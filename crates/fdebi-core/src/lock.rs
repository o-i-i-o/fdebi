//! dpkg 前端锁探测:执行特权包管理操作前,等待其他包管理前端占锁结束。
//!
//! 互斥本身由 dpkg 维护(前端锁 /var/lib/dpkg/lock-frontend);这里的探测
//! 只用于等待期间向用户说明卡住的原因,避免一上来就撞锁报错。优先用
//! `fcntl(F_GETLK)` 直接读取锁文件状态,僵尸/同名进程不会误判;只有锁文件
//! 不可读时才回退到 `ps -e -o comm=` 进程名扫描。
//!
//! 白名单刻意**不含** `apt-mark`(本工具自身在安装收尾阶段调用,纳入
//! 即死锁)与 `unattended-upgrades`(非交互前端,撞锁会立即被
//! FailureKind::Locked 归类上报,长时间静默等待反而更难理解)。

use std::process::Command;
use std::time::Duration;

use crate::error::FdebiError;
use crate::i18n::gettext;
use crate::install::CancelHandle;
use crate::ui::InstallProgress;

/// 轮询间隔
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// dpkg 前端锁文件:现代 dpkg/apt 使用 lock-frontend,dpkg 本体使用 lock。
const FRONTEND_LOCKS: &[&str] = &["/var/lib/dpkg/lock-frontend", "/var/lib/dpkg/lock"];

/// 通过 `fcntl(F_GETLK)` 探测真实锁状态,比按进程名猜测可靠:
/// 僵尸进程、任意用户改名的进程都不会造成误判。
/// 返回 `Some(held)` 表示探测成功;`None` 表示锁文件都打不开(回退进程名扫描)。
fn frontend_lock_held() -> Option<bool> {
    use std::os::unix::io::AsRawFd;
    let mut probed = false;
    let mut held = false;
    for path in FRONTEND_LOCKS {
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        probed = true;
        // struct flock 在 Linux 上为 (short, short, off_t, off_t, pid_t)
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as libc::c_short;
        fl.l_whence = libc::SEEK_SET as libc::c_short;
        fl.l_start = 0;
        fl.l_len = 0;
        // F_GETLK 只查询,不需要写权限,只读打开的 fd 即可
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl) };
        if rc == 0 && fl.l_type != libc::F_UNLCK as libc::c_short {
            held = true;
        }
    }
    probed.then_some(held)
}

/// 是否有包管理前端正在运行
pub fn frontend_busy() -> bool {
    if let Some(held) = frontend_lock_held() {
        return held;
    }
    // 锁文件不可读(权限/非标准布局)时退回进程名扫描;真正的互斥仍由
    // dpkg 锁保证,这里只影响等待提示。
    process_scan_busy()
}

fn process_scan_busy() -> bool {
    let Ok(out) = Command::new("ps").args(["-e", "-o", "comm="]).output() else {
        // ps 不可用时按空闲处理:真正的互斥仍由 dpkg 锁保证
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| is_lock_holder(line.trim()))
}

/// 进程名 → 是否持有 dpkg 前端锁
/// (ps comm 按可执行名匹配;dpkg 系子进程 dpkg-deb/dpkg-query 等不持有锁)
fn is_lock_holder(comm: &str) -> bool {
    matches!(comm, "dpkg" | "apt" | "apt-get" | "aptitude" | "synaptic")
}

/// 等待其他包管理事务结束;等待期间可取消。返回时 dpkg 前端空闲。
pub fn wait_until_idle(
    progress: &dyn InstallProgress,
    cancel: &CancelHandle,
) -> Result<(), FdebiError> {
    if !frontend_busy() {
        return Ok(());
    }
    progress.stage(&gettext(
        "Another package operation is in progress; waiting...",
    ));
    progress.output_line(&gettext("dpkg is running; waiting for it to finish..."));
    while frontend_busy() {
        if cancel.is_cancelled() {
            return Err(FdebiError::Cancelled);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_lock_holder;

    #[test]
    fn interactive_frontend_holders_match() {
        assert!(is_lock_holder("dpkg"));
        assert!(is_lock_holder("apt"));
        assert!(is_lock_holder("apt-get"));
        assert!(is_lock_holder("aptitude"));
        assert!(is_lock_holder("synaptic"));
        // 不持有前端锁 / 会导致死锁的名字不匹配
        assert!(!is_lock_holder("dpkg-deb"));
        assert!(!is_lock_holder("dpkg-query"));
        assert!(!is_lock_holder("apt-mark"));
        assert!(!is_lock_holder("unattended-upgr"));
        assert!(!is_lock_holder(""));
    }
}
