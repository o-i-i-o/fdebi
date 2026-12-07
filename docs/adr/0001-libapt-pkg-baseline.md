# ADR 0001：以 libapt-pkg 作为依赖管理基线

- 状态：接受
- 日期：2026-12-07
- 决策者：fdebi maintainers

## 背景

fdebi v0.1 使用纯 Rust SAT 求解器与自维护的 dpkg/apt 状态解析。包管理语义
（Multi-Arch、Essential/Protected、版本化 Provides、候选选择、降级、自动标记
等）边界多且随 apt 演进，自维护实现难以长期与系统行为保持一致。

v0.2 起改为通过 `crates/fdebi-core/native/apt_shim.cc` 的 C ABI 调用系统
`libapt-pkg`，由 apt 自身负责求解、候选选择、下载与 apt-mark 标记；Rust 侧
只保留 deb 解析、conffile 预检和 dpkg 执行编排。

2026-11 的 `oma` 分支曾尝试 `fdebi-apt-worker` + `oma-apt` 的独立 worker
进程管线。逐提交审查后确认：其架构与 main 的进程内 apt shim 互斥，worker 仍
以 root 分析不受信 deb，并未降低暴露面；其中与架构无关的可用改动已被 main
吸收或已由 main 独立实现。

## 决策

1. **`libapt-pkg` 是唯一的依赖管理基线**：依赖求解、版本比较、仓库候选选择、
   包下载、反向依赖、异常状态检测和 apt-mark 标记全部来自 libapt-pkg。
2. 通过 `native/apt_shim.cc` 的 C ABI **进程内调用**；Rust 侧只保留薄封装
   [`crates/fdebi-core/src/apt.rs`](../../crates/fdebi-core/src/apt.rs)。
3. 写入系统由 `dpkg` 执行（`dpkg --auto-deconfigure -i/-r`），fdebi 不自行
   解包 `data.tar` 写入系统目录。
4. **不再引入**纯 Rust SAT 求解器、自维护的 `sysstate`/`reverse`/`health`
   替代实现，或独立的 apt-worker 进程管线。`oma` 分支已归档为 tag
   `archive/oma-2026-12-07`，不再维护。
5. 安装执行保持 `dpkg -i` 语义：只安装硬依赖，不安装 Recommends/Suggests；
   已安装更高版本时拒绝静默降级；conffile 冲突必须由用户显式选择策略。

## 后果

- fdebi 的求解/下载/标记行为与系统 apt 保持一致，减少语义漂移。
- 构建与运行依赖 `libapt-pkg-dev`（构建期）及对应运行时包；非 Linux 或
  Flatpak 客户端构建使用 `FDEBI_APT_STUB=1` 的桩，仅用于通过 `cargo check`。
- 打包脚本通过 `ldd` 反查实际链接的 `libapt-pkg` SONAME，避免写死随发行版
  变化的包名。
- 安全边界集中在 deb 解析、`apt_opts` 白名单和 dpkg 输入校验；守护进程仍在
  进程内以 root 解析不受信 deb，由 SEC-01/SEC-03 等输入限制控制风险。
- 需要 apt 行为修复时，优先确认 libapt-pkg 是否已提供，不复制 apt 的求解逻辑。

## 约束

- 修改 shim 时必须同步 C ABI 头文件、`apt.rs` 封装与相关测试。
- 新增 apt 配置项必须经守护进程 `apt_opts` 白名单，并评估 root 路径重定向或
  命令执行风险。
- 只读分析不得获取 dpkg 锁；安装/卸载的实际互斥由 dpkg 锁与事务队列保证。
- 不得合并 `oma` 分支或重新引入其 worker 架构；如需回溯历史，检出归档 tag。
