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

use std::path::Path;
use std::sync::Arc;

use zbus::message::Header;

use crate::txn::{self, Manager};

/// 免授权分析入口只接受只读的布局类 apt 选项。
/// `apt_opts` 由调用方直接传给 `apt-get -o` 并决定读取哪些目录;
/// 若不加限制,任意本地用户可借 root 守护进程注入危险配置,
/// 或把索引目录指向不可信位置。
const ALLOWED_APT_OPTS: &[&str] = &[
    "Dir::State::lists",
    "Dir::State::status",
    "Dir::Etc::sourcelist",
    "Dir::Etc::sourceparts",
    "Dir::Cache",
    "APT::Architecture",
    "APT::Architectures",
];

/// 校验 `apt_opts`:只允许白名单键、`key=value` 形式、无控制字符,
/// 目录类选项必须是绝对路径。
fn validate_apt_opts(opts: &[String]) -> Result<(), String> {
    if opts.len() > ALLOWED_APT_OPTS.len() {
        return Err("too many apt options".to_string());
    }
    for opt in opts {
        let (key, value) = opt
            .split_once('=')
            .ok_or_else(|| format!("invalid apt option: {opt}"))?;
        if !ALLOWED_APT_OPTS.contains(&key) {
            return Err(format!("unsupported apt option: {key}"));
        }
        if value.is_empty() || value.chars().any(|c| c.is_control()) {
            return Err(format!("invalid value for apt option: {key}"));
        }
        if key.starts_with("Dir::") && !Path::new(value).is_absolute() {
            return Err(format!("apt option {key} must be an absolute path"));
        }
    }
    Ok(())
}

pub struct FdebiIface {
    manager: Arc<Manager>,
}

impl FdebiIface {
    pub fn new(manager: Arc<Manager>) -> Self {
        Self { manager }
    }

    fn caller(header: &Header<'_>) -> Option<String> {
        header
            .sender()
            .map(|s| s.as_str().to_string())
            .filter(|s| !s.is_empty())
    }

    /// 调用方进程 pid:用于把分析结果与后续安装请求绑定。
    /// 取不到时返回 None(降级为仅文件指纹校验,不阻塞功能)。
    async fn caller_pid(conn: &zbus::Connection, header: &Header<'_>) -> Option<u32> {
        let sender = header.sender()?.clone();
        let proxy = zbus::fdo::DBusProxy::new(conn).await.ok()?;
        let name = zbus::names::BusName::Unique(sender);
        proxy.get_connection_unix_process_id(name).await.ok()
    }
}

#[zbus::interface(name = "org.fdebi")]
impl FdebiIface {
    async fn analyze_local_file(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        path: String,
        apt_opts: Vec<String>,
    ) -> zbus::fdo::Result<fdebi_core::AnalyzeResult> {
        validate_apt_opts(&apt_opts).map_err(zbus::fdo::Error::InvalidArgs)?;
        let caller_pid = Self::caller_pid(conn, &header).await;
        // 求解是重活(索引解析),放独立线程避免阻塞总线 executor
        let manager = self.manager.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            // send 是 async 方法,同步线程内必须用 send_blocking:
            // let _ = tx.send(..) 只创建 future 即丢弃,消息永远不会入队
            let _ = tx.send_blocking(txn::analyze(&manager, &path, &apt_opts, caller_pid));
        });
        rx.recv()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// 批量分析:一次加载系统状态并按批内依赖顺序求解,供 GUI 多选安装使用
    async fn analyze_local_files(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        paths: Vec<String>,
        apt_opts: Vec<String>,
    ) -> zbus::fdo::Result<Vec<fdebi_core::AnalyzeItem>> {
        validate_apt_opts(&apt_opts).map_err(zbus::fdo::Error::InvalidArgs)?;
        let caller_pid = Self::caller_pid(conn, &header).await;
        let manager = self.manager.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(txn::analyze_batch(&manager, &paths, &apt_opts, caller_pid));
        });
        rx.recv()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// 卸载前反向依赖预检(只读):返回 [(受影响包, 依赖组)]
    async fn check_removal(&self, name: String) -> zbus::fdo::Result<Vec<(String, String)>> {
        let manager = self.manager.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(txn::check_removal(&manager, &name));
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
        validate_apt_opts(&apt_opts).map_err(zbus::fdo::Error::InvalidArgs)?;
        let caller = Self::caller(&header)
            .ok_or_else(|| zbus::fdo::Error::Failed("unknown caller".to_string()))?;
        let caller_pid = Self::caller_pid(conn, &header).await;
        txn::start_install(
            &self.manager,
            conn,
            paths,
            apt_opts,
            conf_policy,
            caller,
            caller_pid,
        )
        .ok_or_else(|| zbus::fdo::Error::Failed("too many transactions".to_string()))
    }

    async fn remove_package(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        name: String,
    ) -> zbus::fdo::Result<u32> {
        if !fdebi_core::install::valid_package_name(&name) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid package name: {name}"
            )));
        }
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

    #[test]
    fn accepts_known_layout_options() {
        assert!(validate_apt_opts(&[]).is_ok());
        assert!(
            validate_apt_opts(&[
                "Dir::State::lists=/tmp/lists".to_string(),
                "Dir::Etc::sourcelist=/tmp/sources.list".to_string(),
                "APT::Architecture=amd64".to_string(),
            ])
            .is_ok()
        );
    }

    #[test]
    fn rejects_unknown_or_malformed_options() {
        // 未列入白名单的 apt 键一律拒绝
        assert!(validate_apt_opts(&["APT::Update::Pre-Invoke=/bin/sh".to_string()]).is_err());
        // 缺少 '='
        assert!(validate_apt_opts(&["Dir::State::lists".to_string()]).is_err());
        // 目录选项必须是绝对路径
        assert!(validate_apt_opts(&["Dir::State::lists=relative".to_string()]).is_err());
        // 控制字符(换行注入)
        assert!(validate_apt_opts(&["Dir::State::lists=/tmp/a\nb".to_string()]).is_err());
        // 数量上限
        let many: Vec<String> = (0..10)
            .map(|i| format!("Dir::State::lists=/tmp/{i}"))
            .collect();
        assert!(validate_apt_opts(&many).is_err());
    }
}
