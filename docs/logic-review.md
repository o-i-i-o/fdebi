# fdebi 逻辑审查报告

> 注意：本报告针对 2026-12-05 的旧架构。当前 libapt-pkg 迁移后的全局审计见
> [`audit-2026-12-09-libapt-pkg.md`](audit-2026-12-09-libapt-pkg.md)。文中部分
> “已修复”项（如全局安装互斥、事务线程 `catch_unwind`、分析/指纹同 fd）在当前代码中
> 已不存在或实现方式已改变，请勿直接沿用本报告的结论。

- 审查对象：`fdebi` workspace（`fdebi-core`、`fdebi-daemon`、`fdebi-gtk`）
- 审查日期：2026-12-05
- 审查方式：静态阅读 + 关键路径复核 + 差分/语义测试对照；四个子审查并行覆盖「事务/安装执行」「GTK/CLI」「解析/下载基础模块」「求解器/系统状态」，主审查逐条复核后合并去重
- 代码状态：审查基于工作区当前提交（最近两次 UI 重构 `5bccbf2`、`eb93800`）；本报告只记录结论，不修改源码
- 验证情况：
  - `cargo test -p fdebi-core --all-targets`：通过
  - `cargo clippy -p fdebi-core -p fdebi-daemon --all-targets`：无告警
  - `cargo check --workspace --all-targets`：因环境缺少 GTK4 开发库（`gtk4.pc` 不存在）无法编译 `fdebi-gtk`，GTK 侧为人工审查

## 修复进展（2026-12-05 验证并修复）

已修复并补充回归测试（`cargo test -p fdebi-core -p fdebi-daemon --all-targets` 通过，clippy 无告警）：

- P0：SEC-01 conffile 路径/类型/大小校验；SEC-02 `apt_opts` 白名单 + 索引文件 `O_NOFOLLOW|O_NONBLOCK`/普通文件/大小上限；SEC-03 control.tar 压缩体与解压后大小上限、限流 writer。
- P1：INT-01 分析时按“进程 pid + 规范化路径”记录内容 sha256，安装打开时复核；解析/指纹均取自同一 fd；INT-02 缓存键改为 sha256、唯一 `.part`、`sync_all` + 目录 fsync、空校验和拒绝；INT-03 只接受根 `control` 成员。
- P2：CFG-01/CFG-02（新增 conffile 预检、`data_content` 返回 `Option` 区分缺失）、STA-01（下载后复核文件哈希并重新加载系统状态/求解）、CON-01（全局安装互斥）、CAN-01（`register` 取消竞态 + 5 秒 SIGKILL 升级）、SYS-01（triggers 状态）、SYS-02（非 UTF-8 status）、SYS-03（压缩后缀匹配）、SOL-01（Multi-Arch 共装）、SOL-02（批内 install/remove 传播）、SOL-03（Essential/Protected 候选可达性）、SOL-04（版本化 Provides 降级）、SOL-05（反向依赖架构）、BAT-01（OR 组单边 + 版本约束）、PRO-01（子进程 wait）、DL-01（超时/大小/空 sha256）、CTL-01（字段名大小写）、DAE-01（包名校验 + `--`）、DAE-02（未认证包确认绑定）、INS-01（`LC_ALL=C`）、CLI-01（CLI 批量分析改用 `resolve_batch`）、DEB-01（control.tar 增加 bzip2/LZMA-alone 解压）、UI-01（预览失败复位界面并清空 `current_file`）、UI-02（确认框前释放 `changes` 借用 + 安装入口校验）。
- P3（本轮）：HEALTH-01（`iiR`）、FLOW-01（项目符号保留缩进、verbatim 不转换）、I18N-01（单遍占位符替换）、INS-02（卸载/冲突卸载统一 `DEBIAN_FRONTEND`+`LC_ALL`；依赖包 conffile 预检仍未下沉）、INS-03（auto/manual 独立执行）、INS-04（非 UTF-8 输出不中断读取）、INS-05（apt-mark 按完整 key 排除本地包）、PRO-02（PTY `pending` 上限 + 转义状态跨读持久）、SOL-06（保护子句候选纳入 `needed`）、SOL-07/08/09/10（`lost_provides_breakage` 重写为“旧提供者 → 安装后提供者”视图：按选中版本/虚拟冲突/升级旧包判断，并覆盖 Conflicts 移除其他提供者的虚拟名丢失）、SOL-11（空 `Architecture` 视为无效）、SYS-04（`add_candidates` 全局版本降序）、TXN-01（下载失败后恢复 installing）、TXN-02（dpkg 成功后的取消不误记）、TXN-03（worker `catch_unwind` + 失败终态）、TXN-04（表满且无终态事务时拒绝新事务，避免无界增长）、LOCK-01（改用 `fcntl(F_GETLK)` 探测真实 dpkg 锁，进程名扫描仅作回退）、VER-01（按 dpkg `parseversion` 规则校验版本语法，非法版本判为不可安装）、GTK-01/02/03/04/06/07/08/09/10（页脚恢复、conffile 列表、取消后重分析、卸载防重复、空状态代际、markup 转义、对话框断连兜底、流中断取消）。外部包检查器功能（原 GTK-05）已整体移除，该缺陷不再适用。

待处理/需环境验证：

- GTK 侧改动仅经 `rustfmt` 解析与人工审查：本环境缺 GTK4 开发库（`gtk4.pc`），需在可编译 GTK 的环境复核类型与运行行为。
- 无剩余已知 P3 缺陷。
- 守护进程仍在进程内以 root 解析不受信 deb（`native/apt_shim`），未引入独立 worker 进程隔离；解析边界依赖 SEC-01/SEC-03 等校验。完整 libapt-pkg 构建与运行需在安装 `libapt-pkg-dev` 的环境验证。

## 与 `oma` 分支的取舍（2026-12-07）

`oma` 分支采用 `fdebi-apt-worker` + `oma-apt` 的独立 worker 架构；本仓库继续以 `origin/main` 的进程内 `native/apt_shim` 为基线，不引入第二套求解/事务管线。该决策已固化为 [ADR 0001](adr/0001-libapt-pkg-baseline.md)。逐提交对照结论：

- 已由 main 独立实现、无需移植：`RefCell` 刷新与未认证对话框借用修复、lintian 移除、0.3.0 版本、仓库候选版本与未认证标记、PTY 交互、取消后 SIGKILL 升级、事务串行化、反向依赖预检、装后健康检查。
- 已从 `oma` 吸收：求解前显式关闭 `APT::Install-Recommends` / `APT::Install-Suggests`，使分析计划与 `dpkg -i` 的实际安装范围一致；打包脚本按 `ldd` 反查 `libapt-pkg` 运行时包名，避免写死发行版相关 SONAME；修正包描述中已过时的“纯 Rust SAT 求解”说明。
- 未吸收：`oma-apt` worker 架构（与 main 的 apt shim 互斥，且 worker 仍以 root 分析，未降低不受信 deb 的暴露面）；`APT::Get::allow-downgrades=true`（与 fdebi 明确拒绝静默降级的语义冲突）；`sysstate` / `reverse` / `health` 的纯 Rust 实现（由 `apt.rs` 的 apt cache 等价能力覆盖）。
- `oma` 分支归档为 tag（`archive/oma-*`）后清理；如需回溯可检出该 tag，不应再向该分支提交。

## 严重级别定义

| 级别 | 含义 |
|------|------|
| 高 | 可导致 root 守护进程 DoS/任意读、装错包、常见合法操作必然失败 |
| 中高 | 特定合法输入下求解/安装结论错误，或与 dpkg 语义不一致 |
| 中 | 边界或特定场景下的行为错误、状态不一致、可读性/可恢复性缺失 |
| 低 | 展示、兼容性、资源回收等边界问题 |

## 优先级总览

| 优先级 | 编号 | 模块 | 标题 |
|--------|------|------|------|
| P0 | SEC-01 | conffile | conffile 路径未校验，免授权分析可读任意路径/OOM |
| P0 | SEC-02 | daemon/sysstate | 免授权 `apt_opts` 控制索引目录，任意路径读取/OOM/阻塞 |
| P0 | SEC-03 | debfile | control.tar 无大小上限，压缩炸弹打爆 root 守护进程 |
| P1 | INT-01 | daemon/install | 分析→授权→安装 TOCTOU，`FileStamp` 未绑定用户确认内容 |
| P1 | INT-02 | solver/download | 缓存键仅 basename + `.part` 竞态 + 无 fsync |
| P1 | INT-03 | debfile | control 成员按 `file_name` 匹配，嵌套成员可抢先 |
| P2 | CFG-01 | conffile/install | 新增 conffile 未预检，无 tty 下 dpkg EOF 失败 |
| P2 | STA-01 | daemon | 下载期间系统状态漂移，仍按旧方案安装（可降级） |
| P2 | CON-01 | daemon/install/lock | 无全局安装互斥，多个事务可并发 dpkg/写缓存 |
| P2 | CAN-01 | install/pty | 取消只发 SIGTERM 且存在 `register` 竞态 |
| P2 | SYS-01 | sysstate | `status_installed` 漏判 `triggers-pending/awaited` |
| P2 | SOL-01 | solver | Multi-Arch 共装约束缺失 |
| P2 | SOL-02 | solver | `resolve_batch` 不传播前序 install/remove |
| P2 | SOL-03 | solver | 可达性剪枝误杀 Essential/Protected 保护候选 |
| P2 | BAT-01 | batch | OR 依赖组对所有备选加边，制造伪环 |
| P2 | PRO-01 | debfile | `dpkg-deb` 子进程未 `wait`，僵尸累积 |
| P2 | DL-01 | download | 无读超时/无大小上限/空 sha256 直接接受 |
| P2 | CFG-02 | debfile/conffile | `data_content` 缺失成员当空文件，conffile 误报 |
| P2 | CTL-01 | control | 字段名大小写敏感、非法字段污染续行 |
| P2 | SOL-04 | solver | `lost_provides_breakage` 漏报版本化 Provides 降级 |
| P2 | SOL-05 | solver | `reverse_dependents` 用满足者架构当作依赖方架构 |
| P2 | SYS-02 | sysstate | `read_to_string` 遇非 UTF-8 status 整体失败 |
| P2 | DAE-01 | daemon | `RemovePackage` 包名未校验，可注入 dpkg 选项 |
| P2 | DAE-02 | daemon | 守护进程不强制“未认证包”确认 |
| P2 | INS-01 | install | dpkg 未设 `LC_ALL=C`，失败分类在非英文系统失效 |
| P2 | DEB-01 | debfile | control.tar 不支持 bzip2/LZMA-alone |
| P2 | UI-01 | gtk | 预览失败残留旧按钮/旧详情，操作目标不一致 |
| P2 | UI-02 | gtk | `on_install_clicked` 跨嵌套主循环持有 `RefCell` 借用 |
| P2 | CLI-01 | core CLI | 批量分析复用同一 `sys` 快照，批内依赖误判 |
| P3 | 见文末 | 多模块 | 低危/展示/边界问题清单 |

---

# P0：免授权 root 守护进程 DoS / 任意读

## SEC-01 conffile 路径未校验，免授权分析可读任意路径/OOM

- **严重级别**：高
- **位置**：`crates/fdebi-core/src/conffile.rs:44-49`；入口 `crates/fdebi-daemon/src/txn.rs:302-319` → `analyze`（免 Polkit，`crates/fdebi-daemon/src/iface.rs:50-84`）；D-Bus 策略 `data/dbus/org.fdebi.conf:16-17` 允许任意本地用户发送调用。
- **问题**：`conflicts()` 遍历 deb 的 `DEBIAN/conffiles` 路径，直接执行 `std::fs::read(&path)`。没有要求绝对路径、没有拒绝 `..`、没有确认是普通文件。只要把 `Package` 设成某个已装包的名字即可通过 `installed` 查找并进入该循环。
- **触发场景**：
  - 构造 `Package` 与已装包同名、`conffiles` 含 `/dev/zero` 的 deb，调用 `AnalyzeLocalFile`：`std::fs::read("/dev/zero")` 永不 EOF，root 守护进程内存持续增长直至 OOM。
  - `conffiles` 含自建 FIFO：`std::fs::read` 永久阻塞分析线程，反复调用可耗尽线程。
  - `conffiles` 含 `../../etc/shadow`：按守护进程 CWD 解析，以 root 读取任意可读文件（内容不回传，但会参与 md5 计算）。
- **复现要点**：
  1. 准备一个 `Package` 与系统中已装包（如 `bash`）同名、架构相同的 deb；
  2. 在 `DEBIAN/conffiles` 写入 `/dev/zero`；
  3. 任意本地用户调用 D-Bus `org.fdebi.AnalyzeLocalFile(path, [])`；
  4. 观察守护进程 RSS 持续上升。
- **建议修复**：要求 `Path::is_absolute()`；逐组件拒绝 `..`；用 `symlink_metadata` 确认 `is_file()`；打开时使用 `O_NOFOLLOW | O_NONBLOCK`，或 `canonicalize` 后限制在白名单根目录内；对读取大小设上限。与 SEC-02、SEC-03 一起，为“免授权分析路径”建立统一的输入约束与资源上限。

## SEC-02 免授权 `apt_opts` 控制索引目录，任意路径读取/OOM/阻塞

- **严重级别**：高
- **位置**：`crates/fdebi-daemon/src/iface.rs:50-84`（`AnalyzeLocalFile/AnalyzeLocalFiles` 免 Polkit）、`crates/fdebi-daemon/src/txn.rs:382-392`（`analyze` 透传 `apt_opts`）、`crates/fdebi-daemon/src/txn.rs:139-160`（`sys_state`）、`crates/fdebi-core/src/sysstate.rs:150-157`（从 `apt_opts` 取 `Dir::State::lists=`）、`sysstate.rs:170`（目录内名字含 `Packages` 的文件进入解析）、`sysstate.rs:459`（`std::fs::read(path)`）。
- **问题**：`AnalyzeLocalFile(s path, as apt_opts)` 不需要认证，`apt_opts` 又被原样用于决定读取哪个目录。代码只按文件名包含 `Packages` 过滤，随后对该路径做 `std::fs::read`，不检查它是否为普通文件、是否符号链接。
- **触发场景**：
  - 任意本地用户创建 `/tmp/x/Packages` 为指向 `/dev/zero` 的符号链接，调用 `AnalyzeLocalFile("/tmp/a.deb", ["Dir::State::lists=/tmp/x"])`：`std::fs::read` 无限读取至 OOM。
  - 换成 FIFO：永久阻塞在 `read()`，反复调用耗尽线程。
  - 也可读取任意 root 可读路径（内容参与索引解析，存在信息泄露面）。
- **复现要点**：`ln -s /dev/zero /tmp/x/Packages`，通过 `busctl`/客户端发送带 `Dir::State::lists=/tmp/x` 的 `AnalyzeLocalFile`，观察守护进程内存/线程。
- **建议修复**：
  1. 未认证调用禁止传 `apt_opts`，或仅允许白名单键；
  2. 解析 lists 前用 `symlink_metadata` 确认普通文件，拒绝符号链接/FIFO/设备，限制文件大小（`take(MAX)`），必要时 `O_NOFOLLOW | O_NONBLOCK` 打开；
  3. 匹配不到来源时不要静默回退空 Repo（见 P3 的 SYS-03）。

## SEC-03 control.tar 无大小上限，压缩炸弹打爆 root 守护进程

- **严重级别**：高
- **位置**：`crates/fdebi-core/src/debfile.rs:32-47`（`DebFile::open` 整段读入 `control.tar`）、`crates/fdebi-core/src/debfile.rs:160-185`（`decompress_control_tar` 解压到无界 `Vec`）；`DebFile::open` 在 Polkit 授权前执行（`crates/fdebi-daemon/src/txn.rs:388`、`txn.rs:617`）。
- **问题**：`entry.read_to_end(&mut data)` 把整个 `control.tar` 读入内存；`decompress_control_tar` 对 gz/xz/zstd 一律 `read_to_end` 到 `Vec`，既没有压缩前大小限制，也没有解压后上限。
- **触发场景**：任意本地用户提交一个 `control.tar.gz` 为几 KB、解压后数十 GB 的 `.deb`，调用免授权分析接口；守护进程以 root 运行，瞬间 OOM。分析接口每次新起线程，可反复触发。
- **复现要点**：生成高压缩比 `control.tar.gz`（如全零数据），包成合法 ar 结构，调用 `AnalyzeLocalFile`。
- **建议修复**：读取 `control.tar` 前检查成员 `header().size()`，超过合理上限（如 64 MiB）直接拒绝；解压使用带上限的流式读取（`Read::take(limit)` 或限流 writer），超限返回 `ControlDecompress`。

---

# P1：装错 / 装成非用户确认内容

## INT-01 分析→授权→安装 TOCTOU，`FileStamp` 未绑定用户确认内容

- **严重级别**：高
- **位置**：`crates/fdebi-daemon/src/txn.rs:566-593`（Polkit）、`txn.rs:609`（授权后才打开 deb）、`txn.rs:514-530`（`BatchItem::new` 在 523 行 `FileStamp::capture`）、`crates/fdebi-core/src/install.rs:433-445`（`verify_inputs`）、`install.rs:304-306`、`install.rs:463-467`（dpkg 才真正按路径 `open`）。
- **问题**：`AnalyzeLocalFiles` 只基于路径给出结论，不返回内容摘要；`InstallLocalFiles` 只收 `paths`。`FileStamp` 在 Polkit 授权后才捕获，只能保护“安装侧打开→dpkg 执行”，无法保护“用户看到分析结果→认证→安装”。`std::path::absolute` 不解析符号链接，`FileStamp::matches` 跟随符号链接，验证后到 dpkg 打开之间仍可被 rename/软链切换。
- **触发场景**：用户在 `/tmp/pkg.deb` 上看到包 A 的分析并弹出 Polkit 密码框；另一本地用户在认证期间把该路径替换为包 B；守护进程随后打开并安装 B。
- **建议修复**：分析时计算并返回内容哈希/随机令牌，安装请求回传，守护进程在打开后、执行 dpkg 前校验；或分析时把文件复制到 root 专属临时文件并只安装该副本；执行 dpkg 时用已打开 fd（`/proc/self/fd/N`）或 `O_NOFOLLOW`，避免路径二次解析。

## INT-02 缓存键仅 basename + `.part` 竞态 + 无 fsync

- **严重级别**：高
- **位置**：`crates/fdebi-core/src/solver.rs:1211-1229`（`dest = CACHE_DIR.join(repo_filename 的 basename)`）、`crates/fdebi-core/src/download.rs:96`（`partial = dest.with_extension("part")`）、`download.rs:118-128`（先写 `.part` 再 `rename`，`rename` 前只 `flush` 未 `fsync`）。
- **问题**：
  - 缓存键只取 `repo_filename.rsplit('/').next()`，不同仓库/套件/架构下同名的 `.deb` 共用同一缓存路径。
  - 并发事务写同一个 `.part`，交错写入导致内容损坏，或一方 `rename` 后另一方继续写已改名文件，sha 校验随机失败。
  - `rename` 前未 `fsync` 文件及目录，断电后可能留下零长度/部分内容的 `dest`。
- **触发场景**：系统同时配置多个仓库，或两个事务并发下载同名 deb；用户安装 A 仓库的包，实际 dpkg 装到了 B 仓库同 basename 的文件。
- **建议修复**：
  1. 缓存键改为 `sha256`（或 `repo_id + repo_filename` 的哈希）；
  2. 临时文件使用每事务唯一名（`<dest>.part.<pid>.<txnid>` 或 `tempfile::NamedTempFile` 于同目录）；
  3. 写完后 `file.sync_all()`，`rename` 后 `fsync` 目录；
  4. 安装前对最终文件再校验一次 sha256。

## INT-03 control 成员按 `file_name` 匹配，嵌套成员可抢先

- **严重级别**：中高
- **位置**：`crates/fdebi-core/src/debfile.rs:188-199`（`entry.path()?.file_name() == Some("control")`，重复时返回第一个）。
- **问题**：`file_name()` 会匹配 `foo/control`、`control/` 等任意层级；dpkg 解包时后者会覆盖前者。构造 control.tar 先放 `./foo/control`（伪造 Package/Version/Description），再放真正的 `./control`，fdebi 展示/求解用伪造元数据，dpkg 安装的却是真包，形成 confused deputy。
- **触发场景**：恶意 deb 让用户看到的是无害包的元数据，实际安装的是另一个包。
- **建议修复**：只接受 `normalize_member(path) == "control"` 的根成员；重复成员报错或取最后一个；同时校验 `debian-binary` 存在且内容为 `2.0\n`。

---

# P2：常见合法场景下的失败 / 破坏

## CFG-01 新增 conffile 未预检，无 tty 下 dpkg EOF 失败

- **严重级别**：中高
- **位置**：`crates/fdebi-core/src/conffile.rs:36-38`（包未安装直接返回空）、`conffile.rs:75-78`（`recorded_md5=None` 返回 `false`）；`crates/fdebi-core/src/install.rs:466`（`stdin(Stdio::null())`）；`crates/fdebi-gtk/src/gtk_app.rs:2304-2305`（冲突为空则 `conf_policy=""`，不追加 `--force-conf*`）。
- **问题**：升级时新版本新增的 conffile 在 dpkg status 中没有记录，`recorded=None` → 判为无冲突；若该路径在磁盘上已存在且内容不同，dpkg 会弹 conffile 提示，而 fdebi 用 `stdin=null`，EOF 使整次安装失败。全新安装时若 conffile 路径已存在也同理（`conflicts()` 对未安装包直接返回空）。
- **触发场景**：已装 `foo 1.0` 升级到 `foo 1.1`，1.1 新增 `/etc/foo/extra.conf`，管理员此前手工创建过该文件。
- **建议修复**：包未安装时也检查 conffile（`recorded=None`）；`None` 分支改为“磁盘存在且与包内容不同即冲突”。更贴近 dpkg 可把 `rc` 状态包的 `Conffiles` 也纳入查询。

## STA-01 下载期间系统状态漂移，仍按旧方案安装（可降级）

- **严重级别**：中高
- **位置**：`crates/fdebi-daemon/src/txn.rs:714-734`（加载 sys、求解）、`txn.rs:736-762`（下载）、`txn.rs:779-806`（构造 batch 并安装）、`crates/fdebi-core/src/install.rs:264-320`。
- **问题**：每包只在下载前求解一次，下载可能持续很久且不持锁；`install::install` 虽会再次 `wait_until_idle`，但不会重新加载 `SysState`、不会重新求解，直接使用旧的 `dep_debs`、`remove`、`auto_mark`。
- **触发场景**：
  - 求解时依赖 `libfoo 1.0`，开始下载；用户同时把 `libfoo` 升级到 2.0；fdebi 下载完执行 `dpkg -i libfoo_1.0.deb local.deb`，把已装的 2.0 降级回 1.0。
  - 求解时 `libfoo` 未安装，`auto_mark` 含它；下载期间用户手动 `apt install libfoo`；fdebi 安装后 `apt-mark auto libfoo`，把用户显式安装的包改成 auto，后续可能被 autoremove。
  - 旧 `remove` 集也可能在期间变得不适用，造成多余卸载或卸载失败。
- **建议修复**：下载完成后、执行 dpkg 前重新 `wait_until_idle` + 重新加载 `SysState` + 重新求解；若方案变化（版本/remove/auto_mark）则重新下载或中止并告知用户。

## CON-01 无全局安装互斥，多个事务可并发 dpkg/写缓存

- **严重级别**：高（对普通用户表现为“莫名安装失败/装错版本”，难以复现定位）
- **位置**：`crates/fdebi-daemon/src/txn.rs:224-248`（`start_install` 每次直接 `spawn` 线程）、`txn.rs:693-711`（仅靠 `wait_until_idle`）、`crates/fdebi-core/src/install.rs:264`、`crates/fdebi-core/src/lock.rs:25-59`（仅按进程名判断）。
- **问题**：守护进程对同一时刻的安装事务没有队列/互斥。`wait_until_idle` 在真正执行 `dpkg` 之前探测，两个事务可以同时通过“空闲”检查，然后同时进入下载、写缓存、调用 `dpkg`。dpkg 自身的锁只能让后到者失败，不能防止此前的缓存写入竞争与状态读取竞争。
- **触发场景**：GUI 里快速对两个包各点一次安装，或一个客户端连续发起两个安装请求；两个事务并行下载同名依赖到同一缓存路径、并行求解并互相看到半完成状态。
- **建议修复**：在 `Manager` 内维护全局安装互斥（`Mutex`/信号量或单工作线程队列），同一时刻只允许一个安装/卸载事务进入 `run_install`/`run_remove`；后续事务排队并向前端上报“等待前一个事务”。

## CAN-01 取消只发 SIGTERM 且存在 `register` 竞态

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/install.rs:80-100`（`cancel` 置位后读 `pgid`，`register` 只写 pid 不检查 `cancelled`）、`install.rs:463-477`、`crates/fdebi-core/src/pty.rs:87-128`。
- **问题**：
  - 取消只对进程组发一次 SIGTERM。若维护脚本/子进程忽略 SIGTERM，或 debconf 前端在 PTY 中阻塞、后台子进程仍持有从端，父进程读循环不会收到 EOF，`child.wait()` 永远等不到，事务与 dpkg 锁都无法释放。
  - 取消发生在最后一次取消检查之后、`register()` 之前时，`cancel()` 看到 `None` 不做任何事，随后 `register()` 写入 pid，子进程完整执行，直到结束后才返回 `Cancelled`——大型包会“装完才报已取消”。
- **触发场景**：安装带 `postinst` 的包，脚本忽略 SIGTERM 或启动常驻子进程；用户点取消后 UI 一直停在“取消中”。
- **建议修复**：`register()` 在锁内检查 `cancelled`，已取消则立即 `kill(-pid, SIGTERM)`；spawn 后再次检查；取消后启动看门狗，数秒未退出则补发 `SIGKILL`；PTY 路径同时关闭主端 fd 以打断读循环。

## SYS-01 `status_installed` 漏判 `triggers-pending/awaited`

- **严重级别**：中高
- **位置**：`crates/fdebi-core/src/sysstate.rs:357-368`。
- **问题**：只接受 `install|hold ok installed`。dpkg/apt 将 `install ok triggers-pending`、`install ok triggers-awaited` 视为已配置、仅触发器待处理；`deinstall ok installed` 在真正移除前仍是已安装。
- **触发场景**：升级/安装中断后 status 中常见 `triggers-pending`。若本地 deb 依赖该包，`load_installed` 不把它放入 `installed`，求解器会去仓库找同键候选或误判依赖缺失，导致重复安装、错误卸载或误报 Uninstallable；Essential/Protected 包处于该状态时保护子句也会丢失。
- **建议修复**：按 dpkg 状态机接受 `installed`、`triggers-pending`、`triggers-awaited`；对 `want=deinstall/purge` 但第三词仍为 `installed` 的条目单独处理。

## SOL-01 Multi-Arch 共装约束缺失

- **严重级别**：中高
- **位置**：`crates/fdebi-core/src/solver.rs:919-938`（AMO 只按 `key` 分组）、`solver.rs:403-414`（`dep_arch_matches` 不检查共装规则）、`crates/fdebi-core/src/sysstate.rs:300-306`（key 派生）。
- **问题**：native/all 的 key 是裸包名，外部架构是 `name:arch`，因此 `foo:amd64` 与 `foo:i386`、`foo:all` 与 `foo:i386` 不在同一 AMO 组，可同时为真。
- **触发场景**：amd64 系统已装 `libfoo:amd64`（非 `Multi-Arch: same`），本地 deb 依赖 `libfoo:i386`；求解器会选 `libfoo:i386` 并保留 `libfoo:amd64`，判可安装，但 dpkg 拒绝同名异架构共装。双方都是 `Multi-Arch: same` 但版本不同时，dpkg 也拒绝。
- **建议修复**：增加跨 key 约束——同名不同架构仅在双方 `Multi-Arch: same` 且版本相同时可共存；`Architecture: all` 不能与同名架构特定包共存；`Multi-Arch: no/allowed/foreign` 不能与同名异架构包共存。

## SOL-02 `resolve_batch` 不传播前序 install/remove

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/solver.rs:715-738`。
- **问题**：`extra` 只加入前序 `Installable` 的本地包；没有把前序 `changes.install` 的仓库依赖版本、`changes.remove` 应用到后续求解的 `sys` 状态。
- **触发场景**：批内 A `Conflicts: libx`、B `Depends: libx`，系统已装 libx。A 的分析会移除 libx，但 B 仍看到 libx 已装，被判可安装；实际逐包安装时 A 先移除 libx，B 再解析失败。另一例：A 依赖 `libfoo (>=2)` 选 2.0，B 依赖 `libfoo (<<2)`，分析阶段 B 仍选 1.0，实际 A 先装 2.0 后 B 触发依赖降级拒绝。
- **建议修复**：批内维护模拟 `SysState`/变更集，按前序 `Resolution` 应用 install（含版本）与 remove 后再用于后续包求解。

## SOL-03 可达性剪枝误杀 Essential/Protected 保护候选

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/solver.rs:953-962`（`reachable_closure`）、`solver.rs:1024-1032`（闭包外 `¬u`）、`solver.rs:901-917`（保护子句）。
- **问题**：可达闭包只沿 Depends/Pre-Depends 扩展，闭包外候选被 `¬u` 封死；但保护子句是 `OR(同 key 全部单元)`，可能需要一个仅因“替换被冲突的 Essential 包”才需要的候选，而它不在依赖闭包内。
- **触发场景**：已装 Essential `core 1.0`；本地包 `Conflicts: core (<< 2.0)` 且不依赖 core；仓库有 `core 2.0`。`core 2.0` 不是任何依赖的满足者，被剪枝；保护子句只能选 core1，与冲突子句矛盾，误报 Uninstallable。apt 的正常方案是升级 core 到 2.0。
- **建议修复**：把 Essential/Protected 已装包同 key 的所有候选加入可达种子/闭包（至少不加 `¬u`），或对保护子句单独做“同键候选可达”处理。

## BAT-01 OR 依赖组对所有备选加边，制造伪环

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/batch.rs:26-53`。
- **问题**：对 `A | B` 这类 OR 组，代码对组内每个能在批内找到的依赖都加一条边（`succ[dep_idx].push(i)`）。只要组里任一备选被选中即可满足，给全部备选加边会引入本不存在的先后约束，甚至形成伪环，Kahn 排序失败后回退输入顺序。另外 `by_name` 只按名字匹配，忽略 `Dep` 的 `oper/ver` 和 `provided_names` 的版本。
- **触发场景**：`libB` Pre-Depends `app`，`app` 依赖 `libA | libB`，批内顺序为 `[libB, app, libA]`。代码同时建 `libB→app` 和 `app→libB`，形成假环；Kahn 失败后按输入顺序追加，得到 `libA, libB, app`，libB 在 app 之前解包，Pre-Depends 不满足，dpkg 报错。
- **建议修复**：每个 OR 组只选择一个满足者（优先批内已存在、且用 `cmp_version` 校验版本/Provides 版本），只加一条边；`by_name` 的值改为候选列表而非单个首现者，匹配时校验约束。

## PRO-01 `dpkg-deb` 子进程未 `wait`，僵尸累积

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/debfile.rs:89-115`（`data_filelist`）、`crates/fdebi-core/src/debfile.rs:118-133`（`data_content`）。
- **问题**：两者 `Command::new("dpkg-deb").spawn()` 后只读 `stdout`，从不 `child.wait()`。`data_content` 找到目标文件后直接 `return`，还会提前关闭管道，子进程收到 SIGPIPE；无论哪种情况，子进程退出后都不会被回收。守护进程是常驻 root 进程，僵尸会持续累积。
- **触发场景**：用户在 GUI 中反复点击文件树查看 `data.tar` 内容，或反复打开文件列表；长时间运行后 `ps` 中出现大量 `<defunct>`。
- **建议修复**：保存 `Child`，读完/提前返回时先 `drop(stdout)` 再 `wait()`；封装统一的 `dpkg_deb_fsys_tarfile` 辅助函数收尾。

## DL-01 无读超时/无大小上限/空 sha256 直接接受

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/download.rs:80-128`（尤其 `:121` 的 `if !spec.sha256.is_empty() && got != spec.sha256`）。
- **问题**：
  - `ureq` 默认 `timeout_read = None`，`reader.read()` 在服务器发完响应头后停住时会永久阻塞；取消标志只在两次 `read` 之间检查，无法打断阻塞读。
  - `received` 只用于进度回调，从未与 `spec.size` 或任何上限比较；恶意/被劫持的 HTTP 镜像可持续发送数据，写满 `/var/cache/fdebi/*.part`，进而写满根分区。
  - `sha256` 为空时不做任何完整性校验，截断内容、HTML 200 响应等都会被 `rename` 成 `.deb` 交给 dpkg。
- **触发场景**：使用未提供 sha256 的第三方/本地仓库；或镜像停住/持续发送数据。
- **建议修复**：设置 `timeout_read`/总超时；读取时用 `Read::take(size + slack)` 或累计字节上限；`sha256` 为空时拒绝下载（至少拒绝安装并标记 unauthenticated）；下载完成后校验 ar 魔数/大小。

## CFG-02 `data_content` 缺失成员当空文件，conffile 误报

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/debfile.rs:90-133`（找不到成员返回 `Ok(Vec::new())`，不检查 `dpkg-deb` 退出码）、`crates/fdebi-core/src/conffile.rs:44-48`（只对 `Err` 做 `continue`）。
- **问题**：`conffiles` 声明了某路径但 data.tar 实际未携带时，fdebi 用 md5(空) 与磁盘比较；若磁盘文件被修改且 status 有记录，会报一个 dpkg 根本不处理的冲突，用户被误导选择 `--force-confnew/confold`，该 force 作用于整批 conffile。`dpkg-deb --fsys-tarfile` 失败时也只返回空内容，GUI 显示“无文件”而非报错。
- **建议修复**：`data_content` 区分“成员不存在”和“空文件”（返回 `Option<Vec<u8>>` 或 `MissingMember` 错误）；`conffile.rs` 对缺失成员跳过；检查 `dpkg-deb` 的 `ExitStatus`。

## CTL-01 字段名大小写敏感、非法字段污染续行

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/control.rs:13-18`（`k == name` 精确比较）、`control.rs:56-67`（非法字段名落到续行逻辑）。
- **问题**：dpkg 字段查找大小写不敏感（Debian Policy 5.1），fdebi 对 `package:`/`VERSION:` 取不到字段，`solver` 会判 “missing Package or Version” 拒绝安装。另外 `Foo_Bar: x` + 续行会被 `append_continuation` 并入上一个字段（如 `Package` 变成 `"foo\n continuation"`），而 dpkg 会直接报错。
- **建议修复**：字段名存取统一 `eq_ignore_ascii_case`；非法字段名返回解析错误，或至少跳过其后续续行，绝不并入上一字段。

## SOL-04 `lost_provides_breakage` 漏报版本化 Provides 降级

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/solver.rs:553-559`。
- **问题**：`lost` 是旧 `Provides` 名字集合减去新名字集合。旧 `Provides: foo (= 2.0)`、新 `Provides: foo (= 1.0)` 时名字仍在，`lost` 为空，函数直接返回。
- **触发场景**：已装 `plugin` 依赖 `foo (>= 2.0)`；升级本地包后仍提供 `foo`，但版本降为 1.0。求解器卸载 `plugin`，但安全检查不报错，`dpkg -i` 成功后 `plugin` 处于依赖未满足状态。
- **建议修复**：对每个受影响依赖组用 `pkg_satisfies(local, d, ...)` 判断新 Provides 是否仍满足版本约束；或比较 `(name, version)` 并显式检测降级。

## SOL-05 `reverse_dependents` 用满足者架构当作依赖方架构

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/solver.rs:506-510`；对照 `was_satisfied`（518-522）使用正确的 `&pkg.arch`。
- **问题**：`pkg_satisfies(p, d, &p.arch, native)` 中 `depender_arch` 应是外层被检查包 `pkg.arch`，不是满足者 `p.arch`。
- **触发场景**：已装 `app:i386` 无限定依赖 `libfoo`；同时有 `libfoo:i386` 与 `libfoo:amd64`。卸载 `libfoo:i386` 时，`satisfied` 用 `libfoo:amd64` 的 arch 作为 depender_arch，误判 amd64 满足 i386 的无限定依赖，漏报反向依赖破坏。
- **建议修复**：`satisfied` 接受 `depender_arch: &str`，调用处传 `&pkg.arch`；或复用 `was_satisfied` 写法。

## SYS-02 `read_to_string` 遇非 UTF-8 status 整体失败

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/sysstate.rs:342`。
- **问题**：`/var/lib/dpkg/status` 是字节流，历史/第三方包的 Description/Maintainer 可能含非 UTF-8；`read_to_string` 返回 Err，`SysState::load` 整体失败。同文件 `decompress_to_string` 对索引用了 `from_utf8_lossy`，行为不一致。
- **触发场景**：系统中有非 UTF-8 字段的已装包，fdebi 无法加载任何系统状态。
- **建议修复**：改为 `std::fs::read` + `String::from_utf8_lossy`（或 `read_to_string` 失败时 lossy 回退）。

## DAE-01 `RemovePackage` 包名未校验，可注入 dpkg 选项

- **严重级别**：中
- **位置**：`crates/fdebi-daemon/src/txn.rs:858-903`（尤其 902 行）、`crates/fdebi-core/src/install.rs:419-420`、`crates/fdebi-daemon/src/iface.rs:124-133`。
- **问题**：`name` 从 D-Bus 原样传给 `Command::new("dpkg").arg("-r").arg(name)`，未校验 Debian 包名格式。以 `-` 开头的值会被 dpkg 当作选项。
- **触发场景**：已通过 `remove-package` 授权的调用者传 `--force-remove-essential`、`--force-all`、`--root=...` 等。
- **建议修复**：校验 `^[a-z0-9][a-z0-9+.-]*(:[a-z0-9-]+)?$`，拒绝空串和 `-` 开头；并在参数前加 `--` 终止选项解析。

## DAE-02 守护进程不强制“未认证包”确认

- **严重级别**：中
- **位置**：`crates/fdebi-daemon/src/txn.rs:721-797`；`crates/fdebi-core/src/install.rs:252-253`（注释称“unauthenticated 的确认由前端负责”）。
- **问题**：`AnalyzeLocalFiles` 返回 `unauthenticated`，GUI 提交前确认；但 `InstallLocalFiles` 会重新求解并自行 `download_all()`，`run_install` 完全不检查 `resolution.changes.unauthenticated`。若分析时与安装时结果不同（索引更新、批量上下文差异、传入不同 `apt_opts`），守护进程可能下载/安装用户未确认的未认证包。
- **建议修复**：确认逻辑下沉到守护进程，或安装请求携带用户确认过的 `unauthenticated` 集合/哈希并校验；含未确认未认证包时拒绝或要求单独确认。

## INS-01 dpkg 未设 `LC_ALL=C`，失败分类失效

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/install.rs:158-184`（`FailureKind::classify` 匹配英文）、`install.rs:314`（只设 `DEBIAN_FRONTEND`）、`install.rs:455-482`（`run_dpkg` 未设 `LC_ALL`）、`crates/fdebi-core/src/pty.rs:65-66`（只设 `TERM`）。
- **问题**：`classify()` 依赖 `"dependency problems prevent configuration"`、`"no space left on device"` 等英文子串，但 dpkg 继承守护进程 locale，未设 `LC_ALL=C`。中文等环境 dpkg 输出翻译消息，分类落到 `Unknown`，用户只看到 `dpkg exited with status N`。
- **建议修复**：对所有 dpkg 调用设 `LC_ALL=C`（`sysstate`/`health` 已这样做），或改为基于退出码/结构化信息分类。

## DEB-01 control.tar 不支持 bzip2/LZMA-alone

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/debfile.rs:160-185`。
- **问题**：只识别 gzip/xz/zstd，其余按未压缩 tar 处理。旧 deb 可能使用 `control.tar.bz2`（`BZh`）或 `control.tar.lzma`（LZMA-alone），会被当 tar 解析并报晦涩错误。
- **建议修复**：增加 `BZh` → bzip2、LZMA-alone → `lzma_rs::lzma_decompress`；或直接复用 `dpkg-deb --control` 提取。

## UI-01 预览失败残留旧按钮/旧详情，操作目标不一致

- **严重级别**：中
- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:1082-1091`（`load_deb` 在 `preview_deb` 失败时提前返回，复位代码只在成功分支）、`1107-1135`（`preview_deb` 开头即 `*current_file = Some(file)`，校验失败只 `return None`）、`2312`（`on_install_clicked` 取 `current_file`）。
- **问题**：先打开可安装的 A（按钮敏感、标题显示 A），再打开不存在/损坏的 B。`current_file` 变成 B，但界面仍显示 A 的元数据与可点击安装按钮；点击安装会以 B 发起事务（守护进程会因打不开而失败，但界面与操作目标不一致）。
- **建议修复**：`preview_deb` 校验通过后再写 `current_file`；或失败分支复位按钮/状态/标题/文件树并清空 `current_file`。`on_install_clicked` 开头要求 `changes.is_some()` 且 `current_file` 非空。

## UI-02 `on_install_clicked` 跨嵌套主循环持有 `RefCell` 借用

- **严重级别**：中
- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:2283-2301`；`ui.confirm` 内部 `MainContext::iteration(true)` 嵌套循环在 `100-105`。
- **问题**：`if let Some(c) = gui.changes.borrow().as_ref() && ...` 的 `Ref` 在整个 if-let 块（含 `ui.confirm`）存活。嵌套循环处理 GApplication `open` 信号时，`load_files`/`load_deb`/`reset_empty_ui` 会 `*changes.borrow_mut() = ...`，触发 `already borrowed` panic。
- **触发场景**：未认证确认框打开时，从文件管理器用本应用再打开另一个 deb。
- **建议修复**：先 `let unauth = gui.changes.borrow().as_ref().map(|c| c.unauthenticated.clone()).unwrap_or_default();` 立即释放借用，再弹框。

## CLI-01 批量分析复用同一 `sys` 快照，批内依赖误判

- **严重级别**：中
- **位置**：`crates/fdebi-core/src/main.rs:138-143`、`203-304`（`analyze_item(&sys, item)` → `solver::resolve(sys, deb)`）；对照守护进程 `crates/fdebi-daemon/src/txn.rs:419` 的 `resolve_batch`。
- **问题**：CLI 对所有包用同一 `sys`，不按批内拓扑序把前序可安装包注入上下文；GUI/守护进程则明确支持批内依赖。CLI 对“A 依赖同批 B”会误判 A 不可安装，`--dry-run` 退出码 1。
- **触发场景**：`fdebi-core -n A.deb B.deb`，A 依赖 B。
- **建议修复**：CLI 分析改用 `solver::resolve_batch`，或按 `batch::order_by_dependencies` 顺序逐包注入前序包。

---

# P3：低危 / 展示 / 边界问题

> 以下问题影响较小或仅在边界场景出现，按模块归类，建议随迭代修复。

## 求解器 / 系统状态

### SYS-03 压缩 Packages 列表文件无法匹配来源，回退空 Repo

- **位置**：`crates/fdebi-core/src/sysstate.rs:157-176`、`sysstate.rs:416-428`。
- **问题**：`target_for_lists_file` 用 `indextargets` 的 `URI`（不带压缩扩展名）做 `ends_with`，而实际文件可能是 `..._Packages.lz4/.xz/.zst/.gz`，匹配失败；`unwrap_or_default()` 得到 `Repo { base_uri: "", trusted: false }`。
- **触发**：`Acquire::KeepCompressed=true` 时所有候选 `base_uri` 为空，下载 URL 变成 `/pool/...`，安装失败且全部标为未认证。
- **修复**：用 `indextargets` 的 `Filename` 匹配实际文件路径，或匹配前去掉压缩后缀；匹配不到时跳过或报错，不生成空 Repo。

### SOL-06 `extract_needed` 可能丢弃保护子句所需候选

- **位置**：`crates/fdebi-core/src/solver.rs:769-811`、`1238-1247`。
- **问题**：`needed` 只从“模型为真的已装单元 ∪ 本地 deb”贪心扩展，没有把仅由保护子句需要的同键候选加入；`changes.remove` 可能把对应的已装 Essential/Protected 包列为待卸载。
- **修复**：提取后按硬子句（保护、AMO、Conflicts）复核；或直接以模型真值构造 remove/install 集合并只做依赖闭包裁剪。

### SOL-07 `lost_provides_breakage` 的 `planned` 使用该 key 的全部候选版本

- **位置**：`crates/fdebi-core/src/solver.rs:571-577`、`620-628`。
- **问题**：`sys.candidates.get(k)` 返回该 key 的所有版本，`still_satisfied` 可能被未被选中的版本满足，漏报依赖方破坏。
- **修复**：用 `changes.install_details` 的 `new_version` 定位实际选中的候选版本。

### SOL-08 `lost_provides_breakage` 只检查与本地包同键的旧版本

- **位置**：`crates/fdebi-core/src/solver.rs:549-562`。
- **问题**：本地包通过 `Conflicts/Replaces` 移除另一个提供虚拟包的已装包时，`old=None` 直接返回，不检查该提供者的 Provides 丢失。
- **修复**：遍历 `changes.remove` 中所有被移除包，比较旧 Provides 与安装后仍存在的提供者。

### SOL-09 `explicitly_removed` 不识别虚拟包冲突

- **位置**：`crates/fdebi-core/src/solver.rs:588-596`。
- **问题**：只用 `relation_covers`（真实包名）判断，未走 `hits` 的 `providers` 路径；本地 `Conflicts: virtual` 时被移除包通过 `Provides: virtual` 命中，仍会被误报为“静默破坏”。
- **修复**：复用 `hits`/`relation_covers + providers + provide_ver_matches` 判断显式移除。

### SOL-10 `lost_provides_breakage` 的 `remaining` 未排除正在被升级/替换的旧包

- **位置**：`crates/fdebi-core/src/solver.rs:566-575`。
- **问题**：`remaining` 只排除当前本地包旧版本和显式卸载集，没有排除“本次将被新版本替换的其他已装包”，旧包元数据可能让函数误判“仍被满足”。
- **修复**：排除所有 `changes.install` 中同键的旧已装包，只保留确定保留的已装包；或直接用求解后的目标状态判断满足性。

### SYS-04 `add_candidates` 多次调用破坏“按版本降序”不变量

- **位置**：`crates/fdebi-core/src/sysstate.rs:181-210`、`224-231`；`crates/fdebi-core/src/solver.rs:1125-1131`。
- **问题**：每次调用只对本批 `sort_by` 然后追加，第二次加入更高版本时列表不再全局降序；`candidate_version` 取第一个非本地条目，可能选到旧版本。
- **修复**：合并后按 `cmp_version` 全局降序重排，或插入到正确位置。

### SOL-11 缺失 `Architecture` 被默认成 `all`

- **位置**：`crates/fdebi-core/src/solver.rs:656-659`；`crates/fdebi-core/src/sysstate.rs:300-306`。
- **问题**：`resolve` 用 `unwrap_or("all")`，而 `local_candidate`/`pkg_from_fields` 把空架构当 `arch=""`；dpkg 对没有 `Architecture` 的 deb 会拒绝安装。
- **修复**：把空 `Architecture` 视为无效包（Uninstallable/错误），不要默认 `all`。

## debfile / install / download

### PRO-02 PTY 行缓冲无界 + ANSI 跨读边界残片

- **位置**：`crates/fdebi-core/src/pty.rs:189-214`。
- **问题**：读线程按换行切分，持续无换行且写满缓冲时 `pending` 无界增长；转义序列状态在每次 `sanitize` 时重置，跨读边界的 CSI/OSC 会留下残片。
- **修复**：给 `pending` 设上限；把转义解析状态提升为读线程持久状态。

### INS-02 卸载路径未设 `DEBIAN_FRONTEND`，依赖包 conffile 未预检

- **位置**：`crates/fdebi-core/src/install.rs:267-290`（冲突包卸载）、`install.rs:408-430`（`remove`）、`install.rs:297-320`（只应用本地包策略）；`crates/fdebi-daemon/src/txn.rs:302-319`（只对本地 deb 计算 conffile 冲突）。
- **问题**：`dpkg -r` 走普通管道但未设 `DEBIAN_FRONTEND=noninteractive`，维护脚本 debconf 在无 tty 时可能失败/阻塞；求解器升级的依赖包若有本地修改的 conffile，GUI 不提示。
- **修复**：所有非交互 dpkg 调用统一设 `DEBIAN_FRONTEND=noninteractive`；分析阶段对 `resolution.changes.install` 中将被升级的仓库 deb 也做 conffile 预检。

### INS-03 `apt-mark` auto 失败会跳过 manual；取消时标记永不补齐

- **位置**：`crates/fdebi-core/src/aptmark.rs:30-49`；`crates/fdebi-core/src/install.rs:384-405`；`crates/fdebi-daemon/src/txn.rs:789-795`。
- **问题**：`apply()` 先 `run("auto", ...)?`，auto 失败立即返回，`run("manual", local)` 不执行；`mark_installed()` 在取消时直接跳过，而下次安装的 `auto_mark` 会过滤掉已安装依赖，导致这些包永远不会被补标 auto。
- **修复**：auto 与 manual 独立执行并聚合错误；记录未完成标记并在下次启动/安装时重试。

### INS-04 `forward_output` 遇非 UTF-8 输出提前停止读取

- **位置**：`crates/fdebi-core/src/install.rs:488-523`（`BufReader::lines().map_while(Result::ok)`）。
- **问题**：`lines()` 遇非法 UTF-8 返回 `Err(InvalidData)`，`map_while(Result::ok)` 使该 reader 线程结束并丢弃该流剩余输出，后续错误行（及失败分类所需尾部）丢失。
- **修复**：按字节 `read_until(b'\n')` 后用 `String::from_utf8_lossy` 转换。

### INS-05 dpkg `apt-mark` 按 `base_name` 排除本地包，误排除同名异架构依赖

- **位置**：`crates/fdebi-core/src/aptmark.rs:20-27`。
- **问题**：`dependency_names` 用 `base_name(key) != base_name(local)` 过滤，把同包名不同架构的依赖也排除（如本地 `foo:amd64` 依赖 `foo:i386`），后者不会被标 auto。
- **修复**：按完整 key（含架构）比较，只有完全相同的 key 才视为本地包自身。

### PRO-03 `dpkg-deb` 失败被当成空结果

- 与 CFG-02 同源：`data_filelist`/`data_content` 不检查子进程退出码，失败时返回空列表/空内容；见 CFG-02 的修复。

## lock / version / health / flow / i18n

### LOCK-01 锁探测按进程名白名单，僵尸/同名进程误判

- **位置**：`crates/fdebi-core/src/lock.rs:25-59`。
- **问题**：`ps -e -o comm=` 只取进程名；僵尸 `dpkg` 仍会命中，`wait_until_idle` 无限轮询；任意用户把进程命名为 `apt`/`dpkg` 即可让 fdebi 误等待；`packagekitd` 等持锁前端不在白名单。
- **修复**：探测 `/var/lib/dpkg/lock-frontend` 的实际锁状态（`fcntl(F_GETLK)`/`/proc/locks`），或读取 `/proc/<pid>/stat` 排除 `Z` 状态、校验 `/proc/<pid>/exe`/`cmdline`。

### VER-01 非法版本号被静默强制转换

- **位置**：`crates/fdebi-core/src/version.rs:62-78`。
- **问题**：`split_epoch` 对非全数字 epoch 头当“无 epoch”，`head.parse().unwrap_or(0)` 对超大 epoch 静默归零；`split_revision` 把 `1.0-` 当作空 revision。dpkg 对这些输入直接报版本语法错误，fdebi 却给出比较结果。
- **修复**：在 `DebFile::open` 时按 dpkg `parseversion` 规则校验 Version，非法时返回明确错误；或让 `cmp_version` 返回 `Result`。

### HEALTH-01 健康检查只看状态第二字符，漏报 `R`（reinstreq）

- **位置**：`crates/fdebi-core/src/health.rs:17-22`。
- **问题**：`${db:Status-Abbrev}` 是 3 字符（desired + status + error），`iiR` 的 `get(1)==b'i'` 不会被报告，而 `dpkg --audit` 会报告、dpkg 也拒绝配置此类包。
- **修复**：同时检查 `get(2) == Some(b'R')`。

### FLOW-01 Description 项目符号判断前 `trim_start`，丢失嵌套缩进

- **位置**：`crates/fdebi-core/src/flow.rs:60-68`。
- **问题**：`let content = trimmed.trim_start();` 后判断 `* `/`- `，命中输出 `• {rest}`，丢弃原始缩进；嵌套列表层级丢失，verbatim 块中以 `* ` 开头的行也被误转成项目符号。
- **修复**：去掉一个格式空格后先计算前导空白 `indent`，判断项目符号时保留 `indent`；verbatim 块不参与 bullet 转换。

### I18N-01 `tf` 顺序替换占位符，参数值中的 `{n}` 被二次替换

- **位置**：`crates/fdebi-core/src/i18n.rs:44-49`。
- **问题**：`s.replace("{0}", arg0)` 后继续 `s.replace("{1}", arg1)`，若 `arg0` 含字面 `{1}`（Linux 文件名允许），会被后续替换破坏。
- **修复**：单遍扫描模板，遇到 `{digit+}` 查表写入输出，代入内容不再参与扫描。

## daemon 事务

### TXN-01 下载失败后状态停留在 `downloading`

- **位置**：`crates/fdebi-daemon/src/txn.rs:658-762`（`INSTALLING` 只在 628 行循环前和 760 行下载成功后设置）。
- **问题**：某包有下载且 `download_all` 非取消失败后 `continue`，状态仍是 `DOWNLOADING`；下一个包若没有 `downloads`，不会重新发 `INSTALLING`，后续安装期间 GUI 一直显示 `downloading`。
- **修复**：每次循环迭代开始（或确认无下载后）显式设 `INSTALLING` 并发射事件。

### TXN-02 取消与“已成功安装”记账不一致

- **位置**：`crates/fdebi-daemon/src/txn.rs:806-855`；`crates/fdebi-core/src/install.rs:388-391`、`475-477`。
- **问题**：循环只在下一轮开头检查取消，最后一个包成功后取消会被忽略；`run_dpkg` 在 `wait()` 后无条件检查 `cancel.is_cancelled()`，dpkg 实际成功但取消标志已置位时会返回 `Cancelled`，摘要少算已装包。
- **修复**：区分“子进程被取消信号终止”和“子进程已成功退出后收到取消”；成功安装的包即使随后取消也应计入 installed 并尽量完成标记。

### TXN-03 工作线程未捕获 panic，事务可能永久停在非终态

- **位置**：`crates/fdebi-daemon/src/txn.rs:242-246`、`550-856`。
- **问题**：`start_install/start_remove` 用裸 `std::thread::spawn`，没有 `catch_unwind`；求解/解析路径 panic 后线程退出，`Txn` 仍留在表中且非终态，`Finished` 不发出，GUI 一直等待。
- **修复**：worker 外层 `catch_unwind`，捕获后 `finalize(FAILED, "internal error")`；并为事务增加看门狗超时。

### TXN-04 事务表在全部非终态时不淘汰

- **位置**：`crates/fdebi-daemon/src/txn.rs:85-97`。
- **问题**：`MAX_TXNS` 只在存在终态事务时回收；大量事务长期非终态（取消挂起、PTY 阻塞）时表不回收，内存与取消句柄持续累积。
- **修复**：对非终态事务增加超时/心跳，超时后强制标记失败并回收；触顶时拒绝新事务并返回明确错误。

## GTK 前端

### GTK-01 事务失败后 footer 被紧随其后的重载清空

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:2091-2094`（失败分支 `set_footer_status(failed)`）、`2157-2168`（未提前 return，继续 `load_files`/`load_deb` 重分析）、`1075`、`1156`（两个入口都 `set_footer_status("")`）。
- **问题**：失败提示写入页脚后，重分析入口立即把它清空，用户关闭错误框后无法从页脚确认“上次失败”。
- **修复**：失败时在重载前保存状态，重载后恢复 footer（给 `load_deb`/`load_files` 增加 `preserve_footer` 参数，或重载后重新写入）。

### GTK-02 `confirm_conffiles` 文案模板缺少 `{0}`

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:2253-2256`；`crates/fdebi-core/src/i18n.rs:44-47`（`tf` 只替换 `{i}`）。
- **问题**：`tf("...different versions:", &[&list])` 的模板没有 `{0}`，`list` 被丢弃，用户看不到哪些 conffile 冲突。
- **修复**：模板末尾补 `\n\n{0}`，或改用 `set_secondary_text` 追加列表。

### GTK-03 取消路径提前 return，跳过“取消后重分析”

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:2132-2143`（`user_closed && !finished` 分支直接 `return`）vs `2157-2168`。
- **问题**：取消时守护进程可能已执行部分 dpkg 操作，但界面仍显示取消前的结论，再次安装可能基于过期结论。
- **修复**：取消分支恢复界面后同样触发 `load_files`/`load_deb` 重分析。

### GTK-04 `on_remove_clicked` 异步预检期间可重复触发/卸载错包

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:2387-2441`。
- **问题**：点击后 `spawn_future_local` 做预检，期间不禁用按钮、不置 busy；用户可重复点击产生多个事务，也可切换文件但闭包捕获旧 `pkgname`。
- **修复**：进入异步流程前 `button_remove.set_sensitive(false)` 或置全局 busy；发起事务前复核 `current_file` 仍对应 `pkgname`。

### GTK-05 外部包检查器输出以路径判过期（功能已移除）

- **状态**：该外部包检查器功能已整体移除（UI 页签、后台调用、翻译条目、`Command` 依赖一并删除），此缺陷随之不再适用。
- **原位置**：`crates/fdebi-gtk/src/gtk_app.rs:857-865`、`909-940`。
- **原问题**：过期判定只比较 `current_file` 路径；同一文件 Refresh 时旧 future 不判过期，新旧输出交错/重复；切换文件后旧子进程只是 `break` 停止回填，不 kill。

### GTK-06 `reset_empty_ui` 不递增 `analysis_gen`，在途分析回填空状态

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:1343-1368`（对照 `1077`、`1157` 都递增）。
- **问题**：清空列表时在途分析回调的代际判断仍相等，会继续 `apply_verdict`/批量回填，覆盖空状态。
- **修复**：`reset_empty_ui` 开头递增 `analysis_gen`。

### GTK-07 批量模式首项 `preview_deb` 失败时详情区残留

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:1203-1209`（`preview_deb(gui, &files[0])` 返回值被忽略）；`dedup_files` 保留打不开的文件（1277-1295）。
- **问题**：`files[0]` 打不开时详情区仍是上一文件内容，批量列表却显示新文件名。
- **修复**：进入批量模式时先复位详情区，再 `preview_deb`。

### GTK-08 `fill_static` 用包名直接 `set_markup`，未转义

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:1660-1661`；对照 `1453`、`1467` 已用 `glib::markup_escape_text`。
- **问题**：恶意/异常 `Package` 字段含 `<`、`&` 会导致 markup 解析错误或样式注入。
- **修复**：`glib::markup_escape_text(&info.package)` 后再拼接。

### GTK-09 `confirm`/`confirm_conffiles` 嵌套迭代无退出兜底

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:100-105`、`2273-2278`（`loop { iteration(true); if let Ok(v) = rx.try_recv() { return } }`）。
- **问题**：对话框被销毁而未触发 `connect_response` 时，`try_recv()` 只返回 `Err(Disconnected)`，循环永不退出，应用卡死。
- **修复**：处理 `Disconnected` 退出；连接 `connect_destroy` 发送取消值；或改用异步对话框状态机。

### GTK-10 信号流中断只恢复 UI，不取消事务也无超时

- **位置**：`crates/fdebi-gtk/src/gtk_app.rs:1983-1984`、`2145-2154`。
- **问题**：总线断开/守护进程退出时只恢复窗口、置失败 footer，不调用 `proxy.cancel(id)`，也无超时/重连；若只是订阅中断而事务仍在跑，UI 已允许再次发起安装。
- **修复**：流中断时像取消路径一样发 `cancel(id)`（或先查询 `Status`），并对无 `Finished` 的等待设超时兜底。

## CLI

### CLI-02 `libc::signal` 默认 `SA_RESTART`，确认提示/分析阶段无法被 Ctrl+C 中断

- **位置**：`crates/fdebi-core/src/main.rs:84-99`、`160-170`、`607`。
- **问题**：`signal()` 在 glibc 上带 `SA_RESTART`，`read_line` 自动重启；分析循环（138-143）也不检查 `SIGNALLED`。
- **修复**：用 `sigaction` 且不设 `SA_RESTART`，或确认前轮询 `SIGNALLED`；分析循环周期检查取消标志。

### CLI-03 确认时 EOF/空输入被当作“取消”却以退出码 0 结束

- **位置**：`crates/fdebi-core/src/main.rs:166-169`、`603-610`。
- **问题**：`confirm` 对 `read_line` 返回 0（EOF）返回 `Ok(false)`，`run` 打印 “Cancelled.” 并 `return 0`；脚本/管道场景中未安装任何包却报告成功。
- **修复**：区分 EOF 与显式 “n”，EOF 返回错误并以非零退出码结束；或非 tty 且未加 `-y` 时直接报错。

---

# 已核查、判断不构成实际缺陷

以下项经复核后认为不属于需要修复的逻辑缺陷，列出以避免后续重复排查：

- `solver.rs` 的 `extract_needed` 保留所有模型为真的已装单元：属保守策略，通常只会多装/多保留，不会漏装（除 SOL-06 的边界外）。
- `sysstate.rs` 的 `index` 裸名映射可能指向异架构包：生产代码未使用 `SysState.index`，仅测试构造使用，当前无实际影响。
- `txn.rs` 的 `analyze_batch` 中 `opened` 过滤后顺序与 `verdicts` 消费一致，未发现错位。
- GTK 最近两次布局重构（`GtkStatusbar` → `footer_status: gtk::Label`）的成功/失败/取消/信号中断路径均更新页脚，未发现页脚残留缺陷。
- 合法版本比较与 `dpkg --compare-versions` 差分 0 不一致（`1.0 == 1.0-0`、`~~ < ~`、`0:1.0 == 1.0`、`1.0a < 1.0+` 等边界对齐）。
- `ar`/`tar` 边界处理、gz/xz/zstd/none 四种 control 压缩 fixture、`ureq` 默认重定向/连接超时、NUL 预览保护、deb822 合法输入解析均正确。
- conffile 的三种基本无冲突判定（磁盘不存在、内容一致、status 记录与磁盘一致）与 dpkg 一致。
- Polkit 调用签名、`Cancel/SendInput/GetTransactionStatus` 的调用者校验、`run_dpkg` 双 reader 无死锁、`pty::run` 从端关闭/`FD_CLOEXEC`/EIO 收尾、`ConfPolicy` 选项位置均正确。
- 事务表/状态锁的加锁顺序未发现反向路径，暂未发现死锁。

---

# 修复优先级建议

1. **P0（安全，立即）**：SEC-01、SEC-02、SEC-03。三者都是“免授权入口 + root 守护进程 + 无界输入”，建议统一做输入约束与资源上限。
2. **P1（正确性，优先）**：INT-01、INT-02、INT-03。建议一起设计“内容哈希绑定 + 唯一缓存键 + 原子落盘”。
3. **P2（常见场景）**：
   - 先做 CFG-01、STA-01、CON-01、CAN-01（安装正确性与可恢复性）；
   - 再做 SYS-01、SOL-01、SOL-02、SOL-03（求解器与系统状态）；
   - 其余按模块迭代。
4. **P3**：随迭代修复，优先处理会影响用户判断的 UI 状态类（GTK-01/02/03）与 CLI 退出码（CLI-03）。

---

# 附录：审查与复现环境

- 系统：Linux，`dpkg 1.23.7`
- Rust workspace：`fdebi-core`、`fdebi-daemon`、`fdebi-gtk`
- 关键依赖：`varisat`（SAT）、`ureq 2.12.1`（HTTP）、`ar 0.9.0`（deb 容器）、`zbus 5.19.0`（D-Bus）
- 建议的复现原则：所有 P0/P1 项都可在不修改生产代码的前提下，用独立测试程序/脚本构造输入并调用 D-Bus 接口验证；修复时应补充对应的回归测试（尤其是 conffile 路径校验、control.tar 上限、缓存键唯一性、Multi-Arch 共装、`triggers-pending` 解析）。
