//! .deb 文件打开:ar 容器 → control.tar(gz/xz/zstd/无压缩)→ control 内容。
//! control 以原始字节保留(dpkg 语义,允许非 UTF-8 字节,如 gdebi-test6);
//! 字段解析在 lossy 转换后的文本上进行,仅用于展示。
//!
//! data.tar 的成员列表与内容提取经 `dpkg-deb --fsys-tarfile` 子进程:
//! 与 apt-get/dpkg 同为"系统能力经子进程"模式,一次覆盖全部压缩格式
//! (gzip/xz/zstd),避免逐格式引入解压依赖。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::control::parse_control;
use crate::error::FdebiError;

/// 成员内容预读上限:文本预览足够,二进制只需探测 MIME;
/// 超出部分流式丢弃仅计数,避免 GB 级 data 成员整读进内存
pub const PREVIEW_MAX: usize = 1 << 20;

/// control.tar 压缩体上限:正常包仅数 KB~数 MB,超过即视为异常输入,
/// 避免免授权分析被压缩炸弹拖垮 root 守护进程。
const MAX_CONTROL_TAR_BYTES: u64 = 16 * 1024 * 1024;
/// control.tar 解压后上限(含脚本/md5sums/conffiles,正常远小于此)。
const MAX_CONTROL_PLAIN_BYTES: u64 = 64 * 1024 * 1024;

/// dpkg 支持的 control.tar 成员名。只接受这些名字,避免 `control.tar.dpkg-new`
/// 之类的近似名被误认;多个匹配成员一律拒绝(见 [`DebFile::open`])。
const CONTROL_TAR_NAMES: &[&[u8]] = &[
    b"control.tar",
    b"control.tar.gz",
    b"control.tar.xz",
    b"control.tar.zst",
    b"control.tar.bz2",
    b"control.tar.lzma",
];

const DEBIAN_BINARY: &[u8] = b"debian-binary";
const DEBIAN_BINARY_CONTENT: &[u8] = b"2.0\n";
const MAX_DEBIAN_BINARY_BYTES: u64 = 64;

/// 已打开的 .deb:control 内容与解析结果
pub struct DebFile {
    path: PathBuf,
    /// 打开时保留的 fd。所有 data.tar 提取都通过它作为子进程 stdin,
    /// 不再按路径重新打开:分析后路径被替换/符号链接攻击也无法让
    /// `dpkg-deb` 读取到另一份内容(A9/A12)。
    file: std::fs::File,
    control_tar: Vec<u8>,
    control_bytes: Vec<u8>,
    paragraphs: Vec<crate::control::ControlParagraph>,
}

impl DebFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FdebiError> {
        let path = path.as_ref();
        // 一次完成安全打开:O_NOFOLLOW 拒绝符号链接,O_NONBLOCK 防止被
        // 替换成 FIFO 时永久阻塞,再用同一个 fd 的 fstat 确认普通文件。
        // 免授权的分析请求不能先 metadata 再 open(存在检查后替换的竞态)。
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| {
                let reason = if e.raw_os_error() == Some(libc::ELOOP) {
                    "symbolic links are not accepted; open the target file directly".to_string()
                } else {
                    e.to_string()
                };
                FdebiError::OpenFailed(path.to_path_buf(), reason)
            })?;
        let meta = file
            .metadata()
            .map_err(|e| FdebiError::OpenFailed(path.to_path_buf(), e.to_string()))?;
        if !meta.is_file() {
            return Err(FdebiError::OpenFailed(
                path.to_path_buf(),
                "not a regular file".to_string(),
            ));
        }
        let mut archive = ar::Archive::new(file.try_clone()?);

        let mut control_tar: Option<Vec<u8>> = None;
        let mut has_debian_binary = false;
        while let Some(entry) = archive.next_entry() {
            let mut entry = entry?;
            let name = entry.header().identifier().to_vec();
            if name == DEBIAN_BINARY {
                if has_debian_binary {
                    return Err(FdebiError::MalformedDeb(
                        "multiple debian-binary members".into(),
                    ));
                }
                has_debian_binary = true;
                let mut data = Vec::new();
                entry
                    .take(MAX_DEBIAN_BINARY_BYTES + 1)
                    .read_to_end(&mut data)?;
                if data.len() as u64 > MAX_DEBIAN_BINARY_BYTES {
                    return Err(FdebiError::MalformedDeb(
                        "debian-binary member is too large".into(),
                    ));
                }
                // dpkg 只接受格式版本 2.0;提前拒绝,避免展示内容与 dpkg 实际
                // 解析结果不一致(例如非标准 ar 容器直到 dpkg -i 才失败)。
                if data != DEBIAN_BINARY_CONTENT {
                    return Err(FdebiError::MalformedDeb(format!(
                        "unsupported deb format version {:?}",
                        String::from_utf8_lossy(&data)
                    )));
                }
                continue;
            }
            if !CONTROL_TAR_NAMES.contains(&name.as_slice()) {
                // data.tar 可能达 GB 级:定位到成员末尾,Drop 时便不再复制读取
                entry.seek(SeekFrom::End(0))?;
                continue;
            }
            // dpkg/apt 取第一个 control.tar 成员;若允许多个,后一个会覆盖
            // 前一个,形成"展示 goodpkg、实际安装 evilpkg"的不一致。
            if control_tar.is_some() {
                return Err(FdebiError::MalformedDeb(
                    "multiple control.tar members".into(),
                ));
            }
            let mut data = Vec::new();
            entry
                .take(MAX_CONTROL_TAR_BYTES + 1)
                .read_to_end(&mut data)?;
            if data.len() as u64 > MAX_CONTROL_TAR_BYTES {
                return Err(FdebiError::ControlDecompress(
                    "control.tar is too large".into(),
                ));
            }
            control_tar = Some(data);
        }

        if !has_debian_binary {
            return Err(FdebiError::MalformedDeb(
                "missing debian-binary member".into(),
            ));
        }
        let control_tar = control_tar.ok_or_else(|| FdebiError::NotADeb(path.to_path_buf()))?;
        let control_bytes = extract_control_bytes(decompress_control_tar(&control_tar)?)?;
        let paragraphs = parse_control(&String::from_utf8_lossy(&control_bytes));
        Ok(Self {
            path: path.to_path_buf(),
            file,
            control_tar,
            control_bytes,
            paragraphs,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 启动 `dpkg-deb --fsys-tarfile` 读取*已打开*的归档:把保留的 fd
    /// 作为 stdin 传入,子进程不再按路径重新打开。`dup` 共享文件偏移,
    /// 因此每次调用先把偏移复位到 0。
    fn fsys_tarfile_child(&self) -> Result<std::process::Child, FdebiError> {
        use std::process::Stdio;
        let mut input = self.file.try_clone()?;
        input.seek(SeekFrom::Start(0))?;
        Ok(Command::new("dpkg-deb")
            .arg("--fsys-tarfile")
            .arg("-")
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .spawn()?)
    }

    /// control 文件原始字节(与 `dpkg-deb -f` 输出对齐)
    pub fn raw_control(&self) -> &[u8] {
        &self.control_bytes
    }

    /// 主段落字段值(lossy,展示用)
    pub fn field(&self, name: &str) -> Option<&str> {
        self.paragraphs.first()?.get(name)
    }

    /// 修剪后的字段值(展示用)
    pub fn field_trimmed(&self, name: &str) -> Option<&str> {
        self.field(name).map(str::trim)
    }

    /// control.tar 成员名列表(排序)
    pub fn control_filelist(&self) -> Result<Vec<String>, FdebiError> {
        let mut out = Vec::new();
        let plain = decompress_control_tar(&self.control_tar)?;
        for entry in tar::Archive::new(Cursor::new(plain)).entries()? {
            let entry = entry?;
            out.push(normalize_member(&entry.path()?.to_string_lossy()));
        }
        out.sort();
        Ok(out)
    }

    /// data.tar 成员名列表(按 tar 流顺序)
    pub fn data_filelist(&self) -> Result<Vec<String>, FdebiError> {
        let mut child = self.fsys_tarfile_child()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let result = Self::filelist_from_stdout(stdout);
        let _ = child.wait();
        result
    }

    fn filelist_from_stdout(stdout: std::process::ChildStdout) -> Result<Vec<String>, FdebiError> {
        let mut out = Vec::new();
        for entry in tar::Archive::new(stdout).entries()? {
            let entry = entry?;
            out.push(normalize_member(&entry.path()?.to_string_lossy()));
        }
        Ok(out)
    }

    /// data.tar 成员名列表(按路径;独立函数便于后台线程调用,不必整包打开)
    pub fn data_filelist_at(path: &Path) -> Result<Vec<String>, FdebiError> {
        let mut child = Command::new("dpkg-deb")
            .arg("--fsys-tarfile")
            .arg(path)
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let result = Self::filelist_from_stdout(stdout);
        // 无论成败都收割子进程:提前退出时 dpkg-deb 因管道关闭而结束,
        // 不 wait 会留下僵尸进程(常驻 GUI 进程会被逐渐拖垮)
        let _ = child.wait();
        result
    }

    /// control.tar 内单文件内容(name 为去前缀后的展示名)
    pub fn control_content(&self, name: &str) -> Result<Vec<u8>, FdebiError> {
        let plain = decompress_control_tar(&self.control_tar)?;
        for entry in tar::Archive::new(Cursor::new(plain)).entries()? {
            let mut entry = entry?;
            if normalize_member(&entry.path()?.to_string_lossy()) == name {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                return Ok(bytes);
            }
        }
        Ok(Vec::new())
    }

    /// data.tar 内单文件内容(name 为去前缀后的展示名)
    pub fn data_content(&self, name: &str) -> Result<Vec<u8>, FdebiError> {
        Ok(self.data_content_capped(name, usize::MAX)?.0)
    }

    /// data.tar 内单文件内容,流式限量读取:最多保留 `max_keep` 字节,
    /// 超出部分丢弃仅计数,返回 (保留内容, 成员总字节数)。
    /// GB 级成员不再整读进内存;`max_keep` 取 [`PREVIEW_MAX`] 即预览所需
    pub fn data_content_capped(
        &self,
        name: &str,
        max_keep: usize,
    ) -> Result<(Vec<u8>, u64), FdebiError> {
        let mut child = self.fsys_tarfile_child()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let result = Self::extract_member_capped(stdout, name, max_keep);
        // 收割子进程,避免僵尸(见 data_filelist_at)
        let _ = child.wait();
        result
    }

    /// 一次遍历 data.tar,读取多个成员的内容(带上限)。
    ///
    /// 返回值:`成员名 → Some(内容)` 或 `None`(成员超过 `max_keep`)。
    /// 未出现的成员不在表中。同名成员以最后一个为准(与 dpkg 解包语义一致)。
    ///
    /// 与逐个调用 [`Self::data_content_capped`] 相比,避免每个成员都重新
    /// spawn 一次 `dpkg-deb --fsys-tarfile`(conffile 预检的 DoS 放大点)。
    pub fn data_contents_capped(
        &self,
        names: &[String],
        max_keep: usize,
    ) -> Result<HashMap<String, Option<Vec<u8>>>, FdebiError> {
        let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut child = self.fsys_tarfile_child()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let result = Self::extract_members_capped(stdout, &wanted, max_keep);
        // 收割子进程,避免僵尸(见 data_filelist_at)
        let _ = child.wait();
        result
    }

    fn extract_members_capped(
        stdout: std::process::ChildStdout,
        wanted: &HashSet<&str>,
        max_keep: usize,
    ) -> Result<HashMap<String, Option<Vec<u8>>>, FdebiError> {
        let mut out: HashMap<String, Option<Vec<u8>>> = HashMap::new();
        if wanted.is_empty() {
            return Ok(out);
        }
        for entry in tar::Archive::new(stdout).entries()? {
            let mut entry = entry?;
            let member = normalize_member(&entry.path()?.to_string_lossy());
            if !wanted.contains(member.as_str()) {
                continue;
            }
            let mut kept: Vec<u8> = Vec::new();
            let mut total: u64 = 0;
            let mut too_large = false;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > max_keep as u64 {
                    too_large = true;
                } else {
                    kept.extend_from_slice(&buf[..n]);
                }
            }
            // 同名成员后出现的覆盖先出现的,与 tar 解包/dpkg 行为一致
            out.insert(member, if too_large { None } else { Some(kept) });
        }
        Ok(out)
    }

    /// 从 tar 流中定位成员并限量读取;未找到返回空内容
    fn extract_member_capped(
        stdout: std::process::ChildStdout,
        name: &str,
        max_keep: usize,
    ) -> Result<(Vec<u8>, u64), FdebiError> {
        for entry in tar::Archive::new(stdout).entries()? {
            let mut entry = entry?;
            if normalize_member(&entry.path()?.to_string_lossy()) == name {
                let mut kept: Vec<u8> = Vec::new();
                let mut total: u64 = 0;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = entry.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    total += n as u64;
                    if kept.len() < max_keep {
                        let take = (max_keep - kept.len()).min(n);
                        kept.extend_from_slice(&buf[..take]);
                    }
                }
                return Ok((kept, total));
            }
        }
        Ok((Vec::new(), 0))
    }

    /// 包声明的 conffiles 列表(DEBIAN/conffiles 成员,每行一个绝对路径;
    /// 成员不存在时返回空表)
    pub fn conffiles(&self) -> Result<Vec<String>, FdebiError> {
        let raw = self.control_content("conffiles")?;
        Ok(String::from_utf8_lossy(&raw)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect())
    }
}

/// tar 成员名规范化:去 "./" 前缀;根目录项 "./" 保留原样
/// (与 python-apt 的 TarMember.name 语义一致)
fn normalize_member(name: &str) -> String {
    match name.strip_prefix("./") {
        Some("") => "./".to_string(),
        Some(n) => n.to_string(),
        None => name.to_string(),
    }
}

/// 带上限的读取:超过 control.tar 解压上限即报错,避免无界内存增长
fn capped_read<R: Read>(r: R) -> Result<Vec<u8>, FdebiError> {
    let mut out = Vec::new();
    r.take(MAX_CONTROL_PLAIN_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| FdebiError::ControlDecompress(e.to_string()))?;
    if out.len() as u64 > MAX_CONTROL_PLAIN_BYTES {
        return Err(FdebiError::ControlDecompress(
            "control.tar expands beyond limit".into(),
        ));
    }
    Ok(out)
}

/// 带上限的 writer(xz 解压是 Write 接口,不能直接 `take`)
struct LimitedVec {
    buf: Vec<u8>,
    limit: u64,
}

impl std::io::Write for LimitedVec {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() as u64 + data.len() as u64 > self.limit {
            return Err(std::io::Error::other("control.tar expands beyond limit"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// control.tar 原始字节 → 解压后的 tar 字节(魔数判定:gz/xz/zstd/bz2/
/// LZMA-alone,其余按无压缩处理;均纯 Rust 后端,与索引解压同一套依赖)。
/// 解压结果有大小上限,防止压缩炸弹。
fn decompress_control_tar(data: &[u8]) -> Result<Vec<u8>, FdebiError> {
    const GZ: [u8; 2] = [0x1f, 0x8b];
    const XZ: [u8; 6] = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
    const ZSTD: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    const BZ2: &[u8] = b"BZh";
    if data.starts_with(&GZ) {
        capped_read(flate2::read::GzDecoder::new(data))
    } else if data.starts_with(&XZ) {
        let mut out = LimitedVec {
            buf: Vec::new(),
            limit: MAX_CONTROL_PLAIN_BYTES,
        };
        lzma_rs::xz_decompress(&mut Cursor::new(data), &mut out)
            .map_err(|e| FdebiError::ControlDecompress(e.to_string()))?;
        Ok(out.buf)
    } else if data.starts_with(&ZSTD) {
        let decoder = ruzstd::StreamingDecoder::new(data)
            .map_err(|e| FdebiError::ControlDecompress(e.to_string()))?;
        capped_read(decoder)
    } else if data.starts_with(BZ2) {
        capped_read(bzip2::read::BzDecoder::new(data))
    } else if data.len() >= 5 && data[0] == 0x5d && data[1] == 0x00 {
        // LZMA-alone(.lzma):属性字节 0x5d(lc=3,lp=0,pb=2)+ 4 字节字典大小
        let mut out = LimitedVec {
            buf: Vec::new(),
            limit: MAX_CONTROL_PLAIN_BYTES,
        };
        lzma_rs::lzma_decompress(&mut Cursor::new(data), &mut out)
            .map_err(|e| FdebiError::ControlDecompress(e.to_string()))?;
        Ok(out.buf)
    } else if data.len() as u64 > MAX_CONTROL_PLAIN_BYTES {
        Err(FdebiError::ControlDecompress(
            "control.tar expands beyond limit".into(),
        ))
    } else {
        Ok(data.to_vec())
    }
}

/// 解压后的 control.tar → control 文件字节。
/// 只接受根成员 `control`(规范化后严格等于),避免嵌套 `foo/control` 抢先。
/// tar 内重复的根 `control` 直接拒绝:tar 解包/dpkg-deb 对重复成员的取舍
/// (通常后者覆盖前者)不应成为展示内容与安装内容不一致的来源。
fn extract_control_bytes(plain_tar: Vec<u8>) -> Result<Vec<u8>, FdebiError> {
    let mut tar = tar::Archive::new(Cursor::new(plain_tar));
    let mut found: Option<Vec<u8>> = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        if normalize_member(&entry.path()?.to_string_lossy()) == "control" {
            if found.is_some() {
                return Err(FdebiError::MalformedDeb(
                    "multiple control members in control.tar".into(),
                ));
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            found = Some(bytes);
        }
    }
    found.ok_or(FdebiError::MissingControl)
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    /// 仓库 tests/ 目录下的 gdebi-test4.deb(data.tar 含 "./..deb" 与
    /// "./.deb" 特殊文件名,是成员名规范化的关键样本)
    fn test4() -> DebFile {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/gdebi-test4.deb");
        DebFile::open(&path).expect("open gdebi-test4.deb")
    }

    #[test]
    fn data_filelist_matches_python_apt_semantics() {
        // 真值取自 python-apt: data 成员名去 "./" 前缀,根目录项保留 "./",
        // 顺序为 tar 流序
        let deb = test4();
        assert_eq!(deb.data_filelist().unwrap(), vec!["./", "..deb", ".deb"]);
    }

    #[test]
    fn control_filelist_is_sorted() {
        // 控制成员列表经排序;根目录项为 "./"
        let deb = test4();
        assert_eq!(deb.control_filelist().unwrap(), vec!["./", "control"]);
    }

    /// 包声明 conffiles 的解析(fixture 自带 conffiles 成员)
    #[test]
    fn conffiles_list_from_control() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/conf-test-package_1.1.deb");
        let deb = DebFile::open(&path).expect("open conf-test-package_1.1.deb");
        assert_eq!(deb.conffiles().unwrap(), vec!["/etc/configuration-file"]);
        // 无 conffiles 成员的包返回空表
        let plain = test4();
        assert!(plain.conffiles().unwrap().is_empty());
    }

    #[test]
    fn data_content_extracts_bytes() {
        // 长度基准来自 dpkg-deb -c(test4 固定内容);内嵌 NUL 是
        // flow::content_preview 二进制判定与 MIME 展示的关键样本
        let deb = test4();
        let bin = deb.data_content("..deb").unwrap();
        assert_eq!(bin.len(), 904);
        assert!(bin.contains(&0));
        assert_eq!(deb.data_content(".deb").unwrap().len(), 1396);
    }

    #[test]
    fn data_content_capped_keeps_prefix_and_total() {
        // 限量读取:保留字节为完整内容的前缀,total 报告成员完整大小;
        // 上限足够大时与 data_content 等价
        let deb = test4();
        let (kept, total) = deb.data_content_capped("..deb", 100).unwrap();
        assert_eq!(kept.len(), 100);
        assert_eq!(total, 904);
        let (all, total) = deb.data_content_capped("..deb", PREVIEW_MAX).unwrap();
        assert_eq!(total, 904);
        assert_eq!(all, deb.data_content("..deb").unwrap());
        // 缺失成员返回空内容与零计数
        assert_eq!(
            deb.data_content_capped("no-such-file", 10).unwrap(),
            (Vec::new(), 0)
        );
    }

    #[test]
    fn data_extraction_uses_opened_fd_not_path() {
        // 分析打开归档后路径被替换:data.tar 提取必须仍读原 fd 的内容,
        // 不能按路径重新打开(否则可让分析与 dpkg 安装看到不同包)。
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/gdebi-test4.deb");
        let base = std::env::temp_dir().join(format!("fdebi-fd-pin-{}", std::process::id()));
        let path = base.with_extension("deb");
        let other = base.with_extension("other.deb");
        std::fs::copy(&src, &path).unwrap();
        std::fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/gdebi-test3.deb"),
            &other,
        )
        .unwrap();
        let deb = DebFile::open(&path).unwrap();
        // rename 覆盖目录项:原 inode 仍由 deb.file 持有
        std::fs::rename(&other, &path).unwrap();
        let content = deb.data_content("..deb").unwrap();
        assert_eq!(content.len(), 904);
        let list = deb.data_filelist().unwrap();
        assert!(list.contains(&"..deb".to_string()));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn data_contents_capped_collects_multiple_members() {
        let deb = test4();
        let names = vec!["..deb".to_string(), ".deb".to_string()];
        let map = deb.data_contents_capped(&names, PREVIEW_MAX).unwrap();
        assert_eq!(map["..deb"].as_ref().unwrap().len(), 904);
        assert_eq!(map[".deb"].as_ref().unwrap().len(), 1396);
        // 超过上限的成员记为 None(调用方按保守冲突处理)
        let capped = deb
            .data_contents_capped(&["..deb".to_string()], 10)
            .unwrap();
        assert!(capped["..deb"].is_none());
        // 未请求/不存在的成员不出现在结果里
        assert!(!map.contains_key("no-such-file"));
    }

    #[test]
    fn data_filelist_at_matches_method() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/gdebi-test4.deb");
        assert_eq!(
            DebFile::data_filelist_at(&path).unwrap(),
            test4().data_filelist().unwrap()
        );
    }

    #[test]
    fn content_of_missing_member_is_empty() {
        let deb = test4();
        assert!(deb.data_content("no-such-file").unwrap().is_empty());
        assert!(deb.control_content("no-such-file").unwrap().is_empty());
    }

    #[test]
    fn control_content_returns_control_file() {
        let deb = test4();
        let bytes = deb.control_content("control").unwrap();
        assert!(!bytes.is_empty());
        assert!(String::from_utf8_lossy(&bytes).contains("Package: gdebi-test4"));
    }

    /// 现代 dpkg 默认压缩(xz):control.tar.xz 打开/字段/成员列表
    #[test]
    fn opens_xz_compressed_control_tar() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/control-xz_1.0_all.deb");
        let deb = DebFile::open(&path).expect("open control.tar.xz deb");
        assert_eq!(deb.field_trimmed("Package"), Some("control-xz"));
        assert_eq!(deb.control_filelist().unwrap(), vec!["./", "control"]);
    }

    /// zstd 压缩(新版 dpkg 可选):control.tar.zst 打开/字段/成员列表
    #[test]
    fn opens_zstd_compressed_control_tar() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/control-zst_1.0_all.deb");
        let deb = DebFile::open(&path).expect("open control.tar.zst deb");
        assert_eq!(deb.field_trimmed("Package"), Some("control-zst"));
        assert_eq!(deb.control_filelist().unwrap(), vec!["./", "control"]);
    }

    /// dpkg-deb 压缩矩阵(-Zgzip/-Zxz/-Zzstd/-Znone,与 Ubuntu/Debian
    /// 各版本默认压缩兼容):open/字段/成员列表/ar 成员名/原始 control
    /// 字节全部对齐 dpkg-deb(1) 规范行为
    #[test]
    fn opens_all_dpkg_compression_types() {
        let cases = [
            ("ctrl-gz", "control.tar.gz"),
            ("ctrl-xz", "control.tar.xz"),
            ("ctrl-zstd", "control.tar.zst"),
            ("ctrl-none", "control.tar"),
        ];
        for (pkg, member) in cases {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../tests/{pkg}_1.0_all.deb"));
            // ar 成员名符合规范(control.tar.<ext> / control.tar)
            let mut names = Vec::new();
            let mut archive = ar::Archive::new(File::open(&path).unwrap());
            while let Some(entry) = archive.next_entry() {
                names.push(
                    String::from_utf8_lossy(entry.unwrap().header().identifier()).into_owned(),
                );
            }
            assert!(names.contains(&member.to_string()), "{pkg}: {names:?}");
            assert!(names.contains(&"debian-binary".to_string()), "{pkg}");

            let deb = DebFile::open(&path).unwrap_or_else(|e| panic!("open {pkg}: {e}"));
            assert_eq!(deb.field_trimmed("Package"), Some(pkg), "{pkg}");
            assert_eq!(
                deb.control_filelist().unwrap(),
                vec!["./", "control"],
                "{pkg}"
            );
            // control 原始字节与 dpkg-deb -f 逐字节一致(压缩不得改动内容)
            let out = Command::new("dpkg-deb")
                .arg("-f")
                .arg(&path)
                .output()
                .unwrap();
            assert!(out.status.success(), "dpkg-deb -f {pkg}");
            assert_eq!(
                deb.raw_control(),
                out.stdout.as_slice(),
                "{pkg} control bytes"
            );
        }
    }

    /// data.tar.zst(deb 全 zstd 场景):文件列表与内容提取
    /// 经 dpkg-deb --fsys-tarfile 链路
    #[test]
    fn data_tar_zstd_filelist_and_content() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data-zst_1.0_all.deb");
        let deb = DebFile::open(&path).expect("open data.tar.zst deb");
        assert_eq!(deb.field_trimmed("Package"), Some("data-zst"));
        let files = deb.data_filelist().unwrap();
        assert!(
            files.contains(&"usr/share/doc/data-zst/README".to_string()),
            "{files:?}"
        );
        let readme = deb.data_content("usr/share/doc/data-zst/README").unwrap();
        assert_eq!(String::from_utf8_lossy(&readme), "hello-data\n");
    }

    /// 构造只含 control.tar 的合成 deb,写入临时文件
    fn synthetic_deb(tag: &str, members: &[(&[u8], &[u8])]) -> PathBuf {
        let mut builder = ar::Builder::new(Vec::new());
        for (name, data) in members {
            let header = ar::Header::new(name.to_vec(), data.len() as u64);
            builder.append(&header, *data).unwrap();
        }
        let bytes = builder.into_inner().unwrap();
        let path =
            std::env::temp_dir().join(format!("fdebi-debfile-{}-{tag}.deb", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn control_tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    /// 多个 control.tar* 成员必须拒绝:dpkg/apt 用第一个,fdebi 曾用最后一个,
    /// 可让展示内容与安装内容不一致(严重)。
    #[test]
    fn rejects_multiple_control_tar_members() {
        let tar = control_tar_with(&[("control", b"Package: good\nVersion: 1\n")]);
        let path = synthetic_deb(
            "dup-control-tar",
            &[
                (b"debian-binary", b"2.0\n"),
                (b"control.tar", &tar),
                (b"control.tar.zst", &tar),
            ],
        );
        let err = DebFile::open(&path).err().expect("must reject");
        assert!(
            matches!(err, FdebiError::MalformedDeb(_)),
            "unexpected error: {err:?}"
        );
        let _ = std::fs::remove_file(path);
    }

    /// control.tar 内重复根 `control` 也必须拒绝,不能在 tar 层再出现歧义。
    #[test]
    fn rejects_duplicate_control_members() {
        let tar = control_tar_with(&[
            ("control", b"Package: good\nVersion: 1\n"),
            ("control", b"Package: evil\nVersion: 9\n"),
        ]);
        let path = synthetic_deb(
            "dup-control",
            &[(b"debian-binary", b"2.0\n"), (b"control.tar", &tar)],
        );
        let err = DebFile::open(&path).err().expect("must reject");
        assert!(
            matches!(err, FdebiError::MalformedDeb(_)),
            "unexpected error: {err:?}"
        );
        let _ = std::fs::remove_file(path);
    }

    /// debian-binary 必须是 2.0,且不能缺失。
    #[test]
    fn validates_debian_binary() {
        let tar = control_tar_with(&[("control", b"Package: good\nVersion: 1\n")]);
        let bad_version = synthetic_deb(
            "bad-debian-binary",
            &[(b"debian-binary", b"3.0\n"), (b"control.tar", &tar)],
        );
        let err = DebFile::open(&bad_version).err().expect("must reject");
        assert!(matches!(err, FdebiError::MalformedDeb(_)), "{err:?}");
        let _ = std::fs::remove_file(bad_version);

        let missing = synthetic_deb("no-debian-binary", &[(b"control.tar", &tar)]);
        let err = DebFile::open(&missing).err().expect("must reject");
        assert!(matches!(err, FdebiError::MalformedDeb(_)), "{err:?}");
        let _ = std::fs::remove_file(missing);
    }

    /// 截断的压缩流不得 panic,必须返回 ControlDecompress
    /// (样本取自规范 fixture 的真实压缩流,截去后半)
    #[test]
    fn truncated_compressed_streams_report_decompress_error() {
        let truncate_member = |deb_path: &str, member: &str| -> Vec<u8> {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(deb_path);
            let mut archive = ar::Archive::new(File::open(&path).unwrap());
            while let Some(entry) = archive.next_entry() {
                let mut entry = entry.unwrap();
                if entry.header().identifier() == member.as_bytes() {
                    let mut data = Vec::new();
                    entry.read_to_end(&mut data).unwrap();
                    data.truncate(data.len() / 2);
                    return data;
                }
            }
            panic!("member {member} not found");
        };
        let gz = truncate_member("../../tests/ctrl-gz_1.0_all.deb", "control.tar.gz");
        let zst = truncate_member("../../tests/ctrl-zstd_1.0_all.deb", "control.tar.zst");
        for (what, data) in [("gz", gz), ("zstd", zst)] {
            match decompress_control_tar(&data) {
                Err(FdebiError::ControlDecompress(_)) => {}
                other => panic!("truncated {what}: expected ControlDecompress, got {other:?}"),
            }
        }
    }
}
