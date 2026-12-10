//! conffile 预检:安装前识别「本地已修改且新包携带不同版本」的配置文件。
//!
//! 守护进程无 tty,dpkg 的 conffile 交互提示不可透传;预检把决策提前到
//! GUI 对话框(保留我的版本 / 使用包的新版本),安装时映射为
//! `dpkg --force-confold/--force-confnew` 确定性执行(见 install::ConfPolicy)。
//!
//! 冲突判定与 dpkg 提示条件一致:
//! 1. 磁盘文件存在;
//! 2. 磁盘内容 ≠ 新包携带内容(内容一致时静默替换,无提示);
//! 3. 磁盘内容 ≠ status 记录的装包时 md5(未修改时 dpkg 静默升级)。

use std::io::Read;
use std::path::{Component, Path};

use md5::{Digest, Md5};

use crate::debfile::DebFile;
use crate::error::FdebiError;

/// 单个 conffile 的读取上限(磁盘与包内一致)。
const MAX_CONFFILE_BYTES: u64 = 8 * 1024 * 1024;
/// conffiles 条数上限:control.tar 解压上限内可容纳百万行,免授权分析
/// 不能按行数放大磁盘读取/解包成本。
const MAX_CONFFILES: usize = 10_000;

/// 磁盘 conffile 的读取结果。区分「不存在」与「存在但无法安全读取」:
/// 后者应按保守冲突处理,不能当作无冲突让 dpkg 在安装阶段 EOF 失败。
enum DiskConffile {
    Absent,
    Unreadable,
    Content(Vec<u8>),
}

/// 读取磁盘上的 conffile:只接受绝对路径、无 `..`、普通文件;
/// 拒绝符号链接/FIFO/设备并限制大小,避免免授权分析被拖入
/// 任意路径读取或 OOM(conffiles 内容来自不可信 deb)。
fn read_conffile_disk(path: &str) -> DiskConffile {
    let p = Path::new(path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return DiskConffile::Absent;
    }
    // 先 lstat(不跟随符号链接)区分「不存在」和「存在但不是普通文件」;
    // 最终读取仍用 O_NOFOLLOW,消除检查后替换的竞态。
    let lmeta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DiskConffile::Absent,
        Err(_) => return DiskConffile::Unreadable,
    };
    if !lmeta.is_file() || lmeta.len() > MAX_CONFFILE_BYTES {
        return DiskConffile::Unreadable;
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
    {
        Ok(f) => f,
        Err(_) => return DiskConffile::Unreadable,
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(_) => return DiskConffile::Unreadable,
    };
    if !meta.is_file() || meta.len() > MAX_CONFFILE_BYTES {
        return DiskConffile::Unreadable;
    }
    let mut buf = Vec::new();
    if file
        .take(MAX_CONFFILE_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() as u64 > MAX_CONFFILE_BYTES
    {
        return DiskConffile::Unreadable;
    }
    DiskConffile::Content(buf)
}

/// 一个需要用户决策的 conffile 冲突
#[derive(Debug, Clone)]
pub struct ConffileConflict {
    pub package: String,
    pub path: String,
}

/// 预检 deb 的 conffile 冲突。
///
/// 包未安装时同样检查:全新安装/升级新增的 conffile 若在磁盘上已存在
/// 且与包内容不同,dpkg 仍会提示,而无 tty 下会因 EOF 失败。
///
/// `installed_conffiles` 为已装版本的 Conffiles 记录 `(path, md5)`,
/// 来自 [`crate::apt::Apt::conffiles`](调用方按 deb 的 apt 键查询)。
///
/// 解包/读取失败返回错误(调用方据此把分析标为失败,而不是静默跳过预检
/// 让 dpkg 在安装阶段因 conffile EOF 硬失败)。
pub fn conflicts(
    deb: &DebFile,
    installed_conffiles: &[(String, String)],
) -> Result<Vec<ConffileConflict>, FdebiError> {
    let pkg = deb.field_trimmed("Package").unwrap_or("").to_string();
    if pkg.is_empty() {
        return Ok(Vec::new());
    }

    let shipped = deb.conffiles()?;
    if shipped.len() > MAX_CONFFILES {
        return Err(FdebiError::MalformedDeb(format!(
            "too many conffiles ({})",
            shipped.len()
        )));
    }

    // 先判断磁盘状态:文件不存在时 dpkg 不会因 conffile 冲突提示,无需
    // 解包该成员;存在但无法安全读取时保守报冲突。只有确实存在且可比较
    // 的才收集内容。
    let mut out = Vec::new();
    let mut pending: Vec<(String, String, Vec<u8>)> = Vec::new();
    for path in shipped {
        let p = Path::new(&path);
        if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            continue;
        }
        // 免授权分析只读取 /etc 下的配置,或 dpkg status 已登记为该包
        // conffile 的路径;否则恶意 deb 可把任意 root 可读文件当作
        // “相等性 oracle”(A16)。非 /etc 的非登记路径极罕见,跳过。
        let recorded_by_dpkg = installed_conffiles.iter().any(|(p, _)| p == &path);
        if !path.starts_with("/etc/") && !recorded_by_dpkg {
            continue;
        }
        match read_conffile_disk(&path) {
            DiskConffile::Absent => {}
            DiskConffile::Unreadable => out.push(ConffileConflict {
                package: pkg.clone(),
                path,
            }),
            DiskConffile::Content(disk) => {
                let member = path.trim_start_matches('/').to_string();
                pending.push((path, member, disk));
            }
        }
    }
    if pending.is_empty() {
        return Ok(out);
    }

    // 一次遍历 data.tar 取回全部成员,避免 O(conffiles) 次全量解包。
    let names: Vec<String> = pending
        .iter()
        .map(|(_, member, _)| member.clone())
        .collect();
    let contents = deb.data_contents_capped(&names, MAX_CONFFILE_BYTES as usize)?;

    for (path, member, disk) in pending {
        let recorded = installed_conffiles
            .iter()
            .find(|(p, _)| p == &path)
            .map(|(_, h)| h.as_str());
        let conflict = match contents.get(&member) {
            Some(Some(content)) => is_conflict(Some(&disk), content, recorded),
            // 成员缺失或超过大小上限:无法安全预检。按保守策略报冲突,
            // 让用户显式决策,而不是让 dpkg 在无 tty 下 EOF 失败。
            _ => true,
        };
        if conflict {
            out.push(ConffileConflict {
                package: pkg.clone(),
                path,
            });
        }
    }
    Ok(out)
}

/// 单文件冲突判定(纯函数):
/// 磁盘文件不存在、或与新包内容一致、或与装包时记录一致(用户未改)→ 无冲突。
/// 未登记(全新安装、升级新增 conffile)且磁盘内容与包不同 → 冲突:
/// dpkg 在这种情况下仍会提示,无 tty 会 EOF 失败,必须提前让用户决策。
fn is_conflict(disk: Option<&[u8]>, shipped: &[u8], recorded_md5: Option<&str>) -> bool {
    let Some(disk) = disk else {
        return false;
    };
    let disk_md5 = md5_hex(disk);
    if disk_md5 == md5_hex(shipped) {
        return false;
    }
    match recorded_md5 {
        Some(h) => h != disk_md5,
        None => true,
    }
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_decision() {
        let shipped = b"new config\n";
        // 文件不存在:全新落地,无冲突
        assert!(!is_conflict(None, shipped, Some("aaa")));
        // 内容与新包一致:静默替换
        assert!(!is_conflict(Some(b"new config\n"), shipped, Some("aaa")));
        // 未修改(recorded md5 匹配):dpkg 静默升级
        let recorded = md5_hex(b"old config\n");
        assert!(!is_conflict(
            Some(b"old config\n"),
            shipped,
            Some(&recorded)
        ));
        // 本地修改过且与新包不同:冲突
        assert!(is_conflict(Some(b"my config\n"), shipped, Some(&recorded)));
        // 未登记的 conffile(新装/升级新增)且磁盘内容不同:dpkg 仍会提示,
        // 无 tty 下会 EOF 失败,必须报冲突
        assert!(is_conflict(Some(b"my config\n"), shipped, None));
    }

    #[test]
    fn conffile_path_validation_rejects_unsafe_paths() {
        // 相对路径与包含 .. 的路径一律不读取
        assert!(matches!(
            read_conffile_disk("etc/passwd"),
            DiskConffile::Absent
        ));
        assert!(matches!(
            read_conffile_disk("../../etc/shadow"),
            DiskConffile::Absent
        ));
        // 不存在的绝对路径 → Absent(不是错误)
        assert!(matches!(
            read_conffile_disk("/nonexistent/fdebi-conffile-test"),
            DiskConffile::Absent
        ));
        // 符号链接存在但不是普通文件 → Unreadable(保守冲突)
        let dir = std::env::temp_dir().join(format!("fdebi-conffile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        let link = dir.join("link");
        std::fs::write(&target, b"x").unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            read_conffile_disk(link.to_str().unwrap()),
            DiskConffile::Unreadable
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn md5_hex_known_vector() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    }
}
