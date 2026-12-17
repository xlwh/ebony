//! 备份 / 恢复（M2，DD-106）：目录式 + `EBONY-BACKUP v1` 流式容器。
//!
//! # 两种形态
//!
//! | 形态 | 适用 | 产物 |
//! |---|---|---|
//! | 目录式 [`write_dir_backup`] | 同机、快 | `dst/ebony-<seqno>/`（可直接 `open`） |
//! | 流式 [`write_stream_backup`] | 跨机 / 归档 | 自描述容器（[`restore_from_reader`] 解析） |
//!
//! # 为什么备份目录不需要 WAL
//!
//! 备份前先 `flush()` 把 memtable 落成 SST 并提交 manifest，因此备份点之后
//! 没有"只存在于 WAL"的数据。恢复出来的库直接就是干净状态，**不重放 WAL**。
//!
//! # 为什么 vLog 段必须物理拷贝、SST 可以硬链接
//!
//! | 文件 | id 复用 | 写入方式 | 硬链接 |
//! |---|---|---|---|
//! | `<seg_id>.vlog` | **会复用**（05 篇 GC 状态机 `Dead → Active`） | 原地 truncate + 覆盖写 ⇒ **同一 inode 被改写** | **禁止** |
//! | `<sst_id>.sst` | 会复用（DD-044） | 写 `.tmp` → fsync → rename ⇒ 新 inode 占旧路径 | 安全，但依赖"永不原地写 SST"这条实现约束 |
//!
//! 硬链接只用于 SST，且失败（跨 FS / 不支持）时退化为拷贝并计入
//! [`BackupReport::bytes_copied`]。
//!
//! # `BACKUP-MANIFEST` 不是可选项
//!
//! 它把"被链接的段在源库侧被原地改写"这类**静默损坏**转成 restore 时的显式
//! `EBONY_ERR_CORRUPT`，而不是让用户拿到一份看起来能用、内容错位的库。

use crate::db::Error;
use crate::io::{IoBackend, IoError, OpenOpts, SyncIo, UnifiedFile};
use crate::lsm::version::Version;
use crate::types::version_edit::SegmentState;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// 备份目录内的自校验清单文件名。
pub const BACKUP_MANIFEST: &str = "BACKUP-MANIFEST";

/// 流式容器 magic：磁盘字节为 `"EBAK"`。
pub const BACKUP_MAGIC: u32 = 0x4B41_4245;

/// 流式容器版本号（**不是**库格式版本；容器只增不改）。
pub const BACKUP_CONTAINER_VERSION: u16 = 1;

/// `BACKUP-MANIFEST` 的 magic：磁盘字节为 `"EBMB"`。
const MANIFEST_MAGIC: u32 = 0x424D_4245;

/// 清单版本。
const MANIFEST_VERSION: u16 = 1;

/// 文件类别：manifest（`CURRENT` / `MANIFEST-<n>`）。
const KIND_MANIFEST: u8 = 0;
/// 文件类别：SST。
const KIND_SST: u8 = 1;
/// 文件类别：vLog 段。
const KIND_VLOG: u8 = 2;
/// 文件类别：当前 WAL 段。
///
/// 备份点就是"已 flush"的状态，段内记录的 seqno 全部 ≤ `version.seqno`，
/// 恢复后 replay 会按 `min_seqno` 全部跳过。带它的唯一目的是让恢复出的目录
/// **打开即完整**：manifest 引用了 `<log_number>.wal`，只读打开会要求该文件存在。
const KIND_WAL: u8 = 3;

/// 拷贝/校验的块大小。
const CHUNK: usize = 1 << 20;

/// 备份结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupReport {
    /// 备份点的 seqno（备份目录名 `ebony-<seqno>` 用同一个值）。
    pub seqno: u64,
    /// 备份的文件数（含 `CURRENT` / `MANIFEST` / `BACKUP-MANIFEST`）。
    pub files: u64,
    /// 物理拷贝的字节数。
    pub bytes_copied: u64,
    /// 硬链接的字节数（同 FS 且允许链接的 SST）。
    pub bytes_linked: u64,
    /// 写者被阻塞的时长（微秒）。备份全程持写锁：
    /// 语义是"备份点之后没有写"，因此这里就是写侧等待时间。
    pub blocked_writes_us: u64,
}

/// 恢复结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// 落盘的文件数（不含 `BACKUP-MANIFEST`，它只在备份侧）。
    pub files: u64,
    /// 落盘的字节数。
    pub bytes: u64,
}

/// 备份源中的一个文件。
struct Entry {
    name: String,
    kind: u8,
    size: u64,
}

/// 清单里的一行：`(name, kind, size, crc32c)`。
type ManifestEntry = (String, u8, u64, u32);

fn io_err(op: &'static str, path: &Path, e: std::io::Error) -> Error {
    Error::Io(IoError::from_std(op, &e).with_path(path))
}

fn corrupt(msg: impl Into<String>) -> Error {
    Error::Corrupt(msg.into())
}

/// 列出这次备份要带走的全部文件。
///
/// 只取 **manifest 当前引用**的 SST 与**未 Dead** 的 vLog 段：孤儿文件
/// （`DropSegment` 已提交但 unlink 前崩溃、GC 归还的 id）不属于备份点状态。
///
/// 源侧一律走 `io` 而不是 `std::fs`：否则内存模式（M6）没有真实文件可读，
/// 备份会直接失败。目标侧仍然写真实文件（备份的用途就是落盘）。
fn collect(
    io: &dyn IoBackend,
    dir: &Path,
    manifest_number: u64,
    version: &Version,
) -> Result<Vec<Entry>, Error> {
    let mut out = Vec::new();
    let mut push = |name: String, kind: u8| -> Result<(), Error> {
        let p = dir.join(&name);
        let f = io.open(&p, OpenOpts::read_only()).map_err(Error::Io)?;
        out.push(Entry {
            name,
            kind,
            size: f.size().map_err(Error::Io)?,
        });
        Ok(())
    };
    push(crate::lsm::manifest::CURRENT.to_string(), KIND_MANIFEST)?;
    push(
        crate::lsm::manifest::manifest_file_name(manifest_number),
        KIND_MANIFEST,
    )?;
    for f in &version.files {
        push(format!("{:08}.sst", f.sst_id), KIND_SST)?;
    }
    for s in &version.segments {
        if s.state == SegmentState::Dead {
            continue;
        }
        push(crate::vlog::segment_file_name(s.seg_id), KIND_VLOG)?;
    }
    push(
        crate::lsm::wal::wal_file_name(version.log_number.max(1)),
        KIND_WAL,
    )?;
    Ok(out)
}

/// 分块搬运骨架：`next` 每次给出一块（`None` = 源已结束），`sink` 决定落地方式，
/// 返回 `(字节数, crc32c)`。
///
/// 备份/恢复路径上原有四处几乎相同的循环（只算 crc、边拷边算、只写不校验、
/// 恢复流），彼此只差"块从哪来 / 往哪去 / 算不算 crc"。统一到这里后，
/// **"源在读取过程中变短 ⇒ Corrupt"** 这条判据只写一次——不会再出现某条
/// 路径漏检查而静默写出半个文件。
fn pump<N, S>(mut next: N, mut sink: S) -> Result<(u64, u32), Error>
where
    N: FnMut() -> Result<Option<Vec<u8>>, Error>,
    S: FnMut(&[u8]) -> Result<(), Error>,
{
    let mut total = 0u64;
    let mut crc = 0u32;
    while let Some(buf) = next()? {
        sink(&buf)?;
        crc = crate::types::coding::crc32c_extend(crc, &buf);
        total += buf.len() as u64;
    }
    Ok((total, crc))
}

/// 顺序读一个 `IoBackend` 文件的块源（`pump` 的输入端）。
struct FileChunks<'a> {
    f: Box<dyn UnifiedFile>,
    path: &'a Path,
    size: u64,
    off: u64,
}

impl<'a> FileChunks<'a> {
    fn open(io: &dyn IoBackend, path: &'a Path) -> Result<Self, Error> {
        let f = io.open(path, OpenOpts::read_only()).map_err(Error::Io)?;
        let size = f.size().map_err(Error::Io)?;
        Ok(Self {
            f,
            path,
            size,
            off: 0,
        })
    }

    /// 只读到 `len`（流式备份按清单记录的 `size` 收尾，避免被尾部追加带偏）。
    fn with_len(mut self, len: u64) -> Self {
        self.size = len;
        self
    }

    fn next(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if self.off >= self.size {
            return Ok(None);
        }
        let want = (self.size - self.off).min(CHUNK as u64) as usize;
        let buf = self.f.pread(self.off, want).map_err(Error::Io)?;
        if buf.is_empty() {
            return Err(corrupt(format!(
                "备份源文件在读取过程中变短：{}",
                self.path.display()
            )));
        }
        self.off += buf.len() as u64;
        Ok(Some(buf))
    }
}

/// 流式计算文件 crc32c（硬链接场景无法边拷边算，只能回读）。
fn crc_of(io: &dyn IoBackend, path: &Path) -> Result<u32, Error> {
    let mut chunks = FileChunks::open(io, path)?;
    Ok(pump(|| chunks.next(), |_| Ok(()))?.1)
}

/// 拷贝文件并同时计算 crc32c，返回 `(字节数, crc)`。落盘前 `fsync`。
///
/// 源走 `io`（内存模式也能备份），目标走 `std::fs`（备份就是要落盘）。
fn copy_with_crc(io: &dyn IoBackend, src: &Path, dst: &Path) -> Result<(u64, u32), Error> {
    let mut chunks = FileChunks::open(io, src)?;
    let mut w = fs::File::create(dst).map_err(|e| io_err("backup_create", dst, e))?;
    let stat = pump(
        || chunks.next(),
        |b| w.write_all(b).map_err(|e| io_err("backup_write", dst, e)),
    )?;
    w.sync_all().map_err(|e| io_err("backup_fsync", dst, e))?;
    Ok(stat)
}

/// 一次写满并 fsync 一个小文件（清单 / `CURRENT` 这类）。
fn write_file_sync(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let mut f = fs::File::create(path).map_err(|e| io_err("backup_create", path, e))?;
    f.write_all(bytes)
        .map_err(|e| io_err("backup_write", path, e))?;
    f.sync_all().map_err(|e| io_err("backup_fsync", path, e))?;
    Ok(())
}

/// fsync 目录项。复用 IO 后端以保留 macOS `EINVAL` 视为成功的口径。
fn sync_dir(io: &dyn IoBackend, path: &Path) -> Result<(), Error> {
    io.fsync_dir(path).map_err(Error::Io)
}

// ---------------------------------------------------------------------------
// BACKUP-MANIFEST 编解码
// ---------------------------------------------------------------------------

fn encode_manifest(entries: &[ManifestEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + entries.iter().map(|e| 24 + e.0.len()).sum::<usize>());
    out.extend_from_slice(&MANIFEST_MAGIC.to_le_bytes());
    out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, kind, size, crc) in entries {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(*kind);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
    }
    out
}

/// 解析游标：越界一律报 `Corrupt`，绝不 panic（备份文件来自外部，必须当敌意输入）。
struct Cursor<'a> {
    b: &'a [u8],
    off: usize,
}

impl<'a> Cursor<'a> {
    fn new(b: &'a [u8]) -> Self {
        Cursor { b, off: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .off
            .checked_add(n)
            .ok_or_else(|| corrupt("备份清单长度溢出"))?;
        if end > self.b.len() {
            return Err(corrupt(format!(
                "备份清单被截断：需要 {n} 字节，剩余 {}",
                self.b.len().saturating_sub(self.off)
            )));
        }
        let s = &self.b[self.off..end];
        self.off = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

fn parse_manifest(bytes: &[u8]) -> Result<Vec<ManifestEntry>, Error> {
    let mut c = Cursor::new(bytes);
    if c.u32()? != MANIFEST_MAGIC {
        return Err(corrupt("BACKUP-MANIFEST magic 不匹配"));
    }
    let v = c.u16()?;
    if v > MANIFEST_VERSION {
        return Err(Error::FormatUnsupported(format!(
            "BACKUP-MANIFEST 版本 {v} 高于本引擎支持的 {MANIFEST_VERSION}"
        )));
    }
    let n = c.u32()? as usize;
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let name_len = c.u16()? as usize;
        let name = String::from_utf8(c.take(name_len)?.to_vec())
            .map_err(|_| corrupt("BACKUP-MANIFEST 文件名不是合法 UTF-8"))?;
        check_file_name(&name)?;
        let kind = c.u8()?;
        if kind > KIND_WAL {
            return Err(corrupt(format!("BACKUP-MANIFEST 未知文件类别 {kind}")));
        }
        let size = c.u64()?;
        let crc = c.u32()?;
        out.push((name, kind, size, crc));
    }
    Ok(out)
}

/// 文件名白名单：拒绝路径分隔符与 `..`，防止恢复时写到目标目录外。
fn check_file_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(corrupt(format!("备份中的文件名非法：{name:?}")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 目录式备份
// ---------------------------------------------------------------------------

/// 目录式备份：`dst/ebony-<seqno>/`。
///
/// 步骤（任何一步失败都只留下 `dst/.partial`，不会产生"半份可用备份"）：
/// 1. `dst` 不存在则创建；
/// 2. 写 `dst/.partial/`：`CURRENT` + `MANIFEST` + 全部引用 SST + 全部 vLog 段
///    + `BACKUP-MANIFEST`；
/// 3. `fsync(partial)` → `rename(partial → dst/ebony-<seqno>)` → `fsync(dst)`。
pub fn write_dir_backup(
    io: &dyn IoBackend,
    dir: &Path,
    manifest_number: u64,
    version: &Version,
    seqno: u64,
    dst: &Path,
) -> Result<BackupReport, Error> {
    let start = Instant::now();
    let entries = collect(io, dir, manifest_number, version)?;
    fs::create_dir_all(dst).map_err(|e| io_err("backup_mkdir", dst, e))?;

    let final_dir = dst.join(format!("ebony-{seqno}"));
    if final_dir.exists() {
        return Err(Error::InvalidOptions(format!(
            "备份目标已存在：{}",
            final_dir.display()
        )));
    }
    let partial = dst.join(".partial");
    if partial.exists() {
        fs::remove_dir_all(&partial).map_err(|e| io_err("backup_cleanup", &partial, e))?;
    }
    fs::create_dir(&partial).map_err(|e| io_err("backup_mkdir", &partial, e))?;

    let mut report = BackupReport {
        seqno,
        ..BackupReport::default()
    };
    let mut manifest_entries: Vec<ManifestEntry> = Vec::with_capacity(entries.len());

    for e in &entries {
        let src = dir.join(&e.name);
        let out = partial.join(&e.name);
        // SST 优先硬链接；vLog / manifest 必须物理拷贝（见模块注释）。
        let linked = e.kind == KIND_SST && fs::hard_link(&src, &out).is_ok();
        let (size, crc) = if linked {
            report.bytes_linked += e.size;
            (e.size, crc_of(io, &src)?)
        } else {
            let (s, c) = copy_with_crc(io, &src, &out)?;
            report.bytes_copied += s;
            (s, c)
        };
        report.files += 1;
        manifest_entries.push((e.name.clone(), e.kind, size, crc));
    }

    let mb = encode_manifest(&manifest_entries);
    write_file_sync(&partial.join(BACKUP_MANIFEST), &mb)?;
    report.files += 1;

    sync_dir(&SyncIo::new(), &partial)?;
    fs::rename(&partial, &final_dir).map_err(|e| io_err("backup_rename", &final_dir, e))?;
    sync_dir(&SyncIo::new(), dst)?;

    report.blocked_writes_us = start.elapsed().as_micros() as u64;
    Ok(report)
}

// ---------------------------------------------------------------------------
// 流式备份
// ---------------------------------------------------------------------------

fn write_all<W: Write + ?Sized>(w: &mut W, b: &[u8]) -> Result<(), Error> {
    w.write_all(b)
        .map_err(|e| io_err("backup_write", Path::new("<stream>"), e))
}

fn write_file_to<W: Write + ?Sized>(
    io: &dyn IoBackend,
    w: &mut W,
    path: &Path,
    len: u64,
) -> Result<(), Error> {
    let mut chunks = FileChunks::open(io, path)?.with_len(len);
    pump(|| chunks.next(), |b| write_all(w, b))?;
    Ok(())
}

/// 流式备份到任意 `Write`：`EBONY-BACKUP v1` 容器。
pub fn write_stream_backup<W: Write + ?Sized>(
    io: &dyn IoBackend,
    dir: &Path,
    manifest_number: u64,
    version: &Version,
    seqno: u64,
    w: &mut W,
) -> Result<BackupReport, Error> {
    let start = Instant::now();
    let entries = collect(io, dir, manifest_number, version)?;

    write_all(w, &BACKUP_MAGIC.to_le_bytes())?;
    write_all(w, &BACKUP_CONTAINER_VERSION.to_le_bytes())?;
    write_all(w, &0u16.to_le_bytes())?; // flags 保留
    write_all(w, &seqno.to_le_bytes())?;
    write_all(w, &(entries.len() as u32).to_le_bytes())?;

    let mut report = BackupReport {
        seqno,
        ..BackupReport::default()
    };
    let mut manifest_entries: Vec<ManifestEntry> = Vec::with_capacity(entries.len());
    for e in &entries {
        let src = dir.join(&e.name);
        // 容器布局是「文件头（含 crc）在前、payload 在后」，而 `W` 只承诺
        // `Write`（管道 / socket 不可 seek）⇒ 无法边拷边回填 crc，只能先读一遍
        // 算 crc、再读一遍写 payload。这是流式容器的固有代价，不是漏优化；
        // 目录式备份没有这个问题（硬链接后单独回读一次算 crc）。
        let crc = crc_of(io, &src)?;
        write_all(w, &(e.name.len() as u16).to_le_bytes())?;
        write_all(w, e.name.as_bytes())?;
        write_all(w, &[e.kind])?;
        write_all(w, &e.size.to_le_bytes())?;
        write_all(w, &crc.to_le_bytes())?;
        write_file_to(io, w, &src, e.size)?;
        report.files += 1;
        report.bytes_copied += e.size;
        manifest_entries.push((e.name.clone(), e.kind, e.size, crc));
    }

    let mb = encode_manifest(&manifest_entries);
    write_all(w, &(mb.len() as u32).to_le_bytes())?;
    write_all(w, &mb)?;
    write_all(w, &crate::types::coding::crc32c(&mb).to_le_bytes())?;
    w.flush()
        .map_err(|e| io_err("backup_flush", Path::new("<stream>"), e))?;

    report.blocked_writes_us = start.elapsed().as_micros() as u64;
    Ok(report)
}

// ---------------------------------------------------------------------------
// 恢复
// ---------------------------------------------------------------------------

/// 恢复用的临时目录：`<parent>/.<name>.partial`。
///
/// 放在目标**同目录**而非目标内部：只有最后一步 rename 才让目标出现，
/// 中途 kill -9 时 `open(dst)` 必然报"库不存在"，不会读到一个半成品库。
fn partial_path(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "ebony-restore".to_string());
    dst.with_file_name(format!(".{name}.partial"))
}

fn prepare_partial(dst: &Path) -> Result<PathBuf, Error> {
    if dst.exists() {
        let md = fs::metadata(dst).map_err(|e| io_err("restore_stat", dst, e))?;
        if !md.is_dir() {
            return Err(Error::InvalidOptions(format!(
                "恢复目标不是目录：{}",
                dst.display()
            )));
        }
        let empty = fs::read_dir(dst)
            .map_err(|e| io_err("restore_readdir", dst, e))?
            .next()
            .is_none();
        if !empty {
            return Err(Error::InvalidOptions(format!(
                "恢复目标非空：{}",
                dst.display()
            )));
        }
        // 空目录直接删掉，最后用 rename 原子生成。
        fs::remove_dir(dst).map_err(|e| io_err("restore_rmdir", dst, e))?;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err("restore_mkdir", parent, e))?;
    }
    let partial = partial_path(dst);
    if partial.exists() {
        fs::remove_dir_all(&partial).map_err(|e| io_err("restore_cleanup", &partial, e))?;
    }
    fs::create_dir(&partial).map_err(|e| io_err("restore_mkdir", &partial, e))?;
    Ok(partial)
}

fn finish_restore(io: &dyn IoBackend, dst: &Path, partial: &Path) -> Result<(), Error> {
    sync_dir(io, partial)?;
    fs::rename(partial, dst).map_err(|e| io_err("restore_rename", dst, e))?;
    if let Some(parent) = dst.parent() {
        sync_dir(io, parent)?;
    }
    Ok(())
}

/// 从目录式备份恢复：校验 `BACKUP-MANIFEST` 的 size + crc 后才落盘。
pub fn restore_from_dir(
    io: &dyn IoBackend,
    src: &Path,
    dst: &Path,
) -> Result<RestoreReport, Error> {
    // 备份**源**永远是真实目录（恢复的目标也是真实目录），因此这里显式用
    // `SyncIo` 读源；`io` 只用于目标侧的目录 fsync。
    let src_io = SyncIo::new();
    let mb_path = src.join(BACKUP_MANIFEST);
    let mb = fs::read(&mb_path).map_err(|e| io_err("restore_read", &mb_path, e))?;
    let entries = parse_manifest(&mb)?;

    // 第一步：**先校验全部 crc**，避免把半份/被改动的备份落成"能打开的库"。
    for (name, kind, size, crc) in &entries {
        let p = src.join(name);
        let md = fs::metadata(&p).map_err(|e| io_err("restore_stat", &p, e))?;
        if md.len() != *size {
            return Err(corrupt(format!(
                "备份文件 {name} 长度不符：清单 {size}，实际 {}",
                md.len()
            )));
        }
        if crc_of(&src_io, &p)? != *crc {
            return Err(corrupt(format!(
                "备份文件 {name} crc32c 不匹配（备份已损坏或源库段被改写；kind={kind}）"
            )));
        }
    }

    let partial = prepare_partial(dst)?;
    let mut report = RestoreReport::default();
    for (name, _kind, _size, crc) in &entries {
        let (n, got) = copy_with_crc(&src_io, &src.join(name), &partial.join(name))?;
        if got != *crc {
            return Err(corrupt(format!("恢复 {name} 时源文件被改动（crc 不匹配）")));
        }
        report.files += 1;
        report.bytes += n;
    }
    finish_restore(io, dst, &partial)?;
    Ok(report)
}

fn read_exact_or_corrupt<R: Read + ?Sized>(
    r: &mut R,
    n: usize,
    what: &str,
) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    while got < n {
        let k = r
            .read(&mut buf[got..])
            .map_err(|e| io_err("restore_read", Path::new("<stream>"), e))?;
        if k == 0 {
            return Err(corrupt(format!(
                "备份流被截断：{what} 需要 {n} 字节，只读到 {got}"
            )));
        }
        got += k;
    }
    Ok(buf)
}

fn read_u16<R: Read + ?Sized>(r: &mut R, what: &str) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(
        read_exact_or_corrupt(r, 2, what)?.try_into().unwrap(),
    ))
}
fn read_u32<R: Read + ?Sized>(r: &mut R, what: &str) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(
        read_exact_or_corrupt(r, 4, what)?.try_into().unwrap(),
    ))
}
fn read_u64<R: Read + ?Sized>(r: &mut R, what: &str) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(
        read_exact_or_corrupt(r, 8, what)?.try_into().unwrap(),
    ))
}

/// 从 `EBONY-BACKUP v1` 流恢复。全部文件 crc 通过后才 rename 成 `dst`。
pub fn restore_from_reader<R: Read + ?Sized>(
    io: &dyn IoBackend,
    r: &mut R,
    dst: &Path,
) -> Result<RestoreReport, Error> {
    let magic = read_u32(r, "magic")?;
    if magic != BACKUP_MAGIC {
        return Err(corrupt(format!(
            "不是 EBONY-BACKUP 流：magic 0x{magic:08x}"
        )));
    }
    let ver = read_u16(r, "version")?;
    if ver > BACKUP_CONTAINER_VERSION {
        return Err(Error::FormatUnsupported(format!(
            "EBONY-BACKUP 容器版本 {ver} 高于本引擎支持的 {BACKUP_CONTAINER_VERSION}"
        )));
    }
    let _flags = read_u16(r, "flags")?;
    let _seqno = read_u64(r, "seqno")?;
    let count = read_u32(r, "file_count")? as usize;

    let partial = prepare_partial(dst)?;
    let mut report = RestoreReport::default();
    let mut seen: Vec<(String, u8, u64, u32)> = Vec::with_capacity(count.min(1 << 20));

    for _ in 0..count {
        let name_len = read_u16(r, "name_len")? as usize;
        let name = String::from_utf8(read_exact_or_corrupt(r, name_len, "name")?)
            .map_err(|_| corrupt("备份流中的文件名不是合法 UTF-8"))?;
        check_file_name(&name)?;
        let kind = read_exact_or_corrupt(r, 1, "kind")?[0];
        if kind > KIND_WAL {
            return Err(corrupt(format!("备份流中的未知文件类别 {kind}")));
        }
        let size = read_u64(r, "file_len")?;
        let crc = read_u32(r, "file_crc")?;

        // 边写边算 crc：内存占用是块大小，与文件大小无关。
        let out_path = partial.join(&name);
        let mut f =
            fs::File::create(&out_path).map_err(|e| io_err("restore_create", &out_path, e))?;
        let mut buf = vec![0u8; CHUNK];
        let mut left = size;
        let (_, got_crc) = pump(
            || {
                if left == 0 {
                    return Ok(None);
                }
                let want = left.min(CHUNK as u64) as usize;
                let n = r
                    .read(&mut buf[..want])
                    .map_err(|e| io_err("restore_read", Path::new("<stream>"), e))?;
                if n == 0 {
                    return Err(corrupt(format!("备份流在文件 {name} 中途结束")));
                }
                left -= n as u64;
                Ok(Some(buf[..n].to_vec()))
            },
            |b| {
                f.write_all(b)
                    .map_err(|e| io_err("restore_write", &out_path, e))
            },
        )?;
        f.sync_all()
            .map_err(|e| io_err("restore_fsync", &out_path, e))?;
        if got_crc != crc {
            return Err(corrupt(format!(
                "备份流中 {name} 的 crc32c 不匹配：清单 {crc:#x}，实际 {got_crc:#x}"
            )));
        }
        report.files += 1;
        report.bytes += size;
        seen.push((name, kind, size, crc));
    }

    // 尾部清单块：既自校验，也与逐文件记录交叉核对。
    let mb_len = read_u32(r, "manifest_len")? as usize;
    let mb = read_exact_or_corrupt(r, mb_len, "manifest")?;
    let mb_crc = read_u32(r, "manifest_crc")?;
    if crate::types::coding::crc32c(&mb) != mb_crc {
        return Err(corrupt("备份流的 BACKUP-MANIFEST 块 crc32c 不匹配"));
    }
    let listed = parse_manifest(&mb)?;
    if listed.len() != seen.len() {
        return Err(corrupt(format!(
            "备份流自相矛盾：文件数 {}，清单 {}",
            seen.len(),
            listed.len()
        )));
    }
    for (a, b) in listed.iter().zip(seen.iter()) {
        if a != b {
            return Err(corrupt(format!("备份流自相矛盾：{} vs {}", a.0, b.0)));
        }
    }

    finish_restore(io, dst, &partial)?;
    Ok(report)
}
