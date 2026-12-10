//! dpkg 执行层(实际写入由 dpkg 完成;求解/索引/下载由 libapt-pkg 完成)。
//!
//! 语义:
//! - 需先卸载的冲突包:`dpkg --auto-deconfigure -r <names>`(源自求解器)
//! - 依赖 deb + 本地 deb 单次批量:`dpkg --auto-deconfigure -i <debs>`,
//!   dpkg 自行处理解包/配置顺序与 Pre-Depends
//! - conffile 提示:GUI 预检阶段由用户决策([`ConfPolicy`]),安装时以
//!   `--force-confold/--force-confnew` 确定性执行
//! - debconf:包携带模板时([`InstallBatch::interactive`])在 PTY 中运行并
//!   使用 readline 前端,前端经 [`pty::InputHandle`] 应答应答;其余安装用
//!   管道 + noninteractive(无 tty,提示按默认值执行)
//! - 进度:子进程输出逐行转发 [`InstallProgress::output_line`]
//!   (stdout/stderr 双 reader 线程合并,避免管道缓冲死锁)
//! - 互斥:执行前经 [`lock`] 探测包管理前端是否占锁(dpkg/apt-get/apt 等)
//!   并等待其结束
//! - 复核:dpkg 执行前用 [`FileStamp`] 确认本地 deb 未被替换
//! - 标记:成功后经 [`crate::apt`] 重读 dpkg 状态并写入 extended_states
//!   (依赖 auto / 本地包 manual),对齐 apt 的 autoremove 语义;
//!   标记失败仅告警,不影响安装结论
//! - 失败:保留输出尾部并归类([`FailureKind`]),返回 [`InstallReport`]
//! - 取消:[`CancelHandle`] 标志位 + 对子进程组发 SIGTERM

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::apt::Apt;
use crate::batch::{self, LocalMeta};
use crate::debfile::DebFile;
use crate::error::FdebiError;
use crate::i18n::{gettext, tf};
use crate::lock;
use crate::pty;
use crate::ui::{AlertKind, InstallProgress, Ui};

/// conffile 覆盖策略(GUI 预检对话框的用户决策;D-Bus 上以字符串传递)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfPolicy {
    /// 无冲突:dpkg 默认语义(未修改的 conffile 静默升级)
    #[default]
    Default,
    /// 保留本地已修改版本(新版本落为 <file>.dpkg-dist)
    Keep,
    /// 使用包携带的新版本(本地版本备份为 <file>.dpkg-old)
    Replace,
}

impl ConfPolicy {
    /// D-Bus 字符串(""/"keep"/"replace")→ 策略
    pub fn from_arg(s: &str) -> Self {
        match s {
            "keep" => Self::Keep,
            "replace" => Self::Replace,
            _ => Self::Default,
        }
    }

    fn dpkg_arg(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Keep => Some("--force-confold"),
            Self::Replace => Some("--force-confnew"),
        }
    }
}

/// 取消句柄:跨线程共享;cancel() 置位并向当前子进程组发 SIGTERM
#[derive(Default)]
pub struct CancelHandle {
    cancelled: AtomicBool,
    pgid: Mutex<Option<u32>>,
}

/// 读取进程启动时间(/proc/<pid>/stat 第 22 字段),用于在补发 SIGKILL
/// 前确认 pid 未被复用。
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm 字段可能含空格/括号,从最后一个 ')' 之后开始数
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// 向子进程组发 SIGTERM;5 秒后若同一进程仍存活则补发 SIGKILL。
/// 维护脚本忽略 SIGTERM 时也能结束事务、释放 dpkg 锁。
fn terminate_group(pid: u32) {
    // process_group(0) 使子进程自成一个进程组,pgid == 子 pid;
    // 负 pid 表示向整组投递,维护脚本等子进程也一并收到信号
    unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
    let Some(start) = proc_start_time(pid) else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(5));
        // 启动时间一致才说明是同一个进程,避免 pid 复用后误杀
        if proc_start_time(pid) == Some(start) {
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
    });
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 请求取消:置位并终止运行中的子进程组(幂等)
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.pgid.lock().unwrap() {
            terminate_group(pid);
        }
    }

    pub(crate) fn register(&self, pid: u32) {
        let mut slot = self.pgid.lock().unwrap();
        *slot = Some(pid);
        // 取消发生在 spawn 与 register 之间:锁内补发信号,避免整包装完
        // 才返回 Cancelled
        if self.cancelled.load(Ordering::SeqCst) {
            terminate_group(pid);
        }
    }

    pub(crate) fn unregister(&self) {
        *self.pgid.lock().unwrap() = None;
    }
}

/// 本地 deb 的文件指纹:求解/授权/下载期间文件可能被替换或删除
/// (TOCTOU),dpkg 执行前据此确认仍是用户确认过的那一份。
/// 含 ctime:它与 mtime 不同,文件属主无法回填,可发现"改写内容后
/// 把 mtime/大小恢复原样"的绕过。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    pub fn capture(path: &Path) -> Result<Self, FdebiError> {
        let m = std::fs::metadata(path)?;
        Ok(Self::from_metadata(&m))
    }

    /// 从已打开文件的元数据构造:与解析所用 fd 一致,避免路径在
    /// open 与 stat 之间被替换。
    pub fn from_metadata(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }

    /// 文件仍存在且指纹一致
    pub fn matches(&self, path: &Path) -> bool {
        Self::capture(path).is_ok_and(|s| s == *self)
    }
}

/// dpkg 失败归类:把输出尾部映射为可读原因,前端不必解析 dpkg 文本
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 成功,或输出中没有可识别的原因(仅凭退出码报告)
    Unknown,
    /// 全局锁被占用(dpkg 前后端锁)
    Locked,
    /// 磁盘空间不足
    DiskFull,
    /// 依赖问题(未满足的依赖)
    Dependency,
    /// 维护脚本(postinst/prerm 等)失败
    Script,
}

impl FailureKind {
    /// 从合并后的输出行归类;顺序即优先级
    pub fn classify(lines: &[String]) -> Self {
        let text = lines.join("\n").to_lowercase();
        let has = |needle: &str| text.contains(needle);
        if has("lock was locked by another process")
            || has("unable to acquire the dpkg frontend lock")
            || has("unable to acquire the dpkg backend lock")
            || has("is another process using it")
        {
            Self::Locked
        } else if has("no space left on device") {
            Self::DiskFull
        } else if has("dependency problems prevent configuration")
            || has("unmet dependencies")
            || has("dependency problems - leaving")
        {
            Self::Dependency
        } else if has("maintainer script")
            || has("post-installation script")
            || has("pre-installation script")
            || has("post-removal script")
            || has("pre-removal script")
        {
            Self::Script
        } else {
            Self::Unknown
        }
    }

    fn message(self) -> Option<String> {
        match self {
            Self::Locked => Some(gettext(
                "Another package operation is in progress. Please try again later.",
            )),
            Self::DiskFull => Some(gettext(
                "There is not enough disk space to complete the operation.",
            )),
            Self::Dependency => Some(gettext(
                "Dependency problems prevented the operation from completing.",
            )),
            Self::Script => Some(gettext(
                "A package maintainer script failed; see the log for details.",
            )),
            Self::Unknown => None,
        }
    }
}

/// dpkg 一步(卸载/安装)的执行结果
#[derive(Debug, Clone)]
pub struct InstallReport {
    pub code: i32,
    pub failure: FailureKind,
}

impl InstallReport {
    fn from_outcome(out: DpkgOutcome) -> Self {
        Self {
            code: out.code,
            failure: FailureKind::classify(&out.tail),
        }
    }

    /// 面向用户的失败描述;成功时为空串
    pub fn detail(&self) -> String {
        if self.code == 0 {
            return String::new();
        }
        match self.failure.message() {
            Some(msg) => msg,
            None => tf("dpkg exited with status {0}", &[&self.code.to_string()]),
        }
    }
}

/// 一次安装事务的执行载荷
pub struct InstallBatch {
    /// 本地 deb(命令行目标)
    pub local: PathBuf,
    /// 打开 deb 时捕获的指纹;Some 时 dpkg 执行前复核
    pub local_stamp: Option<FileStamp>,
    /// 已下载的依赖 deb(download_all 的产物)
    pub dep_debs: Vec<PathBuf>,
    /// 与 `dep_debs` 一一对应的下载后指纹;dpkg 执行前复核
    pub dep_stamps: Vec<FileStamp>,
    /// 需先卸载的冲突包(求解器给出的 remove 集)
    pub remove: Vec<String>,
    /// conffile 覆盖策略(GUI 预检决策)
    pub conf_policy: ConfPolicy,
    /// 随包新装的依赖键(changes.install 去掉本地包);成功后 apt-mark auto
    pub auto_mark: Vec<String>,
    /// 本地包名;成功后 apt-mark manual(对齐 apt 显式安装语义)
    pub local_package: String,
    /// 包(本地或其依赖)携带 debconf 模板:在 PTY 中运行并接受应答
    pub interactive: bool,
}

/// 执行安装,返回 dpkg 执行结果。unauthenticated 的确认由前端负责;
/// 交互式安装的应答经 `input` 注入(仅 [`InstallBatch::interactive`] 时生效)。
pub fn install(
    ui: &dyn Ui,
    progress: &dyn InstallProgress,
    cancel: &CancelHandle,
    input: &pty::InputHandle,
    batch: &InstallBatch,
) -> Result<InstallReport, FdebiError> {
    if cancel.is_cancelled() {
        return Err(FdebiError::Cancelled);
    }
    lock::wait_until_idle(progress, cancel)?;
    verify_inputs(batch)?;

    if !batch.remove.is_empty() {
        progress.stage(&gettext("Removing conflicting packages..."));
        let mut cmd = Command::new("dpkg");
        cmd.arg("--auto-deconfigure").arg("-r");
        // 卸载也走普通管道,统一非交互并固定英文输出
        cmd.env("DEBIAN_FRONTEND", "noninteractive");
        cmd.env("LC_ALL", "C");
        for name in &batch.remove {
            cmd.arg(name);
        }
        let report = InstallReport::from_outcome(run_dpkg(cmd, progress, cancel)?);
        if report.code != 0 {
            let _ = ui.alert(
                AlertKind::Error,
                &gettext("Error during install"),
                Some(&report.detail()),
            );
            return Ok(report);
        }
        if cancel.is_cancelled() {
            return Err(FdebiError::Cancelled);
        }
        // 卸载与安装之间可能被其他包管理操作插入
        lock::wait_until_idle(progress, cancel)?;
        // 卸载耗时期间本地 deb 也可能被替换,装机前再复核一次
        verify_inputs(batch)?;
    }

    progress.stage(&gettext("Installing packages..."));
    let mut cmd = Command::new("dpkg");
    cmd.arg("--auto-deconfigure").arg("-i");
    // conffile 策略是 dpkg 选项,必须排在归档文件参数之前 —— 曾追加在
    // 文件列表之后,dpkg 将其误解析为归档路径(dpkg 退出状态 2)
    if let Some(arg) = batch.conf_policy.dpkg_arg() {
        cmd.arg(arg);
    }
    // 安装顺序按关系拓扑排序(被依赖者在前)。dpkg 会先解包全部归档
    // 再统一配置,普通 Depends 不要求顺序;但 Pre-Depends 必须在解包前
    // 满足 —— 旧实现固定“本地 deb 在前、依赖 deb 在后”,本地包带
    // Pre-Depends 时必然失败(dpkg: 预依赖问题)。
    for deb in ordered_paths(batch) {
        cmd.arg(std::path::absolute(&deb)?);
    }
    // 交互式:readline 前端把 debconf 问题转成行式问答(PTY 提供终端语义);
    // 其余情况(noninteractive)问题按默认策略静默处理
    let frontend = if batch.interactive {
        "readline"
    } else {
        "noninteractive"
    };
    cmd.env("DEBIAN_FRONTEND", frontend);
    // 失败分类依赖英文输出;守护进程 locale 可能非 C,必须固定
    cmd.env("LC_ALL", "C");
    let outcome = if batch.interactive {
        ensure_spawn_env(&mut cmd);
        let (code, tail) = pty::run(cmd, progress, cancel, input)?;
        DpkgOutcome { code, tail }
    } else {
        run_dpkg(cmd, progress, cancel)?
    };
    let report = InstallReport::from_outcome(outcome);
    if report.code != 0 {
        let _ = ui.alert(
            AlertKind::Error,
            &gettext("Error during install"),
            Some(&report.detail()),
        );
    } else {
        mark_installed(progress, cancel, batch);
    }
    Ok(report)
}

/// dpkg -i 的归档顺序:按 Depends/Pre-Depends 拓扑排序,被依赖者在前。
/// 读取 control 失败时保留空元数据参与排序(仍会传给 dpkg,由 dpkg 报错),
/// 不会因单个文件无法解析而中断安装。
fn ordered_paths(batch: &InstallBatch) -> Vec<PathBuf> {
    struct Item {
        path: PathBuf,
        name: String,
        depends: String,
        pre_depends: String,
        provides: String,
    }
    let mut items: Vec<Item> = Vec::with_capacity(batch.dep_debs.len() + 1);
    for path in batch.dep_debs.iter().chain(std::iter::once(&batch.local)) {
        let item = match DebFile::open(path) {
            Ok(deb) => {
                let field = |n: &str| deb.field_trimmed(n).unwrap_or("").to_string();
                Item {
                    path: path.clone(),
                    name: field("Package"),
                    depends: field("Depends"),
                    pre_depends: field("Pre-Depends"),
                    provides: field("Provides"),
                }
            }
            Err(_) => Item {
                path: path.clone(),
                name: String::new(),
                depends: String::new(),
                pre_depends: String::new(),
                provides: String::new(),
            },
        };
        items.push(item);
    }
    let metas: Vec<LocalMeta<'_>> = items
        .iter()
        .map(|it| LocalMeta {
            name: &it.name,
            depends: &it.depends,
            pre_depends: &it.pre_depends,
            provides: &it.provides,
        })
        .collect();
    batch::order_by_dependencies(&metas)
        .into_iter()
        .map(|i| items[i].path.clone())
        .collect()
}

/// 从求解器的 install 集筛出"随包依赖":去掉本地包自身(显式安装)。
/// 按完整 apt 键比较:同名的其他架构依赖(如本地 `myapp` 依赖
/// `myapp:i386`)仍应标为 auto,不能被基名误排除。
pub fn dependency_names(install: &[String], local: &str) -> Vec<String> {
    install
        .iter()
        .filter(|key| key.as_str() != local)
        .cloned()
        .collect()
}

/// 成功后补齐 apt 标记;失败降级为输出警告(包已装好,只是 autoremove 语义退化)。
///
/// 经 libapt-pkg 写 extended_states:dpkg 刚写完 status,这里新开一个
/// apt 会话重读系统状态(旧会话的缓存还是安装前的快照),把依赖标 auto、
/// 本地包标 manual,对齐 apt 显式安装语义。
fn mark_installed(progress: &dyn InstallProgress, cancel: &CancelHandle, batch: &InstallBatch) {
    if batch.auto_mark.is_empty() && batch.local_package.is_empty() {
        return;
    }
    // dpkg 成功后用户已取消:跳过收尾(标记可在下次安装时补齐)
    if cancel.is_cancelled() {
        return;
    }
    if !batch.auto_mark.is_empty() {
        progress.stage(&gettext(
            "Marking dependencies as automatically installed...",
        ));
    }
    // 并发分析可能短暂持有 apt 全局锁:Busy 时重试,避免静默丢失
    // auto/manual 标记(A5)。真实错误仍按警告上报。
    let mut result = Err(FdebiError::Busy);
    for attempt in 0..100 {
        result = Apt::open(&[]).and_then(|mut apt| {
            apt.build()
                .and_then(|_| apt.mark(&batch.auto_mark, &batch.local_package))
        });
        if !matches!(result, Err(FdebiError::Busy)) {
            break;
        }
        if attempt < 99 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Err(e) = result
        && !matches!(e, FdebiError::Cancelled)
    {
        progress.output_line(&tf(
            "Warning: could not update apt installation marks: {0}",
            &[&e.to_string()],
        ));
    }
}

/// Debian 包名格式校验(可带 `:arch` 后缀)。
/// 只接受小写字母/数字与 `+.-`,首字符为字母或数字;拒绝空串与 `-` 开头,
/// 防止把 D-Bus 传入的字符串当作 dpkg 选项。
pub fn valid_package_name(name: &str) -> bool {
    let (base, arch) = match name.split_once(':') {
        Some((b, a)) => (b, Some(a)),
        None => (name, None),
    };
    let valid_part = |s: &str, first: fn(char) -> bool| {
        !s.is_empty()
            && s.chars().next().is_some_and(first)
            && s.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.')
            })
    };
    valid_part(base, |c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && arch.is_none_or(|a| valid_part(a, |c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// 执行卸载,返回 dpkg 执行结果(dpkg 语义:反向依赖会阻止卸载并报错)
pub fn remove(
    ui: &dyn Ui,
    progress: &dyn InstallProgress,
    cancel: &CancelHandle,
    name: &str,
) -> Result<InstallReport, FdebiError> {
    if cancel.is_cancelled() {
        return Err(FdebiError::Cancelled);
    }
    if !valid_package_name(name) {
        return Err(FdebiError::InvalidPackageName(name.to_string()));
    }
    lock::wait_until_idle(progress, cancel)?;
    progress.stage(&gettext("Removing packages..."));
    let mut cmd = Command::new("dpkg");
    // `--` 终止选项解析:即使校验有遗漏也不会把包名当选项
    cmd.arg("-r").arg("--").arg(name);
    // 非交互管道:维护脚本的 debconf 问题按默认值处理,避免无 tty 阻塞
    cmd.env("DEBIAN_FRONTEND", "noninteractive");
    cmd.env("LC_ALL", "C");
    let report = InstallReport::from_outcome(run_dpkg(cmd, progress, cancel)?);
    if report.code != 0 {
        let _ = ui.alert(
            AlertKind::Error,
            &gettext("Error during install"),
            Some(&report.detail()),
        );
    }
    Ok(report)
}

/// dpkg 执行前复核输入文件:本地 deb 与依赖 deb 的指纹都不得变化。
/// 仅 `exists()` 无法发现依赖归档被替换(A10)。
fn verify_inputs(batch: &InstallBatch) -> Result<(), FdebiError> {
    if let Some(stamp) = batch.local_stamp
        && !stamp.matches(&batch.local)
    {
        return Err(FdebiError::FileChanged(batch.local.clone()));
    }
    for (deb, stamp) in batch.dep_debs.iter().zip(batch.dep_stamps.iter()) {
        if !stamp.matches(deb) {
            return Err(FdebiError::FileChanged(deb.clone()));
        }
    }
    // 调用方必须为每个依赖提供指纹;缺失说明构造有误,拒绝继续
    if batch.dep_debs.len() != batch.dep_stamps.len() {
        return Err(FdebiError::FileChanged(batch.local.clone()));
    }
    Ok(())
}

/// dpkg 一步的输出结果
struct DpkgOutcome {
    code: i32,
    /// 输出尾部:归类失败原因用
    tail: Vec<String>,
}

/// 启动(独立进程组)、注册取消句柄、转发输出、等待退出码
/// dbus 激活的守护进程可能继承极简环境(无 PATH),而 dpkg 依赖 PATH
/// 查找 dpkg-deb 等组件;缺失时补默认值,已设置时不覆盖
fn ensure_spawn_env(cmd: &mut Command) {
    if std::env::var_os("PATH").is_none() {
        cmd.env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    }
}

fn run_dpkg(
    mut cmd: Command,
    progress: &dyn InstallProgress,
    cancel: &CancelHandle,
) -> Result<DpkgOutcome, FdebiError> {
    ensure_spawn_env(&mut cmd);
    use std::os::unix::process::CommandExt as _;
    // spawn 前设独立进程组:cancel() 可对整组 SIGTERM(含维护脚本子进程)
    cmd.process_group(0);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()?;
    // process_group(0) 后 pgid == 子 pid
    cancel.register(child.id());
    // forward_output 内部并发等待子进程,避免维护脚本留下的后台进程
    // 持有 stdout/stderr 时,读取循环永远等不到 EOF(A14)
    let (tail, status) = forward_output(&mut child, progress);
    cancel.unregister();
    let status = status?;
    // 子进程已成功退出后收到取消:安装实际已完成,不能当作取消而漏记
    if cancel.is_cancelled() && !status.success() {
        return Err(FdebiError::Cancelled);
    }
    Ok(DpkgOutcome {
        code: status.code().unwrap_or(-1),
        tail,
    })
}

/// 输出尾部保留行数(失败归类只需末尾的诊断信息)
pub(crate) const TAIL_LINES: usize = 200;

/// 子进程退出后继续排空输出的宽限时间:后台进程可能仍持有管道写端。
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// 合并子进程 stdout/stderr 逐行转发到 progress,同时用 `try_wait` 探测
/// 子进程退出。返回 (输出尾部, 退出状态)。
///
/// 不能先等两个 reader 线程 EOF 再 `wait`:维护脚本启动的后台进程若继承了
/// stdout/stderr,EOF 永远不到,事务会永久挂起(A14)。这里以子进程退出为
/// 准,再给后台进程一个短暂排空窗口;仍未结束的读线程直接分离(它们只
/// 持有管道,不会留下僵尸进程)。
fn forward_output(
    child: &mut Child,
    progress: &dyn InstallProgress,
) -> (Vec<String>, std::io::Result<std::process::ExitStatus>) {
    let (tx, rx) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            forward_lines(out, tx);
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            forward_lines(err, tx);
        }));
    }
    // 主线程不再需要发送端:reader 都结束后 channel 才会关闭
    drop(tx);

    let mut tail = VecDeque::with_capacity(TAIL_LINES);
    let mut exit: Option<std::process::ExitStatus> = None;
    let mut deadline: Option<Instant> = None;
    let mut readers_done = false;
    loop {
        let timeout = match deadline {
            Some(d) => d
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
            None => Duration::from_millis(100),
        };
        match rx.recv_timeout(timeout) {
            Ok(line) => {
                progress.output_line(&line);
                if tail.len() == TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                readers_done = true;
                break;
            }
        }
        if exit.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit = Some(status);
                    deadline = Some(Instant::now() + DRAIN_GRACE);
                }
                Ok(None) => {}
                Err(e) => return (tail.into(), Err(e)),
            }
        }
        if exit.is_some() && deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
    }
    let status = match exit {
        Some(status) => Ok(status),
        // 输出管道先关闭但进程仍在运行/尚未被探测到:正常等待退出
        None => child.wait(),
    };
    // 仅在 reader 已结束时 join;仍被后台进程阻塞的线程分离,避免事务挂起
    if readers_done {
        for t in readers {
            let _ = t.join();
        }
    }
    (tail.into(), status)
}

/// 从 reader 按字节读到换行,lossy 转换后发送;读取错误时结束该流
fn forward_lines<R: Read>(reader: R, tx: mpsc::Sender<String>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                let line = text.strip_suffix('\n').unwrap_or(&text);
                let line = line.strip_suffix('\r').unwrap_or(line);
                if tx.send(line.to_string()).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FailureKind, FileStamp, dependency_names};

    #[test]
    fn local_package_excluded_from_auto_marks() {
        let install = vec![
            "myapp".to_string(),
            "libfoo".to_string(),
            "libbar:amd64".to_string(),
        ];
        assert_eq!(
            dependency_names(&install, "myapp"),
            vec!["libfoo".to_string(), "libbar:amd64".to_string()]
        );
    }

    #[test]
    fn same_name_other_arch_stays_auto() {
        // 只排除与本地包完全相同的 apt 键;同名的其他架构依赖仍标 auto
        let install = vec!["myapp".to_string(), "myapp:i386".to_string()];
        assert_eq!(
            dependency_names(&install, "myapp"),
            vec!["myapp:i386".to_string()]
        );
    }

    #[test]
    fn stamp_detects_replacement_and_removal() {
        let path =
            std::env::temp_dir().join(format!("fdebi-stamp-{}-replace.deb", std::process::id()));
        std::fs::write(&path, b"first").unwrap();
        let stamp = FileStamp::capture(&path).unwrap();
        assert!(stamp.matches(&path));
        std::fs::write(&path, b"second!").unwrap();
        assert!(!stamp.matches(&path));
        std::fs::remove_file(&path).unwrap();
        assert!(!stamp.matches(&path));
    }

    #[test]
    fn classify_dpkg_failures() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            FailureKind::classify(&lines(&[
                "dpkg: error: dpkg frontend lock was locked by another process with pid 1234",
            ])),
            FailureKind::Locked
        );
        assert_eq!(
            FailureKind::classify(&lines(&[
                "dpkg: error processing archive foo.deb (--install):",
                "cannot copy extracted data: No space left on device",
            ])),
            FailureKind::DiskFull
        );
        assert_eq!(
            FailureKind::classify(&lines(&[
                "dpkg: dependency problems prevent configuration of foo:",
            ])),
            FailureKind::Dependency
        );
        assert_eq!(
            FailureKind::classify(&lines(&[
                "dpkg: error processing package foo (--install):",
                " installed post-installation script subprocess returned error exit status 1",
            ])),
            FailureKind::Script
        );
        assert_eq!(
            FailureKind::classify(&lines(&["Errors were encountered while processing:"])),
            FailureKind::Unknown
        );
    }
}
