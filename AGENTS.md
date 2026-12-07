# AGENTS.md

## 架构基线

**`libapt-pkg` 是 fdebi 唯一的依赖管理基线。** 依赖求解、版本比较、仓库候选
选择、包下载、反向依赖、异常状态检测与 apt-mark 标记全部经
`crates/fdebi-core/native/apt_shim.cc` 调用系统 libapt-pkg；Rust 侧只保留
`crates/fdebi-core/src/apt.rs` 薄封装。系统写入由 `dpkg` 执行。

决策记录：[`docs/adr/0001-libapt-pkg-baseline.md`](docs/adr/0001-libapt-pkg-baseline.md)。

禁止重新引入：

- 纯 Rust SAT 求解器或自维护的 `sysstate` / `reverse` / `health` 依赖语义实现
  （`solver.rs` 仅保留求解结果的数据类型，不承载求解逻辑）；
- `oma` 分支的 `fdebi-apt-worker` + `oma-apt` 独立 worker 管线；
- 绕开 libapt-pkg 的候选选择、降级判断或自动标记逻辑。

`oma` 分支已归档为 tag `archive/oma-2026-12-07`；不要合并或向其提交。

## 分层

```
fdebi-gtk（无特权）
    │ D-Bus org.fdebi
    ▼
fdebi-daemon（root，Polkit 授权，事务状态机）
    │
    ▼
fdebi-core（deb 解析、conffile 预检、dpkg 编排、apt 薄封装）
    │ C ABI
    ▼
native/apt_shim.cc → libapt-pkg
    │
    └── 实际写入：dpkg -i / dpkg -r
```

- 只有 `fdebi-daemon` 以 root 运行；GUI 永不 root。
- `fdebi-core` 的 `main.rs` 只是开发/测试 CLI，不进入生产打包；生产二进制是
  `fdebi-gtk` 与 `fdebi-daemon`。
- `Apt` 不是 `Send`/`Sync`：一个 apt 会话只能在创建它的线程使用，用完即弃。

## 必须保持的行为

- 安装遵循 `dpkg -i` 语义：只安装硬依赖，不安装 Recommends/Suggests；已安装
  更高版本时拒绝静默降级。
- conffile 冲突必须由用户显式选择 `keep` / `replace`，执行时转换为
  `--force-confold` / `--force-confnew`。
- 只读分析不得获取 dpkg 锁；安装/卸载的互斥由 dpkg 锁和守护进程事务队列保证。
- 分析路径免 Polkit，但必须先执行 `apt_opts` 白名单、文件类型与解析上限检查。
- 安装路径必须先完成 Polkit 授权，再打开 deb 文件。
- 本地 deb 在 dpkg 执行前必须用 `FileStamp` 复核，防止分析后文件被替换。

## 安全约束

- deb 解析必须保留大小/路径/成员约束（control.tar 压缩体与解压上限、只接受根
  `control`、conffile 绝对路径且拒绝 `..`/符号链接/FIFO）。
- 不得向 root 守护进程开放 `Dir::*`、`Dpkg::Options`、`Bin::*`、`AptCli::Hooks`
  等可重定向路径或执行命令的 apt 选项。
- 事务表满且无终态事务时必须拒绝新事务，避免无界增长。
- 取消后先发 SIGTERM，超时后确认 pid 未复用再补发 SIGKILL。

## 构建与测试

完整构建需要：

- Rust（edition 2024）
- C++ 编译器、`pkg-config`、`libapt-pkg-dev`
- GTK4 开发库（`libgtk-4-dev`）用于 `fdebi-gtk`
- `gettext`、`dpkg-deb` 用于翻译与打包

常用命令：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p fdebi-gtk -p fdebi-daemon
scripts/build-deb.sh
```

缺少 libapt-pkg 头文件或 GTK4 开发库时，可只验证 Rust 侧：

```bash
FDEBI_APT_STUB=1 cargo check -p fdebi-core -p fdebi-daemon --all-targets
FDEBI_APT_STUB=1 cargo test -p fdebi-core -p fdebi-daemon --all-targets
```

`FDEBI_APT_STUB=1` 只用于通过 `cargo check`/单测，不代表真实 apt 求解路径已验证。
涉及 `native/apt_shim.cc` 的改动必须在安装 `libapt-pkg-dev` 的环境实际编译并
运行。

## 修改约定

- 改 apt 行为时，同步修改 `native/apt_shim.cc`、`apt.rs` 封装、C ABI 头文件与
  测试；不要在 Rust 侧重写一套求解逻辑。
- 改安装/卸载流程时，保持 D-Bus 方法签名、事务状态机和信号语义兼容。
- 提交前运行 `cargo fmt`，并尽量覆盖 clippy 与相关测试。
