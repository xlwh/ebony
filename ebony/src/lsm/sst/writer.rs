//! SST 写出（01 篇 §6、§6.8 的写出语义）。
//!
//! 文件布局：
//!
//! ```text
//! +0        header (8B) + 补齐到 4KB
//! +4K       data block 0（每块补齐到 4KB）
//!           ...
//!           index block
//!           bloom block
//!           meta block
//! 末尾 64B  footer
//! ```
//!
//! 写出纪律（01 篇 §6.8，**崩溃安全的关键**）：
//!
//! 1. 全部写到 `<sst_id>.sst.tmp`；
//! 2. `fdatasync`；
//! 3. `rename` 成 `<sst_id>.sst`；
//! 4. `fsync(dir)`；
//! 5. **之后**才允许在 manifest edit 里引用它（06 篇）。
//!
//! 任何一步失败都留下 `.tmp`，由启动清理删除；已存在的旧文件不受影响。

use super::{SstError, SstInfo, SstWriteOptions};
use crate::io::{CrashPoint, IoBackend, OpenOpts, SyncKind, UnifiedFile};
use crate::types::sst_block::{wrap_raw_block, BlockBuilder, BLOCK_TYPE_BLOOM, BLOCK_TYPE_META};
use crate::types::sst_index::IndexBuilder;
use crate::types::sst_meta::{BlockHandle, FileCounts, Footer, MetaBlock, SegLive};
use crate::types::{bloom::BloomBuilder, FORMAT_VERSION};
use crate::types::{RefKind, ValueRef};
use std::path::{Path, PathBuf};

/// 4KB 对齐粒度（block 起点与文件补齐）。
use crate::types::sst_meta::SST_BLOCK_ALIGN as BLOCK_ALIGN;

/// 魔数 `"EBNY"`。
const SST_MAGIC: u32 = 0x4542_4E59;

/// 写出器。
pub struct SstWriter<'a> {
    io: &'a dyn IoBackend,
    file: Box<dyn UnifiedFile>,
    tmp_path: PathBuf,
    final_path: PathBuf,
    sst_id: u64,
    opts: SstWriteOptions,
    /// 已写入的物理字节数（含 4KB 补齐），也是下一次写入的偏移。
    physical: u64,
    data: BlockBuilder,
    index: IndexBuilder,
    bloom: BloomBuilder,
    /// 当前 data block 里最后一条 key（作为 index 的 key）。
    block_last_key: Vec<u8>,
    /// 上一个加入的 user_key（顺序校验）。
    prev_key: Vec<u8>,
    /// 上一个加入的 entry seqno（同 key 多版本必须严格递减，DD-130）。
    prev_seqno: u64,
    smallest: Vec<u8>,
    largest: Vec<u8>,
    seqno_min: u64,
    seqno_max: u64,
    entry_count: u64,
    deleted_count: u64,
    inline_bytes: u64,
    vlog_refs: std::collections::BTreeMap<u32, (u64, u32)>,
    finished: bool,
}

impl std::fmt::Debug for SstWriter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SstWriter")
            .field("sst_id", &self.sst_id)
            .field("physical", &self.physical)
            .field("entry_count", &self.entry_count)
            .finish()
    }
}

impl<'a> SstWriter<'a> {
    /// 创建临时文件并写入 header。
    pub fn create(
        io: &'a dyn IoBackend,
        dir: &Path,
        sst_id: u64,
        opts: SstWriteOptions,
    ) -> Result<Self, SstError> {
        let tmp_path = dir.join(format!("{sst_id:08}.sst.tmp"));
        let final_path = dir.join(format!("{sst_id:08}.sst"));
        let file = io.open(&tmp_path, OpenOpts::create_rw())?;
        let mut w = SstWriter {
            io,
            file,
            tmp_path,
            final_path,
            sst_id,
            opts,
            physical: 0,
            data: BlockBuilder::with_capacity_and_seqno(opts.block_bytes),
            index: IndexBuilder::new_with_seqno(),
            bloom: BloomBuilder::new(opts.bloom_bits_per_key),
            block_last_key: Vec::new(),
            prev_key: Vec::new(),
            prev_seqno: 0,
            smallest: Vec::new(),
            largest: Vec::new(),
            seqno_min: u64::MAX,
            seqno_max: 0,
            entry_count: 0,
            deleted_count: 0,
            inline_bytes: 0,
            vlog_refs: std::collections::BTreeMap::new(),
            finished: false,
        };
        w.write_header()?;
        Ok(w)
    }

    pub fn sst_id(&self) -> u64 {
        self.sst_id
    }

    pub fn entry_count(&self) -> u64 {
        self.entry_count
    }

    /// 当前文件大小（含补齐）。
    pub fn current_size(&self) -> u64 {
        self.physical
    }

    /// 追加一条记录。
    ///
    /// `user_key` 必须**非递减**（DD-015 + DD-130）：v2 允许同一 user_key 携带多个
    /// 版本，但同 key 的 seqno 必须**严格递减**（新版本在前）。
    pub fn add(
        &mut self,
        user_key: &[u8],
        value_ref: ValueRef,
        inline: Option<&[u8]>,
        seqno: u64,
    ) -> Result<(), SstError> {
        assert!(!self.finished, "writer 已 finish");
        let same_key = self.entry_count > 0 && self.prev_key.as_slice() == user_key;
        if self.entry_count > 0 {
            assert!(
                self.prev_key.as_slice() <= user_key,
                "SST 内 user_key 必须非递减"
            );
            if same_key {
                assert!(seqno < self.prev_seqno, "同 key 的 seqno 必须严格递减");
            }
        }
        // 封块判定：加上这条会超过目标大小（单条超大时独占一块）。
        //
        // 只在 **key 边界**封块：同一 user_key 的全部版本必须落在同一个 data block，
        // 否则 index 里会出现重复的 last_key（查找退化），且 `Block::get_value`
        // 只看一个块就再也找不到更老的版本。
        let inline_len = inline.map_or(0, |v| v.len());
        if !same_key
            && !self.data.is_empty()
            && self.data.entries_len()
                + self
                    .data
                    .estimated_add_size_with_seqno(user_key, inline_len, seqno)
                > self.opts.block_bytes
        {
            self.flush_data_block()?;
        }

        self.data
            .add_with_seqno(user_key, &value_ref, inline, seqno);
        self.bloom.add(user_key);
        self.block_last_key.clear();
        self.block_last_key.extend_from_slice(user_key);

        if self.entry_count == 0 {
            self.smallest.extend_from_slice(user_key);
        }
        self.largest.clear();
        self.largest.extend_from_slice(user_key);
        self.prev_key.clear();
        self.prev_key.extend_from_slice(user_key);
        self.prev_seqno = seqno;

        self.seqno_min = self.seqno_min.min(seqno);
        self.seqno_max = self.seqno_max.max(seqno);
        self.entry_count += 1;
        match value_ref.kind() {
            RefKind::Delete => self.deleted_count += 1,
            RefKind::Inline | RefKind::ExpireInline => {
                self.inline_bytes += u64::from(value_ref.len());
            }
            RefKind::Value | RefKind::VLog | RefKind::ExpireVLog => {
                let e = self.vlog_refs.entry(value_ref.seg_id()).or_insert((0, 0));
                e.0 += u64::from(value_ref.len());
                e.1 += 1;
            }
        }
        Ok(())
    }

    /// 收尾：写 index/bloom/meta/footer，落盘并原子改名。
    pub fn finish(mut self) -> Result<SstInfo, SstError> {
        if !self.data.is_empty() {
            self.flush_data_block()?;
        }
        // 先各自生成字节，再写块：避免 `self.write_block(self.xxx())` 的双重可变借用。
        let index_bytes = self.index_bytes();
        let index_handle = self.write_block(index_bytes, "index")?;
        let bloom_bytes = self.bloom_bytes();
        let bloom_handle = self.write_block(bloom_bytes, "bloom")?;
        let meta_bytes = self.meta_bytes();
        let meta_handle = self.write_block(meta_bytes, "meta")?;

        let footer = Footer {
            format_version: FORMAT_VERSION,
            level: self.opts.level,
            index: index_handle,
            bloom: bloom_handle,
            meta: meta_handle,
            entry_count: self.entry_count as u32,
            flags: crate::types::sst_meta::FOOTER_FLAG_ENTRIES_HAVE_SEQNO,
        };
        let fbytes = footer.encode();
        self.file.pwrite_all(self.physical, &fbytes)?;
        self.physical += fbytes.len() as u64;

        // 落盘 → 改名 → 目录同步（01 篇 §6.8）
        //
        // C4：此刻 SST 内容已写完但未 fsync —— 崩溃后 `.tmp` 是半写的，必须被清理。
        self.io.crash_point(CrashPoint::DuringFlush)?;
        // `sync=false`：只写进页缓存（`Options::flush_sync=false` 的 flush 路径）。
        // 此时调用方承诺"提交 manifest 之前补 fsync"，见 `Core::checkpoint`。
        if self.opts.sync {
            self.file.fsync(SyncKind::Data)?;
        }
        self.io.rename(&self.tmp_path, &self.final_path)?;
        // 提交前必须**确认最终文件真的存在**：rename 若被静默丢弃（F4 的注入模型）
        // 或目录项未落盘，这里就会返回错误，而不是把"幽灵文件"写进 manifest
        // —— 否则重启后会引用一个不存在的 SST（静默数据丢失）。
        if !self.io.exists(&self.final_path) {
            return Err(SstError::Corrupt(format!(
                "rename 后目标文件不存在: {}",
                self.final_path.display()
            )));
        }
        // 到这里最终文件才真正就位；在此之前任何失败都要靠 `Drop` 清掉 `.tmp`。
        self.finished = true;
        // C5：已 rename 但 manifest 未提交 —— 崩溃后是孤儿 SST，启动时被删。
        self.io.crash_point(CrashPoint::AfterSstRename)?;
        if let Some(dir) = self.final_path.parent() {
            // 目录项同样只在 `sync=true` 时落盘；`sync=false` 的那批文件由
            // checkpoint 统一 `fsync_dir`（一次覆盖全部 rename）。
            if self.opts.sync {
                self.io.fsync_dir(dir)?;
            }
        }

        Ok(SstInfo {
            sst_id: self.sst_id,
            file_size: self.physical,
            level: self.opts.level,
            // `SstWriter` 实现了 `Drop`，不能从 `self` 里移出字段；用 `take` 换出空值。
            smallest_key: std::mem::take(&mut self.smallest),
            largest_key: std::mem::take(&mut self.largest),
            seqno_min: if self.entry_count == 0 {
                0
            } else {
                self.seqno_min
            },
            seqno_max: self.seqno_max,
            entry_count: self.entry_count,
            deleted_count: self.deleted_count,
            vlog_live_bytes: self.vlog_refs.values().map(|(bytes, _)| *bytes).sum(),
        })
    }

    /// 放弃写出（删除临时文件）。
    pub fn abort(self) {
        let _ = self.io.remove(&self.tmp_path);
    }

    fn write_header(&mut self) -> Result<(), SstError> {
        let mut buf = vec![0u8; BLOCK_ALIGN];
        buf[0..4].copy_from_slice(&SST_MAGIC.to_le_bytes());
        buf[4..6].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        // 偏移 6 是 header 的 flags：bit0 = entry 携带 seqno（v2 恒置位）。
        buf[6] = crate::types::sst_meta::FOOTER_FLAG_ENTRIES_HAVE_SEQNO;
        self.file.pwrite_all(0, &buf)?;
        self.physical = BLOCK_ALIGN as u64;
        Ok(())
    }

    fn flush_data_block(&mut self) -> Result<(), SstError> {
        let block = std::mem::replace(
            &mut self.data,
            BlockBuilder::with_capacity_and_seqno(self.opts.block_bytes),
        );
        let bytes = block.finish_with(self.opts.compression, self.opts.compression_level)?;
        let handle = self.write_block(bytes, "data")?;
        let key = std::mem::take(&mut self.block_last_key);
        self.index.add(&key, handle);
        Ok(())
    }

    /// 写一个 block（含 4KB 补齐），返回其 handle（长度不含补齐）。
    fn write_block(&mut self, bytes: Vec<u8>, _what: &str) -> Result<BlockHandle, SstError> {
        let len = bytes.len();
        let handle = BlockHandle::new(self.physical, len as u32);
        // 一次写入"内容 + 补齐零"，避免两次 syscall。
        let padded = round_up(len, BLOCK_ALIGN);
        let mut buf = bytes;
        buf.resize(padded, 0);
        self.file.pwrite_all(self.physical, &buf)?;
        self.physical += padded as u64;
        Ok(handle)
    }

    fn index_bytes(&mut self) -> Vec<u8> {
        let b = std::mem::take(&mut self.index);
        b.finish()
    }

    fn bloom_bytes(&mut self) -> Vec<u8> {
        let b = std::mem::replace(&mut self.bloom, BloomBuilder::new(1));
        // 套统一 trailer，让 bloom 也受 CRC 保护（DD-057）
        wrap_raw_block(b.finish(), BLOCK_TYPE_BLOOM)
    }

    fn meta_bytes(&self) -> Vec<u8> {
        let meta = MetaBlock {
            min_key: self.smallest.clone(),
            max_key: self.largest.clone(),
            seqno_min: if self.entry_count == 0 {
                0
            } else {
                self.seqno_min
            },
            seqno_max: self.seqno_max,
            counts: FileCounts {
                puts: (self.entry_count - self.deleted_count) as u32,
                deletes: self.deleted_count as u32,
                inline_bytes: self.inline_bytes,
                ref_count: self.vlog_refs.values().map(|(_, n)| *n).sum(),
            },
            vlog_refs: self
                .vlog_refs
                .iter()
                .map(|(seg, (bytes, count))| SegLive {
                    seg_id: *seg,
                    live_bytes: *bytes,
                    live_count: *count,
                })
                .collect(),
            level_hint: Some(self.opts.level),
        };
        // 套统一 trailer，让 meta 也受 CRC 保护（DD-057）
        wrap_raw_block(meta.encode(), BLOCK_TYPE_META)
    }
}

#[inline]
fn round_up(n: usize, align: usize) -> usize {
    (n + align - 1) & !(align - 1)
}

/// **失败路径的兜底清理**：只要没有成功 finish（`finished == false`），
/// 无论是 `?` 提前返回、panic 还是调用方丢弃 writer，临时文件都会被删掉。
///
/// 没有这个守卫时，flush/compaction 失败会在库里留下 `.tmp`；虽然启动时的
/// `cleanup_dir` 会清理，但运行期反复失败会持续堆积（`flush_rollback.rs` 实测踩到）。
impl Drop for SstWriter<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.io.remove(&self.tmp_path);
        }
    }
}
