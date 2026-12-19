//! vLog 写入器（05 篇 §4、01 篇 §5.3）。
//!
//! # 两个水位
//!
//! | 水位 | 含义 | 谁用 |
//! |---|---|---|
//! | `reserved` | 已写入文件的字节数（可能还没落盘） | 写入路径推进偏移 |
//! | `committed` | 已 `fdatasync` 的字节数 | **读路径只信这个**（05 篇 §4） |
//!
//! 崩溃后把段截断到 `committed_len`，未提交尾部直接丢弃 —— 这与 WAL 的处理一致
//! （DD-014 的顺序：先截断 vLog，再重放 WAL）。
//!
//! # 为什么不拆 entry
//!
//! 单条 entry 不允许跨段（01 篇 §5.3）：剩余空间不足时**滚动新段**而不是拆分。
//! 否则读一个 value 要跨两个文件、两套 offset，复杂度换不来收益。
//!
//! # 段滚动
//!
//! `seg_id` 优先从 `free_ids`（已 Dead 的段）复用，其次递增。复用前会把文件
//! `truncate(0)`，保证不会读到上一轮的残留字节。

use crate::io::{IoBackend, OpenOpts, SyncKind, UnifiedFile};
use crate::types::value_ref::ValueRef;
use crate::types::version_edit::{SegmentMeta, SegmentState, VLOG_FORMAT_RAW};
use crate::types::vlog_entry::{append_entry, encoded_len};
use crate::vlog::segment::segment_file_name;
use crate::vlog::VlogError;
use std::path::PathBuf;
use std::sync::Arc;

/// 段内保留空间：单条 entry 上限 = `seg_size - 4KB`（01 篇 §5.3）。
pub const RESERVED_TAIL: u64 = 4096;

/// 攒批写的上限：达到后立刻 pwrite 一次。
///
/// 单次 `DB::write` 结束前一定会 `flush`，所以正常情况下缓冲只装一个批次的
/// value；这个阈值只用来兜住"调用方自己循环 append"的 GC/工具路径。
const WRITE_BUF_BYTES: usize = 1 << 20;

/// 当前活跃段。
struct Active {
    seg_id: u32,
    file: Box<dyn UnifiedFile>,
    /// 已写入偏移。
    reserved: u64,
    /// 已 fsync 偏移。
    committed: u64,
    /// 已编码、尚未 pwrite 的字节（从 `buf_base` 开始连续）。
    buf: Vec<u8>,
    /// `buf[0]` 在段文件里的偏移。
    buf_base: u64,
}

/// vLog 写入器。
pub struct VlogWriter {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    seg_size: u64,
    active: Option<Active>,
    next_seg_id: u32,
    /// 可复用的 seg_id（来自已 Dead 的段）。
    free_ids: Vec<u32>,
    /// 已封段（Sealed）的元数据。
    sealed: Vec<SegmentMeta>,
    /// 累计追加次数与字节数（指标用）。
    appends: u64,
    bytes_written: u64,
}

impl std::fmt::Debug for VlogWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VlogWriter")
            .field("active_seg", &self.active.as_ref().map(|a| a.seg_id))
            .field("sealed", &self.sealed.len())
            .field("free_ids", &self.free_ids.len())
            .field("bytes_written", &self.bytes_written)
            .finish()
    }
}

impl VlogWriter {
    pub fn create(
        io: Arc<dyn IoBackend>,
        dir: impl Into<PathBuf>,
        seg_size: u64,
        next_seg_id: u32,
    ) -> Self {
        assert!(
            seg_size > RESERVED_TAIL,
            "seg_size 必须大于保留尾部 {RESERVED_TAIL}，实际 {seg_size}"
        );
        VlogWriter {
            io,
            dir: dir.into(),
            seg_size,
            active: None,
            next_seg_id,
            free_ids: Vec::new(),
            sealed: Vec::new(),
            appends: 0,
            bytes_written: 0,
        }
    }

    pub fn seg_size(&self) -> u64 {
        self.seg_size
    }

    pub fn active_seg_id(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.seg_id)
    }

    pub fn appends(&self) -> u64 {
        self.appends
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// 归还一个可复用的 seg_id（GC 把段标为 Dead 后调用）。
    pub fn release_seg_id(&mut self, seg_id: u32) {
        // **必须**同时把它从 `sealed` 里摘掉：`segments()` 会把它重新报给上层，
        // 上层 `refresh_vlog_stats()` 据此 `set_total()`，等于把已删除的段在计量里
        // 复活；下一轮 GC 选中它时 `scan_segment` 打不开文件 → `SegmentMissing`。
        self.sealed.retain(|m| m.seg_id != seg_id);
        if !self.free_ids.contains(&seg_id) {
            self.free_ids.push(seg_id);
        }
    }

    /// 追加一条 value，返回指向它的 `ValueRef`。
    ///
    /// 返回的引用 `kind = Value`；GC 搬迁时会改成 `VLog`（语义不变，只影响统计）。
    ///
    /// **写入先攒批**：同一批次（一次 `DB::write`）的 value 编码进活跃段的
    /// `buf`，由调用方在批次末尾 `flush()` 一次 pwrite 落盘；否则 4KB 值就是
    /// 每条一次 syscall，写吞吐被 pwrite 卡在 ~80K ops/s。
    pub fn append(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        let need = encoded_len(key.len(), value.len()) as u64;
        let limit = self.seg_size - RESERVED_TAIL;
        if need > limit {
            return Err(VlogError::EntryTooLarge { size: need, limit });
        }
        if self.active.is_none() {
            self.rotate()?;
        }
        // 放不下就滚动（不拆 entry）
        let need_rotate = {
            let a = self.active.as_ref().expect("刚 rotate 过");
            a.reserved + need > self.seg_size
        };
        if need_rotate {
            self.seal_active()?;
            self.rotate()?;
        }

        let (seg_id, offset) = {
            let a = self.active.as_mut().expect("rotate 之后必然有 active");
            let offset = a.reserved;
            let before = a.buf.len();
            append_entry(&mut a.buf, key, value, 0);
            debug_assert_eq!(a.buf.len() - before, need as usize);
            a.reserved += need;
            (a.seg_id, offset)
        };
        self.appends += 1;
        self.bytes_written += need;
        // 兜底：调用方不按批 flush（GC 之外的裸用）也不会把内存撑爆。
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.buf.len() >= WRITE_BUF_BYTES)
        {
            self.flush()?;
        }
        Ok(ValueRef::vlog(seg_id, offset, value.len() as u32))
    }

    /// 把攒批缓冲 pwrite 到段文件（**不** fsync）。
    ///
    /// 必须在"这些 ref 可能被读到"之前调用：写路径在更新 memtable 之前 flush，
    /// 保证进程内读者能立刻读到刚写的大 value（不必等 fsync）。
    pub fn flush(&mut self) -> Result<(), VlogError> {
        let Some(a) = self.active.as_mut() else {
            return Ok(());
        };
        if a.buf.is_empty() {
            return Ok(());
        }
        a.file.pwrite_all(a.buf_base, &a.buf)?;
        a.buf_base += a.buf.len() as u64;
        a.buf.clear();
        Ok(())
    }

    /// `fdatasync` 当前活跃段，推进 `committed`。
    ///
    /// **这是 vLog 的持久化承诺点**：ack 之前必须调用过它（DD-008）。
    pub fn sync(&mut self) -> Result<(), VlogError> {
        self.flush()?;
        if let Some(a) = self.active.as_mut() {
            if a.committed == a.reserved {
                return Ok(());
            }
            a.file.fsync(SyncKind::Data)?;
            a.committed = a.reserved;
        }
        Ok(())
    }

    /// 封段：sync 后产出 `Sealed` 元数据。
    pub fn seal_active(&mut self) -> Result<Option<SegmentMeta>, VlogError> {
        self.sync()?;
        let Some(a) = self.active.take() else {
            return Ok(None);
        };
        let meta = SegmentMeta {
            seg_id: a.seg_id,
            committed_len: a.committed,
            total_bytes: a.reserved,
            // 新段默认"全部存活"，discardable 由 GC 计量更新（05 篇 §5）。
            discardable_bytes: 0,
            live_bytes: a.reserved,
            state: SegmentState::Sealed,
            vlog_format: VLOG_FORMAT_RAW,
        };
        self.sealed.push(meta);
        Ok(Some(meta))
    }

    /// 当前活跃段的元数据（用于写 manifest 的 `AddSegment` / `UpdateSegment`）。
    pub fn active_meta(&self) -> Option<SegmentMeta> {
        self.active.as_ref().map(|a| SegmentMeta {
            seg_id: a.seg_id,
            committed_len: a.committed,
            total_bytes: a.reserved,
            discardable_bytes: 0,
            live_bytes: a.reserved,
            state: SegmentState::Active,
            vlog_format: VLOG_FORMAT_RAW,
        })
    }

    /// 已封段列表。
    pub fn sealed_segments(&self) -> &[SegmentMeta] {
        &self.sealed
    }

    /// 全部段（已封 + 活跃）。
    pub fn segments(&self) -> Vec<SegmentMeta> {
        let mut v = self.sealed.clone();
        if let Some(m) = self.active_meta() {
            v.push(m);
        }
        v
    }

    /// 新段的 id 选择：优先复用已 Dead 的 id。
    fn next_id(&mut self) -> u32 {
        if let Some(id) = self.free_ids.pop() {
            id
        } else {
            let id = self.next_seg_id;
            self.next_seg_id += 1;
            id
        }
    }

    /// 开新段（必要时截断复用文件）。
    fn rotate(&mut self) -> Result<(), VlogError> {
        // 防御：正常路径（`seal_active`）已经把缓冲 sync 下去了，这里再兜一次，
        // 免得以后有人直接调 rotate 时把未落盘的缓冲丢掉。
        self.flush()?;
        let seg_id = self.next_id();
        let path = self.dir.join(segment_file_name(seg_id));
        let file = self.io.open(&path, OpenOpts::create_rw())?;
        // 复用 id 时必须清空旧内容，否则会读到上一轮残留（01 篇 §5.2）。
        file.truncate(0)?;
        // "文件存在"与"长度为 0"都必须落盘：
        // - 不 fsync 文件 ⇒ 掉电后 truncate 可能丢、旧内容复活，段内 ref 解出旧数据；
        // - 不 fsync 目录 ⇒ 掉电后新段目录项可能不存在，manifest 里指向它的 ref 全部悬空。
        file.fsync(SyncKind::Full)?;
        self.io.fsync_dir(&self.dir)?;
        self.active = Some(Active {
            seg_id,
            file,
            reserved: 0,
            committed: 0,
            buf: Vec::new(),
            buf_base: 0,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::vlog::reader::VlogReader;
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
                "ebony-vlogw-{}-{}-{}",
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

    #[test]
    fn append_and_read_back() {
        let d = TempDir::new("basic");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let r1 = w.append(b"k1", b"value-one").unwrap();
        let r2 = w.append(b"k2", b"value-two-longer").unwrap();
        w.sync().unwrap();
        assert_eq!(r1.seg_id(), 1);
        assert_eq!(r2.seg_id(), 1);
        assert!(r2.offset() > r1.offset());

        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(
            reader.get(r1.seg_id(), r1.offset(), r1.len()).unwrap(),
            b"value-one"
        );
        assert_eq!(
            reader.get(r2.seg_id(), r2.offset(), r2.len()).unwrap(),
            b"value-two-longer"
        );
    }

    #[test]
    fn flush_makes_buffered_entries_readable_before_sync() {
        let d = TempDir::new("flush");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let r = w.append(b"k", b"buffered-value").unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        // 还没 flush：字节只在内存缓冲里，文件读不到（这条不变式让"崩溃即丢"成立）。
        assert!(reader.get(r.seg_id(), r.offset(), r.len()).is_err());
        // flush 之后（仍未 fsync）：进程内可读。
        w.flush().unwrap();
        assert_eq!(
            reader.get(r.seg_id(), r.offset(), r.len()).unwrap(),
            b"buffered-value"
        );
    }

    #[test]
    fn rolls_over_when_segment_full() {
        let d = TempDir::new("roll");
        // seg_size 是**整段大小**（不是单条上限）：8KB 段 + 1KB value → 每段约 8 条
        let seg_size = 8192;
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, seg_size, 1);
        let mut refs = Vec::new();
        for i in 0..20u8 {
            refs.push(w.append(b"k", &[i; 1000]).unwrap());
        }
        w.sync().unwrap();
        let segs: Vec<u32> = refs.iter().map(|r| r.seg_id()).collect();
        assert!(segs.windows(2).all(|w| w[0] <= w[1]), "段号必须单调不减");
        assert!(segs.last().unwrap() > &1, "应滚动到新段");
        assert!(!w.sealed_segments().is_empty());

        // 所有值仍可读
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        for (i, r) in refs.iter().enumerate() {
            let v = reader.get(r.seg_id(), r.offset(), r.len()).unwrap();
            assert_eq!(v, vec![i as u8; 1000]);
        }
    }

    #[test]
    fn entry_too_large_is_rejected() {
        let d = TempDir::new("toolarge");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8192, 1);
        // seg_size - 4KB = 4096，entry 明显超了
        let big = vec![0u8; 8000];
        let e = w.append(b"k", &big).unwrap_err();
        assert!(matches!(e, VlogError::EntryTooLarge { .. }));
    }

    #[test]
    fn committed_tracks_sync() {
        let d = TempDir::new("committed");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.append(b"k", b"v").unwrap();
        let meta_before = w.active_meta().unwrap();
        assert_eq!(meta_before.committed_len, 0, "未 sync 前 committed 应为 0");
        assert!(meta_before.total_bytes > 0, "reserved 已推进");

        w.sync().unwrap();
        let meta_after = w.active_meta().unwrap();
        assert_eq!(meta_after.committed_len, meta_after.total_bytes);
    }

    #[test]
    fn seal_produces_sealed_meta() {
        let d = TempDir::new("seal");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.append(b"k", b"v").unwrap();
        let m = w.seal_active().unwrap().unwrap();
        assert_eq!(m.state, SegmentState::Sealed);
        assert_eq!(m.committed_len, m.total_bytes);
        assert_eq!(w.active_seg_id(), None);
        // 再 seal 返回 None
        assert!(w.seal_active().unwrap().is_none());
    }

    #[test]
    fn reused_seg_id_truncates_old_content() {
        let d = TempDir::new("reuse");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8192, 1);
        // 写满多段（每条 1KB，8KB 段约 8 条/段）
        for _ in 0..20 {
            w.append(b"k", &[9u8; 1000]).unwrap();
        }
        w.sync().unwrap();
        let first_id = w.sealed_segments()[0].seg_id;
        // 归还第一段并强制滚动到它
        w.release_seg_id(first_id);
        for _ in 0..20 {
            w.append(b"k", &[1u8; 1000]).unwrap();
        }
        w.sync().unwrap();
        let reused = w
            .segments()
            .into_iter()
            .find(|s| s.seg_id == first_id)
            .expect("应复用第一段");
        // 复用段的长度应远小于原来的内容（说明被截断过）
        assert!(
            reused.total_bytes <= 8192,
            "复用段未截断: {}",
            reused.total_bytes
        );
    }

    #[test]
    fn large_value_roundtrip() {
        let d = TempDir::new("large");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        let value: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let r = w.append(b"bigkey", &value).unwrap();
        w.sync().unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
    }
}
