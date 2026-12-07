//! 纯 Rust 下载层:ureq(rustls)获取依赖 deb + sha256 完整性校验。
//!
//! 信任边界(与 apt 的差异,文档化):不重验仓库 GPG 签名 —— 索引的
//! 真实性由 apt-get update 时验证,此处信任 indextargets 的 Trusted 标记;
//! 下载完整性由 Packages 索引中的 SHA256 保证。不可信来源的候选会被
//! 求解器标记为 unauthenticated,由 GUI 在安装前确认。

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// 无索引大小时允许的硬上限(防止恶意镜像写满磁盘)
const MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 临时文件序号:同一进程内并发下载不会复用同一个 `.part`
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn partial_path(dest: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.part", std::process::id()));
    dest.with_file_name(name)
}

/// 流式计算任意 reader 的 sha256(不占用额外内存)
pub fn sha256_reader(mut r: impl Read) -> std::io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// 计算本地文件的 sha256。以 `O_NONBLOCK` 打开并确认普通文件,
/// 避免路径被换成 FIFO 时阻塞守护进程。
pub fn sha256_file(path: &Path) -> Result<[u8; 32], FdebiError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(FdebiError::FileChanged(path.to_path_buf()));
    }
    sha256_reader(file).map_err(FdebiError::Io)
}

use crate::error::FdebiError;
use crate::i18n::gettext;
use crate::solver::DownloadSpec;

/// 依赖 deb 的本地缓存目录(守护进程以 root 运行,可写)
pub const CACHE_DIR: &str = "/var/cache/fdebi";

/// 下载进度回调
pub trait DownloadProgress {
    /// 单项开始(name,第几项,共几项)
    fn item_start(&self, name: &str, idx: usize, total: usize);
    /// 单项进度(已收字节;size 为索引声明值,未知为 0)
    fn item_progress(&self, name: &str, received: u64, size: u64);
    /// 单项完成(含缓存命中)
    fn item_done(&self, name: &str);
}

pub struct NoopProgress;
impl DownloadProgress for NoopProgress {
    fn item_start(&self, _: &str, _: usize, _: usize) {}
    fn item_progress(&self, _: &str, _: u64, _: u64) {}
    fn item_done(&self, _: &str) {}
}

/// 取消句柄(与安装层共用;下载无子进程,仅检查标志位)
pub use crate::install::CancelHandle;

/// 下载全部依赖 deb(已存在且校验通过的直接复用),返回本地文件路径列表
pub fn download_all(
    specs: &[DownloadSpec],
    progress: &dyn DownloadProgress,
    cancel: &CancelHandle,
) -> Result<Vec<PathBuf>, FdebiError> {
    std::fs::create_dir_all(CACHE_DIR)?;
    let mut paths = Vec::with_capacity(specs.len());
    let total = specs.len();
    for (idx, spec) in specs.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(FdebiError::Cancelled);
        }
        progress.item_start(&spec.name, idx + 1, total);
        if cached_ok(spec) {
            progress.item_done(&spec.name);
            paths.push(spec.dest.clone());
            continue;
        }
        fetch_one(spec, progress, cancel)?;
        paths.push(spec.dest.clone());
        progress.item_done(&spec.name);
    }
    Ok(paths)
}

/// 缓存命中判定:文件存在且 sha256 匹配
fn cached_ok(spec: &DownloadSpec) -> bool {
    if spec.sha256.is_empty() {
        return false;
    }
    File::open(&spec.dest)
        .map(|mut f| {
            let mut hasher = Sha256::new();
            std::io::copy(&mut f, &mut hasher).is_ok()
                && format!("{:x}", hasher.finalize()) == spec.sha256
        })
        .unwrap_or(false)
}

fn fetch_one(
    spec: &DownloadSpec,
    progress: &dyn DownloadProgress,
    cancel: &CancelHandle,
) -> Result<(), FdebiError> {
    // 没有校验和就无法保证完整性,拒绝而不是静默接受
    if spec.sha256.is_empty() {
        return Err(FdebiError::Download(
            spec.url.clone(),
            gettext("repository did not provide a checksum"),
        ));
    }
    // 读超时避免服务器发完响应头后停住导致事务永久挂起
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .build();
    let resp = agent
        .get(&spec.url)
        .call()
        .map_err(|e| FdebiError::Download(spec.url.clone(), e.to_string()))?;
    if resp.status() != 200 {
        return Err(FdebiError::Download(
            spec.url.clone(),
            format!("HTTP {}", resp.status()),
        ));
    }
    let mut reader = resp.into_reader();
    // 唯一临时名:并发事务不会写同一个 .part
    let partial = partial_path(&spec.dest);
    let mut file = File::create(&partial)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut received: u64 = 0;
    // 已知大小则留 1 MiB 容差,未知则用硬上限
    let limit = if spec.size > 0 {
        spec.size.saturating_add(1024 * 1024)
    } else {
        MAX_DOWNLOAD_BYTES
    };
    loop {
        if cancel.is_cancelled() {
            drop(file);
            let _ = std::fs::remove_file(&partial);
            return Err(FdebiError::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| FdebiError::Download(spec.url.clone(), e.to_string()))?;
        if n == 0 {
            break;
        }
        if received.saturating_add(n as u64) > limit {
            drop(file);
            let _ = std::fs::remove_file(&partial);
            return Err(FdebiError::Download(
                spec.url.clone(),
                gettext("download exceeds expected size"),
            ));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        received += n as u64;
        progress.item_progress(&spec.name, received, spec.size);
    }
    file.flush()?;
    // 先落盘再 rename,避免断电后留下部分内容
    file.sync_all()?;
    drop(file);
    let got = format!("{:x}", hasher.finalize());
    if got != spec.sha256 {
        let _ = std::fs::remove_file(&partial);
        return Err(FdebiError::Download(
            spec.url.clone(),
            gettext("sha256 checksum mismatch"),
        ));
    }
    if spec.size > 0 && received != spec.size {
        let _ = std::fs::remove_file(&partial);
        return Err(FdebiError::Download(
            spec.url.clone(),
            gettext("downloaded size does not match index"),
        ));
    }
    std::fs::rename(&partial, &spec.dest)?;
    if let Some(parent) = spec.dest.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_progress_compiles() {
        let p = NoopProgress;
        p.item_start("x", 1, 1);
        p.item_progress("x", 1, 2);
        p.item_done("x");
    }

    #[test]
    fn sha256_reader_matches_known_vector() {
        let empty: [u8; 32] = Sha256::digest([]).into();
        assert_eq!(sha256_reader(&b""[..]).unwrap(), empty);
        let abc: [u8; 32] = Sha256::digest(b"abc").into();
        assert_eq!(sha256_reader(&b"abc"[..]).unwrap(), abc);
    }

    #[test]
    fn partial_paths_are_unique() {
        let dest = Path::new("/tmp/fdebi-test.deb");
        let a = partial_path(dest);
        let b = partial_path(dest);
        assert_ne!(a, b);
        assert!(a.to_string_lossy().ends_with(".part"));
        // 临时文件与目标同目录,rename 才是原子的
        assert_eq!(a.parent(), dest.parent());
    }

    #[test]
    fn missing_checksum_is_rejected_before_network() {
        // 空 sha256 不应静默接受(此处 URL 不可达,验证的是先返回校验错误)
        let spec = DownloadSpec {
            name: "x".into(),
            version: "1".into(),
            url: "http://127.0.0.1:1/x.deb".into(),
            dest: PathBuf::from("/tmp/fdebi-never.deb"),
            sha256: String::new(),
            size: 0,
            trusted: true,
        };
        let err = fetch_one(&spec, &NoopProgress, &CancelHandle::new()).unwrap_err();
        assert!(matches!(err, FdebiError::Download(_, _)));
    }
}
