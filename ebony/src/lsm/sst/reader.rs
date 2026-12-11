//! SST 读取（01 篇 §6.7 的打开流程、07 篇的读路径）。
//!
//! 打开一次完成三件事：
//!
//! 1. 读文件末 64B → 校验 magic/version/CRC → 得到 index/bloom/meta 三个 handle；
//! 2. 读 index block 并解析成内存数组（`last_key → handle`，DD-006）；
//! 3. 读 meta block（min/max key、计数、per-seg 计量）。
//!
//! 点查顺序（07 篇 §4）：**bloom → index 的 `upper_bound` → 读一个 block → block 内
//! 二分**。bloom 判否时**一次 IO 都不做**，这是 KV 分离下点读的主要加速点。

use super::SstError;
use crate::io::{IoBackend, OpenOpts, UnifiedFile};
use crate::lsm::cache::{BlockCache, CachedBlock};
use crate::types::bloom::BloomFilter;
use crate::types::sst_block::Block;
use crate::types::sst_block::{strip_raw_block, BLOCK_TYPE_BLOOM, BLOCK_TYPE_META};
use crate::types::sst_index::{parse_index, upper_bound};
use crate::types::sst_meta::{BlockHandle, Footer, MetaBlock, FOOTER_SIZE};
use crate::types::value_ref::ValueRef;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 从 SST 读到的一条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstValue {
    /// 值引用（inline 时 `kind = Inline`，`len` 为内联长度）。
    pub value_ref: ValueRef,
    /// 内联字节；指向 vLog 时为 `None`。
    pub inline: Option<Vec<u8>>,
}

/// 只读 SST 句柄。
pub struct SstReader {
    file: Box<dyn UnifiedFile>,
    path: PathBuf,
    footer: Footer,
    index: Vec<(Vec<u8>, BlockHandle)>,
    meta: MetaBlock,
    bloom_raw: Vec<u8>,
    /// bloom 块的 CRC 是否通过（DD-057）。读侧在失败时**静默降级**为"可能存在"，
    /// 但 `ebony-inspect verify` 需要把"降级"这件事报出来，否则损坏永远不可见。
    bloom_verified: bool,
    size: u64,
    /// 文件编号（block cache 的键）；直接 `open` 时为 0（表示不进缓存）。
    sst_id: u64,
    /// 可选的 block cache；`None` 表示不走缓存（compaction、verify 等顺序读）。
    cache: Option<Arc<BlockCache>>,
}

impl std::fmt::Debug for SstReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SstReader")
            .field("path", &self.path)
            .field("size", &self.size)
            .field("entries", &self.footer.entry_count)
            .field("blocks", &self.index.len())
            .finish()
    }
}

impl SstReader {
    /// 打开并校验。
    pub fn open(io: &dyn IoBackend, path: &Path) -> Result<Self, SstError> {
        Self::open_with_cache(io, path, 0, None)
    }

    /// 打开并接入 block cache（读路径用；`sst_id` 是缓存键）。
    pub fn open_with_cache(
        io: &dyn IoBackend,
        path: &Path,
        sst_id: u64,
        cache: Option<Arc<BlockCache>>,
    ) -> Result<Self, SstError> {
        let file = io.open(path, OpenOpts::read_only())?;
        let size = file.size()?;
        if size < FOOTER_SIZE as u64 {
            return Err(SstError::Corrupt(format!(
                "文件过小（{size} 字节），放不下 footer"
            )));
        }
        // 1) footer
        let fbuf = file.pread_all(size - FOOTER_SIZE as u64, FOOTER_SIZE)?;
        let footer = Footer::decode(&fbuf)?;
        if footer.format_version > crate::types::FORMAT_VERSION {
            return Err(SstError::Corrupt(format!(
                "格式版本过高：{} > {}",
                footer.format_version,
                crate::types::FORMAT_VERSION
            )));
        }
        // 2) index / bloom / meta
        let index_raw = read_block(&*file, footer.index)?;
        let index = parse_index(&index_raw)?;
        // bloom / meta 也带统一 trailer（DD-057）：先校验 CRC 再去掉 trailer。
        //
        // bloom 校验失败 → **不能**据此判否（假阴性 = 静默漏数据），退化为"可能
        // 存在"，让后续 block 查找给出权威答案；meta 校验失败 → 直接判定文件损坏，
        // 因为区间/计数错了会误导 compaction（宁可比错更早失败）。
        let bloom_block = read_block(&*file, footer.bloom)?;
        let (bloom_raw, bloom_verified) = match strip_raw_block(&bloom_block, BLOCK_TYPE_BLOOM) {
            Ok(payload) => (payload.to_vec(), true),
            Err(_) => (Vec::new(), false), // 空 → may_contain 恒 true
        };
        let meta_block = read_block(&*file, footer.meta)?;
        let meta_payload = strip_raw_block(&meta_block, BLOCK_TYPE_META)
            .map_err(|e| SstError::Corrupt(format!("meta block 损坏: {e}")))?;
        let meta = MetaBlock::decode(meta_payload)?;

        Ok(SstReader {
            file,
            path: path.to_path_buf(),
            footer,
            index,
            meta,
            bloom_raw,
            bloom_verified,
            size,
            sst_id,
            cache,
        })
    }

    /// 读第 `idx` 个 data block 的**解压后字节**，优先走 block cache。
    ///
    /// 缓存里存的是原始字节（不解析），所以语义与不走缓存完全一致。
    /// 取一个 data block 的原始字节，并告知**它是否已通过 CRC 校验**。
    ///
    /// 缓存不变量：**缓存里只存已校验的块**（插入前校验一次）。于是命中缓存时
    /// `verified = true`，调用方用 `parse_assuming_valid` 跳过重复 CRC —— 16KB 块的
    /// CRC 即使 slicing-by-8 也要 ≈6.6µs，而点查会反复读同一块（DD-075）。
    /// 缓存关闭时返回 `verified = false`，调用方照常校验（正确性不受影响）。
    fn block_raw(&self, idx: usize) -> Result<(Arc<Vec<u8>>, bool), SstError> {
        let handle = self
            .index
            .get(idx)
            .ok_or_else(|| SstError::Corrupt(format!("block 下标越界: {idx}")))?
            .1;
        if let Some(c) = &self.cache {
            if let Some(b) = c.get(self.sst_id, idx) {
                return Ok((Arc::clone(&b.raw), true)); // 命中：零拷贝 + 已校验
            }
            let raw = Arc::new(read_block(&*self.file, handle)?);
            // 插入前校验一次，把"已校验"变成缓存不变量。
            Block::verify(&raw)?;
            c.insert(
                self.sst_id,
                idx,
                Arc::new(CachedBlock::new(Arc::clone(&raw))),
            );
            return Ok((raw, true));
        }
        Ok((Arc::new(read_block(&*self.file, handle)?), false))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn footer(&self) -> &Footer {
        &self.footer
    }

    pub fn meta(&self) -> &MetaBlock {
        &self.meta
    }

    /// 返回可能包含 `user_key` 的 block 下标（index 的 `upper_bound`）。
    ///
    /// 供 `MergingIter::seek` 使用：范围扫描不必从第一个 block 开始。
    pub fn block_index_for(&self, user_key: &[u8]) -> Option<usize> {
        upper_bound(&self.index, user_key)
    }

    pub fn block_count(&self) -> usize {
        self.index.len()
    }

    /// bloom 块的 CRC 是否通过（DD-057）。`false` 表示读侧已降级为"可能存在"。
    pub fn bloom_verified(&self) -> bool {
        self.bloom_verified
    }

    /// bloom 判定。`false` 表示**一定不存在**。
    pub fn may_contain(&self, user_key: &[u8]) -> bool {
        match BloomFilter::parse(&self.bloom_raw) {
            Ok(f) => f.may_contain(user_key),
            // bloom 损坏时不能据此判否（会漏数据），退化为"可能存在"。
            Err(_) => true,
        }
    }

    /// 点查。
    pub fn get(&self, user_key: &[u8]) -> Result<Option<SstValue>, SstError> {
        if !self.may_contain(user_key) {
            return Ok(None);
        }
        let Some(idx) = upper_bound(&self.index, user_key) else {
            return Ok(None);
        };
        let (raw, verified) = self.block_raw(idx)?;
        let block = if verified {
            Block::parse_assuming_valid(&raw)?
        } else {
            Block::parse(&raw)?
        };
        Ok(block.get(user_key)?.map(|e| SstValue {
            value_ref: e.value_ref,
            inline: e.inline,
        }))
    }

    /// 顺序读取某个 data block 的全部条目（compaction/verify 用）。
    pub fn read_block_entries(&self, idx: usize) -> Result<Vec<(Vec<u8>, SstValue)>, SstError> {
        let (raw, verified) = self.block_raw(idx)?;
        let block = if verified {
            Block::parse_assuming_valid(&raw)?
        } else {
            Block::parse(&raw)?
        };
        let mut it = block.iter();
        let mut out = Vec::new();
        while let Some(e) = it.next_entry()? {
            out.push((
                e.key.to_vec(),
                SstValue {
                    value_ref: e.value_ref,
                    inline: e.inline.map(|v| v.to_vec()),
                },
            ));
        }
        Ok(out)
    }

    /// 第 `idx` 个 data block 的压缩方式（0=none 1=zstd）。
    ///
    /// 只解析 block 头，不做完整 CRC 校验 —— 用于"按层策略是否生效"的检查。
    pub fn block_compression(&self, idx: usize) -> Result<u8, SstError> {
        let handle = self
            .index
            .get(idx)
            .ok_or_else(|| SstError::Corrupt(format!("block 下标越界: {idx}")))?
            .1;
        let raw = read_block(&*self.file, handle)?;
        // trailer 的 compression 字段在倒数第 9 字节
        if raw.len() < crate::types::sst_block::BLOCK_TRAILER_SIZE {
            return Err(SstError::Corrupt("block 过短".into()));
        }
        Ok(raw[raw.len() - 9])
    }

    /// 全部条目数（来自 footer，与 meta 的 counts 应一致）。
    pub fn entry_count(&self) -> u64 {
        u64::from(self.footer.entry_count)
    }
}

/// 按 handle 读一个 block（长度取 handle.len，不含 4KB 补齐）。
fn read_block(file: &dyn UnifiedFile, h: BlockHandle) -> Result<Vec<u8>, SstError> {
    if h.len == 0 {
        return Err(SstError::Corrupt("block handle 长度为 0".into()));
    }
    Ok(file.pread_all(h.offset, h.len as usize)?)
}
