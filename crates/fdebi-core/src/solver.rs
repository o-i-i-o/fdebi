//! varisat(CDCL SAT)编码的依赖求解器。
//!
//! 求解域:已安装库(可卸载)∪ 仓库候选 ∪ 本地 deb(强制)∪ 批量上下文。
//! 批量上下文是同批前序已判定可安装的本地包:它们按“已安装且必须保持”
//! 参与本包求解,使 A 依赖同批 B 时 A 也能通过预分析。
//! 编码:
//! - 变量 = 选择单元:已安装包"保持安装"或某候选版本"被选中"
//! - 同名二进制包(键)单元两两互斥(AMO)
//! - Depends/Pre-Depends:选中 → 每个依赖组至少一个满足者(直接命中或虚拟提供);
//!   架构限定按 Debian Multi-Arch 规则匹配
//! - Conflicts/Breaks:互斥子句(Replaces 不豁免:dpkg 会卸载被替换包)
//! - Essential/Protected 包强制同键包保持存在(保护性约束)
//!
//! 求解策略:已装包默认全部保持(apt 语义快路径)→ 必要时退回假设式
//! 迭代精化(最小化卸载、新装键优先新版本)。
//!
//! 失败原因统一为"求解失败"类消息(不逐条罗列);or 组解析交给 SAT
//! 而非首分支回溯。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use sha2::{Digest, Sha256};
use varisat::{ExtendFormula, Lit, Solver};

use crate::batch::{self, LocalMeta};
use crate::debfile::DebFile;
use crate::error::FdebiError;
use crate::i18n::{gettext, tf};
use crate::sysstate::{Dep, Pkg, SysState, base_name};
use crate::version::cmp_version;

/// 下载坐标(仓库候选被选中时生成;本地 deb 直接走 dpkg -i)
#[derive(Debug, Clone)]
pub struct DownloadSpec {
    pub name: String,
    pub version: String,
    pub url: String,
    pub dest: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub trusted: bool,
}

/// 待安装包的变更类型(相对当前已装版本)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    New,
    Upgrade,
    Downgrade,
    Reinstall,
}

impl ChangeKind {
    /// D-Bus/AnalyzeResult 线型标签
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Upgrade => "upgrade",
            Self::Downgrade => "downgrade",
            Self::Reinstall => "reinstall",
        }
    }

    /// 线型标签 → 枚举(未知标签按新装处理,保证旧客户端/新守护进程兼容)
    pub fn from_arg(s: &str) -> Self {
        match s {
            "upgrade" => Self::Upgrade,
            "downgrade" => Self::Downgrade,
            "reinstall" => Self::Reinstall,
            _ => Self::New,
        }
    }
}

/// 单个安装项的分类明细(GUI/CLI 呈现"新装/升级/降级/重装")
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallChange {
    pub name: String,
    pub kind: ChangeKind,
    /// 已装版本(新装为空串)
    pub old_version: String,
    /// 候选版本
    pub new_version: String,
}

/// 求解结果中的变更集(名称列表 + 分类明细,GUI 呈现用)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub install: Vec<String>,
    /// 与 `install` 同序的分类明细
    pub install_details: Vec<InstallChange>,
    pub remove: Vec<String>,
    pub unauthenticated: Vec<String>,
}

/// 完整求解结果
#[derive(Debug, Clone)]
pub struct Resolution {
    pub changes: Changes,
    pub downloads: Vec<DownloadSpec>,
}

/// 依赖检查结论
#[derive(Debug, Clone)]
pub enum Verdict {
    Installable(Resolution),
    Uninstallable(String),
}

/// 选择单元;编号空间:Installed 0..n,随后 Candidate
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Unit {
    /// installed 下标:该包保持安装
    Installed(usize),
    /// all_candidates 下标:该候选被选中
    Candidate(usize),
}

/// SAT 编码器:单元编号 ↔ varisat 变量(var 编号 = 单元编号 + 1)
struct Encoding<'a> {
    sys: &'a SysState,
    /// 本地 deb(独立单元,排在候选之后;不落入 sys 的缓存对象)。
    /// 借用而非持有:索引键可直接借用 sys/local 中的字符串,避免为数万
    /// 单元逐个 clone 包名/键。
    local: Option<&'a crate::sysstate::Candidate>,
    /// 有效已装包 = 系统已装 + 批量上下文。批量分析时,同批前序已判定
    /// 可安装的本地包作为后续包的“已安装”上下文,使 A 依赖同批 B 时
    /// A 也能被判定可安装。
    installed: Vec<&'a Pkg>,
    /// installed 前 n_sys_installed 项为真实已装;其后为批量上下文。
    /// 真实已装可被卸载,批量上下文在本包求解中强制保持(前端整批提交,
    /// 若本包要求卸载批内包,逐包安装必然失败)。
    n_sys_installed: usize,
    /// 批量上下文包键(用于跳过同键旧已装单元的 keep-all 假设与卸载上报)
    extra_keys: HashSet<&'a str>,
    n_installed: usize,
    n_cands: usize,
    /// 虚拟名 → 提供者单元;HashMap 仅做点查(不迭代),比 BTreeMap
    /// 在数万候选规模下插入/查找更快
    providers: HashMap<&'a str, Vec<Unit>>,
    /// 包名 → 全部架构/版本的单元
    by_name: HashMap<&'a str, Vec<Unit>>,
    /// 键 → 单元(AMO 分组)
    groups: HashMap<&'a str, Vec<Unit>>,
}

impl<'a> Encoding<'a> {
    fn new(
        sys: &'a SysState,
        local: Option<&'a crate::sysstate::Candidate>,
        extra: &'a [Pkg],
    ) -> Self {
        let n_sys_installed = sys.installed.len();
        let local_key = local.map(|l| l.pkg.key.as_str());
        let mut installed: Vec<&'a Pkg> = sys.installed.iter().collect();
        let mut extra_keys: HashSet<&'a str> = HashSet::new();
        for pkg in extra {
            // 与本次本地包同键的上下文包会被本次安装替换,不进入编码;
            // 同键重复上下文保留最后一个(批内后续版本覆盖前序版本)。
            if Some(pkg.key.as_str()) == local_key {
                continue;
            }
            if let Some(pos) = installed[n_sys_installed..]
                .iter()
                .position(|p| p.key == pkg.key)
            {
                installed[n_sys_installed + pos] = pkg;
            } else {
                extra_keys.insert(pkg.key.as_str());
                installed.push(pkg);
            }
        }
        let n_installed = installed.len();
        let n_cands = sys.all_candidates.len();
        let cap = n_installed + n_cands + usize::from(local.is_some());
        let mut providers: HashMap<&str, Vec<Unit>> = HashMap::with_capacity(cap);
        let mut by_name: HashMap<&str, Vec<Unit>> = HashMap::with_capacity(cap);
        let mut groups: HashMap<&str, Vec<Unit>> = HashMap::with_capacity(cap);
        let mut push = |u: Unit, pkg: &'a Pkg| {
            by_name.entry(pkg.name.as_str()).or_default().push(u);
            for p in &pkg.provides {
                providers.entry(p.0.as_str()).or_default().push(u);
            }
            groups.entry(pkg.key.as_str()).or_default().push(u);
        };
        for (i, pkg) in installed.iter().enumerate() {
            push(Unit::Installed(i), pkg);
        }
        for (c, cand) in sys.all_candidates.iter().enumerate() {
            push(Unit::Candidate(c), &cand.pkg);
        }
        if let Some(local) = local {
            push(Unit::Candidate(n_cands), &local.pkg);
        }
        Self {
            sys,
            local,
            installed,
            n_sys_installed,
            extra_keys,
            n_installed,
            n_cands,
            providers,
            by_name,
            groups,
        }
    }

    fn unit(&self, idx: usize) -> Unit {
        if idx < self.n_installed {
            Unit::Installed(idx)
        } else {
            Unit::Candidate(idx - self.n_installed)
        }
    }

    /// 单元 → 统一编号(SAT 模型下标空间:Installed 0..n,随后 Candidate)
    fn unit_idx(&self, u: Unit) -> usize {
        match u {
            Unit::Installed(i) => i,
            Unit::Candidate(c) => self.n_installed + c,
        }
    }

    fn plit(&self, idx: usize) -> Lit {
        Lit::from_dimacs((idx + 1) as isize)
    }

    fn nlit(&self, idx: usize) -> Lit {
        Lit::from_dimacs(-((idx + 1) as isize))
    }

    fn meta(&self, u: Unit) -> &Pkg {
        match u {
            Unit::Installed(i) => self.installed[i],
            Unit::Candidate(c) => {
                if c >= self.n_cands {
                    &self.local.expect("local unit present").pkg
                } else {
                    &self.sys.all_candidates[c].pkg
                }
            }
        }
    }

    /// 依赖满足者:直接命中与虚拟提供的并集(or 组取舍交给 SAT)。
    /// 曾用"直连优先、无直连才看提供":仓库存在同名候选时已装提供者
    /// 被排除出依赖子句,keep-all 模型被迫安装无关候选(如已由
    /// sysvinit-utils 提供的 lsb-base 仍被要求安装仓库候选)。
    /// 版本化约束经虚拟提供命中时要求版本化提供(dpkg ≥1.17.11 语义)。
    /// depender_arch 是发起依赖的包自身架构(arch:all 由匹配函数按 native 处理),
    /// 无限定依赖的跨架构匹配必须据此判断。
    ///
    /// 复用调用方缓冲(依赖子句生成在真实索引规模下调用数十万次,
    /// 逐次分配是 resolve 的主要开销)。
    fn satisfiers_into(&self, d: &Dep, depender_arch: &str, out: &mut Vec<Unit>) {
        out.clear();
        if let Some(units) = self.by_name.get(base_name(&d.name)) {
            out.extend(units.iter().copied().filter(|&u| {
                let pkg = self.meta(u);
                dep_name_matches(&d.name, pkg, depender_arch, self.sys.native_arch.as_str())
                    && ver_matches(&pkg.version, &d.oper, &d.ver)
            }));
        }
        if let Some(units) = self.providers.get(base_name(&d.name)) {
            out.extend(
                units
                    .iter()
                    .copied()
                    .filter(|&u| self.provide_matches(u, d, depender_arch)),
            );
        }
    }

    /// 提供命中:虚拟名 + 架构规则 + 版本约束(无版本约束恒真;
    /// 有版本约束时必须存在匹配的版本化提供)
    fn provide_matches(&self, u: Unit, d: &Dep, depender_arch: &str) -> bool {
        let pkg = self.meta(u);
        if !dep_arch_matches(&d.name, pkg, depender_arch, self.sys.native_arch.as_str()) {
            return false;
        }
        if d.ver.is_empty() || d.oper.is_empty() {
            return true;
        }
        pkg.provides.iter().any(|(n, pv)| {
            n == base_name(&d.name)
                && pv
                    .as_ref()
                    .is_some_and(|pv| ver_matches(pv, &d.oper, &d.ver))
        })
    }

    /// U 的 Conflicts/Breaks 条目 c 是否命中单元 v。
    /// 冲突关系的架构语义与依赖不同:无限定名匹配任意架构,
    /// ":any" 也匹配任意架构(Debian Policy 7.1;已用 dpkg 实测)。
    fn hits(&self, c: &Dep, v: Unit) -> bool {
        let native = self.sys.native_arch.as_str();
        let pkg = self.meta(v);
        if relation_covers(&c.name, pkg, native) {
            c.ver.is_empty() || ver_matches(&pkg.version, &c.oper, &c.ver)
        } else if self
            .providers
            .get(base_name(&c.name))
            .is_some_and(|ps| ps.contains(&v))
        {
            // 提供命中:版本化约束仅适用版本化提供
            // (否则 dpkg 的版本化 Breaks 会误伤无版本提供者,如
            //  dpkg Breaks lsb-base (<< x) 对 sysvinit-utils 的无版本提供)
            relation_arch_matches(&c.name, pkg, native) && self.provide_ver_matches(v, c)
        } else {
            false
        }
    }

    /// 提供命中时的版本约束检查(架构由调用方另行检查)
    fn provide_ver_matches(&self, u: Unit, d: &Dep) -> bool {
        if d.ver.is_empty() || d.oper.is_empty() {
            return true;
        }
        self.meta(u).provides.iter().any(|(n, pv)| {
            n == base_name(&d.name)
                && pv
                    .as_ref()
                    .is_some_and(|pv| ver_matches(pv, &d.oper, &d.ver))
        })
    }

    /// 单个依赖组的子句:¬idx ∨ 各备选的满足者(与全量编码同构)
    fn dep_group_clause(
        &self,
        idx: usize,
        group: &[Dep],
        solver: &mut Solver,
        lits: &mut Vec<Lit>,
        sats: &mut Vec<Unit>,
    ) {
        let depender_arch = self.meta(self.unit(idx)).arch.as_str();
        lits.clear();
        lits.push(self.nlit(idx));
        for d in group {
            sats.clear();
            self.satisfiers_into(d, depender_arch, sats);
            lits.extend(sats.iter().map(|&s| self.plit_of(s)));
        }
        add_clause(solver, lits);
    }

    /// 单元的全部依赖子句(含 Pre-Depends)
    fn add_dep_clauses(
        &self,
        idx: usize,
        solver: &mut Solver,
        lits: &mut Vec<Lit>,
        sats: &mut Vec<Unit>,
    ) {
        let meta = self.meta(self.unit(idx));
        for group in meta.depends.iter().chain(meta.pre_depends.iter()) {
            self.dep_group_clause(idx, group, solver, lits, sats);
        }
    }

    /// 依赖闭包:从种子单元出发,经 Depends/Pre-Depends 的全部满足者
    /// 可达的单元集(satisfiers 含直接命中与虚拟提供,覆盖全部候选版本)
    fn reachable_closure(&self, seeds: impl IntoIterator<Item = usize>) -> HashSet<usize> {
        let mut seen: HashSet<usize> = seeds.into_iter().collect();
        let mut queue: Vec<usize> = seen.iter().copied().collect();
        let mut sats: Vec<Unit> = Vec::new();
        while let Some(idx) = queue.pop() {
            let meta = self.meta(self.unit(idx));
            let depender_arch = meta.arch.as_str();
            for group in meta.depends.iter().chain(meta.pre_depends.iter()) {
                for d in group {
                    self.satisfiers_into(d, depender_arch, &mut sats);
                    for u in sats.drain(..) {
                        let ui = self.unit_idx(u);
                        if seen.insert(ui) {
                            queue.push(ui);
                        }
                    }
                }
            }
        }
        seen
    }
}

/// 添加子句(排序去重,空子句即 UNSAT 由求解器报告);复用调用方缓冲
fn add_clause(solver: &mut Solver, lits: &mut Vec<Lit>) {
    lits.sort();
    lits.dedup();
    solver.add_clause(lits);
}

/// 依赖的架构限定是否命中给定包(Debian Multi-Arch 规范,已用 dpkg 实测):
/// - 无限定:同架构(arch:all 依赖方按 native 处理)/ arch:all /
///   Multi-Arch: foreign;
/// - `:any`:仅 Multi-Arch: allowed(arch:all 也需标记 allowed);
/// - 显式架构:精确匹配;显式本机架构同时接受 arch:all。
///
/// `:native` 不是二进制依赖的限定符(dpkg 1.23 只认真实架构名与 `any`,
/// 实测将其当作字面架构名 "native",永不命中;该写法仅用于构建依赖),
/// 因此这里不特殊处理,按显式架构规则匹配。
fn dep_arch_matches(dep_name: &str, pkg: &Pkg, depender_arch: &str, native_arch: &str) -> bool {
    let depender_arch = if depender_arch.is_empty() || depender_arch == "all" {
        native_arch
    } else {
        depender_arch
    };
    match dep_name.split_once(':').map(|(_, a)| a) {
        Some("any") => pkg.multi_arch == "allowed",
        Some(a) => pkg.arch == a || (a == native_arch && pkg.arch == "all"),
        None => pkg.arch == depender_arch || pkg.arch == "all" || pkg.multi_arch == "foreign",
    }
}

/// 依赖名(含 :arch 限定)是否命中包的 name 与架构
fn dep_name_matches(dep_name: &str, pkg: &Pkg, depender_arch: &str, native_arch: &str) -> bool {
    pkg.name == base_name(dep_name) && dep_arch_matches(dep_name, pkg, depender_arch, native_arch)
}

/// Conflicts/Breaks 的架构限定是否命中(与依赖规则不同):
/// 无限定与 `:any` 均匹配任意架构;显式本机架构接受 arch:all;
/// 其余显式架构精确匹配。`:native` 同样按字面架构名处理(见
/// [`dep_arch_matches`])。已用 dpkg 实测。
fn relation_arch_matches(dep_name: &str, pkg: &Pkg, native_arch: &str) -> bool {
    match dep_name.split_once(':').map(|(_, a)| a) {
        None | Some("any") => true,
        Some(a) => pkg.arch == a || (a == native_arch && pkg.arch == "all"),
    }
}

/// 冲突名是否命中包的 name 与架构
fn relation_covers(dep_name: &str, pkg: &Pkg, native_arch: &str) -> bool {
    pkg.name == base_name(dep_name) && relation_arch_matches(dep_name, pkg, native_arch)
}

/// Conflicts/Breaks 关系是否命中包:真实名或虚拟 Provides 均可,含版本约束
/// (与依赖不同,虚拟名不要求版本化提供才能命中)。
fn conflict_hits(c: &Dep, pkg: &Pkg, native_arch: &str) -> bool {
    let ver_ok = |v: &str| c.ver.is_empty() || ver_matches(v, &c.oper, &c.ver);
    if relation_covers(&c.name, pkg, native_arch) && ver_ok(&pkg.version) {
        return true;
    }
    if !relation_arch_matches(&c.name, pkg, native_arch) {
        return false;
    }
    let base = base_name(&c.name);
    pkg.provides.iter().any(|(n, pv)| {
        n == base
            && (c.ver.is_empty()
                || c.oper.is_empty()
                || pv
                    .as_ref()
                    .is_some_and(|pv| ver_matches(pv, &c.oper, &c.ver)))
    })
}

/// dpkg 关系操作符版本匹配("<"/">" 为 "<<"(">>") 的旧写法)
pub(crate) fn ver_matches(v: &str, oper: &str, w: &str) -> bool {
    if oper.is_empty() || w.is_empty() {
        return true;
    }
    let c = cmp_version(v, w);
    match oper {
        "<=" => c != std::cmp::Ordering::Greater,
        ">=" => c != std::cmp::Ordering::Less,
        "<<" | "<" => c == std::cmp::Ordering::Less,
        ">>" | ">" => c == std::cmp::Ordering::Greater,
        "=" => c == std::cmp::Ordering::Equal,
        _ => true,
    }
}

/// 单个包是否满足依赖表达式(直接同名或虚拟提供,含架构/版本约束)
fn pkg_satisfies(pkg: &Pkg, d: &Dep, depender_arch: &str, native_arch: &str) -> bool {
    if dep_name_matches(&d.name, pkg, depender_arch, native_arch)
        && ver_matches(&pkg.version, &d.oper, &d.ver)
    {
        return true;
    }
    if !dep_arch_matches(&d.name, pkg, depender_arch, native_arch) {
        return false;
    }
    pkg.provides.iter().any(|(n, pv)| {
        n == base_name(&d.name)
            && (d.ver.is_empty()
                || d.oper.is_empty()
                || pv
                    .as_ref()
                    .is_some_and(|pv| ver_matches(pv, &d.oper, &d.ver)))
    })
}

/// 一条反向依赖告警:卸载某包会破坏 `package` 的依赖组 `requires`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseDepend {
    pub package: String,
    /// 依赖组原文(备选以 " | " 分隔)
    pub requires: String,
}

/// 反向依赖预检(对应 deepin `packageReverseDependsList`,但只做只读告警)。
///
/// 仅检查 Depends/Pre-Depends(忽略 Recommends/Suggests,与 dpkg 阻止卸载的
/// 关系一致)。只有"移除前由待卸载包满足、移除后其余已装包都无法满足"的
/// 依赖组才算本次卸载引入的破坏;系统本来就未满足的依赖不报告。
pub fn reverse_dependents(sys: &SysState, removed: &[String]) -> Vec<ReverseDepend> {
    let removed_pkgs: Vec<&Pkg> = sys
        .installed
        .iter()
        .filter(|p| {
            removed
                .iter()
                .any(|r| r == &p.key || r == &p.name || r == &format!("{}:{}", p.name, p.arch))
        })
        .collect();
    if removed_pkgs.is_empty() {
        return Vec::new();
    }
    let removed_keys: HashSet<&str> = removed_pkgs.iter().map(|p| p.key.as_str()).collect();
    let remaining: Vec<&Pkg> = sys
        .installed
        .iter()
        .filter(|p| !removed_keys.contains(p.key.as_str()))
        .collect();
    let native = sys.native_arch.as_str();
    // 架构判定必须用“依赖方”的架构,而不是满足者的架构
    let satisfied = |group: &[Dep], pool: &[&Pkg], depender_arch: &str| {
        group.iter().any(|d| {
            pool.iter()
                .any(|p| pkg_satisfies(p, d, depender_arch, native))
        })
    };
    let mut out: Vec<ReverseDepend> = Vec::new();
    for pkg in &remaining {
        for group in pkg.depends.iter().chain(pkg.pre_depends.iter()) {
            if satisfied(group, &remaining, &pkg.arch) {
                continue;
            }
            // 移除前该组只由待卸载包满足 → 本次卸载会把它变成未满足
            let was_satisfied = group.iter().any(|d| {
                removed_pkgs
                    .iter()
                    .any(|p| pkg_satisfies(p, d, &pkg.arch, native))
            });
            if was_satisfied {
                out.push(ReverseDepend {
                    package: pkg.name.clone(),
                    requires: group
                        .iter()
                        .map(|d| d.name.clone())
                        .collect::<Vec<_>>()
                        .join(" | "),
                });
            }
        }
    }
    out.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.requires.cmp(&b.requires))
    });
    out.dedup();
    out
}

/// 检测安装本地包是否会让已装依赖方因“虚拟包提供者消失”而损坏。
///
/// 触发条件:某个已装包(依赖方)的 Depends/Pre-Depends 组引用了某个虚拟名,
/// 该虚拟名在安装前由本地包的旧版本或本次将为冲突而移除的包提供,而安装后
/// 不再由本地新版本、计划新装的包或保留的已装包提供。此时依赖方会被 dpkg
/// 停在未配置状态(或被求解器纳入卸载),属于用户未预期的静默破坏。
///
/// 返回 (依赖方, 虚拟名)。显式 Conflicts/Breaks 命中的依赖方不报告
/// (用户已确认该冲突)。
fn lost_provides_breakage(sys: &SysState, local: &Pkg, changes: &Changes) -> Vec<(String, String)> {
    let native = sys.native_arch.as_str();
    let removed: HashSet<&str> = changes.remove.iter().map(String::as_str).collect();
    // 本次将升级/重装的包:其旧已装版本即将被替换,不能当作“仍保留的
    // 提供者”(新版本由 planned 代表)。
    let installing: HashSet<&str> = changes.install.iter().map(String::as_str).collect();
    let remaining: Vec<&Pkg> = sys
        .installed
        .iter()
        .filter(|p| {
            p.key != local.key
                && !removed.contains(p.key.as_str())
                && !installing.contains(p.key.as_str())
        })
        .collect();
    // 本次求解计划新装的仓库候选。按 install_details 的 new_version 定位
    // 实际选中的版本,不能用该 key 的全部候选版本。
    let selected: HashMap<&str, &str> = changes
        .install_details
        .iter()
        .map(|d| (d.name.as_str(), d.new_version.as_str()))
        .collect();
    let planned: Vec<&Pkg> = changes
        .install
        .iter()
        .filter(|k| *k != &local.key)
        .filter_map(|k| {
            let list = sys.candidates.get(k)?;
            let want = selected.get(k.as_str());
            list.iter()
                .map(|&i| &sys.all_candidates[i].pkg)
                .find(|p| want.is_none_or(|w| p.version == *w))
        })
        .collect();
    // 安装后仍存在的提供者
    let after: Vec<&Pkg> = std::iter::once(local)
        .chain(planned.iter().copied())
        .chain(remaining.iter().copied())
        .collect();

    // 可能消失的提供者:本地包旧版本 + 本次所有被移除包(含冲突移除)。
    let mut former: Vec<&Pkg> = Vec::new();
    if let Some(old) = sys.installed.iter().find(|p| p.key == local.key) {
        former.push(old);
    }
    for key in &changes.remove {
        if key == &local.key {
            continue;
        }
        if let Some(p) = sys.installed.iter().find(|p| &p.key == key) {
            former.push(p);
        }
    }
    // 这些旧提供者提供的虚拟名(名字层面;版本变化由下面的 pkg_satisfies 判断)
    let lost_names: HashSet<&str> = former
        .iter()
        .flat_map(|p| p.provides.iter().map(|(n, _)| n.as_str()))
        .collect();
    if lost_names.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<(String, String)> = Vec::new();
    for dep_pkg in &sys.installed {
        // 本地包自身旧版本由新版本代表,不作为依赖方检查
        if dep_pkg.key == local.key {
            continue;
        }
        // 显式 Conflicts/Breaks 命中的依赖方是用户确认的冲突解决,不报告
        let explicitly_removed = local
            .conflicts
            .iter()
            .chain(local.breaks.iter())
            .flatten()
            .any(|c| conflict_hits(c, dep_pkg, native));
        if explicitly_removed {
            continue;
        }
        for group in dep_pkg.depends.iter().chain(dep_pkg.pre_depends.iter()) {
            // 组里是否引用了旧提供者给出的虚拟名
            let Some(lost_name) = group
                .iter()
                .map(|d| base_name(&d.name))
                .find(|n| lost_names.contains(n))
            else {
                continue;
            };
            // 安装前该组必须确实被满足;系统本来就未满足的依赖不报告
            let satisfied_before = group.iter().any(|d| {
                sys.installed
                    .iter()
                    .any(|p| pkg_satisfies(p, d, &dep_pkg.arch, native))
            });
            if !satisfied_before {
                continue;
            }
            // 安装后能否由新 deb、计划新装的包或保留的已装包满足
            let still_satisfied = group.iter().any(|d| {
                after
                    .iter()
                    .any(|p| pkg_satisfies(p, d, &dep_pkg.arch, native))
            });
            if !still_satisfied {
                out.push((dep_pkg.key.clone(), lost_name.to_string()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 主入口:在给定系统状态上求解安装 deb(不修改 sys)。
pub fn resolve(sys: &SysState, deb: &DebFile) -> Result<Verdict, FdebiError> {
    resolve_with_installed(sys, deb, &[])
}

/// 求解安装 deb,并把 `extra` 作为额外已安装包(批量分析上下文)。
///
/// 批量分析时,同批前序已判定可安装的本地包进入 `extra`:后续包依赖它们
/// 时无需再要求从仓库安装。`extra` 在本包求解中强制保持安装,因此本包
/// 若与批内包冲突会判定不可安装(逐包安装时该冲突同样会失败)。
pub fn resolve_with_installed(
    sys: &SysState,
    deb: &DebFile,
    extra: &[Pkg],
) -> Result<Verdict, FdebiError> {
    let name = deb.field_trimmed("Package").unwrap_or("").to_string();
    let version = deb.field_trimmed("Version").unwrap_or("").to_string();
    let arch = deb.field_trimmed("Architecture").unwrap_or("").to_string();

    // control 缺少 Package/Version/Architecture 时不能进入求解:dpkg 同样
    // 拒绝这种包;旧实现把空架构默认成 all,会给出与 dpkg 不符的结论。
    if name.is_empty() || version.is_empty() || arch.is_empty() {
        return Ok(Verdict::Uninstallable(gettext(
            "Invalid package: missing Package, Version or Architecture field",
        )));
    }
    // 版本号语法按 dpkg parseversion 规则校验:非法版本 dpkg 会拒绝安装,
    // 不能把 `1.0-`/`x:1.0` 之类静默当作可比较版本给出结论。
    if !crate::version::version_is_valid(&version) {
        return Ok(Verdict::Uninstallable(tf(
            "Invalid package: invalid version '{0}'",
            &[&version],
        )));
    }

    // 架构检查(dpkg 语义)
    let mut archs = vec![sys.native_arch.clone(), "all".to_string()];
    archs.extend(sys.foreign_arches.iter().cloned());
    if !archs.contains(&arch) {
        return Ok(Verdict::Uninstallable(tf(
            "Wrong architecture '{0}'",
            &[&arch],
        )));
    }

    // 降级拒绝(dpkg 语义;重装同版本放行)。批量上下文里同键包也算
    // 已装:批内先装的新版本不得被后一个 deb 静默降级。
    let key = if arch == "all" || arch == sys.native_arch {
        name.clone()
    } else {
        format!("{}:{}", name, arch)
    };
    let installed = sys
        .installed_version(&key)
        .map(str::to_string)
        .into_iter()
        .chain(
            extra
                .iter()
                .filter(|p| p.key == key)
                .map(|p| p.version.clone()),
        )
        .max_by(|a, b| cmp_version(a, b));
    if let Some(installed) = installed
        && cmp_version(&installed, &version) == std::cmp::Ordering::Greater
    {
        return Ok(Verdict::Uninstallable(gettext(
            "A later version is already installed",
        )));
    }

    let local = local_candidate(deb, &sys.native_arch);
    Ok(encode_and_solve_with_extra(sys, &local, extra))
}

/// 批量分析:按批内 Depends/Pre-Depends 拓扑序逐包求解,并把前面已判定
/// 可安装的本地包作为后续包的已安装上下文。
///
/// 返回值与输入一一对应。无法同时安装的批内包(版本冲突/Conflicts)会在
/// 后求解的那一项上报不可安装,避免前端把整批提交后逐包安装才失败。
pub fn resolve_batch(sys: &SysState, debs: &[&DebFile]) -> Vec<Result<Verdict, FdebiError>> {
    let metas: Vec<LocalMeta<'_>> = debs
        .iter()
        .map(|deb| LocalMeta {
            name: deb.field_trimmed("Package").unwrap_or(""),
            version: deb.field_trimmed("Version").unwrap_or(""),
            depends: deb.field_trimmed("Depends").unwrap_or(""),
            pre_depends: deb.field_trimmed("Pre-Depends").unwrap_or(""),
            provides: deb.field_trimmed("Provides").unwrap_or(""),
        })
        .collect();
    let order = batch::order_by_dependencies(&metas);

    // 批内模拟状态:前序包的 install/remove 必须反映到后续求解中,
    // 否则会按“系统仍保持原样”给出与实际逐包安装不符的结论。
    let mut sim = sys.clone();
    let mut results: Vec<Option<Result<Verdict, FdebiError>>> = debs.iter().map(|_| None).collect();
    let mut extra: Vec<Pkg> = Vec::new();
    for &i in &order {
        let verdict = resolve_with_installed(&sim, debs[i], &extra);
        if let Ok(Verdict::Installable(r)) = &verdict {
            let pkg = local_candidate(debs[i], &sys.native_arch).pkg;
            // 批内同键包只保留最后一个(安装顺序上的后续版本覆盖前序版本)
            extra.retain(|p| p.key != pkg.key);
            extra.push(pkg.clone());

            // 先应用 remove,再加入本次新装/升级的仓库依赖版本
            sim.installed
                .retain(|p| !r.changes.remove.iter().any(|k| k == &p.key));
            for detail in &r.changes.install_details {
                if detail.name == pkg.key {
                    continue; // 本地包由 extra 强制保持,不进入模拟已装
                }
                let Some(cands) = sim.candidates.get(&detail.name) else {
                    continue;
                };
                let Some(&ci) = cands
                    .iter()
                    .find(|&&ci| sim.all_candidates[ci].pkg.version == detail.new_version)
                else {
                    continue;
                };
                let installed_pkg = sim.all_candidates[ci].pkg.clone();
                sim.installed.retain(|p| p.key != installed_pkg.key);
                sim.installed.push(installed_pkg);
            }
            sim.installed.sort_by(|a, b| a.key.cmp(&b.key));
            sim.index.clear();
            for (idx, p) in sim.installed.iter().enumerate() {
                sim.index.entry(p.key.clone()).or_insert(idx);
                sim.index
                    .entry(format!("{}:{}", p.name, p.arch))
                    .or_insert(idx);
                sim.index.entry(p.name.clone()).or_insert(idx);
            }
        }
        results[i] = Some(verdict);
    }
    results
        .into_iter()
        .map(|r| r.expect("topological order covers every input"))
        .collect()
}

/// 本地 deb → 候选元数据(键派生与 SysState::load 同规则)
fn local_candidate(deb: &DebFile, native_arch: &str) -> crate::sysstate::Candidate {
    let pkg = crate::sysstate::pkg_from_fields(|n| deb.field_trimmed(n), native_arch)
        .expect("DebFile::open 已校验 Package 字段");
    crate::sysstate::Candidate {
        pkg,
        repo: None,
        repo_filename: String::new(),
        sha256: String::new(),
        size: 0,
        local_path: Some(deb.path().to_path_buf()),
    }
}

/// SAT 模型 → 必要选中集(贪心闭包提取)。
///
/// 求解器返回的是全变量赋值模型:与安装无关的自由变量可能被启发式
/// 置真(真实索引规模下曾把 qemu-hwe/dbus-x11 等无关候选拉进变更集),
/// 且已装包的依赖组即使已有保持的已装满足者,模型也可能冗余置真其他
/// 候选满足者。这里从模型真值中的"保持的已装单元 ∪ 本地 deb"出发,
/// 逐组贪心:组已被必要集满足则不新增;否则按 satisfiers 顺序(直连
/// 在前、贴近 apt 的命名偏好)取首个模型置真的满足者。所得子集仍是
/// 原公式模型:每个必需单元的每个依赖组都有必要集内的满足者;
/// AMO/冲突子句对真值子集封闭(子集不引入新的同为真对)。
fn extract_needed(enc: &Encoding<'_>, model: &HashSet<usize>) -> BTreeSet<usize> {
    // 已装保持集:模型真值中的已装单元全部保留(不参与可达性裁剪)。
    // BTreeSet 保证结果按单元编号确定有序(GUI/下载/安装顺序可复现)。
    let mut needed: BTreeSet<usize> = (0..enc.n_installed).filter(|i| model.contains(i)).collect();
    if enc.local.is_some() {
        needed.insert(enc.n_installed + enc.n_cands);
    }
    // Essential/Protected 保护子句是“同键任一单元”:若旧单元在模型中为假
    // (被冲突迫使升级),必须把模型中为真的同键候选加入必要集,否则
    // extract_needed 会丢掉升级候选,dpkg 执行时变成卸载 Essential。
    for pkg in &enc.installed {
        if !(pkg.essential || pkg.protected) {
            continue;
        }
        let Some(units) = enc.groups.get(pkg.key.as_str()) else {
            continue;
        };
        if units.iter().any(|&u| needed.contains(&enc.unit_idx(u))) {
            continue;
        }
        if let Some(&u) = units.iter().find(|&&u| model.contains(&enc.unit_idx(u))) {
            needed.insert(enc.unit_idx(u));
        }
    }
    let mut queue: Vec<usize> = needed.iter().copied().collect();
    // 复用 satisfier 缓冲:每个依赖组只查一次,避免 satisfiers() 的重复分配。
    let mut sats: Vec<Unit> = Vec::new();
    while let Some(idx) = queue.pop() {
        let meta = enc.meta(enc.unit(idx));
        let depender_arch = meta.arch.as_str();
        for group in meta.depends.iter().chain(meta.pre_depends.iter()) {
            let mut satisfied = false;
            let mut chosen = None;
            for d in group {
                enc.satisfiers_into(d, depender_arch, &mut sats);
                // 组已被必要集满足则不新增(模型可能冗余置真其他满足者)
                if sats.iter().any(|&s| needed.contains(&enc.unit_idx(s))) {
                    satisfied = true;
                    break;
                }
                // 组未被满足:按 satisfiers 顺序取首个模型置真的满足者
                if chosen.is_none() {
                    chosen = sats
                        .iter()
                        .map(|&s| enc.unit_idx(s))
                        .find(|&s_idx| model.contains(&s_idx));
                }
            }
            if satisfied {
                continue;
            }
            if let Some(s_idx) = chosen
                && needed.insert(s_idx)
            {
                queue.push(s_idx);
            }
        }
    }
    needed
}

/// 假设求解 + 模型验证(依赖子句惰性编码的收敛循环)。
///
/// 子句库只含已装单元与本地 deb 的全部依赖子句;仓库候选的依赖子句按需
/// 补加:每轮只处理"模型真值中尚未编码的单元",为其全部依赖组补加子句
/// 后重解(varisat 增量接口,已学子句保留)。子句一旦入库,「单元为真 ⇒
/// 组内必有真满足者」由公式自身保证,已编码单元无需随模型重查 —— 曾按
/// "在模型内已满足则跳过补码"验证:满足者无子句钉住,下一轮被求解器
/// 翻转,组再次失配,收敛循环可跑上千轮并全量重查真值单元(真实索引
/// 规模下 resolve 超 20s,其中 satisfiers 查找占九成)。
/// - 返回 None:当前子句库在假设下 UNSAT —— 子句库 ⊆ 全公式,子句集越小
///   可满足性越宽松,故全公式必 UNSAT,结论可直接采信;
/// - 返回 Some:验证通过时模型满足全公式(假值单元的依赖子句被 ¬u 平凡
///   满足);返回原始模型,必要集由调用方按需提取(逐包保持试探只消费
///   "已装单元是否保留",全量提取留到最后做一次)。
///
/// 验证按单元编号升序扫描,同一输入的补加次序确定,结果可复现。
fn solve_verified(
    solver: &mut Solver,
    enc: &Encoding<'_>,
    forced: &[Lit],
    encoded: &mut HashSet<usize>,
    lits: &mut Vec<Lit>,
    sats: &mut Vec<Unit>,
) -> Option<HashSet<usize>> {
    loop {
        solver.assume(forced);
        if !solver.solve().unwrap_or(false) {
            return None;
        }
        let model: HashSet<usize> = solver
            .model()
            .unwrap_or_default()
            .iter()
            .filter(|l| l.is_positive())
            .map(|l| l.index())
            .collect();
        let mut true_units: Vec<usize> = model.iter().copied().collect();
        true_units.sort_unstable();
        let mut added = false;
        for idx in true_units {
            // 已编码单元的依赖子句在库内,任何模型都满足它,直接跳过
            if !encoded.insert(idx) {
                continue;
            }
            enc.add_dep_clauses(idx, solver, lits, sats);
            added = true;
        }
        if !added {
            return Some(model);
        }
    }
}

#[cfg(test)]
fn encode_and_solve(sys: &SysState, local: &crate::sysstate::Candidate) -> Verdict {
    encode_and_solve_with_extra(sys, local, &[])
}

fn encode_and_solve_with_extra(
    sys: &SysState,
    local: &crate::sysstate::Candidate,
    extra: &[Pkg],
) -> Verdict {
    let enc = Encoding::new(sys, Some(local), extra);
    let n_units = enc.n_installed + enc.n_cands + usize::from(enc.local.is_some());
    let local_idx = enc
        .local
        .as_ref()
        .map(|_| enc.n_installed + enc.n_cands)
        .expect("resolve 已注入本地候选");

    let mut solver = Solver::new();
    let mut lits: Vec<Lit> = Vec::new();
    let mut sats: Vec<Unit> = Vec::new();

    // 目标:本地 deb 强制选中
    lits.push(enc.plit(local_idx));
    add_clause(&mut solver, &mut lits);

    // 批量上下文包强制保持安装:它们已由同批前序分析判定可安装,前端会
    // 一并提交;本包若要求卸载其中某个,逐包安装时必然失败。真实已装包
    // 仍可被卸载(keep-all 失败时按失败核放宽)。
    for i in enc.n_sys_installed..enc.n_installed {
        lits.clear();
        lits.push(enc.plit(i));
        add_clause(&mut solver, &mut lits);
    }

    // Essential/Protected 包强制保持安装(保护性约束,dpkg 语义:
    // Essential 是 --force-remove-essential、Protected 是 --force-remove-protected
    // 的守门对象;Protected: yes 同样包括 dpkg 兼容的旧写法 Important: yes)。
    // 约束对象是“同 key 的包仍然存在”,而不是“这个已装单元必须为真”:
    // 升级/重装 Essential 包时本地 deb 与已装单元同 key 互斥,若强制旧单元
    // 为真会与本地强制选择 + AMO 直接 UNSAT(曾导致 bash/dpkg 升级误报不可安装)。
    for (i, pkg) in enc.installed.iter().enumerate() {
        if !(pkg.essential || pkg.protected) {
            continue;
        }
        lits.clear();
        match enc.groups.get(pkg.key.as_str()) {
            Some(units) => lits.extend(units.iter().map(|&u| enc.plit_of(u))),
            None => lits.push(enc.plit(i)),
        }
        add_clause(&mut solver, &mut lits);
    }

    // 同键互斥(AMO)。groups 是 HashMap:只对多单元组按 key 排序后编码,
    // 既跳过绝大多数单候选键,也保持子句加入顺序确定(结果可复现)。
    let mut multi_groups: Vec<&str> = enc
        .groups
        .iter()
        .filter(|(_, group)| group.len() > 1)
        .map(|(key, _)| *key)
        .collect();
    multi_groups.sort_unstable();
    for key in multi_groups {
        let group = &enc.groups[key];
        for a in 0..group.len() {
            for b in a + 1..group.len() {
                lits.clear();
                lits.push(enc.nlit_of(group[a]));
                lits.push(enc.nlit_of(group[b]));
                add_clause(&mut solver, &mut lits);
            }
        }
    }

    // Multi-Arch 共装约束:AMO 只按 key 分组,native 裸名与外部架构
    // name:arch 属于不同 key。同名异架构仅在双方 Multi-Arch: same 且
    // 版本相同时允许共存;Architecture: all 不能与同名架构特定包共存。
    let mut base_groups: HashMap<&str, Vec<&str>> = HashMap::new();
    for key in enc.groups.keys() {
        base_groups.entry(base_name(key)).or_default().push(*key);
    }
    for keys in base_groups.values() {
        if keys.len() < 2 {
            continue;
        }
        for a in 0..keys.len() {
            for b in a + 1..keys.len() {
                for &ua in &enc.groups[keys[a]] {
                    for &ub in &enc.groups[keys[b]] {
                        let (pa, pb) = (enc.meta(ua), enc.meta(ub));
                        let coinstallable = pa.multi_arch == "same"
                            && pb.multi_arch == "same"
                            && pa.version == pb.version
                            && pa.arch != "all"
                            && pb.arch != "all";
                        if !coinstallable {
                            lits.clear();
                            lits.push(enc.nlit_of(ua));
                            lits.push(enc.nlit_of(ub));
                            add_clause(&mut solver, &mut lits);
                        }
                    }
                }
            }
        }
    }

    // 依赖子句(含 Pre-Depends,配置顺序由 dpkg 保证)。
    // 惰性编码(CEGAR):仅已装单元与本地 deb 全量编码 —— keep-all 假设下
    // 已装恒真、本地必选,子句必然起作用;仓库候选(数万单元)的依赖子句
    // 只有该候选为真时才影响可满足性,交由 solve_verified 按模型验证补加
    // (真实索引规模下全量编码曾占 resolve 耗时的七成)
    for idx in 0..enc.n_installed {
        enc.add_dep_clauses(idx, &mut solver, &mut lits, &mut sats);
    }
    enc.add_dep_clauses(local_idx, &mut solver, &mut lits, &mut sats);
    // 已装单元与本地 deb 的依赖子句已全量入库,标记为已编码
    let mut encoded: HashSet<usize> = (0..enc.n_installed).collect();
    encoded.insert(local_idx);

    // 可达性剪枝(先于冲突编码计算):varisat 对无约束变量的默认启发式是
    // 置真,未剪枝时每轮收敛都可能把无关候选拉进模型并级联编码其依赖,
    // 收敛轮数与索引规模同阶(实测 1500+ 轮求解、千万次 satisfiers 查找)。
    // 合法方案中的候选必然落在「已装单元 ∪ 本地 deb」的依赖闭包内,
    // 闭包外候选直接 ¬u 封死:不排除任何可行解,只缩小搜索空间。
    let mut reach_seeds: Vec<usize> = (0..enc.n_installed).collect();
    reach_seeds.push(local_idx);
    // Essential/Protected 的保护子句是“同键任一单元”:可能需要一个仅因
    // 替换被冲突的 Essential 包才需要的候选(如 core 2.0)。它不在依赖
    // 闭包内,必须作为种子,否则会被 ¬u 封死导致误报 Uninstallable。
    for pkg in &enc.installed {
        if (pkg.essential || pkg.protected)
            && let Some(units) = enc.groups.get(pkg.key.as_str())
        {
            reach_seeds.extend(units.iter().map(|&u| enc.unit_idx(u)));
        }
    }
    let reachable = enc.reachable_closure(reach_seeds);
    let mut reachable_flag = vec![false; n_units];
    for &idx in &reachable {
        reachable_flag[idx] = true;
    }

    // Conflicts 与 Breaks(按名字索引取 victim,避免全单元平方级扫描)。
    // 两者对 solver 同构(apt 解析语义:breaks 也是互斥约束),作用于全部单元
    // —— 已装×候选(如已装 dpkg Breaks 旧版 lsb-base,候选 lsb-base 不得
    // 被选中降 dead dpkg)与候选×候选(同一变更集内互不相容)都必须编码,
    // 否则违规要到 dpkg 配置阶段(--auto-deconfigure 会把已装受害方降置
    // deconfigured)才暴露。仅"双方均已安装"的存量违规不回溯修复:
    // dpkg 不会重新校验存量态,历史冲突不应当阻断 keep-all 快路径。
    for (idx, &is_reachable) in reachable_flag.iter().enumerate() {
        // 闭包外候选会被 ¬u 封死,其冲突/破坏子句恒被满足,无需编码。
        // 真实索引里可达单元通常只占候选总量的个位数百分比。
        if idx >= enc.n_installed && !is_reachable {
            continue;
        }
        let u = enc.unit(idx);
        let meta = enc.meta(u);
        if meta.conflicts.is_empty() && meta.breaks.is_empty() {
            continue;
        }
        for deps in meta.conflicts.iter().chain(meta.breaks.iter()) {
            for c in deps {
                // hits() 的名字命中 = 直接同名 ∪ 虚拟提供,victim 集按此索引
                let base = base_name(&c.name);
                let mut victims: Vec<Unit> = enc.by_name.get(base).cloned().unwrap_or_default();
                victims.extend(enc.providers.get(base).cloned().unwrap_or_default());
                for v in victims {
                    if v == u {
                        continue;
                    }
                    // 双方均为真实已装:存量态 dpkg 不会重新校验(apt 亦不重排),
                    // 本事务只需不新增违规,历史违规不回溯修复 —— 否则
                    // 真实系统的存量冲突对会破坏 keep-all 快路径。
                    // 批量上下文单元不是真实已装(接口上仍用 Installed 编号),
                    // 它与真实已装包的冲突必须编码,否则会误判可安装。
                    if idx < enc.n_sys_installed
                        && matches!(v, Unit::Installed(j) if j < enc.n_sys_installed)
                    {
                        continue;
                    }
                    // 注意:Replaces 不豁免冲突子句。dpkg 对
                    // Conflicts+Replaces 的实际动作是卸载被替换包(必要时
                    // --auto-deconfigure 反配置其反向依赖),不是允许两者共存。
                    // 曾经的豁免让模型保留受害方、漏掉 remove,反向依赖被
                    // 误判满足,最终 dpkg -i 失败。
                    if enc.hits(c, v) {
                        let v_idx = match v {
                            Unit::Installed(i) => i,
                            Unit::Candidate(c) => enc.n_installed + c,
                        };
                        lits.clear();
                        lits.push(enc.nlit(idx));
                        lits.push(enc.nlit(v_idx));
                        add_clause(&mut solver, &mut lits);
                    }
                }
            }
        }
    }

    // 快路径(apt 语义):已装包默认全部保持安装,卸载仅在冲突/换版强制时发生。

    // 闭包外候选封死(不排除任何可行解,只缩小搜索空间)
    for c in 0..enc.n_cands {
        let idx = enc.n_installed + c;
        if !reachable_flag[idx] {
            lits.clear();
            lits.push(enc.nlit(idx));
            add_clause(&mut solver, &mut lits);
        }
    }

    // keep-all 快路径假设。本地 deb 与同键已装单元在 AMO 组内互斥:
    // 重装/升级/降级场景下若把该已装单元一并保留,快路径必然 UNSAT 而
    // 跌入逐包试探(O(已装数) 次求解)。这些单元无论如何都得让位
    // (remove 组装同样视"被同键新候选替换"为非卸载),排除不影响任何可行解。
    // 批量上下文同键的旧已装单元同理:extra 已由硬子句强制为真,旧单元
    // 必然让位。extra 单元本身不进 keep-all 假设(已硬强制)。
    let local_key = enc.meta(enc.unit(local_idx)).key.as_str();
    let keeps: Vec<Lit> = (0..enc.n_installed)
        .filter(|&i| {
            let key = enc.installed[i].key.as_str();
            key != local_key && !enc.extra_keys.contains(key)
        })
        .map(|i| enc.plit(i))
        .collect();
    // keep-all 失败时,从 UNSAT 失败核中逐个放宽假设,而不是退化为
    // “无假设模型 + 逐包尝试保留”。后者在真实系统上要对数百个被启发式
    // 置假的已装包各做一次增量求解(实测单次 resolve 约 627 次),是冲突
    // 场景的主要开销。核放宽每轮至少去掉一个导致冲突的保留项。
    let mut forced: Vec<Lit> = keeps;
    let mut relaxed: Vec<usize> = Vec::new();
    let mut model: HashSet<usize> = loop {
        if let Some(m) = solve_verified(
            &mut solver,
            &enc,
            &forced,
            &mut encoded,
            &mut lits,
            &mut sats,
        ) {
            break m;
        }
        let pick = {
            let core = solver.failed_core().unwrap_or(&[]);
            core.iter()
                .filter(|lit| lit.is_positive())
                .map(|lit| lit.index())
                .find(|&i| i < enc.n_sys_installed && !relaxed.contains(&i))
        };
        let Some(i) = pick else {
            return Verdict::Uninstallable(gettext(
                "Failed to satisfy all dependencies (conflicting requests or missing packages)",
            ));
        };
        relaxed.push(i);
        let lit = enc.plit(i);
        if let Some(pos) = forced.iter().position(|&l| l == lit) {
            forced.swap_remove(pos);
        }
    };
    // 失败核可能比必要集更大:逐个把放宽项加回,仍然得到最少卸载方案。
    // relaxed 通常只有个位数项,额外求解成本可忽略。
    for &i in &relaxed {
        let mut assumps = forced.clone();
        assumps.push(enc.plit(i));
        if let Some(m) = solve_verified(
            &mut solver,
            &enc,
            &assumps,
            &mut encoded,
            &mut lits,
            &mut sats,
        ) {
            forced = assumps;
            model = m;
        }
    }
    let mut selected = extract_needed(&enc, &model);

    // 精化:优先最新版本 —— 仅对"新装入"的键尝试强制最新非本地候选。
    // 已装包保持安装时不升级(apt 语义);对无关键强制选择会把整个仓库
    // 拉进安装集,且在真实规模(数万键)下产生海量重复求解。
    let kept_installed_keys: HashSet<&str> = enc
        .installed
        .iter()
        .enumerate()
        .filter(|(i, _)| selected.contains(i))
        .map(|(_, p)| p.key.as_str())
        .collect();
    let mut keys_touched: Vec<String> = selected
        .iter()
        .filter_map(|&i| {
            let c = i.checked_sub(enc.n_installed)?;
            (c < enc.n_cands).then(|| sys.all_candidates[c].pkg.key.clone())
        })
        .collect();
    keys_touched.sort();
    keys_touched.dedup();
    for key in keys_touched {
        if kept_installed_keys.contains(key.as_str()) {
            continue;
        }
        let Some(cands) = sys.candidates.get(&key) else {
            continue;
        };
        // add_candidates 已按版本降序排列;手工构造状态时按列表顺序
        let Some(&newest) = cands.iter().find(|&&c| !sys.all_candidates[c].is_local()) else {
            continue;
        };
        let newest_idx = newest + enc.n_installed;
        if selected.contains(&newest_idx) {
            continue;
        }
        let mut assumps = forced.clone();
        assumps.push(enc.plit(newest_idx));
        if let Some(m) = solve_verified(
            &mut solver,
            &enc,
            &assumps,
            &mut encoded,
            &mut lits,
            &mut sats,
        ) {
            forced = assumps;
            selected = extract_needed(&enc, &m);
        }
    }

    // 依赖驱动降级检查:apt/gdebi 不会为满足依赖自动把已装包降级。
    // 本地包自身的降级已由 resolve 前置检查拦截;这里拦住“依赖要求旧版本,
    // 求解器选了一个低于已装版本的仓库候选”的静默降级。
    for &idx in &selected {
        let Some(c) = idx.checked_sub(enc.n_installed) else {
            continue;
        };
        let cand = if c >= enc.n_cands {
            enc.local.expect("local unit present")
        } else {
            &sys.all_candidates[c]
        };
        if cand.is_local() {
            continue;
        }
        if let Some(installed) = enc.installed.iter().find(|p| p.key == cand.pkg.key)
            && cmp_version(&installed.version, &cand.pkg.version) == std::cmp::Ordering::Greater
        {
            return Verdict::Uninstallable(tf(
                "Installing {0} would require downgrading it from {1} to {2}",
                &[&cand.pkg.key, &installed.version, &cand.pkg.version],
            ));
        }
    }

    // 结果组装
    let mut changes = Changes::default();
    let mut downloads = Vec::new();
    let mut install_keys: HashSet<String> = Default::default();
    for &idx in &selected {
        if idx < enc.n_installed {
            continue;
        }
        let cand_ref: &crate::sysstate::Candidate = if idx - enc.n_installed >= enc.n_cands {
            enc.local.expect("local unit present")
        } else {
            &sys.all_candidates[idx - enc.n_installed]
        };
        if install_keys.insert(cand_ref.pkg.key.clone()) {
            let old_version = enc
                .installed
                .iter()
                .find(|p| p.key == cand_ref.pkg.key)
                .map(|p| p.version.clone());
            let kind = match &old_version {
                None => ChangeKind::New,
                Some(old) => match cmp_version(&cand_ref.pkg.version, old) {
                    std::cmp::Ordering::Greater => ChangeKind::Upgrade,
                    std::cmp::Ordering::Less => ChangeKind::Downgrade,
                    std::cmp::Ordering::Equal => ChangeKind::Reinstall,
                },
            };
            changes.install.push(cand_ref.pkg.key.clone());
            changes.install_details.push(InstallChange {
                name: cand_ref.pkg.key.clone(),
                kind,
                old_version: old_version.unwrap_or_default(),
                new_version: cand_ref.pkg.version.clone(),
            });
        }
        if let Some(repo) = &cand_ref.repo {
            let url = format!(
                "{}/{}",
                repo.base_uri.trim_end_matches('/'),
                cand_ref.repo_filename
            );
            if !repo.trusted {
                changes.unauthenticated.push(cand_ref.pkg.key.clone());
            }
            // 缓存键用 sha256(无校验和时用 URL 摘要),不能用仓库文件名
            // basename:不同仓库/套件下同名 deb 会互相覆盖。
            let cache_name = if !cand_ref.sha256.is_empty() {
                format!("{}.deb", cand_ref.sha256)
            } else {
                let mut h = Sha256::new();
                h.update(url.as_bytes());
                format!("{:x}.deb", h.finalize())
            };
            downloads.push(DownloadSpec {
                name: cand_ref.pkg.key.clone(),
                version: cand_ref.pkg.version.clone(),
                url,
                dest: PathBuf::from(crate::download::CACHE_DIR).join(cache_name),
                sha256: cand_ref.sha256.clone(),
                size: cand_ref.size,
                trusted: repo.trusted,
            });
        }
    }
    // 只对真实已装包报告卸载:批量上下文尚未真正安装,且其同键旧版本
    // 会被批内安装替换,不应出现在 remove 列表。
    for i in 0..enc.n_sys_installed {
        let pkg = enc.installed[i];
        // 被新候选替换(升级/重装)或批内上下文覆盖不算卸载
        if !selected.contains(&i)
            && !install_keys.contains(&pkg.key)
            && !enc.extra_keys.contains(pkg.key.as_str())
        {
            changes.remove.push(pkg.key.clone());
        }
    }
    changes.unauthenticated.sort();
    changes.unauthenticated.dedup();

    let local_pkg = enc.meta(enc.unit(local_idx));
    let breakage = lost_provides_breakage(sys, local_pkg, &changes);
    if !breakage.is_empty() {
        let list = breakage
            .iter()
            .map(|(pkg, virt)| format!("{pkg} ({virt})"))
            .collect::<Vec<_>>()
            .join(", ");
        return Verdict::Uninstallable(tf(
            "Installing {0} would break installed packages that depend on virtual packages it no longer provides: {1}",
            &[&local_pkg.key, &list],
        ));
    }
    Verdict::Installable(Resolution { changes, downloads })
}

impl Encoding<'_> {
    fn plit_of(&self, u: Unit) -> Lit {
        let idx = match u {
            Unit::Installed(i) => i,
            Unit::Candidate(c) => self.n_installed + c,
        };
        self.plit(idx)
    }

    fn nlit_of(&self, u: Unit) -> Lit {
        let idx = match u {
            Unit::Installed(i) => i,
            Unit::Candidate(c) => self.n_installed + c,
        };
        self.nlit(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysstate::{Candidate, Pkg, Repo, SysState};

    fn pkg(key: &str, ver: &str) -> Pkg {
        let name = base_name(key).to_string();
        let arch = key
            .split_once(':')
            .map(|(_, a)| a.to_string())
            .unwrap_or_else(|| "amd64".into());
        Pkg {
            key: key.into(),
            name,
            arch,
            version: ver.into(),
            ..Default::default()
        }
    }

    fn cand(key: &str, ver: &str, trusted: bool) -> Candidate {
        Candidate {
            pkg: pkg(key, ver),
            repo: Some(Repo {
                trusted,
                base_uri: "http://repo".into(),
                ..Default::default()
            }),
            repo_filename: format!("{key}_{ver}.deb"),
            ..Default::default()
        }
    }

    fn sys_with(pkgs: Vec<Pkg>) -> SysState {
        let mut st = SysState {
            native_arch: "amd64".into(),
            ..Default::default()
        };
        for p in pkgs {
            let i = st.installed.len();
            st.index.entry(p.key.clone()).or_insert(i);
            st.index
                .entry(format!("{}:{}", p.name, p.arch))
                .or_insert(i);
            st.index.entry(p.name.clone()).or_insert(i);
            st.installed.push(p);
        }
        st
    }

    fn local(key: &str, ver: &str) -> Candidate {
        Candidate {
            pkg: pkg(key, ver),
            local_path: Some("/tmp/x.deb".into()),
            ..Default::default()
        }
    }

    fn dep(name: &str, oper: &str, ver: &str) -> Vec<Vec<Dep>> {
        vec![vec![Dep {
            name: name.into(),
            ver: ver.into(),
            oper: oper.into(),
        }]]
    }

    fn verdict_ok(v: Verdict) -> Resolution {
        match v {
            Verdict::Installable(r) => r,
            Verdict::Uninstallable(m) => panic!("expected installable, got: {m}"),
        }
    }

    fn assert_uninstallable(v: Verdict) -> String {
        match v {
            Verdict::Uninstallable(m) => m,
            Verdict::Installable(_) => panic!("expected uninstallable"),
        }
    }

    #[test]
    fn simple_dep_resolves() {
        let mut st = sys_with(vec![pkg("libc6", "2.39")]);
        st.add_candidates(vec![cand("libfoo", "1.0", true)]);
        let mut l = local("myapp", "2.0");
        l.pkg.depends = dep("libfoo", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.install.contains(&"libfoo".to_string()));
        assert!(r.changes.install.contains(&"myapp".to_string()));
        assert_eq!(r.downloads.len(), 1);
        assert_eq!(r.downloads[0].url, "http://repo/libfoo_1.0.deb");
        assert!(r.downloads[0].trusted);
    }

    #[test]
    fn or_group_picks_satisfiable_branch() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![cand("pkg-b", "3.0", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = vec![vec![
            Dep {
                name: "pkg-a".into(),
                ver: "2".into(),
                oper: ">=".into(),
            },
            Dep {
                name: "pkg-b".into(),
                ver: String::new(),
                oper: String::new(),
            },
        ]];
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.install.contains(&"pkg-b".to_string()));
        assert!(!r.changes.install.contains(&"pkg-a".to_string()));
    }

    #[test]
    fn versioned_dep_prefers_compatible() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![cand("libx", "1.0", true), cand("libx", "2.0", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("libx", "<<", "1.5");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert_eq!(r.downloads[0].version, "1.0");
    }

    #[test]
    fn unsat_reports_uninstallable() {
        let st = sys_with(vec![]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("nonexistent", "", "");
        assert_uninstallable(encode_and_solve(&st, &l));
    }

    #[test]
    fn conflict_forces_removal_of_non_essential() {
        let st = sys_with(vec![pkg("oldtool", "1.0")]);
        let mut l = local("newtool", "1.0");
        l.pkg.conflicts = dep("oldtool", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.contains(&"oldtool".to_string()));
    }

    #[test]
    fn essential_never_removed() {
        let st = sys_with(vec![Pkg {
            essential: true,
            ..pkg("core", "1.0")
        }]);
        let mut l = local("rival", "1.0");
        l.pkg.conflicts = dep("core", "", "");
        assert_uninstallable(encode_and_solve(&st, &l));
    }

    /// Protected: yes 与 Essential 同级:被本地包冲突时不得自动卸载
    /// (Debian Policy 5.6.11,dpkg --force-remove-protected 的守门对象)
    #[test]
    fn protected_never_removed() {
        let st = sys_with(vec![Pkg {
            protected: true,
            ..pkg("crypto", "1.0")
        }]);
        let mut l = local("rival", "1.0");
        l.pkg.conflicts = dep("crypto", "", "");
        assert_uninstallable(encode_and_solve(&st, &l));
    }

    /// 冲突迫使升级 Essential 包时,同键新候选不能被可达性剪枝封死
    /// (保护子句需要它,而它不在依赖闭包内)
    #[test]
    fn essential_upgrade_candidate_is_reachable() {
        let mut st = sys_with(vec![Pkg {
            essential: true,
            ..pkg("core", "1.0")
        }]);
        st.add_candidates(vec![cand("core", "2.0", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.conflicts = dep("core", "<<", "2.0");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.install.contains(&"core".to_string()));
    }

    /// 已装包 Breaks 版本命中的仓库直连候选:此前该对未编码,keep-all
    /// 快路径误判"可安装",违规延迟到 dpkg 解包阶段才暴露。编码后的
    /// 语义与 Conflicts 一致 —— 冲突方需在事务中先被卸载/保护则不可安装。
    #[test]
    fn installed_breaks_forces_removal_of_breaker() {
        let mut st = sys_with(vec![Pkg {
            breaks: dep("lsb-base", "<<", "3.3"),
            ..pkg("dpkg", "1.20")
        }]);
        st.add_candidates(vec![cand("lsb-base", "3.1", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("lsb-base", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.contains(&"dpkg".to_string()));
    }

    /// 真实 Debian 上 dpkg 本身 Essential: yes:候选受害方不得以卸载
    /// Essential 的代价被选中 → 不可安装
    #[test]
    fn installed_breaks_block_versioned_direct_candidate() {
        let mut st = sys_with(vec![Pkg {
            essential: true,
            breaks: dep("lsb-base", "<<", "3.3"),
            ..pkg("dpkg", "1.20")
        }]);
        st.add_candidates(vec![cand("lsb-base", "3.1", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("lsb-base", "", "");
        assert_uninstallable(encode_and_solve(&st, &l));
    }

    /// 同上场景改经虚拟包满足:无版本提供不受版本化 Breaks 制约(dpkg
    /// ≥1.17.11 语义),经提供者候选仍可满足依赖且不动已装保
    #[test]
    fn installed_breaks_miss_unversioned_candidate_provider() {
        let mut st = sys_with(vec![Pkg {
            breaks: dep("lsb-base", "<<", "3.3"),
            ..pkg("dpkg", "1.20")
        }]);
        st.add_candidates(vec![Candidate {
            pkg: Pkg {
                provides: vec![("lsb-base".into(), None)],
                ..pkg("sysvinit-utils", "3.0")
            },
            ..cand("sysvinit-utils", "3.0", true)
        }]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("lsb-base", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.is_empty());
        assert!(r.changes.install.contains(&"sysvinit-utils".to_string()));
    }

    /// 候选×候选的 Breaks 互斥:同一变更集内两个新装包互 Breaking 时不可
    /// 同时选中(本地同时依赖两者 → 不可安装;仅依赖一方 → 正常安装)
    #[test]
    fn breaks_between_candidates_block_selection() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![
            Candidate {
                pkg: Pkg {
                    breaks: dep("app-b", "", ""),
                    ..pkg("app-a", "1.0")
                },
                ..cand("app-a", "1.0", true)
            },
            cand("app-b", "1.0", true),
        ]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = vec![
            vec![Dep {
                name: "app-a".into(),
                ver: String::new(),
                oper: String::new(),
            }],
            vec![Dep {
                name: "app-b".into(),
                ver: String::new(),
                oper: String::new(),
            }],
        ];
        assert_uninstallable(encode_and_solve(&st, &l));

        let mut l2 = local("myapp2", "1.0");
        l2.pkg.depends = dep("app-a", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l2));
        assert!(r.changes.install.contains(&"app-a".to_string()));
        assert!(!r.changes.install.contains(&"app-b".to_string()));
    }

    #[test]
    fn installed_package_satisfies_dep_without_download() {
        let st = sys_with(vec![pkg("libc6", "2.39")]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("libc6", ">=", "2.30");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.downloads.is_empty());
        // required_changes 仍含本地包自身(变更集语义)
        assert_eq!(r.changes.install, vec!["myapp".to_string()]);
    }

    #[test]
    fn provides_satisfies_dep_when_no_direct_hit() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![Candidate {
            pkg: Pkg {
                provides: vec![("www-browser".into(), None)],
                ..pkg("w3m", "0.5.3")
            },
            ..cand("w3m", "0.5.3", true)
        }]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("www-browser", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.install.contains(&"w3m".to_string()));
    }

    /// dpkg ≥1.17.11:版本化约束仅命中版本化提供 —— 已装包不得因
    /// "版本化 Breaks × 无版本提供"被误判冲突(否则 Essential×Essential
    /// 的假冲突会让真实系统上所有包误报不可安装)
    #[test]
    fn versioned_breaks_miss_unversioned_provider() {
        let st = sys_with(vec![
            Pkg {
                essential: true,
                breaks: dep("lsb-base", "<<", "3.3"),
                ..pkg("dpkg", "1.0")
            },
            Pkg {
                essential: true,
                provides: vec![("lsb-base".into(), None)],
                ..pkg("sysvinit-utils", "3.0")
            },
        ]);
        let r = verdict_ok(encode_and_solve(&st, &local("myapp", "1.0")));
        assert!(r.changes.remove.is_empty());
    }

    /// 版本化提供可满足版本化依赖;无版本提供不可
    #[test]
    fn versioned_dep_needs_versioned_provide() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![Candidate {
            pkg: Pkg {
                provides: vec![("www-browser".into(), Some("1.0".into()))],
                ..pkg("w3m", "0.5.3")
            },
            ..cand("w3m", "0.5.3", true)
        }]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("www-browser", ">=", "0.9");
        assert!(
            verdict_ok(encode_and_solve(&st, &l))
                .changes
                .install
                .contains(&"w3m".to_string())
        );
        // 仅无版本提供时不满足版本化依赖
        let mut st2 = sys_with(vec![]);
        st2.add_candidates(vec![Candidate {
            pkg: Pkg {
                provides: vec![("www-browser".into(), None)],
                ..pkg("w3m", "0.5.3")
            },
            ..cand("w3m", "0.5.3", true)
        }]);
        assert_uninstallable(encode_and_solve(&st2, &l));
    }

    /// 升级后不再提供依赖方所需的虚拟包:必须在分析阶段报不可安装,
    /// 而不是把依赖方静默放进 changes.remove(对应 gdebi compareProvides)
    #[test]
    fn dropped_provide_blocks_dependent_removal() {
        let mut old = pkg("editor", "1.0");
        old.provides = vec![("vim".into(), None)];
        let mut plugin = pkg("plugin", "1.0");
        plugin.depends = dep("vim", "", "");
        let st = sys_with(vec![old, plugin]);
        let msg = assert_uninstallable(encode_and_solve(&st, &local("editor", "2.0")));
        assert!(msg.contains("plugin"), "{msg}");
        assert!(msg.contains("vim"), "{msg}");
    }

    /// 新版本仍提供该虚拟包:正常升级
    #[test]
    fn kept_provide_allows_upgrade() {
        let mut old = pkg("editor", "1.0");
        old.provides = vec![("vim".into(), None)];
        let mut plugin = pkg("plugin", "1.0");
        plugin.depends = dep("vim", "", "");
        let st = sys_with(vec![old, plugin]);
        let mut l = local("editor", "2.0");
        l.pkg.provides = vec![("vim".into(), None)];
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.is_empty());
    }

    /// 其他已装包仍提供该虚拟包:依赖方不受影响
    #[test]
    fn other_provider_keeps_dependent_installed() {
        let mut old = pkg("editor", "1.0");
        old.provides = vec![("vim".into(), None)];
        let mut other = pkg("vim-tiny", "1.0");
        other.provides = vec![("vim".into(), None)];
        let mut plugin = pkg("plugin", "1.0");
        plugin.depends = dep("vim", "", "");
        let st = sys_with(vec![old, other, plugin]);
        let r = verdict_ok(encode_and_solve(&st, &local("editor", "2.0")));
        assert!(r.changes.remove.is_empty());
        assert!(!r.changes.install.contains(&"plugin".to_string()));
    }

    /// 本地新包通过 Conflicts 移除“另一个”已装提供者时,其虚拟名丢失同样
    /// 会破坏依赖方(旧实现只检查与本地包同键的旧版本,old=None 直接返回)
    #[test]
    fn conflict_removed_provider_breaks_dependent() {
        let mut provider = pkg("polyglot", "1.0");
        provider.provides = vec![("virtual-web".into(), None)];
        let mut user = pkg("browser-user", "1.0");
        user.depends = dep("virtual-web", "", "");
        let st = sys_with(vec![provider, user]);
        let mut l = local("rival", "1.0");
        l.pkg.conflicts = dep("polyglot", "", "");
        let msg = assert_uninstallable(encode_and_solve(&st, &l));
        assert!(msg.contains("browser-user"), "{msg}");
        assert!(msg.contains("virtual-web"), "{msg}");
    }

    /// 冲突移除一个提供者但仍有其他提供者:依赖方保留,正常安装
    #[test]
    fn conflict_removed_provider_ok_when_other_provider_remains() {
        let mut provider = pkg("polyglot", "1.0");
        provider.provides = vec![("virtual-web".into(), None)];
        let mut alt = pkg("webserver", "1.0");
        alt.provides = vec![("virtual-web".into(), None)];
        let mut user = pkg("browser-user", "1.0");
        user.depends = dep("virtual-web", "", "");
        let st = sys_with(vec![provider, alt, user]);
        let mut l = local("rival", "1.0");
        l.pkg.conflicts = dep("polyglot", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.contains(&"polyglot".to_string()));
        assert!(!r.changes.remove.contains(&"browser-user".to_string()));
    }

    #[test]
    fn unauth_repos_tracked() {
        let mut st = sys_with(vec![]);
        st.add_candidates(vec![cand("libfoo", "1.0", false)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("libfoo", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert_eq!(r.changes.unauthenticated, vec!["libfoo".to_string()]);
        assert!(!r.downloads[0].trusted);
    }

    #[test]
    fn reinstall_same_version_not_reported_as_removal() {
        let st = sys_with(vec![pkg("myapp", "1.0")]);
        let r = verdict_ok(encode_and_solve(&st, &local("myapp", "1.0")));
        assert!(r.changes.remove.is_empty());
        assert_eq!(r.changes.install, vec!["myapp".to_string()]);
    }

    /// ":any" 依赖只接受 Multi-Arch: allowed(dpkg 实测语义):已装
    /// python3:amd64 标记 allowed 时必须命中,否则 satisfiers 为空会生成
    /// 强制卸载的单元子句,keep-all 快路径 UNSAT 且连带误删依赖方
    #[test]
    fn any_arch_qualifier_matches_installed() {
        let st = sys_with(vec![Pkg {
            multi_arch: "allowed".into(),
            ..pkg("python3", "3.12")
        }]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("python3:any", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.downloads.is_empty());
        assert_eq!(r.changes.install, vec!["app".to_string()]);
        assert!(r.changes.remove.is_empty());
    }

    /// ":any" 不接受仅 Multi-Arch: foreign/same 或无标记的包
    #[test]
    fn any_arch_requires_multi_arch_allowed() {
        for ma in ["", "foreign", "same", "no"] {
            let st = sys_with(vec![Pkg {
                multi_arch: ma.into(),
                ..pkg("python3", "3.12")
            }]);
            let mut l = local("app", "1.0");
            l.pkg.depends = dep("python3:any", "", "");
            assert_uninstallable(encode_and_solve(&st, &l));
        }
    }

    /// Essential/Protected 升级与重装:保护约束是“同 key 仍有包存在”,
    /// 而不是“旧的已装单元必须为真”。后者会与 AMO + 本地强制选择冲突,
    /// 把 bash/dpkg 升级误报为不可安装。
    #[test]
    fn essential_same_key_upgrade_and_reinstall_installable() {
        for (installed, local_ver) in [("5.2", "5.3"), ("5.2", "5.2")] {
            let st = sys_with(vec![Pkg {
                essential: true,
                ..pkg("bash", installed)
            }]);
            let r = verdict_ok(encode_and_solve(&st, &local("bash", local_ver)));
            assert_eq!(r.changes.install, vec!["bash".to_string()]);
            assert!(r.changes.remove.is_empty());
        }
    }

    #[test]
    fn protected_same_key_upgrade_installable() {
        let st = sys_with(vec![Pkg {
            protected: true,
            ..pkg("crypto", "1.0")
        }]);
        let r = verdict_ok(encode_and_solve(&st, &local("crypto", "2.0")));
        assert_eq!(r.changes.install, vec!["crypto".to_string()]);
        assert!(r.changes.remove.is_empty());
    }

    /// Replaces 不豁免 Conflicts/Breaks:dpkg 会卸载被替换包并反配置其
    /// 反向依赖,而不是允许两者共存。旧豁免会漏报 remove,反向依赖被
    /// 误判满足,最终 dpkg -i 失败。
    #[test]
    fn replaces_does_not_exempt_conflict() {
        let st = sys_with(vec![
            pkg("oldtool", "1.0"),
            Pkg {
                depends: dep("oldtool", "", ""),
                ..pkg("dependent", "1.0")
            },
        ]);
        let mut l = local("newtool", "1.0");
        l.pkg.conflicts = dep("oldtool", "", "");
        l.pkg.replaces = dep("oldtool", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.remove.contains(&"oldtool".to_string()));
        assert!(r.changes.remove.contains(&"dependent".to_string()));
    }

    /// 无限定依赖接受 Multi-Arch: foreign 的异架构包
    #[test]
    fn unqualified_dep_accepts_multi_arch_foreign() {
        let st = sys_with(vec![Pkg {
            multi_arch: "foreign".into(),
            ..pkg("foo:i386", "1.0")
        }]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("foo", "", "");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.downloads.is_empty());
    }

    /// 无 Multi-Arch: foreign 标记的异架构包不满足无限定依赖
    #[test]
    fn unqualified_dep_rejects_foreign_without_multi_arch() {
        let st = sys_with(vec![pkg("foo:i386", "1.0")]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("foo", "", "");
        assert_uninstallable(encode_and_solve(&st, &l));
    }

    /// 显式本机架构接受 arch:all;`:native` 按字面架构名处理,不命中
    /// (dpkg 二进制依赖只支持真实架构名与 `:any`)
    #[test]
    fn native_arch_qualifier_and_arch_all() {
        let st = sys_with(vec![Pkg {
            arch: "all".into(),
            ..pkg("data", "1.0")
        }]);
        let mut explicit = local("app", "1.0");
        explicit.pkg.depends = dep("data:amd64", "", "");
        assert!(
            verdict_ok(encode_and_solve(&st, &explicit))
                .downloads
                .is_empty()
        );

        let mut native = local("app2", "1.0");
        native.pkg.depends = dep("data:native", "", "");
        assert_uninstallable(encode_and_solve(&st, &native));

        // 即使目标包就是本机架构,`:native` 也不命中
        let native_st = sys_with(vec![pkg("foo", "1.0")]);
        let mut literal = local("app3", "1.0");
        literal.pkg.depends = dep("foo:native", "", "");
        assert_uninstallable(encode_and_solve(&native_st, &literal));
    }

    /// 依赖要求旧版本时不得静默降级已装包(apt/gdebi 同样拒绝)
    #[test]
    fn dependency_driven_downgrade_rejected() {
        let mut st = sys_with(vec![pkg("libx", "2.0")]);
        st.add_candidates(vec![cand("libx", "1.0", true)]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("libx", "<<", "2.0");
        let msg = assert_uninstallable(encode_and_solve(&st, &l));
        assert!(msg.contains("downgrading"), "unexpected message: {msg}");
    }

    #[test]
    fn ver_matches_operators() {
        assert!(ver_matches("2.39", ">=", "2.30"));
        assert!(!ver_matches("1.0", "<<", "1.0"));
        assert!(ver_matches("1.0", "=", "1.0"));
        assert!(ver_matches("1.0", ">", "0.9"));
    }

    /// 无关的仓库候选不得被拉进安装集(精化只作用于已选中的键;
    /// 曾在真实规模上把整个仓库标记为待安装并产生海量重复求解)
    #[test]
    fn unrelated_repo_candidates_not_installed() {
        let mut st = sys_with(vec![]);
        let cands: Vec<Candidate> = (0..200)
            .map(|i| cand(&format!("unrel-{i}"), "1.0", true))
            .collect();
        st.add_candidates(cands);
        let r = verdict_ok(encode_and_solve(&st, &local("myapp", "1.0")));
        assert_eq!(r.changes.install, vec!["myapp".to_string()]);
        assert!(r.downloads.is_empty());
    }

    /// 与安装无关的已装包必须保持(keep-all 快路径;曾因默认假值模型
    /// 把数千已装包误报为"待卸载")
    #[test]
    fn unrelated_installed_packages_kept() {
        let st = sys_with(vec![pkg("unused-a", "1.0"), pkg("unused-b", "2.0")]);
        let r = verdict_ok(encode_and_solve(&st, &local("myapp", "1.0")));
        assert!(r.changes.remove.is_empty());
        assert_eq!(r.changes.install, vec!["myapp".to_string()]);
    }

    /// 版本门槛强制换版:已装旧版被新候选替换,替换不算卸载
    #[test]
    fn version_gate_replaces_installed() {
        let mut st = sys_with(vec![pkg("libx", "1.0")]);
        st.add_candidates(vec![cand("libx", "2.0", true)]);
        let mut l = local("myapp", "1.0");
        l.pkg.depends = dep("libx", ">=", "2.0");
        let r = verdict_ok(encode_and_solve(&st, &l));
        assert!(r.changes.install.contains(&"libx".to_string()));
        assert!(r.changes.remove.is_empty());
    }

    /// 冲突编码按名字索引取 victim:候选带冲突项时复杂度与命中数相关,
    /// 而非单元总数平方(真实索引规模下曾是分钟级卡死)
    #[test]
    fn conflicts_encoding_scales_by_name_index() {
        let mut st = sys_with(vec![]);
        let cands: Vec<Candidate> = (0..500)
            .map(|i| {
                let mut c = cand(&format!("c-{i}"), "1.0", true);
                c.pkg.conflicts = dep("definitely-not-installed", "", "");
                c
            })
            .collect();
        st.add_candidates(cands);
        let r = verdict_ok(encode_and_solve(&st, &local("myapp", "1.0")));
        assert_eq!(r.changes.install, vec!["myapp".to_string()]);
    }

    /// 批量上下文(同批前序可安装的本地包)满足后续包依赖,且不进入
    /// install 变更集(它由批内自己的分析负责安装)
    #[test]
    fn extra_installed_satisfies_dependency() {
        let st = sys_with(vec![]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("batch-b", ">=", "1.0");
        assert_uninstallable(encode_and_solve_with_extra(&st, &l, &[]));

        let r = verdict_ok(encode_and_solve_with_extra(
            &st,
            &l,
            &[pkg("batch-b", "1.0")],
        ));
        assert_eq!(r.changes.install, vec!["app".to_string()]);
        assert!(r.downloads.is_empty());
        assert!(r.changes.remove.is_empty());
    }

    /// 批量上下文覆盖同键旧已装版本:旧版本不算被卸载(整批安装会替换它)
    #[test]
    fn extra_context_replaces_installed_same_key_without_remove() {
        let st = sys_with(vec![pkg("batch-b", "0.9")]);
        let mut l = local("app", "1.0");
        l.pkg.depends = dep("batch-b", ">=", "1.0");
        let r = verdict_ok(encode_and_solve_with_extra(
            &st,
            &l,
            &[pkg("batch-b", "1.0")],
        ));
        assert_eq!(r.changes.install, vec!["app".to_string()]);
        assert!(r.changes.remove.is_empty());
    }

    /// 批量上下文强制保持安装:本包与批内包冲突时不得静默卸载它,
    /// 否则前端会提交一个逐包安装必然失败的批次
    #[test]
    fn extra_context_conflict_blocks_local_install() {
        let st = sys_with(vec![]);
        let mut l = local("app", "1.0");
        l.pkg.conflicts = dep("batch-b", "", "");
        assert_uninstallable(encode_and_solve_with_extra(
            &st,
            &l,
            &[pkg("batch-b", "1.0")],
        ));
    }

    /// 批量上下文与真实已装包的冲突必须编码(不能被“双方均已安装”的
    /// 存量违规豁免吞掉):受害方应进入 remove
    #[test]
    fn extra_context_conflict_removes_real_installed_package() {
        let st = sys_with(vec![pkg("oldtool", "1.0")]);
        let extra = Pkg {
            conflicts: dep("oldtool", "", ""),
            ..pkg("batch-new", "1.0")
        };
        let r = verdict_ok(encode_and_solve_with_extra(
            &st,
            &local("app", "1.0"),
            &[extra],
        ));
        assert!(r.changes.remove.contains(&"oldtool".to_string()));
    }

    /// 安装项分类:新装 / 升级 / 重装(降级由前置检查拦截,不在此触发)
    #[test]
    fn install_change_kind_classification() {
        let r = verdict_ok(encode_and_solve(&sys_with(vec![]), &local("app", "1.0")));
        assert_eq!(r.changes.install_details[0].kind, ChangeKind::New);
        assert!(r.changes.install_details[0].old_version.is_empty());
        assert_eq!(r.changes.install_details[0].new_version, "1.0");

        let r = verdict_ok(encode_and_solve(
            &sys_with(vec![pkg("app", "1.0")]),
            &local("app", "2.0"),
        ));
        let c = &r.changes.install_details[0];
        assert_eq!(c.kind, ChangeKind::Upgrade);
        assert_eq!(
            (c.old_version.as_str(), c.new_version.as_str()),
            ("1.0", "2.0")
        );

        let r = verdict_ok(encode_and_solve(
            &sys_with(vec![pkg("app", "1.0")]),
            &local("app", "1.0"),
        ));
        assert_eq!(r.changes.install_details[0].kind, ChangeKind::Reinstall);
    }

    /// 反向依赖预检:真实依赖被卸载才报告;备选仍满足时不误报
    #[test]
    fn reverse_dependents_reports_only_genuine_breakage() {
        let mut app = pkg("app", "1.0");
        app.depends = dep("libfoo", "", "");
        let mut client = pkg("client", "1.0");
        client.depends = vec![vec![
            Dep {
                name: "libfoo".into(),
                ver: String::new(),
                oper: String::new(),
            },
            Dep {
                name: "libbar".into(),
                ver: String::new(),
                oper: String::new(),
            },
        ]];
        let st = sys_with(vec![
            app,
            client,
            pkg("libfoo", "1.0"),
            pkg("libbar", "1.0"),
        ]);
        let rd = reverse_dependents(&st, &["libfoo".to_string()]);
        assert_eq!(rd.len(), 1);
        assert_eq!(rd[0].package, "app");
        assert_eq!(rd[0].requires, "libfoo");
    }

    /// 系统本来就未满足的依赖不算本次卸载引入的破坏
    #[test]
    fn reverse_dependents_ignores_preexisting_breakage() {
        let mut app = pkg("app", "1.0");
        app.depends = dep("missing", "", "");
        let st = sys_with(vec![app, pkg("libfoo", "1.0")]);
        assert!(reverse_dependents(&st, &["libfoo".to_string()]).is_empty());
    }

    /// 虚拟提供同样计入反向依赖:卸载唯一提供者才报告
    #[test]
    fn reverse_dependents_uses_provides() {
        let mut app = pkg("app", "1.0");
        app.depends = dep("www-browser", "", "");
        let mut browser = pkg("w3m", "1.0");
        browser.provides = vec![("www-browser".to_string(), None)];
        let st = sys_with(vec![app, browser, pkg("libfoo", "1.0")]);
        let rd = reverse_dependents(&st, &["w3m".to_string()]);
        assert_eq!(rd.len(), 1);
        assert_eq!(rd[0].package, "app");
        assert!(reverse_dependents(&st, &["libfoo".to_string()]).is_empty());
    }
}
