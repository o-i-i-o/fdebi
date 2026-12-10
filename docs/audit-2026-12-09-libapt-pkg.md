# fdebi libapt-pkg 架构全局逻辑审计

- 审计日期：2026-12-09
- 代码基线：`413e65b`（`调整.lock文件版本`），工作树干净，未修改源码
- 审计范围：`fdebi-core`、`fdebi-daemon`、`fdebi-gtk`、`native/apt_shim.cc`
- 审计方式：逐文件静态阅读 + 关键路径运行时验证 + 真实 libapt-pkg/GTK4 构建
- 验证结果：
  - `cargo fmt --all -- --check`：通过
  - `cargo clippy --workspace --all-targets -- -D warnings`：通过
  - `cargo test --workspace`：通过
  - `cargo check --workspace --all-targets`：通过（真实 apt-pkg shim + GTK4）
  - 真实 apt 求解/下载路径已用 `tests/*.deb`、`/var/cache/apt/archives/*.deb` 和自建探针 deb 验证

> 说明：仓库中的 `docs/logic-review.md`（2026-12-05）针对旧架构，其中部分“已修复”项在当前
> libapt-pkg 迁移后的代码里已不存在或实现方式改变（例如全局安装互斥、事务线程
> `catch_unwind`、分析/指纹同 fd）。本报告以当前代码为准，不沿用旧报告的结论。

## 结论概览

| 级别 | 数量 | 主题 |
| --- | --- | --- |
| 严重 | 1 | 多个 `control.tar*` 成员导致 fdebi 展示/预检与 dpkg 实际安装内容不一致 |
| 高 | 5 | conffile 预检 DoS、依赖 conffile 未预检、未认证依赖不复核、无全局写事务互斥、PTY 成功误报取消 |
| 中 | 6 | 卸载忽略架构、`Remove anyway` 必然失败、分析线程无上限/打开 TOCTOU、依赖 deb 完整性、auto 标记按基名、确认快照未绑定执行 |
| 低 | 5 | 事务线程无 panic 兜底、PTY/管道等待 EOF、apt busy 错误不可区分、conffile 错误吞噬/相等性 oracle、`apt_opts` 白名单过宽 |

## 修复状态（2026-12-10）

以下问题已按本报告建议在当前工作树修复；修复保持 libapt-pkg 基线不变，
未引入 Rust 侧求解或 `oma` worker 路径。

| 编号 | 状态 | 修复要点 |
| --- | --- | --- |
| A1 | 已修复 | `DebFile::open` 校验 `debian-binary == "2.0\n"`、拒绝多个 `control.tar*`、只接受 dpkg 支持的成员名；`extract_control_bytes` 拒绝重复根 `control`。新增回归测试。 |
| A2 | 已修复 | `conffile::conflicts` 先检查磁盘存在性，再用 `data_contents_capped` 单次遍历 data.tar；限制 conffile 数量（10,000）与单文件（8 MiB）；解包/读取失败保守判冲突。 |
| A3 | 已修复 | daemon 下载依赖后逐包预检 conffile，有冲突 fail closed（提示先用 apt 单独升级）；CLI 安装路径加入同样的预检。不再把本地包的 force 策略套到依赖。 |
| A4 | 已修复 | 新增 D-Bus 方法 `install_local_files_confirmed` 传递用户确认集合；安装重新求解后，未认证包不在确认集合内即拒绝。旧方法以空集合 fail closed。 |
| A5 | 已修复 | daemon 内新增 `write_lock`，安装/卸载整个“求解→下载→dpkg→标记”流程串行化；排队事务先进入 `waiting` 状态。 |
| A6 | 已修复 | PTY 路径仅当取消**且**子进程未成功退出时才返回 `Cancelled`，避免成功后误报取消。 |
| A7 | 已修复 | GUI 卸载按 `Package` + `Architecture` 派生 apt 键（非 `all` 用 `name:arch`），与 dpkg/apt 键一致。 |
| A8 | 已修复 | 反向依赖存在时只提示无法卸载并中止，不再提供无法兑现的 “Remove it anyway?”；预检错误显式上报。 |
| A9 | 已修复 | `DebFile::open` 使用 `O_NOFOLLOW \| O_NONBLOCK` + 同一 fd 的 fstat；data.tar 提取改为把打开时保留的 fd 作为 `dpkg-deb --fsys-tarfile -` 的 stdin，不再按路径重新打开；daemon 分析/反向依赖线程上限 4，超限返回 busy。 |
| A10 | 已修复 | 新增缓存目录属主/权限校验；`InstallBatch` 记录依赖 deb 指纹，dpkg 执行前逐项复核。 |
| A11 | 已修复 | `dependency_names` 改为完整 apt 键比较，同名其他架构依赖仍标 auto。 |
| A12 | 已修复 | GUI 在入口一次性快照文件/未认证/conffile，确认框与安装请求共用该快照；daemon 安装阶段重新预检并要求命中确认集合；本地 deb 的 control 与 data 提取共用同一打开 fd，分析内容不会被路径替换偷换。 |
| A13 | 已修复 | 安装/卸载线程 `catch_unwind`；panic 且事务未终态时 `finalize(FAILED, "internal error")`。 |
| A14 | 已修复 | PTY/管道以 `try_wait` 探测子进程退出，退出后仅留 500ms 排空窗口；仍阻塞的读线程分离，避免事务永久挂起。 |
| A15 | 已修复 | `apt_opts` 改为精确键 + 取值白名单（超时/重试/代理），拒绝 `APT::Get::AllowUnauthenticated`、TLS 校验改写、`Debug::NoLocking` 与所有路径/命令执行键。 |
| A16 | 已修复 | conffile 解析/读取错误向上传播；对“存在但不可安全读取”按冲突处理；免授权分析只读取 `/etc` 或 dpkg 已登记路径，消除任意 root 文件相等性 oracle。 |
| A17 | 已修复 | shim 用 thread-local 标记区分 apt 忙与初始化失败，映射为 `FdebiError::Busy`；daemon 对分析、快照、求解会话做有界重试，不再把查询失败当成无异常包。 |

修复后的验证：

- `cargo fmt --all -- --check`：通过
- `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：通过（57 unit + 4 integration + 5 daemon）
- 真实 apt 环境安装 `tests/gdebi-test3.deb`、`--keep` 升级 `conf-test-package` 并确认保留用户修改：通过
- 构造 `debian-binary` 为 `3.0` 的 deb：被 A1 拒绝；符号链接 deb：被 A9 拒绝
- 打开 deb 后 rename 覆盖原路径，`data_content`/`data_filelist` 仍读取原 fd 内容：回归测试通过

剩余可选加强（不阻塞本次修复）：把分析阶段的 `FileStamp`/内容哈希显式传给安装请求，
做更强的“分析快照 = 执行内容”绑定；目前由安装期重新求解 + 重新预检 + 本地 deb 指纹复核
共同覆盖。

---

## 严重

### A1. 多个 `control.tar*` 成员：fdebi 取最后一个，dpkg/apt 取第一个

**位置**

- `crates/fdebi-core/src/debfile.rs:46`：按 `name.starts_with(b"control.tar")` 匹配
- `crates/fdebi-core/src/debfile.rs:60`：`control_tar = Some(data);`，后出现的成员覆盖先出现的
- `crates/fdebi-core/src/debfile.rs:36-38`：没有校验 `debian-binary` 的内容

**触发条件**

构造一个 ar 容器，包含两个都能匹配 `control.tar*` 的成员（例如 `control.tar` 和
`control.tar.zst`），且两者携带不同的 `Package` / `Version` / `Depends` / `conffiles` /
维护脚本。`dpkg-deb`/apt 使用第一个匹配成员，fdebi 使用最后一个。

**实际验证**

构造 `spoof-rev.deb`：成员顺序为 `debian-binary`、`control.tar`（evilpkg 9.9）、
`data.tar.zst`、`control.tar.zst`（goodpkg 1.0）。

```
$ dpkg-deb -f /tmp/opencode/spoof-rev.deb Package Version
Package: evilpkg
Version: 9.9

$ fdebi-core -n /tmp/opencode/spoof-rev.deb
==> /tmp/opencode/spoof-rev.deb
    软件包: goodpkg 1.0 [all]
    ...
    local package missing from apt cache
```

即：GUI 展示和预检的是 `goodpkg`，dpkg 实际会安装 `evilpkg`；同时 apt 的本地源索引
看到的也是第一个成员，导致 fdebi 的 `solve` 与自身展示的包名不一致。

**影响**

- 可绕过用户审阅：展示的包名、版本、依赖、conffile、未认证包列表都可能与 dpkg 实际读取的不同。
- 可绕过 A3/A4 的 conffile/未认证预检：fdebi 用最后一个 control 判断冲突，dpkg 用第一个
  control 执行安装，隐藏新的 conffile 冲突或维护脚本差异。
- 缺少 `debian-binary` 校验时，fdebi 还可能接受非标准 ar 容器，直到 `dpkg -i` 才失败。

**修复建议**

1. 在 `DebFile::open` 中拒绝歧义：`control.tar*` 成员数量必须恰好为 1；成员名必须是
   dpkg 支持的名字（`control.tar`、`control.tar.gz`、`control.tar.xz`、`control.tar.zst`、
   `control.tar.bz2`、`control.tar.lzma`）。
2. 校验 `debian-binary` 存在且内容为 `2.0\n`。
3. 对 `control.tar` 内的 `control` 成员同样拒绝重复项，避免 tar 层再出现“第一个/最后一个”差异。
4. 补回归测试：重复 control 成员必须报错，而不是静默选择。

---

## 高

### A2. 免授权 conffile 预检可被恶意 deb 放大为 OOM/CPU DoS

**位置**

- `crates/fdebi-core/src/conffile.rs:60` `conflicts`
- `crates/fdebi-core/src/conffile.rs:72`：对每个 conffile 调用 `deb.data_content(member)`
- `crates/fdebi-core/src/conffile.rs:75`：读取磁盘内容发生在解包之后
- `crates/fdebi-core/src/debfile.rs:147-148`：`data_content` 使用 `usize::MAX` 上限
- `crates/fdebi-core/src/debfile.rs:154-166`：每次调用都重新 spawn `dpkg-deb --fsys-tarfile`，
  从 data.tar 开头解压到目标成员

**触发条件**

任意本地用户构造一个 deb：

- `DEBIAN/conffiles` 写入大量绝对路径（control.tar 解压上限 64 MiB，可容纳约百万行）；
- `data.tar` 很大，或 conffile 成员本身很大；
- 通过 D-Bus `AnalyzeLocalFile`/`AnalyzeLocalFiles` 触发分析（分析路径免 Polkit）。

**实际验证**

10 个 conffile 的探针 deb，`strace -f -e trace=execve` 统计到 10 次
`dpkg-deb --fsys-tarfile <deb>` 调用；即每个 conffile 都重新解压一次 data.tar。

**影响**

- 免授权的 root 守护进程可被单个 deb 拖入长时间 CPU/IO 解压：O(conffiles × data.tar)。
- `data_content` 不设上限，单个超大 conffile 成员会被完整读入内存，可直接 OOM 守护进程。
- 即使磁盘上不存在该 conffile，也会先解包再判断，正常包也会多付解包成本。
- 守护进程 OOM/被杀会影响正在运行的事务；本地用户即可造成系统级 DoS。

**修复建议**

1. 先 `read_conffile_disk`，磁盘文件不存在就直接跳过；只有存在时才需要包内内容。
2. 使用带上限的 `data_content_capped`（例如 8 MiB，与磁盘 conffile 读取上限一致）；
   超过上限时按“无法安全预检”处理（报错或保守判为冲突），不要无限增长 `Vec`。
3. 一次 `dpkg-deb --fsys-tarfile` 遍历 data.tar，把所有需要的 conffile 成员收集完再退出，
   避免 O(conffiles) 次全量解压。
4. 在解包前过滤 conffile 路径：只接受绝对路径、拒绝 `..`；同时限制 conffile 数量
   （例如 10,000），超过即视为异常 deb。
5. 为 `dpkg-deb` 子进程增加超时/取消（当前 `data_content` 会无限等待子进程）。

---

### A3. 依赖包 conffile 未预检；全局 `--force-confold/confnew` 会作用到依赖

**位置**

- `crates/fdebi-daemon/src/txn.rs:264-267` `conffile_conflicts_of`：只对当前本地 deb 调用
- `crates/fdebi-daemon/src/txn.rs:282`：分析阶段只预检本地 deb
- `crates/fdebi-daemon/src/txn.rs:729-746`：安装阶段才下载依赖 deb，下载后没有 conffile 预检
- `crates/fdebi-daemon/src/txn.rs:772-776`：整个批次共用一个 `conf_policy`
- `crates/fdebi-core/src/install.rs:332-344`：`dpkg --auto-deconfigure -i` 一次性安装依赖 + 本地包
- `crates/fdebi-core/src/install.rs:566`：`run_dpkg` 显式 `stdin(Stdio::null())`

**触发条件**

本地包依赖一个仓库中的新版本依赖，而该依赖包升级时携带与本地已修改 conffile
不同的版本。分析阶段只看到本地包的 conffile（通常没有冲突），GUI 不会提示；
安装阶段 `dpkg -i` 一次性安装依赖和本地包。

**实际验证**

在临时 dpkg root 中安装 `confp 1.0`，修改其 conffile，再用 `dpkg -i` 升级到 `confp 2.0`，
stdin 为 `/dev/null`：

```
*** confp.conf (Y/I/N/O/D/Z) [默认选项=N] ? dpkg: 处理软件包 confp (--install)时出错：
 在 conffile 提示时读取标准输入时遭遇 EOF
在处理时有错误发生：
 confp
```

即 noninteractive 情况下会硬失败，且 `confp.conf.dpkg-new` 残留。

**影响**

- 正常安装可能因为用户完全没被告知的依赖 conffile 冲突而失败。
- 如果用户为本地包选择了 `replace`，`--force-confnew` 会同时作用于同一 dpkg 命令中的
  依赖包，可能在没有任何提示的情况下覆盖依赖包的本地配置（数据丢失）。
- 如果用户选择 `keep`，依赖包也会被强制保留旧配置，可能导致新版本依赖运行异常。
- 这违反 AGENTS 中“conffile 冲突必须由用户显式选择 keep/replace”的要求。

**修复建议**

1. `fetch_all` 成功后，对每个下载的依赖 deb 计算 conffile 冲突，并与本地 deb 冲突合并。
2. 增加安装阶段的第二次确认通道（扩展 D-Bus 或复用交互式 PTY），让用户对新增冲突做
   keep/replace 决策；如果 daemon 无法确认，必须 fail closed 并列出冲突路径。
3. 不要把单一批次的 `conf_policy` 无条件传给包含依赖包的 `dpkg -i`。dpkg 的
   `--force-confold/confnew` 是整条命令全局生效的；若要按包决策，需要拆分 dpkg 调用，
   或确保所有参与归档的冲突都已被同一策略确认。
4. 回归测试覆盖“本地包无冲突、依赖包有冲突”的场景。

---

### A4. 安装阶段重新求解后不复核 `unauthenticated`

**位置**

- `crates/fdebi-daemon/src/txn.rs:301`、`443`、`482`：分析阶段把 `unauthenticated` 返回给前端
- `crates/fdebi-gtk/src/gtk_app.rs:2329-2349`、`2401-2416`：GUI 基于分析快照弹确认框
- `crates/fdebi-daemon/src/txn.rs:714`：安装阶段重新 `apt.solve`
- `crates/fdebi-daemon/src/txn.rs:756-779`：构造 `InstallBatch` 时没有检查
  `resolution.changes.unauthenticated`

**触发条件**

分析后、安装前，包文件被替换、源/索引变化，或调用者传入不同的 `apt_opts`，导致安装阶段
重新求解出的依赖集合里出现分析阶段未展示的未认证包。

**影响**

- GUI/CLI 的“未认证包确认”只覆盖分析时的快照；daemon 无法弹确认框，却在安装阶段
  直接接受新的未认证依赖。
- 与 A1 的文件替换、A12 的快照未绑定叠加时，可绕过用户对未认证软件的确认。

**修复建议**

1. `run_install` 在每次 `apt.solve` 后检查 `resolution.changes.unauthenticated`：
   - 非空时直接 `finalize(FAILED, ...)`，在 detail 中列出未认证包，要求用户重新分析确认；
   - 或新增 D-Bus 确认事件，由 GUI 明确确认后才继续。
2. 在 daemon 侧强制 `APT::Get::AllowUnauthenticated=false`（类似
   `APT::Install-Recommends=false`），避免调用者通过 `apt_opts` 放宽。
3. 将分析结果与安装请求绑定（见 A12），确保安装使用的求解上下文就是用户确认的上下文。

---

### A5. 没有全局安装/卸载互斥或事务队列，与 ADR/AGENTS 的声明不一致

**位置**

- `crates/fdebi-daemon/src/txn.rs:195-218` `start_install`
- `crates/fdebi-daemon/src/txn.rs:221-236` `start_remove`
- `crates/fdebi-daemon/src/txn.rs:213`、`231`：每个事务直接 `std::thread::spawn`
- `crates/fdebi-daemon/src/txn.rs:79-104` `alloc`：只做 64 条表的容量控制，不做串行化
- `crates/fdebi-daemon/src/txn.rs:690`：每个包安装前只调用 `lock::wait_until_idle`
- `AGENTS.md` / `docs/adr/0001-libapt-pkg-baseline.md`：声称“安装/卸载互斥由 dpkg 锁和
  守护进程事务队列保证”

**实际情况**

- daemon 内没有写事务队列或全局互斥；`alloc` 只限制事务表大小。
- `native/apt_shim.cc` 的 `apt_mutex` 是进程内全局锁，`fdebi_apt_open` 使用
  `try_to_lock`。若第一个事务仍持有 apt 会话，并发安装中的第二个事务会在
  `Apt::with_debs` 直接得到 `libapt-pkg could not be initialized`，而不是排队或
  明确返回“忙”。
- `run_remove` 完全不打开 apt 会话，因此卸载可以与安装的 `dpkg -r`/`dpkg -i` 多步流程
  交错；`lock::wait_until_idle` 只是在每一步之前检查，不能保证整个多步事务的原子性。
- 安装路径在 `drop(apt)` 之后才执行 dpkg；此时另一个事务可以打开 apt 并进入自己的
  dpkg 阶段。`dpkg` 自身的锁会串行化单次 dpkg 调用，但两个事务的“状态快照 → 冲突卸载
  → 安装 → mark”整体仍可能交错。
- `mark_installed`（`crates/fdebi-core/src/install.rs:455`）在 dpkg 成功后重新
  `Apt::open`；若此时另一个事务持有 apt 全局锁，标记失败只会输出 warning，
  auto/manual 标记会静默丢失。
- 分析/`check_removal` 在安装期间也会因 apt 忙而失败（见 A17），`broken_snapshot`
  失败时静默返回空表。

**影响**

- 并发安装的用户会看到与“库未初始化”相似的误导性错误，而不是“有事务正在进行”。
- 安装与卸载交错可能让后一个事务基于过期快照执行，留下未满足依赖或错误的包状态。
- 依赖的 auto 标记可能丢失，后续 `apt autoremove` 语义不正确。
- 与安全/一致性文档的承诺不符。

**修复建议**

1. 在 daemon 增加写事务队列（安装 + 卸载共享），限制并发为 1，并在排队时返回明确的
   `waiting`/`busy` 状态；不要依赖 shim 的 `try_lock` 失败作为流控。
2. 分析使用独立的并发限制（见 A9），与写事务分开；写事务进行时，分析可以失败但必须
   返回可理解的“系统正忙，请稍后”。
3. `mark_installed` 应纳入同一个写事务临界区；或至少将 apt 忙视为可重试，而不是静默丢标记。
4. 把 `fdebi_apt_open` 的 `try_lock` 失败映射为独立的 `Busy` 错误码，便于 Rust 侧区分
   “初始化失败”和“已有会话”。

---

### A6. PTY 路径在子进程成功退出后仍可能返回 `Cancelled`

**位置**

- `crates/fdebi-core/src/pty.rs:126-128`：
  ```rust
  if cancel.is_cancelled() {
      return Err(FdebiError::Cancelled);
  }
  Ok((status.code().unwrap_or(-1), tail.into()))
  ```
- 对照 `crates/fdebi-core/src/install.rs:576`：
  ```rust
  if cancel.is_cancelled() && !status.success() {
      return Err(FdebiError::Cancelled);
  }
  ```

**触发条件**

交互式安装（包携带 debconf `templates`，走 PTY）的 dpkg 已以 0 退出，但用户在
`child.wait()` 返回后、`cancel.is_cancelled()` 检查前点击取消；或用户刚好在收尾阶段取消。

**影响**

- 包实际上已经安装成功，但事务被标记为 `cancelled`。
- `run_install` 收到 `Cancelled` 后走取消终态，`mark_installed` 不会执行，auto/manual
  标记丢失。
- GUI 显示取消，用户可能误以为安装未生效并再次安装。

**修复建议**

与管道路径保持一致：只有 `cancel.is_cancelled() && !status.success()` 才返回
`Cancelled`；成功退出时即使取消标志已置位也应继续完成收尾（或至少保留已成功的语义）。

---

## 中

### A7. 卸载外架构包时忽略 `Architecture`

**位置**

- `crates/fdebi-gtk/src/gtk_app.rs:2435-2441`：只取 `Package` 字段
- `crates/fdebi-gtk/src/gtk_app.rs:2450`：`check_removal_via_daemon(&pkgname)`
- `crates/fdebi-gtk/src/gtk_app.rs:2489`：`TxnRequest::Remove { name: pkgname }`
- `crates/fdebi-core/src/install.rs:489-515`：`remove` 直接把裸名交给 `dpkg -r`
- `crates/fdebi-core/src/install.rs:472-486`：`valid_package_name` 实际支持 `name:arch`

**触发条件**

在 amd64 主机上打开并卸载 `foo:i386` 的外架构 deb。

**影响**

- `dpkg -r foo` 会尝试卸载本机原生 `foo`（若存在），或直接失败；不会卸载 `foo:i386`。
- 反向依赖预检 `check_removal("foo")` 查的也是原生 `foo`，警告列表错误。
- 极端情况下会卸载用户并未选择的另一个架构包。

**修复建议**

- 从 deb 的 `Package` + `Architecture` 派生 apt key：`Architecture == "all"` 时用裸名，
  否则用 `name:arch`；与 `Apt::key_for` 的规则一致。
- `check_removal` 和 `remove_package` 都使用同一个 key。`valid_package_name` 和
  `dpkg -r` 已支持 `name:arch`，不需要改 D-Bus 签名。
- 或者新增“按 deb 路径卸载”的 daemon 方法，由 daemon 重新解析 `Package/Architecture`，
  避免客户端自行拼 key。

---

### A8. 用户确认 “Remove it anyway?” 后 `dpkg -r` 仍会因反向依赖失败

**位置**

- `crates/fdebi-gtk/src/gtk_app.rs:2453-2483`：列出反向依赖并询问 “Remove it anyway?”
- `crates/fdebi-core/native/apt_shim.cc:753-810`：`reverse_deps` 只统计 `IsCritical()`
  的硬依赖（Depends/Pre-Depends）
- `crates/fdebi-core/src/install.rs:505`：`dpkg -r -- <name>`，没有 `--force-depends`

**触发条件**

要卸载的包被其他已安装包硬依赖。

**实际验证**

临时 dpkg root 中安装 `dep-a` 和 `dep-b`（`dep-b` Depends: `dep-a`），执行
`dpkg -r dep-a`：

```
dpkg: 依赖问题阻止了卸载 dep-a 的操作：
 dep-b 依赖于 dep-a.
dpkg: 处理软件包 dep-a (--remove)时出错：
 依赖问题 - 不会执行卸载
```

**影响**

- UI 明确询问“是否仍要卸载”，用户确认后却必然失败；提示与实际行为矛盾。
- 用户会看到 dpkg 的“依赖问题”错误，而不是可理解的“无法卸载”。
- 若后续为了“让确认生效”而盲目加 `--force-depends`，又会把系统留在依赖破损状态。

**修复建议**

- 明确产品语义：
  1. 不支持强制卸载：把对话框改为“无法卸载，因为以下包依赖它”，不提供 “anyway”；
  2. 或支持强制卸载：在用户二次确认后传 `--force-depends`，并在结果中明确提示系统
     将处于依赖破损状态，建议随后修复；
  3. 或通过 libapt-pkg 求解“卸载该包需要同时卸载/替换哪些包”，把这些变更一起执行。
- 无论哪种方案，都需要让文案、预检和执行行为一致。

---

### A9. 分析/预检线程无并发上限；`DebFile::open` 存在检查后替换为 FIFO 的 TOCTOU

**位置**

- `crates/fdebi-daemon/src/iface.rs:81`、`100`、`112`：每个分析/反向依赖请求直接
  `std::thread::spawn`
- `crates/fdebi-daemon/src/txn.rs:79-104`：`MAX_TXNS` 只约束 install/remove 事务表，
  不约束分析线程
- `crates/fdebi-daemon/src/txn.rs:601-610`：`std::fs::metadata` 检查后调用 `DebFile::open`
- `crates/fdebi-core/src/debfile.rs:36-38`：`File::open(path)`，没有 `O_NOFOLLOW`/`O_NONBLOCK`

**触发条件**

- 任意本地用户并发调用 `AnalyzeLocalFile(s)`/`CheckRemoval`，可创建任意多 root 线程；
- 在 `metadata` 判定为普通文件之后、`File::open` 之前把路径替换成 FIFO。

**影响**

- 无授权的 root 线程/内存/CPU 放大（与 A2 叠加）。
- `File::open` 打开 FIFO 会无限阻塞，分析线程永不返回，占用线程与连接资源。
- 分析耗时期间会占用 apt 全局锁，进一步放大 A5/A17 的可用性问题。

**修复建议**

1. 对分析/预检使用有界并发（例如 2-4 个信号量槽位）和按调用者限流。
2. 在 `DebFile::open` 内部一次完成安全打开：
   - `OpenOptions::new().read(true).custom_flags(O_NOFOLLOW | O_NONBLOCK).open(path)`；
   - 对打开的 fd 做 `fstat`，要求普通文件；
   - 用同一个 `File` 构造 `ar::Archive`，消除“检查路径 → 再打开路径”的竞态。
3. 若必须支持符号链接，需明确接受策略（例如先解析并限制目标），不要依赖 `metadata`
   后再 `File::open` 的两步检查。

---

### A10. 依赖 deb 只校验存在性；缓存目录权限未校验

**位置**

- `crates/fdebi-core/src/apt.rs:27`：`CACHE_DIR = "/var/cache/fdebi"`
- `crates/fdebi-core/src/apt.rs:433`：`std::fs::create_dir_all(CACHE_DIR)`，不设置/校验
  所有者与权限
- `crates/fdebi-core/src/install.rs:521-533` `verify_inputs`：
  - 本地 deb 用 `FileStamp`；
  - 依赖 deb 只检查 `deb.exists()`

**触发条件**

- `/var/cache/fdebi` 已存在且对非 root 可写（历史遗留、错误 umask、打包脚本、
  管理员误操作等）；
- 依赖 deb 下载完成后、`dpkg -i` 执行前被替换。

**影响**

- 非 root 用户可以把 root 即将安装的依赖归档替换为任意 deb，形成本地提权路径。
- 即使目录权限正常，`exists()` 也不能发现文件内容被替换（仅能发现删除）。

**修复建议**

1. 创建缓存目录时显式设置 `0755`（或更严格的 `0700`）并校验 `uid == 0`、无 group/other
   写权限；不满足时拒绝安装。
2. 下载后记录每个依赖 deb 的 apt 期望哈希（`HashStringList`），`verify_inputs` 在
   `dpkg` 前重新计算并比对；或至少对下载文件捕获 `FileStamp` 并在 dpkg 前复核。
3. `ordered_paths`/`deb_has_templates` 会重新打开依赖 deb，建议复用已校验的 fd/哈希，
   缩短“校验 → dpkg”窗口。

---

### A11. `dependency_names` 按基名排除，同名的其他架构依赖被错误留在 manual

**位置**

- `crates/fdebi-core/src/install.rs:428-434`
- 现有测试 `crates/fdebi-core/src/install.rs:658-666`
  `same_name_other_arch_stays_manual`

**触发条件**

本地包（例如 amd64 的 `myapp`）依赖同名的其他架构包 `myapp:i386`；apt 求解的 install
集合同时包含 `myapp` 和 `myapp:i386`。

**影响**

- `base_name` 把两者都归为 `myapp`，`myapp:i386` 不会被标为 auto；
- 它会被长期保留为 manual，`apt autoremove` 不会清理，偏离 apt 的自动标记语义。

**修复建议**

- 用完整 apt key 比较：只排除与 `local_key` 完全相同的项，而不是按 base name 排除。
- 更新/替换现有测试：同名其他架构的依赖应进入 auto 列表；本地包自身（同 key）才应排除。

---

### A12. GUI 确认所依据的分析快照没有与执行绑定

**位置**

- `crates/fdebi-gtk/src/gtk_app.rs:2329`：读取 `unauthenticated`
- `crates/fdebi-gtk/src/gtk_app.rs:2351`：读取 `conflicts`
- `crates/fdebi-gtk/src/gtk_app.rs:2360`：在两次嵌套模态确认之后才读取 `current_file`
- `crates/fdebi-daemon/src/txn.rs:549-560`：安装请求只携带路径，不携带分析指纹
- `crates/fdebi-daemon/src/txn.rs:714`：安装时重新求解
- `crates/fdebi-daemon/src/txn.rs:772-776`：直接使用调用者传入的 `conf_policy`

**触发条件**

- 分析后、安装前替换本地 deb；
- 或在 `GtkUi::confirm` 的嵌套主循环期间通过菜单/拖放/GApplication 打开另一个文件
  （代码注释已说明这种事件是可能的）。

**影响**

- `unauthenticated`、`conflicts`、`file` 可能来自不同的快照；用户确认 A 文件，实际安装
  B 文件，或把针对 A 的 conffile 策略应用到 B。
- daemon 重新求解可能得到不同的依赖集合，但不会重新确认未认证包或 conffile 冲突
  （见 A3/A4）。
- `FileStamp` 只在安装事务开始时捕获，不能证明“执行的内容就是分析时展示的内容”。

**修复建议**

1. 在 `on_install_clicked` 入口一次性快照 `file`、`changes`、`conflicts`；所有确认框
   使用该快照；确认返回后再次读取当前状态，若发生变化则中止并要求重新分析。
2. D-Bus `InstallLocalFiles` 增加分析指纹（内容哈希或 `FileStamp`）与确认过的
   unauthenticated/conflict 集合；daemon 在打开/求解后复核，不一致时 fail closed。
3. 将 A3/A4 的执行期复核与这里的绑定结合，形成“分析快照 = 用户确认 = 实际执行”的闭环。

---

## 低

### A13. 事务线程没有 panic 兜底，panic 会让事务永久停在非终态

**位置**

- `crates/fdebi-daemon/src/txn.rs:213`、`231`：直接 `std::thread::spawn`
- 仓库内没有 `catch_unwind`/panic hook

**影响**

- `run_install`/`run_remove` 内任意 panic（例如互斥锁中毒后的 `unwrap`、后续维护代码
  引入的索引/断言）会让事务状态停在 `installing`/`waiting-auth` 等非终态。
- GUI 会一直等待 `Finished`；事务表逐渐被占满，最终 `alloc` 拒绝新事务，直到 daemon 重启。
- 旧版 `docs/logic-review.md` 曾声称有 TXN-03（worker `catch_unwind` + 失败终态），
  当前代码没有对应实现。

**修复建议**

在事务线程入口包一层 `std::panic::catch_unwind(AssertUnwindSafe(...))`，捕获后
`finalize(FAILED, "internal error")`；同时记录 panic 信息，避免事务表被无终态条目占满。

---

### A14. PTY/管道读取要等 EOF 才 `child.wait()`，后台进程持有 fd 时会挂起

**位置**

- `crates/fdebi-core/src/pty.rs:109-118`：先 `for line in line_rx` 直到读线程结束，再
  `child.wait()`
- `crates/fdebi-core/src/install.rs:591-617`：`forward_output` 先等两个 reader 线程结束，
  回到 `run_dpkg` 后才 `child.wait()`

**触发条件**

维护脚本启动了一个后台进程，且该进程继承了 dpkg 的 stdout/stderr 或 PTY 从端，
在 dpkg 退出后仍保持 fd 打开。

**影响**

- 即使 dpkg 已经退出，读取循环仍等不到 EOF，事务挂起；取消可以打断（若后台进程仍在
  同一进程组），但正常路径会无限等待。
- 后台进程数量多时更容易触发。

**修复建议**

- 让读线程与 `wait` 并发：读线程负责 EOF，主线程用 `waitpid(WNOHANG)` 轮询子进程状态；
  子进程退出后给读线程一个短暂收尾窗口，超时则放弃剩余输出。
- 或使用 `poll`/`select` 同时等待 fd 和 `SIGCHLD`。
- 为整个 dpkg 执行增加可配置超时（取消句柄之外）。

---

### A15. `apt_opts` 前缀白名单过宽

**位置**

- `crates/fdebi-daemon/src/iface.rs:55-68`：允许 `apt::`、`acquire::`、`debug::` 前缀
- 相关测试：`whitelist_allows_behavior_network_debug_keys`

**说明**

白名单确实阻止了 `Dir::*`、`Bin::*`、`Dpkg::Options`、`AptCli::Hooks` 等 AGENTS 明令
禁止的项（`AptCli::` 不会匹配 `apt::`），但它仍允许：

- `APT::Get::AllowUnauthenticated`
- `Acquire::http::Proxy` / `Acquire::https::Verify-Peer` / `Acquire::https::CAInfo`
- `Debug::NoLocking`

分析路径免授权，任意本地用户都能把这些选项交给 root daemon。当前没有直接 RCE 证据，
但会削弱 A4 的确认语义、允许分析期间绕开锁或使用自定义代理/TLS 配置。

**修复建议**

改成“精确 key + 明确取值”的白名单（例如只允许 GUI 需要的 `Acquire::http::Timeout`、
`Acquire::Retries`、`Debug::*` 中明确安全的项），并在 daemon 侧强制
`APT::Get::AllowUnauthenticated=false`。如果确实需要 `Acquire::*` 代理配置，至少
禁止 `Verify-Peer=false` 和自定义 `CAInfo`。

---

### A16. conffile 预检吞掉解包错误，并可作为 root 文件相等性 oracle

**位置**

- `crates/fdebi-core/src/conffile.rs:66-68`：`deb.conffiles()` 失败直接返回空列表
- `crates/fdebi-core/src/conffile.rs:72-74`：`data_content` 失败 `continue`
- `crates/fdebi-core/src/conffile.rs:22-45`：`read_conffile_disk` 可以读取任意绝对普通文件
  （≤8 MiB）

**影响**

- 解包/control 读取失败时静默跳过预检，dpkg 安装时才因 conffile EOF 失败（与 A3 类似）。
- 免授权分析可以用构造的 `conffiles: /root/secret` 判断 root 可读文件是否与包内内容
  完全相等（返回是否冲突），形成布尔相等性/存在性 oracle。该通道只能确认“完全相等”，
  不能直接读出内容，但仍是分析路径不应具备的能力。

**修复建议**

- 预检失败应显式上报（分析结果增加“无法预检”状态），不要静默 `continue`。
- 限制 conffile 预检只针对 `/etc` 等配置目录，或只对 dpkg status 中已登记为该包
  conffile 的路径读取磁盘；对全新安装的未知路径采用保守策略并记录原因。
- 考虑把“包内 conffile 与磁盘内容比较”放到有授权的安装阶段，而不是免授权分析阶段。

---

### A17. apt 会话忙与初始化失败不可区分；`check_removal` 静默降级

**位置**

- `crates/fdebi-core/src/apt.rs:103-110`：`fdebi_apt_open` 返回 null 时统一报
  “libapt-pkg could not be initialized”
- `crates/fdebi-core/native/apt_shim.cc:334-342`：`try_to_lock` 失败返回 null
- `crates/fdebi-daemon/src/txn.rs:325-329`：`broken_snapshot` 失败静默返回空
- `crates/fdebi-gtk/src/gtk_app.rs:2450-2452`：`check_removal_via_daemon(...).unwrap_or_default()`

**影响**

- 安装/分析并发时，用户会看到误导性的“库初始化失败”，而不是“系统正忙”。
- 反向依赖预检失败会被当成“没有受影响包”，卸载确认可能漏掉真实警告。
- 装后健康检查失败会被当成“没有新增异常包”。

**修复建议**

- 让 shim 返回可区分的 busy 状态（或 `errno`/错误码），Rust 侧映射为 `FdebiError::Busy`。
- daemon 对 busy 做短重试或排队（结合 A5）。
- `check_removal`/`broken_snapshot` 失败时显式上报，不要 `unwrap_or_default`；GUI 应
  显示“无法完成预检，请稍后重试”，而不是继续静默执行。

---

## 已核实为正确/非问题

以下项目在本次审计中重点复核，未发现逻辑错误：

1. `analyze_batch` 的 `verdicts`/`opened` 索引映射：成功项与求解结果顺序一致，
   `verdicts.next()` 只在 `Ok` 分支消费，索引正确。
2. `lock.rs` 同时探测 `lock-frontend` 与 `lock` 并取 OR，dpkg 单独持锁也能检测到。
3. `Apt::solve` 的 Rust 侧降级检查与 shim 的 `requested.CurrentVer() > package_version`
   双重校验，未发现静默降级路径。
4. `fdebi_apt_fetch` 通过 `pkgAcqArchive` 下载，apt 自身校验归档哈希；
   `version_has_repository_file` 正确排除本地源。
5. `polkit.rs` 的 `CheckAuthorization` 使用三元组返回签名，sender 为 D-Bus 唯一名，
   `AllowUserInteraction` 正确。
6. `batch.rs` 的基础拓扑排序、Provides、Pre-Depends、环回退测试正确。OR 组对每个
   可选包加边是保守启发式，可能产生伪环并回退输入顺序，但未构造出确定的失败场景。
7. `version.rs` 与 dpkg 的差分测试通过；非法 epoch 静默归 0 只影响异常版本展示，
   shim 最终以 apt 比较兜底。
8. `i18n::tf` 单遍替换正确，参数中的 `{n}` 不会被二次替换。
9. `conffile::is_conflict` 的判定与 dpkg 的“磁盘存在、内容不同、且与记录 md5 不同”语义
   一致；`read_conffile_disk` 正确拒绝相对路径、`..`、符号链接、FIFO/设备与超过 8 MiB
   的文件。
10. `run_install` 在调用 `install::install` 前显式 `drop(apt)`，因此 `mark_installed`
    重新打开 apt 会话不会与当前会话的全局锁冲突（这一点容易误判）。
11. `Apt::open` 在用户 `apt_opts` 之后强制
    `APT::Install-Recommends=false` / `APT::Install-Suggests=false`，调用者无法覆盖，
    与 `dpkg -i` 只装硬依赖的语义一致。
12. `debfile` 的 control.tar 压缩体/解压体上限、只接受根 `control` 成员、conffile
    路径检查等，能阻止 control.tar 压缩炸弹。
13. 只读分析不获取 dpkg 锁；安装/卸载的 dpkg 互斥由 `dpkg` 自身锁保证（但事务级互斥
    缺失，见 A5）。
14. `valid_package_name` 拒绝空串、`-` 开头和非法字符，`dpkg -r -- <name>` 使用 `--`
    终止选项解析，未发现参数注入。
15. `run_dpkg` 的取消判定已正确使用 `cancel.is_cancelled() && !status.success()`；
    问题只在 `pty.rs` 的对应实现（A6）。
16. `ControlParagraph::get` 大小写不敏感，与 dpkg 字段名规则一致；解析保留折行正文。

---

## 建议修复顺序

1. **A1**：拒绝多个 `control.tar*` + 校验 `debian-binary`。改动小，直接消除展示/执行内容
   不一致。
2. **A2**：conffile 预检改为“先看磁盘、再单次解包、带上限”。消除免授权 DoS/OOM。
3. **A3**：依赖 deb conffile 预检 + 去掉全局 force 策略的误用。消除安装硬失败和静默覆盖。
4. **A4 + A12**：安装阶段复核 `unauthenticated`，并把分析快照与执行绑定（哈希/Stamp +
   确认集合）。
5. **A6**：PTY 成功退出不因取消标志误报。
6. **A5**：增加 daemon 写事务队列/互斥，busy 状态可区分。
7. **A7 + A8**：卸载按 `name:arch`，并让“强制卸载”的文案与行为一致。
8. **A9 + A10**：分析并发限制、安全打开（`O_NOFOLLOW|O_NONBLOCK` + fstat）、依赖归档
   哈希复核、缓存目录权限校验。
9. **A11**：auto 标记按完整 key 比较。
10. **A13-A17**：panic 兜底、EOF/等待模型、busy 错误、conffile 错误上报、apt_opts 精确白名单。

修复后建议至少回归：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/build-deb.sh
```

涉及 `native/apt_shim.cc` 的改动必须在安装 `libapt-pkg-dev` 的环境实际编译并运行真实
求解/下载路径，不能只用 `FDEBI_APT_STUB=1` 验证。
