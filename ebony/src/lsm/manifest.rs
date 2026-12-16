//! Manifest：版本元数据的追加日志 + 周期快照（06 篇 §3、DD-013、**DD-030**）。
//!
//! # 文件布局
//!
//! ```text
//! MANIFEST-<n> := [magic u32 = "EBMF"][version u16][flags u16][edit record...]
//! CURRENT      := "%010n\n"（11 字节，十进制补零 + 换行）
//! ```
//!
//! 一个 `MANIFEST-<n>` 内部 = **快照 edit 序列** + 后续增量 edit，两者格式完全相同，
//! 恢复时按顺序全部 apply 即可。
//!
//! # DD-030：为什么不用"追加日志 + 独立快照文件"
//!
//! 01 篇 DD-013 描述为三件套（`CURRENT` + 追加式 `MANIFEST` + `MANIFEST-<n>` 快照）。
//! 但"快照文件与追加日志分离"在滚动时无法做到崩溃安全：
//!
//! - 先切 `CURRENT` 再清空追加日志 → 中间崩溃会重放已在快照里的 edit（要求 apply 幂等）；
//! - 先清空追加日志再切 `CURRENT` → 中间崩溃会丢掉这批 edit（**丢数据**）。
//!
//! 落地为"每代一个 `MANIFEST-<n>`（快照 + 增量同文件）"，滚动时**先写新文件、
//! 再原子切 `CURRENT`、最后删旧文件**，任何一步崩溃都落在可恢复状态：
//! 要么看到旧代（完整），要么看到新代（完整）。
//!
//! `apply` 仍然做成幂等的（见 [`Version::apply`]），作为双保险。

use crate::io::{CrashPoint, IoBackend, IoErrorKind, OpenOpts, SyncKind, UnifiedFile};
use crate::lsm::version::Version;
use crate::types::version_edit::VersionEdit;
use std::path::{Path, PathBuf};

/// manifest 文件 magic：`"EBMF"`。
pub const MANIFEST_MAGIC: u32 = 0x4542_4D46;

/// 文件格式版本（**能力序号，只增不复用**，DD-102）。
///
/// `1` = v1 基线；`2` = 可能出现 `RefKind::ExpireInline/ExpireVLog`（TTL，DD-095）；
/// `3` = SST entry 逐条带 seqno（格式 v2 立项，尚未落地）。
///
/// 写入时恒写当前支持的最高版本；读取时接受 ≤ 自身的版本，更高版本报
/// [`ManifestError::Unsupported`]（调用方映射成 `EBONY_ERR_FORMAT_UNSUPPORTED`），
/// 而不是伪装成"数据损坏"。
pub const MANIFEST_VERSION: u16 = 2;

/// header 长度。
pub const MANIFEST_HEADER: usize = 8;

/// `CURRENT` 文件名。
pub const CURRENT: &str = "CURRENT";

/// 每多少条 edit 滚动一次快照（01 篇 §7.1）。
pub const EDITS_PER_SNAPSHOT: u64 = 1024;

/// manifest 错误。
#[derive(Debug)]
pub enum ManifestError {
    Io(crate::io::IoError),
    Decode(crate::types::DecodeError),
    Corrupt(String),
    /// 文件格式版本高于本引擎支持的能力序号（DD-102）。
    ///
    /// 与 `Corrupt` 严格区分：**数据没坏**，只是本引擎太旧。调用方据此提示
    /// "升级引擎"而不是"修数据"。
    Unsupported(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Io(e) => write!(f, "manifest io: {e}"),
            ManifestError::Decode(e) => write!(f, "manifest 格式错误: {e}"),
            ManifestError::Corrupt(m) => write!(f, "manifest 损坏: {m}"),
            ManifestError::Unsupported(m) => write!(f, "manifest 格式版本不受支持: {m}"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl From<crate::io::IoError> for ManifestError {
    fn from(e: crate::io::IoError) -> Self {
        ManifestError::Io(e)
    }
}

impl From<crate::types::DecodeError> for ManifestError {
    fn from(e: crate::types::DecodeError) -> Self {
        ManifestError::Decode(e)
    }
}

/// `MANIFEST-<n>` 文件名。
pub fn manifest_file_name(n: u64) -> String {
    format!("MANIFEST-{n:010}")
}

/// 从文件名解析代数。
pub fn parse_manifest_file_name(name: &str) -> Option<u64> {
    name.strip_prefix("MANIFEST-")?.parse::<u64>().ok()
}

/// 恢复结果。
#[derive(Debug)]
pub struct Recovered {
    pub version: Version,
    pub number: u64,
    /// 最后一个成功应用的 edit 结束位置（用于截断坏尾部）。
    pub valid_end: u64,
    /// 尾部是否有无法解析的内容。
    pub had_tail_error: bool,
}

/// 追加式 manifest 写入器。
pub struct Manifest {
    io: std::sync::Arc<dyn IoBackend>,
    dir: PathBuf,
    number: u64,
    file: Box<dyn UnifiedFile>,
    size: u64,
    edits: u64,
}

impl std::fmt::Debug for Manifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manifest")
            .field("number", &self.number)
            .field("size", &self.size)
            .field("edits", &self.edits)
            .finish()
    }
}

impl Manifest {
    /// 新建一代 manifest（把 `version` 的完整状态写成快照 edit 序列）。
    pub fn create(
        io: std::sync::Arc<dyn IoBackend>,
        dir: &Path,
        number: u64,
        version: &Version,
    ) -> Result<Self, ManifestError> {
        let path = dir.join(manifest_file_name(number));
        let file = io.open(&path, OpenOpts::create_rw())?;
        // 新文件从 0 开始（create_rw 不截断，显式截断以防复用同名文件）。
        file.truncate(0)?;
        let mut m = Manifest {
            io,
            dir: dir.to_path_buf(),
            number,
            file,
            size: 0,
            edits: 0,
        };
        m.write_header()?;
        for e in version.snapshot_edits() {
            m.append_quiet(&e)?;
        }
        // 关键：manifest 内容落盘后，才把 CURRENT 指过来（原子 rename）。
        // 少了这一步，恢复时 read_current 返回 None，会被当成"全新库"。
        write_current(&*m.io, dir, number)?;
        Ok(m)
    }

    /// 打开既有世代（恢复期续写用）。
    pub fn open_existing(
        io: std::sync::Arc<dyn IoBackend>,
        dir: &Path,
        number: u64,
    ) -> Result<Self, ManifestError> {
        let path = dir.join(manifest_file_name(number));
        let file = io.open(&path, OpenOpts::read_write())?;
        let size = file.size()?;
        Ok(Manifest {
            io,
            dir: dir.to_path_buf(),
            number,
            file,
            size,
            edits: 0,
        })
    }

    /// 把文件头里的格式版本**就地**升到当前能力序号（只增不减，DD-102）。
    ///
    /// v1 与 v2 的记录布局完全相同，差别只是 v2 允许多出 kind 4/5 的引用。
    /// 提前升版是为了让"老引擎打开新引擎写过的库"稳定得到
    /// FORMAT_UNSUPPORTED，而不是在 manifest 尚未滚动的不巧窗口里读到
    /// kind 4/5 后报"数据损坏"。
    ///
    /// 只读打开**不要调用**（它会写盘）。
    pub fn upgrade_format_version(&mut self) -> Result<(), ManifestError> {
        let head = self.file.pread(4, 2)?;
        if head.len() != 2 {
            return Ok(());
        }
        let on_disk = u16::from_le_bytes([head[0], head[1]]);
        if on_disk < MANIFEST_VERSION {
            self.file.pwrite_all(4, &MANIFEST_VERSION.to_le_bytes())?;
            self.file.fsync(SyncKind::Data)?;
        }
        Ok(())
    }

    /// 截断到 `len`（恢复期丢弃撕裂尾部，06 篇）。
    pub fn truncate_to(&mut self, len: u64) -> Result<(), ManifestError> {
        self.file.truncate(len)?;
        self.file.fsync(SyncKind::Data)?;
        self.size = len;
        Ok(())
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn edits_since_snapshot(&self) -> u64 {
        self.edits
    }

    pub fn should_roll(&self) -> bool {
        self.edits >= EDITS_PER_SNAPSHOT
    }

    /// 追加一条 edit：**先 fsync 再返回**（06 篇的提交纪律）。
    pub fn append(&mut self, edit: &VersionEdit) -> Result<(), ManifestError> {
        self.append_inner(edit, true)
    }

    /// 一次追加多条 edit：**整组写完只 fsync 一次**，然后返回。
    ///
    /// 契约与逐条 [`Self::append`] 相同（返回时整组已落盘），差别只在 fsync 次数。
    /// 之所以安全：崩点落在 `AfterManifestSync`，而恢复只认 fsync 过的字节 ——
    /// 组内不存在"部分 edit 已生效"的可观测状态（要么全在，要么全部被截断）。
    ///
    /// 动机（实测）：一次 L0→L1 后紧跟 21 次 trivial move，每次 2~3 条 edit，
    /// APFS 上单次 fsync 约 4~12ms ⇒ 单次 `put` 多出约 0.25s 的纯 fsync 等待。
    /// 组提交把这部分压成 1 次。
    pub fn append_many(&mut self, edits: &[VersionEdit]) -> Result<(), ManifestError> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for e in edits {
            buf.extend_from_slice(&e.encode_record());
        }
        self.file.pwrite_all(self.size, &buf)?;
        self.size += buf.len() as u64;
        self.file.fsync(SyncKind::Data)?;
        self.edits += edits.len() as u64;
        // C6：整组已落盘 —— 崩溃后新状态生效。
        self.io.crash_point(CrashPoint::AfterManifestSync)?;
        Ok(())
    }

    /// 不注入崩溃点的追加：仅用于**建库**时写初始快照。
    ///
    /// 理由：C6（`AfterManifestSync`）描述的是"运行期提交已落盘"，用来测恢复。
    /// 若建库也注入，`DB::open` 必然失败，测试就没法把库打开到可写状态了。
    fn append_quiet(&mut self, edit: &VersionEdit) -> Result<(), ManifestError> {
        self.append_inner(edit, false)
    }

    fn append_inner(
        &mut self,
        edit: &VersionEdit,
        inject_crash: bool,
    ) -> Result<(), ManifestError> {
        let rec = edit.encode_record();
        self.file.pwrite_all(self.size, &rec)?;
        self.size += rec.len() as u64;
        self.file.fsync(SyncKind::Data)?;
        self.edits += 1;
        if inject_crash {
            // C6：manifest 已落盘 —— 崩溃后新状态生效。
            self.io.crash_point(CrashPoint::AfterManifestSync)?;
        }
        Ok(())
    }

    /// 滚动到下一代：写新文件（含快照）→ 原子切 `CURRENT` → 删旧文件。
    pub fn roll(&mut self, version: &Version) -> Result<(), ManifestError> {
        let new_number = self.number + 1;
        let new_path = self.dir.join(manifest_file_name(new_number));
        {
            let f = self.io.open(&new_path, OpenOpts::create_rw())?;
            f.truncate(0)?;
            let mut buf = Vec::new();
            write_header_into(&mut buf);
            for e in version.snapshot_edits() {
                buf.extend_from_slice(&e.encode_record());
            }
            f.pwrite_all(0, &buf)?;
            f.fsync(SyncKind::Full)?;
        }
        // C8：新 MANIFEST 已落盘、`CURRENT` 尚未切换 —— 崩溃后仍用旧 MANIFEST。
        self.io.crash_point(CrashPoint::DuringSnapshotRoll)?;
        // 原子切换 CURRENT
        write_current(&*self.io, &self.dir, new_number)?;
        // 旧文件此刻已无人引用，可安全删除。
        let old_path = self.dir.join(manifest_file_name(self.number));
        let _ = self.io.remove(&old_path);

        let file = self.io.open(&new_path, OpenOpts::read_write())?;
        let size = file.size()?;
        self.file = file;
        self.number = new_number;
        self.size = size;
        self.edits = 0;
        Ok(())
    }

    fn write_header(&mut self) -> Result<(), ManifestError> {
        let mut buf = Vec::with_capacity(MANIFEST_HEADER);
        write_header_into(&mut buf);
        self.file.pwrite_all(0, &buf)?;
        self.file.fsync(SyncKind::Data)?;
        self.size = buf.len() as u64;
        Ok(())
    }
}

fn write_header_into(buf: &mut Vec<u8>) {
    buf.extend_from_slice(&MANIFEST_MAGIC.to_le_bytes());
    buf.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
}

/// 原子写 `CURRENT`：写 `.tmp` → fsync → rename → fsync(dir)。
pub fn write_current(io: &dyn IoBackend, dir: &Path, number: u64) -> Result<(), ManifestError> {
    let tmp = dir.join(format!("{CURRENT}.tmp"));
    let cur = dir.join(CURRENT);
    {
        let f = io.open(&tmp, OpenOpts::create_rw())?;
        f.truncate(0)?;
        let content = format!("{number:010}\n");
        f.pwrite_all(0, content.as_bytes())?;
        f.fsync(SyncKind::Full)?;
    }
    io.rename(&tmp, &cur)?;
    io.fsync_dir(dir)?;
    Ok(())
}

/// 读 `CURRENT` 得到代数。
pub fn read_current(io: &dyn IoBackend, dir: &Path) -> Result<Option<u64>, ManifestError> {
    let path = dir.join(CURRENT);
    let raw = match io.read_atomically(&path) {
        Ok(b) => b,
        Err(e) if e.kind == IoErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ManifestError::Io(e)),
    };
    let text = std::str::from_utf8(&raw)
        .map_err(|_| ManifestError::Corrupt("CURRENT 不是合法 UTF-8".into()))?
        .trim();
    let n = text
        .parse::<u64>()
        .map_err(|_| ManifestError::Corrupt(format!("CURRENT 内容非法: {text:?}")))?;
    Ok(Some(n))
}

/// 恢复版本。
///
/// 返回 `Ok(None)` 表示"没有 manifest"（全新库或已被清理）。
pub fn recover(io: &dyn IoBackend, dir: &Path) -> Result<Option<Recovered>, ManifestError> {
    if let Some(number) = read_current(io, dir)? {
        // `CURRENT` 是权威：它指向的 manifest 不可用时必须**报错**，不能回退到更老
        // 的代 —— 回退等于静默丢掉已提交的 edit（06 篇 §7 的"宁可失败"原则）。
        return load_manifest(io, dir, number).map(Some);
    }
    // `CURRENT` 缺失（目录被部分复制、清理脚本误删等）：扫描目录，取**最大且可
    // 解析**的代（DD-061）。挑"可解析"而不是"编号最大"：崩溃可能留下一个只写了
    // header 的新代，直接信它会丢数据。
    let Some(number) = scan_largest_valid_manifest(io, dir)? else {
        return Ok(None); // 完全没有 manifest ⇒ 空库
    };
    let recovered = load_manifest(io, dir, number)?;
    // 修复 `CURRENT`，避免每次打开都扫描
    write_current(io, dir, number)?;
    Ok(Some(recovered))
}

/// 目录里**最大且可解析**的 `MANIFEST-n` 编号（DD-061）。
///
/// 只在 `CURRENT` 缺失时使用。从大到小试，第一个能解析（header + 记录结构合法）
/// 的就是答案；全都解析不了 ⇒ `None`（视作空库）。
fn scan_largest_valid_manifest(
    io: &dyn IoBackend,
    dir: &Path,
) -> Result<Option<u64>, ManifestError> {
    let mut numbers: Vec<u64> = io
        .list_dir(dir)?
        .iter()
        .filter_map(|n| parse_manifest_file_name(n))
        .collect();
    numbers.sort_unstable_by(|a, b| b.cmp(a)); // 降序：优先最新代
    for n in numbers {
        if load_manifest(io, dir, n).is_ok() {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// 读入并回放一代 manifest。
///
/// 尾部半条 edit（崩溃留下的）允许截断；**中间空洞必须报错** —— 损坏点之后若还
/// 能解析出记录，说明这不是"写到一半"，而是真正的数据损坏，静默截断会丢掉
/// 已提交的修改（06 篇 §11）。
fn load_manifest(io: &dyn IoBackend, dir: &Path, number: u64) -> Result<Recovered, ManifestError> {
    let path = dir.join(manifest_file_name(number));
    let file = match io.open(&path, OpenOpts::read_only()) {
        Ok(f) => f,
        Err(e) if e.kind == IoErrorKind::NotFound => {
            return Err(ManifestError::Corrupt(format!(
                "CURRENT 指向 {} 但文件不存在",
                manifest_file_name(number)
            )))
        }
        Err(e) => return Err(ManifestError::Io(e)),
    };
    let size = file.size()?;
    let data = file.pread(0, size as usize)?;
    if data.len() < MANIFEST_HEADER {
        return Err(ManifestError::Corrupt("manifest 过短".into()));
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != MANIFEST_MAGIC {
        return Err(ManifestError::Corrupt(format!("magic 不符: {magic:#010x}")));
    }
    let version = u16::from_le_bytes([data[4], data[5]]);
    if version > MANIFEST_VERSION {
        return Err(ManifestError::Unsupported(format!(
            "manifest 版本 {version} 高于本引擎支持的 {MANIFEST_VERSION}"
        )));
    }

    let mut ver = Version::new();
    let mut off = MANIFEST_HEADER;
    let mut valid_end = MANIFEST_HEADER as u64;
    let mut had_tail_error = false;
    while off < data.len() {
        match VersionEdit::decode_record(&data, off) {
            Ok((edit, n)) => {
                ver.apply(&edit);
                off += n;
                valid_end = off as u64;
            }
            Err(e) => {
                // 判断这是"尾部撕裂"还是"中间空洞"：
                // 损坏点之后还能解析出记录 ⇒ 中间空洞 ⇒ 必须报错。
                if has_valid_record_after(&data, off) {
                    return Err(ManifestError::Corrupt(format!(
                        "manifest 中间存在损坏记录（offset {off}）: {e}"
                    )));
                }
                had_tail_error = true;
                break;
            }
        }
    }
    Ok(Recovered {
        version: ver,
        number,
        valid_end,
        had_tail_error,
    })
}

/// 损坏点 `from` 之后是否还能解析出**至少一条**合法记录。
///
/// 只在解码失败路径上调用，且向后最多扫 `HOLE_SCAN_LIMIT` 字节：真正的中间空洞
/// 后面紧跟的就是有效记录，不需要扫到文件末尾。
fn has_valid_record_after(data: &[u8], from: usize) -> bool {
    const HOLE_SCAN_LIMIT: usize = 64 * 1024;
    let end = data.len().min(from.saturating_add(HOLE_SCAN_LIMIT));
    (from + 1..end).any(|at| VersionEdit::decode_record(data, at).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::types::version_edit::FileMeta;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-manifest-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn meta(id: u64) -> FileMeta {
        FileMeta {
            sst_id: id,
            file_size: 4096,
            level: 0,
            flags: 0,
            smallest_key: format!("k{id:04}").into_bytes(),
            largest_key: format!("k{id:04}z").into_bytes(),
            seqno_min: id,
            seqno_max: id,
            entry_count: 10,
            deleted_count: 0,
            vlog_live_bytes: 0,
        }
    }

    #[test]
    fn create_append_and_recover() {
        let d = TempDir::new("basic");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        let mut v = Version::new();
        v.apply(&VersionEdit::SetSeqno(100));
        v.apply(&VersionEdit::SetLogNumber(1));
        v.apply(&VersionEdit::AddFile(meta(1)));

        {
            let mut m = Manifest::create(Arc::clone(&io), &d.path, 1, &v).unwrap();
            m.append(&VersionEdit::AddFile(meta(2))).unwrap();
            m.append(&VersionEdit::SetSeqno(200)).unwrap();
            m.append(&VersionEdit::DelFile {
                level: 0,
                sst_id: 1,
            })
            .unwrap();
        }

        let r = recover(&*io, &d.path).unwrap().unwrap();
        assert_eq!(r.number, 1);
        assert!(!r.had_tail_error);
        assert_eq!(r.version.seqno, 200);
        assert_eq!(r.version.log_number, 1);
        assert_eq!(r.version.files.len(), 1);
        assert_eq!(r.version.files[0].sst_id, 2);
    }

    #[test]
    fn missing_current_means_new_db() {
        let d = TempDir::new("fresh");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        assert!(recover(&*io, &d.path).unwrap().is_none());
    }

    #[test]
    fn current_points_to_missing_file_is_error() {
        let d = TempDir::new("badcurrent");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        write_current(&*io, &d.path, 9).unwrap();
        let e = recover(&*io, &d.path).unwrap_err();
        assert!(matches!(e, ManifestError::Corrupt(_)));
    }

    #[test]
    fn torn_tail_is_reported_and_recoverable() {
        let d = TempDir::new("torn");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        let v = Version::new();
        let mut m = Manifest::create(Arc::clone(&io), &d.path, 1, &v).unwrap();
        m.append(&VersionEdit::SetSeqno(10)).unwrap();
        let good = {
            let f = io
                .open(&d.path.join(manifest_file_name(1)), OpenOpts::read_only())
                .unwrap();
            f.size().unwrap()
        };
        m.append(&VersionEdit::SetSeqno(20)).unwrap();
        drop(m);
        // 截掉最后 5 字节 → 最后一条 edit 撕裂
        {
            let f = io
                .open(&d.path.join(manifest_file_name(1)), OpenOpts::read_write())
                .unwrap();
            f.truncate(good + 3).unwrap();
        }
        let r = recover(&*io, &d.path).unwrap().unwrap();
        assert_eq!(r.version.seqno, 10, "只保留完整的那条");
        assert!(r.had_tail_error);
        assert_eq!(r.valid_end, good);
    }

    #[test]
    fn roll_creates_new_generation_and_removes_old() {
        let d = TempDir::new("roll");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        let mut v = Version::new();
        v.apply(&VersionEdit::SetSeqno(50));
        v.apply(&VersionEdit::AddFile(meta(1)));

        let mut m = Manifest::create(Arc::clone(&io), &d.path, 1, &v).unwrap();
        v.apply(&VersionEdit::AddFile(meta(2)));
        m.roll(&v).unwrap();

        assert_eq!(m.number(), 2);
        assert_eq!(m.edits_since_snapshot(), 0);
        assert_eq!(read_current(&*io, &d.path).unwrap(), Some(2));
        // 旧代已删除
        assert!(!io.exists(&d.path.join(manifest_file_name(1))));
        // 新代可恢复出完整状态（含 roll 前追加的 edit）
        let r = recover(&*io, &d.path).unwrap().unwrap();
        assert_eq!(r.number, 2);
        assert_eq!(r.version.files.len(), 2);
        assert_eq!(r.version.seqno, 50);
    }

    #[test]
    fn roll_threshold_uses_edit_count() {
        let d = TempDir::new("threshold");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        let mut m = Manifest::create(Arc::clone(&io), &d.path, 1, &Version::new()).unwrap();
        assert!(!m.should_roll());
        for i in 0..EDITS_PER_SNAPSHOT {
            m.append(&VersionEdit::SetSeqno(i + 1)).unwrap();
        }
        assert!(m.should_roll(), "达到 1024 条应触发滚动");
    }

    #[test]
    fn current_format_is_11_bytes() {
        let d = TempDir::new("currentfmt");
        let io: Arc<dyn crate::io::IoBackend> = Arc::new(SyncIo::new());
        write_current(&*io, &d.path, 42).unwrap();
        let raw = io.read_atomically(&d.path.join(CURRENT)).unwrap();
        assert_eq!(raw.len(), 11);
        assert_eq!(raw, b"0000000042\n");
        assert_eq!(read_current(&*io, &d.path).unwrap(), Some(42));
    }
}
