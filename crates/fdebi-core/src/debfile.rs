//! .deb 文件打开:ar 容器 → control.tar(gz/xz/zstd/无压缩)→ control 内容。
//! control 以原始字节保留(dpkg 语义,允许非 UTF-8 字节,如 gdebi-test6);
//! 字段解析在 lossy 转换后的文本上进行,仅用于展示。
//!
//! data.tar 的成员列表与内容提取经 `dpkg-deb --fsys-tarfile` 子进程:
//! 与 apt-get/dpkg 同为"系统能力经子进程"模式,一次覆盖全部压缩格式
//! (gzip/xz/zstd),避免逐格式引入解压依赖。

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::control::parse_control;
use crate::error::FdebiError;
use crate::i18n::gettext;

/// control.tar 压缩体上限:正常包仅数 KB~数 MB,超过即视为异常输入,
/// 避免免授权分析被压缩炸弹拖垮 root 守护进程。
const MAX_CONTROL_TAR_BYTES: u64 = 16 * 1024 * 1024;
/// control.tar 解压后上限(含脚本/md5sums/conffiles,正常远小于此)。
const MAX_CONTROL_PLAIN_BYTES: u64 = 64 * 1024 * 1024;

/// 已打开的 .deb:control 内容与解析结果
pub struct DebFile {
    path: PathBuf,
    control_tar: Vec<u8>,
    control_bytes: Vec<u8>,
    paragraphs: Vec<crate::control::ControlParagraph>,
}

impl DebFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FdebiError> {
        let path = path.as_ref();
        let file = File::open(path)
            .map_err(|e| FdebiError::OpenFailed(path.to_path_buf(), e.to_string()))?;
        Self::from_file(path.to_path_buf(), file)
    }

    /// 从已打开的 fd 解析:调用方可在同一 fd 上先计算内容哈希,
    /// 保证“分析所见内容”与“记录的哈希”指向同一 inode,避免路径
    /// 在 open 与 hash 之间被替换。
    pub fn from_file(path: PathBuf, file: File) -> Result<Self, FdebiError> {
        let mut archive = ar::Archive::new(file);

        let mut control_tar: Option<Vec<u8>> = None;
        while let Some(entry) = archive.next_entry() {
            let mut entry = entry?;
            let name = entry.header().identifier().to_vec();
            if !name.starts_with(b"control.tar") {
                // data.tar 可能达 GB 级:定位到成员末尾,Drop 时便不再复制读取
                entry.seek(SeekFrom::End(0))?;
                continue;
            }
            let mut data = Vec::new();
            entry
                .take(MAX_CONTROL_TAR_BYTES + 1)
                .read_to_end(&mut data)?;
            if data.len() as u64 > MAX_CONTROL_TAR_BYTES {
                return Err(FdebiError::ControlDecompress(gettext(
                    "control.tar is too large",
                )));
            }
            control_tar = Some(data);
        }

        let control_tar = control_tar.ok_or_else(|| FdebiError::NotADeb(path.clone()))?;
        let control_bytes = extract_control_bytes(decompress_control_tar(&control_tar)?)?;
        let paragraphs = parse_control(&String::from_utf8_lossy(&control_bytes));
        Ok(Self {
            path,
            control_tar,
            control_bytes,
            paragraphs,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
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

    /// 启动 `dpkg-deb --fsys-tarfile`,调用方负责读取 stdout 并 `wait()`
    /// 回收子进程(常驻 root 守护进程不能留下僵尸)。
    fn spawn_fsys_tarfile(&self) -> Result<Child, FdebiError> {
        Ok(Command::new("dpkg-deb")
            .arg("--fsys-tarfile")
            .arg(&self.path)
            .stdout(Stdio::piped())
            .spawn()?)
    }

    /// data.tar 成员名列表(按 tar 流顺序)
    pub fn data_filelist(&self) -> Result<Vec<String>, FdebiError> {
        let mut child = self.spawn_fsys_tarfile()?;
        let stdout = child.stdout.take().expect("piped stdout");
        // 无论读取成功与否都 wait 回收子进程
        let result = (|| -> Result<Vec<String>, FdebiError> {
            let mut out = Vec::new();
            for entry in tar::Archive::new(stdout).entries()? {
                let entry = entry?;
                out.push(normalize_member(&entry.path()?.to_string_lossy()));
            }
            Ok(out)
        })();
        let status = child.wait()?;
        let out = result?;
        if !status.success() {
            return Err(FdebiError::Subprocess(
                "dpkg-deb --fsys-tarfile".into(),
                format!("exit status {}", status.code().unwrap_or(-1)),
            ));
        }
        Ok(out)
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

    /// data.tar 内单文件内容(name 为去前缀后的展示名)。
    /// 成员不存在返回 `None`(与“存在但为空文件”区分);子进程始终 wait 回收。
    pub fn data_content(&self, name: &str) -> Result<Option<Vec<u8>>, FdebiError> {
        let mut child = self.spawn_fsys_tarfile()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let result = (|| -> Result<Option<Vec<u8>>, FdebiError> {
            for entry in tar::Archive::new(stdout).entries()? {
                let mut entry = entry?;
                if normalize_member(&entry.path()?.to_string_lossy()) == name {
                    let mut bytes = Vec::new();
                    entry.read_to_end(&mut bytes)?;
                    return Ok(Some(bytes));
                }
            }
            Ok(None)
        })();
        let status = child.wait()?;
        match result? {
            // 提前关闭管道可能让 dpkg-deb 收到 SIGPIPE;已拿到目标内容即成功
            Some(bytes) => Ok(Some(bytes)),
            None if status.success() => Ok(None),
            None => Err(FdebiError::Subprocess(
                "dpkg-deb --fsys-tarfile".into(),
                format!("exit status {}", status.code().unwrap_or(-1)),
            )),
        }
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
/// 只接受根成员 `control`(规范化后严格等于),重复成员取最后一个
/// (与 tar 解包/ dpkg-deb 的覆盖语义一致),避免嵌套 `foo/control` 抢先。
fn extract_control_bytes(plain_tar: Vec<u8>) -> Result<Vec<u8>, FdebiError> {
    let mut tar = tar::Archive::new(Cursor::new(plain_tar));
    let mut found: Option<Vec<u8>> = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        if normalize_member(&entry.path()?.to_string_lossy()) == "control" {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            found = Some(bytes);
        }
    }
    found.ok_or(FdebiError::MissingControl)
}

#[cfg(test)]
mod tests {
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

    /// 旧式 control.tar.bz2 / LZMA-alone 解压(魔数识别 + 大小上限)
    #[test]
    fn control_tar_bzip2_and_lzma_roundtrip() {
        use std::io::Write as _;
        let plain = b"0123456789 control.tar payload".repeat(10);

        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
        bz.write_all(&plain).unwrap();
        let bz = bz.finish().unwrap();
        assert!(bz.starts_with(b"BZh"));
        assert_eq!(decompress_control_tar(&bz).unwrap(), plain);

        let mut lz = Vec::new();
        lzma_rs::lzma_compress(&mut Cursor::new(&plain), &mut lz).unwrap();
        assert_eq!(lz[0], 0x5d);
        assert_eq!(decompress_control_tar(&lz).unwrap(), plain);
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
        let bin = deb.data_content("..deb").unwrap().unwrap();
        assert_eq!(bin.len(), 904);
        assert!(bin.contains(&0));
        assert_eq!(deb.data_content(".deb").unwrap().unwrap().len(), 1396);
    }

    #[test]
    fn content_of_missing_member_is_none() {
        let deb = test4();
        // 缺失成员与“存在但为空”必须区分:conffile 预检据此跳过
        assert!(deb.data_content("no-such-file").unwrap().is_none());
        assert!(deb.control_content("no-such-file").unwrap().is_empty());
    }

    /// 嵌套 `foo/control` 不能被当作根 `control`(confused deputy 防护)
    #[test]
    fn control_member_must_be_at_root() {
        fn append(builder: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]) {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            builder.append_data(&mut h, name, data).unwrap();
        }

        // 只有嵌套成员:必须报 MissingControl
        let mut only_nested = tar::Builder::new(Vec::new());
        append(&mut only_nested, "foo/control", b"Package: fake\n");
        assert!(matches!(
            extract_control_bytes(only_nested.into_inner().unwrap()),
            Err(FdebiError::MissingControl)
        ));

        // 同时存在:取根成员(重复时最后一个)
        let mut both = tar::Builder::new(Vec::new());
        append(&mut both, "foo/control", b"Package: fake\n");
        append(&mut both, "control", b"Package: real\n");
        let bytes = extract_control_bytes(both.into_inner().unwrap()).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("Package: real"));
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
        let readme = deb
            .data_content("usr/share/doc/data-zst/README")
            .unwrap()
            .expect("member exists");
        assert_eq!(String::from_utf8_lossy(&readme), "hello-data\n");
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
