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
use crate::io::{IoBackend, MappedBytes, OpenOpts, UnifiedFile};
use crate::lsm::cache::{BlockCache, CachedBlock};
use crate::perf;
use crate::types::bloom::BloomFilter;
use crate::types::sst_block::Block;
use crate::types::sst_block::{
    normalize_uncompressed, strip_raw_block, BLOCK_TYPE_BLOOM, BLOCK_TYPE_META,
};
use crate::types::sst_index::{parse_index, upper_bound};
use crate::types::sst_meta::{BlockHandle, Footer, MetaBlock, FOOTER_SIZE};
use crate::types::value_ref::ValueRef;
use crate::types::DecodeError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 一个 data block 的原始字节（含 14B trailer）。
///
/// 读路径不再"先 `pread` 到 `Vec` 再解析"：有 mmap 时直接借用映射页，
/// 扫描/定位全程零拷贝、零 syscall；没有 mmap（故障注入后端、内存后端）或
/// 命中 block cache 时仍走自有字节。
pub(crate) enum RawBlock<'a> {
    /// 借用只读映射（`off` 是它在文件中的偏移，供零拷贝游标按区间重取）。
    Mapped { bytes: &'a [u8], off: u64 },
    /// 自有字节：无 mmap 时的 `pread` 结果。
    Owned(Arc<Vec<u8>>),
    /// block cache 命中：直接持有缓存条目（单层 `Arc`，不再为原始字节再克隆一次）。
    Cached(Arc<CachedBlock>),
}

impl RawBlock<'_> {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            RawBlock::Mapped { bytes, .. } => bytes,
            RawBlock::Owned(v) => v.as_slice(),
            RawBlock::Cached(b) => b.raw.as_slice(),
        }
    }

    /// 缓存块附带的点查索引（仅 block cache 命中时存在）。
    #[inline]
    pub(crate) fn block_index(&self) -> Option<&crate::types::sst_block::BlockIndex> {
        match self {
            RawBlock::Cached(b) => b.index.as_ref(),
            _ => None,
        }
    }
}

/// 从 SST 读到的一条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstValue {
    /// 值引用（inline 时 `kind = Inline`，`len` 为内联长度）。
    pub value_ref: ValueRef,
    /// 内联字节；指向 vLog 时为 `None`。
    pub inline: Option<Vec<u8>>,
    /// 该 entry 的 seqno。v2 文件为逐条真实值；v1 文件为**文件级虚拟 seqno**
    /// （取 `meta.seqno_range.max`，与迁移时的分配规则同构，DD-128）。
    pub seqno: u64,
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
    /// 整文件只读映射。可用时 data block 直接借用它（零拷贝），否则回退 `pread`。
    map: Option<Arc<dyn MappedBytes>>,
    /// 每个 data block 是否已通过 CRC（`Block::verify`）。
    ///
    /// 取代"块缓存命中即已校验"的隐式不变量：mmap 路径压根不进缓存，
    /// 但 16KB 块算一次 CRC 要 ≈6.6µs，重复校验纯属浪费，故按块记一个标志位
    /// （每块 1 字节，10 万块也才 100KB）。
    verified: Box<[AtomicBool]>,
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

/// 解压 + 归一化，带 PerfContext 计时（关闭时零开销：只读一次开关）。
fn normalize_timed(raw: &[u8]) -> Result<Option<Vec<u8>>, DecodeError> {
    if !perf::enabled() {
        return normalize_uncompressed(raw);
    }
    let t = std::time::Instant::now();
    let r = normalize_uncompressed(raw);
    let ns = t.elapsed().as_nanos() as u64;
    // 只有真解压了（`Some`）才计块数；未压缩块只计时间（≈0）。
    let compressed = matches!(r, Ok(Some(_)));
    perf::add(|p| {
        p.decompress_ns += ns;
        if compressed {
            p.blocks_decompressed += 1;
        }
    });
    r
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
        Self::open_inner(
            io,
            path,
            sst_id,
            cache,
            true,
            crate::io::MapAdvice::WillNeed,
        )
    }

    /// 同 [`open_with_cache`](Self::open_with_cache)，并指定映射的预读建议（S3）。
    pub fn open_with_cache_advised(
        io: &dyn IoBackend,
        path: &Path,
        sst_id: u64,
        cache: Option<Arc<BlockCache>>,
        advice: crate::io::MapAdvice,
    ) -> Result<Self, SstError> {
        Self::open_inner(io, path, sst_id, cache, true, advice)
    }

    /// 打开并校验，**不**建整文件映射。
    ///
    /// 给 compaction 这类"每个 block 只读一次"的顺序消费者用：此时整文件映射拿不到
    /// 零拷贝收益（没有第二次访问），却要为每个 4KB 页付一次缺页（16KB 块 = 4 次），
    /// 比一次 `pread` 把 16KB 搬进缓冲更贵。实测 100B 写（flush/compaction 在写锁内）
    /// 因此慢约 10%，换回 `pread` 后回到基线（§14.3）。
    pub fn open_sequential(io: &dyn IoBackend, path: &Path) -> Result<Self, SstError> {
        Self::open_inner(io, path, 0, None, false, crate::io::MapAdvice::WillNeed)
    }

    /// 只读 footer，返回 `(format_version, flags)`。
    ///
    /// 给打开流程做"目录里有没有 v1 文件"的策略判断用（DD-128）：
    /// 不解 index/bloom/meta，也不建映射，代价是读 64B。
    pub fn read_format_version(io: &dyn IoBackend, path: &Path) -> Result<(u16, u8), SstError> {
        let file = io.open(path, OpenOpts::read_only())?;
        let size = file.size()?;
        if size < FOOTER_SIZE as u64 {
            return Err(SstError::Corrupt(format!(
                "文件过小（{size} 字节），放不下 footer"
            )));
        }
        let fbuf = file.pread_all(size - FOOTER_SIZE as u64, FOOTER_SIZE)?;
        let footer = Footer::decode(&fbuf)?;
        Ok((footer.format_version, footer.flags))
    }

    fn open_inner(
        io: &dyn IoBackend,
        path: &Path,
        sst_id: u64,
        cache: Option<Arc<BlockCache>>,
        want_map: bool,
        advice: crate::io::MapAdvice,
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
                "格式版本过高：{} > {}（v1 引擎请用 ebony-migrate 迁移到 v2）",
                footer.format_version,
                crate::types::FORMAT_VERSION
            )));
        }
        if footer.format_version >= 2
            && footer.flags & crate::types::sst_meta::FOOTER_FLAG_ENTRIES_HAVE_SEQNO == 0
        {
            return Err(SstError::Corrupt(
                "format_version=2 但 footer 未声明 entry seqno".into(),
            ));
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

        // 整文件映射：失败或后端不支持时返回 None，读路径自动回退 pread。
        // 这里**不**把失败当错误：内存后端/故障注入后端本来就不支持 mmap。
        let map = match file.map_readonly_advised(advice) {
            Ok(m) if want_map => m,
            _ => None,
        };
        let verified = index.iter().map(|_| AtomicBool::new(false)).collect();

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
            map,
            verified,
        })
    }

    /// 取一个 data block 的原始字节，并告知**它是否已通过 CRC 校验**（DD-121）。
    ///
    /// 三条路径：
    /// 1. block cache 命中 ⇒ 自有字节、零拷贝（`Arc` 克隆）；
    /// 2. 有 mmap ⇒ **借用映射页，零拷贝、零 syscall**；
    /// 3. 其余（内存/故障注入后端）⇒ `pread`。
    ///
    /// 校验状态一律记在 `verified` 位图里，不再依赖"进缓存前已校验"的隐式不变量：
    /// 16KB 块的 CRC 要 ≈6.6µs，重复校验纯属浪费。
    ///
    /// `hot` 表示"这次访问很可能被重复"（点查）。只有热块才写进 block cache：
    /// 顺序扫描每块只碰一次，写缓存等于把整份数据 memcpy 一遍再把缓存冲刷掉。
    pub(crate) fn raw_block(
        &self,
        idx: usize,
        hot: bool,
    ) -> Result<(RawBlock<'_>, bool), SstError> {
        let handle = self
            .index
            .get(idx)
            .ok_or_else(|| SstError::Corrupt(format!("block 下标越界: {idx}")))?
            .1;
        let mut verified = self
            .verified
            .get(idx)
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false);
        if let Some(c) = &self.cache {
            if let Some(b) = c.get(self.sst_id, idx) {
                if perf::enabled() {
                    perf::add(|p| p.block_cache_hits += 1);
                }
                return Ok((RawBlock::Cached(b), verified));
            }
        }
        if perf::enabled() {
            perf::add(|p| p.block_cache_misses += 1);
        }
        if let Some(m) = &self.map {
            if let Some(bytes) = m.slice(handle.offset as usize, handle.len as usize) {
                if hot {
                    if let Some(c) = &self.cache {
                        // 拷一次进缓存：压缩块先归一化成无压缩块（一次性解压 + 重算
                        // CRC），之后每次命中都零解压、零分配。
                        if !verified {
                            Block::verify(bytes)?;
                            self.mark_verified(idx);
                            // 本次已校验：返回给调用方的 verified 也要同步为 true，
                            // 否则首次补齐缓存后调用方还会把同一块再校验一遍。
                            verified = true;
                        }
                        match normalize_timed(bytes)? {
                            Some(plain) => {
                                let owned = Arc::new(plain);
                                c.insert(
                                    self.sst_id,
                                    idx,
                                    Arc::new(CachedBlock::new_indexed(Arc::clone(&owned))),
                                );
                                return Ok((RawBlock::Owned(owned), true));
                            }
                            None => {
                                let owned = Arc::new(bytes.to_vec());
                                c.insert(
                                    self.sst_id,
                                    idx,
                                    Arc::new(CachedBlock::new_indexed(Arc::clone(&owned))),
                                );
                            }
                        }
                    }
                }
                return Ok((
                    RawBlock::Mapped {
                        bytes,
                        off: handle.offset,
                    },
                    verified,
                ));
            }
        }
        let raw = Arc::new(read_block(&*self.file, handle)?);
        if hot {
            if let Some(c) = &self.cache {
                if !verified {
                    Block::verify(&raw)?;
                    self.mark_verified(idx);
                }
                let (bytes, was_compressed) = match normalize_timed(&raw)? {
                    Some(plain) => (Arc::new(plain), true),
                    None => (Arc::clone(&raw), false),
                };
                c.insert(
                    self.sst_id,
                    idx,
                    Arc::new(CachedBlock::new_indexed(Arc::clone(&bytes))),
                );
                if was_compressed {
                    return Ok((RawBlock::Owned(bytes), true));
                }
            }
        }
        Ok((RawBlock::Owned(raw), verified))
    }

    /// 标记某块已校验（mmap 路径下避免重复算 CRC）。
    pub(crate) fn mark_verified(&self, idx: usize) {
        if let Some(f) = self.verified.get(idx) {
            f.store(true, Ordering::Relaxed);
        }
    }

    /// 按区间借用 mmap 字节（零拷贝游标用）。
    pub(crate) fn mapped_slice(&self, off: u64, len: usize) -> Option<&[u8]> {
        self.map.as_ref()?.slice(off as usize, len)
    }

    /// 是否成功建立了整文件映射。
    pub fn has_map(&self) -> bool {
        self.map.is_some()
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

    /// 该文件的 `meta.seqno_range.max`：v1 文件里所有 entry 的**文件级虚拟 seqno**。
    #[inline]
    pub fn seqno_max(&self) -> u64 {
        self.meta.seqno_max
    }

    /// 该文件是否逐条携带 seqno（格式版本 2）。
    #[inline]
    pub fn entries_have_seqno(&self) -> bool {
        self.footer.format_version >= 2
    }

    /// bloom 块的 CRC 是否通过（DD-057）。`false` 表示读侧已降级为"可能存在"。
    pub fn bloom_verified(&self) -> bool {
        self.bloom_verified
    }

    /// bloom 判定。`false` 表示**一定不存在**。
    pub fn may_contain(&self, user_key: &[u8]) -> bool {
        let hit = match BloomFilter::parse(&self.bloom_raw) {
            Ok(f) => f.may_contain(user_key),
            // bloom 损坏时不能据此判否（会漏数据），退化为"可能存在"。
            Err(_) => true,
        };
        if !hit && perf::enabled() {
            perf::add(|p| {
                p.bloom_checks += 1;
                p.bloom_rejects += 1;
            });
        } else if perf::enabled() {
            perf::add(|p| p.bloom_checks += 1);
        }
        hit
    }

    /// 点查。
    pub fn get(&self, user_key: &[u8]) -> Result<Option<SstValue>, SstError> {
        if !self.may_contain(user_key) {
            return Ok(None);
        }
        let Some(idx) = upper_bound(&self.index, user_key) else {
            return Ok(None);
        };
        let (raw, verified) = self.raw_block(idx, true)?;
        let block = if verified {
            Block::parse_assuming_valid(raw.as_slice())?
        } else {
            Block::verify(raw.as_slice())?;
            self.mark_verified(idx); // 一块只校验一次
            Block::parse_assuming_valid(raw.as_slice())?
        };
        let found = match raw.block_index() {
            Some(ix) => block.get_value_indexed(user_key, ix)?,
            None => block.get_value(user_key)?,
        };
        Ok(found
            .map(|(seqno, value_ref, inline)| SstValue {
                value_ref,
                inline,
                seqno: if block.has_seqno() {
                    seqno
                } else {
                    self.meta.seqno_max
                },
            }))
    }

    /// 快照点查（DD-130）：取 `seqno <= read_seq` 的最新版本。
    ///
    /// v1 文件没有逐条 seqno，整份文件按"文件级虚拟 seqno"（`meta.seqno_range.max`）
    /// 判定可见性 —— 与 v1 读路径的语义一致。
    pub fn get_at(&self, user_key: &[u8], read_seq: u64) -> Result<Option<SstValue>, SstError> {
        if !self.entries_have_seqno() {
            if self.meta.seqno_max > read_seq {
                return Ok(None);
            }
            return self.get(user_key);
        }
        if !self.may_contain(user_key) {
            return Ok(None);
        }
        let Some(idx) = upper_bound(&self.index, user_key) else {
            return Ok(None);
        };
        let (raw, verified) = self.raw_block(idx, true)?;
        let block = if verified {
            Block::parse_assuming_valid(raw.as_slice())?
        } else {
            Block::verify(raw.as_slice())?;
            self.mark_verified(idx);
            Block::parse_assuming_valid(raw.as_slice())?
        };
        let found = match raw.block_index() {
            Some(ix) => block.get_value_at_indexed(user_key, read_seq, ix)?,
            None => block.get_value_at(user_key, read_seq)?,
        };
        Ok(found
            .map(|(seqno, value_ref, inline)| SstValue {
                value_ref,
                inline,
                seqno,
            }))
    }

    /// 取某个 user_key 的**全部版本**（按 seqno 降序；v1 文件至多一条）。
    pub fn versions(&self, user_key: &[u8]) -> Result<Vec<SstValue>, SstError> {
        if !self.may_contain(user_key) {
            return Ok(Vec::new());
        }
        let Some(idx) = upper_bound(&self.index, user_key) else {
            return Ok(Vec::new());
        };
        let (raw, verified) = self.raw_block(idx, true)?;
        let block = if verified {
            Block::parse_assuming_valid(raw.as_slice())?
        } else {
            Block::verify(raw.as_slice())?;
            self.mark_verified(idx);
            Block::parse_assuming_valid(raw.as_slice())?
        };
        Ok(block
            .versions(user_key)?
            .into_iter()
            .map(|(seqno, value_ref, inline)| SstValue {
                value_ref,
                inline,
                seqno: if block.has_seqno() {
                    seqno
                } else {
                    self.meta.seqno_max
                },
            })
            .collect())
    }

    /// 顺序读取某个 data block 的全部条目（compaction/verify 用）。
    pub fn read_block_entries(&self, idx: usize) -> Result<Vec<(Vec<u8>, SstValue)>, SstError> {
        let (raw, verified) = self.raw_block(idx, false)?;
        let block = if verified {
            Block::parse_assuming_valid(raw.as_slice())?
        } else {
            Block::verify(raw.as_slice())?;
            self.mark_verified(idx);
            Block::parse_assuming_valid(raw.as_slice())?
        };
        let mut it = block.iter();
        let mut out = Vec::new();
        while let Some(e) = it.next_entry()? {
            out.push((
                e.key.to_vec(),
                SstValue {
                    value_ref: e.value_ref,
                    inline: e.inline.map(|v| v.to_vec()),
                    seqno: if block.has_seqno() {
                        e.seqno
                    } else {
                        self.meta.seqno_max
                    },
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
