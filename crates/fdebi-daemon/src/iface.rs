//! D-Bus 契约层(org.fdebi):GUI 瘦客户端与守护进程的唯一接口。
//!
//! 方法:
//! - AnalyzeLocalFile(s path, as apt_opts) → (b installable, s failure,
//!   a(ssss) install[(包名,变更类型,旧版本,新版本)], as remove,
//!   as unauthenticated, s installed_version, s repo_version,
//!   as broken_packages, a(ss) conffile_conflicts, b apt_stale)
//! - AnalyzeLocalFiles(as paths, as apt_opts) → 逐文件结果数组
//!   (路径, 可安装, 错误信息, install[(包名,变更类型,旧版本,新版本)],
//!   remove[], unauthenticated[], 已安装版本, 软件源候选版本,
//!   异常状态包[], conffile 冲突, apt 索引过期;按输入顺序;
//!   批内前序可安装包作为后续包的已装上下文)
//! - CheckRemoval(s name) → a(ss)[(受影响包, 依赖组)](只读反向依赖预检)
//! - InstallLocalFiles(as paths, as apt_opts, s conf_policy) → u id
//! - RemovePackage(s name) → u id
//! - Cancel(u id) → b accepted(仅事务发起者)
//! - SendInput(u id, s line) → b accepted(交互式安装应答,仅事务发起者)
//! - GetTransactionStatus(u id) → (s state, s error)(仅事务发起者)
//!
//! 信号:TransactionEvent / OutputLine / ProgressChanged / PackageStatus /
//! InputState(交互应答开关)/ Finished。
//!
//! 分析为只读操作,免 Polkit 授权;安装为批量事务(逐包执行、失败不中断)。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use zbus::message::Header;

use fdebi_core::i18n::gettext;

use crate::txn::{self, Manager};

/// 只读分析/反向依赖预检的最大并发线程数。分析免授权,任意本地用户都能
/// 发起请求;不设上限会让 root 守护进程被线程/内存/CPU 放大拖垮(A9)。
const MAX_ANALYSIS_THREADS: usize = 4;

struct AnalysisLimiter {
    active: AtomicUsize,
}

struct AnalysisSlot(Arc<AnalysisLimiter>);

impl Drop for AnalysisSlot {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AnalysisLimiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicUsize::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Option<AnalysisSlot> {
        let mut current = self.active.load(Ordering::SeqCst);
        loop {
            if current >= MAX_ANALYSIS_THREADS {
                return None;
            }
            match self.active.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(AnalysisSlot(self.clone())),
                Err(actual) => current = actual,
            }
        }
    }
}

pub struct FdebiIface {
    manager: Arc<Manager>,
    analysis: Arc<AnalysisLimiter>,
}

impl FdebiIface {
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            manager,
            analysis: AnalysisLimiter::new(),
        }
    }

    fn caller(header: &Header<'_>) -> Option<String> {
        header
            .sender()
            .map(|s| s.as_str().to_string())
            .filter(|s| !s.is_empty())
    }
}

/// apt_opts 白名单:只放行明确的网络超时/重试/代理键。
///
/// AnalyzeLocalFile 免 Polkit 授权,任意本地用户可调用,守护进程以 root
/// 运行 libapt。前缀式白名单仍会放行 `APT::Get::AllowUnauthenticated`、
/// `Acquire::https::Verify-Peer=false`、`Debug::NoLocking` 等削弱安全语义
/// 的选项,因此改为精确键 + 取值校验(A15)。路径重定向(Dir::*)、
/// 命令执行(Dpkg::Options、AptCli::Hooks、Bin::*)一律不在名单内。
/// libapt 配置键大小写不敏感,故统一小写比较。
fn validate_apt_opts(opts: &[String]) -> zbus::fdo::Result<()> {
    const TIMEOUT_KEYS: [&str; 3] = [
        "acquire::http::timeout",
        "acquire::https::timeout",
        "acquire::ftp::timeout",
    ];
    const PROXY_KEYS: [&str; 3] = [
        "acquire::http::proxy",
        "acquire::https::proxy",
        "acquire::ftp::proxy",
    ];
    for opt in opts {
        let Some((key, value)) = opt.split_once('=') else {
            return Err(zbus::fdo::Error::AccessDenied(format!(
                "apt option '{opt}' must be Key=Value"
            )));
        };
        let key = key.to_ascii_lowercase();
        let ok = if TIMEOUT_KEYS.contains(&key.as_str()) || key == "acquire::retries" {
            value.parse::<u32>().is_ok()
        } else if PROXY_KEYS.contains(&key.as_str()) {
            !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
        } else {
            false
        };
        if !ok {
            return Err(zbus::fdo::Error::AccessDenied(format!(
                "apt option '{key}' is not allowed"
            )));
        }
    }
    Ok(())
}

#[zbus::interface(name = "org.fdebi")]
impl FdebiIface {
    async fn analyze_local_file(
        &self,
        path: String,
        apt_opts: Vec<String>,
    ) -> zbus::fdo::Result<fdebi_core::AnalyzeResult> {
        validate_apt_opts(&apt_opts)?;
        let Some(slot) = self.analysis.try_acquire() else {
            return Err(zbus::fdo::Error::Failed(gettext(
                "system busy: too many concurrent analyses; try again later",
            )));
        };
        // 求解是重活(索引解析),放独立线程避免阻塞总线 executor
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _slot = slot;
            // send 是 async 方法,同步线程内必须用 send_blocking:
            // let _ = tx.send(..) 只创建 future 即丢弃,消息永远不会入队
            let _ = tx.send_blocking(txn::analyze(&path, &apt_opts));
        });
        rx.recv()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// 批量分析:一次加载系统状态并按批内依赖顺序求解,供 GUI 多选安装使用
    async fn analyze_local_files(
        &self,
        paths: Vec<String>,
        apt_opts: Vec<String>,
    ) -> zbus::fdo::Result<Vec<fdebi_core::AnalyzeItem>> {
        validate_apt_opts(&apt_opts)?;
        let Some(slot) = self.analysis.try_acquire() else {
            return Err(zbus::fdo::Error::Failed(gettext(
                "system busy: too many concurrent analyses; try again later",
            )));
        };
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _slot = slot;
            let _ = tx.send_blocking(txn::analyze_batch(&paths, &apt_opts));
        });
        rx.recv()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// 卸载前反向依赖预检(只读):返回 [(受影响包, 依赖组)]
    async fn check_removal(&self, name: String) -> zbus::fdo::Result<Vec<(String, String)>> {
        let Some(slot) = self.analysis.try_acquire() else {
            return Err(zbus::fdo::Error::Failed(gettext(
                "system busy: too many concurrent analyses; try again later",
            )));
        };
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _slot = slot;
            let _ = tx.send_blocking(txn::check_removal(&name));
        });
        rx.recv()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn install_local_files(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        paths: Vec<String>,
        apt_opts: Vec<String>,
        conf_policy: String,
    ) -> zbus::fdo::Result<u32> {
        if paths.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "no package files given".to_string(),
            ));
        }
        validate_apt_opts(&apt_opts)?;
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        txn::start_install(
            &self.manager,
            conn,
            paths,
            apt_opts,
            conf_policy,
            txn::Confirmations::default(),
            caller,
        )
        .ok_or_else(|| zbus::fdo::Error::Failed("too many transactions".to_string()))
    }

    /// 与 install_local_files 相同,但携带分析阶段用户已确认的未认证包与
    /// conffile 冲突。安装阶段重新求解后,任何不在确认集合内的新增项都会被
    /// 拒绝(A4/A12);旧客户端走不带确认的版本,fail closed。
    #[allow(clippy::too_many_arguments)] // D-Bus 方法的扁平参数,无法再收拢
    async fn install_local_files_confirmed(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        paths: Vec<String>,
        apt_opts: Vec<String>,
        conf_policy: String,
        confirmed_unauthenticated: Vec<String>,
        confirmed_conflicts: Vec<String>,
    ) -> zbus::fdo::Result<u32> {
        if paths.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "no package files given".to_string(),
            ));
        }
        validate_apt_opts(&apt_opts)?;
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        let confirm = txn::Confirmations {
            unauthenticated: confirmed_unauthenticated,
            conflicts: confirmed_conflicts,
        };
        txn::start_install(
            &self.manager,
            conn,
            paths,
            apt_opts,
            conf_policy,
            confirm,
            caller,
        )
        .ok_or_else(|| zbus::fdo::Error::Failed("too many transactions".to_string()))
    }

    async fn remove_package(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        name: String,
    ) -> zbus::fdo::Result<u32> {
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        txn::start_remove(&self.manager, conn, name, caller)
            .ok_or_else(|| zbus::fdo::Error::Failed("too many transactions".to_string()))
    }

    async fn cancel(&self, #[zbus(header)] header: Header<'_>, id: u32) -> zbus::fdo::Result<bool> {
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        Ok(self.manager.cancel(id, &caller))
    }

    /// 交互式安装应答:写入 dpkg 的 stdin;非发起者或当前无交互安装时拒绝
    async fn send_input(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: u32,
        line: String,
    ) -> zbus::fdo::Result<bool> {
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        Ok(self.manager.send_input(id, &caller, &line))
    }

    async fn get_transaction_status(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: u32,
    ) -> zbus::fdo::Result<(String, String)> {
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        self.manager
            .status(id, &caller)
            .ok_or_else(|| zbus::fdo::Error::Failed(format!("unknown transaction {id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::validate_apt_opts;

    fn allowed(opt: &str) -> bool {
        validate_apt_opts(&[opt.to_string()]).is_ok()
    }

    #[test]
    fn whitelist_allows_only_safe_network_keys() {
        assert!(allowed("Acquire::http::Timeout=30"));
        assert!(allowed("acquire::https::timeout=30")); // 键大小写不敏感
        assert!(allowed("Acquire::Retries=2"));
        assert!(allowed("Acquire::http::Proxy=http://proxy:3128"));
        assert!(allowed("Acquire::https::Proxy=socks5h://proxy:1080"));
    }

    #[test]
    fn whitelist_rejects_security_reducing_and_path_keys() {
        // A4/A15:调用者不能放宽未认证包策略
        assert!(!allowed("APT::Get::AllowUnauthenticated=true"));
        assert!(!allowed("apt::Sandbox::User=_apt"));
        // TLS 校验与锁行为不能被分析请求改写
        assert!(!allowed("Acquire::https::Verify-Peer=false"));
        assert!(!allowed("Acquire::https::CAInfo=/tmp/evil.pem"));
        assert!(!allowed("Debug::NoLocking=1"));
        assert!(!allowed("Debug::pkgProblemResolver=1"));
        // Dir:: 可重定向 root 读写路径;Bin::methods 是下载执行点
        assert!(!allowed("Dir::Etc::sourcelist=/tmp/evil.list"));
        assert!(!allowed("dir::bin::methods=/tmp/evil")); // 小写亦拒
        assert!(!allowed("Dpkg::Options::=--force-confnew"));
        assert!(!allowed("AptCli::Hooks::Install=/tmp/evil.sh"));
        // 缺少 Key=Value 或取值类型不符一并拒绝
        assert!(!allowed("Acquire::Retries"));
        assert!(!allowed("Acquire::Retries=forever"));
        assert!(!allowed("Acquire::http::Proxy="));
    }

    #[test]
    fn whitelist_accepts_empty_list() {
        assert!(validate_apt_opts(&[]).is_ok());
    }
}
