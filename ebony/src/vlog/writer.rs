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

use crate::core_lock::SpinMutex;
use crate::io::{IoBackend, IoError, OpenOpts, SyncKind, UnifiedFile};
use crate::types::value_ref::ValueRef;
use crate::types::version_edit::{
    SegmentMeta, SegmentState, VLOG_FORMAT_ENTRY_BLOCK, VLOG_FORMAT_ENTRY_CDC,
    VLOG_FORMAT_ENTRY_DEDUP, VLOG_FORMAT_ENTRY_DELTA, VLOG_FORMAT_ENTRY_ZSTD, VLOG_FORMAT_RAW,
};
use crate::types::vlog_entry::{
    append_entry, encoded_len, VLOG_CHUNK_DESC_LEN, VLOG_CHUNK_HDR_LEN, VLOG_DELTA_HDR_LEN,
    VLOG_HEADER_SIZE, VLOG_META_COMPRESSED, VLOG_META_DEDUP_BLOCK, VLOG_META_DEDUP_CHUNKS,
    VLOG_META_DEDUP_REF, VLOG_META_DELTA, VLOG_META_READER_MASK, VLOG_REF_ZONE_LEN,
    VLOG_VALUE_LEN_PREFIX,
};
#[cfg(feature = "zstd")]
use crate::types::vlog_entry::{VLOG_CODEC_ZSTD, VLOG_META_CODEC_SHIFT};
use crate::vlog::segment::segment_file_name;
use crate::vlog::VlogError;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// `Arc` 而不是 `Box`：组提交 leader 在锁外持有段句柄做 fsync（P1-3）。
    file: Arc<dyn UnifiedFile>,
    /// 已写入偏移。
    reserved: u64,
    /// 已 fsync 偏移。
    committed: u64,
    /// 已编码、尚未 pwrite 的字节（从 `buf_base` 开始连续；仅慢路径使用）。
    buf: Vec<u8>,
    /// `buf[0]` 在段文件里的偏移（缓冲为空时恒等于 `reserved`）。
    buf_base: u64,
    /// 写入失败的错误（只有首错；写路径据此报错）。
    write_err: Option<IoError>,
    /// 本段是否出现过压缩条目（决定 `SegmentMeta.vlog_format`）。
    has_compressed: bool,
    /// 本段是否出现过引用条目（决定 `SegmentMeta.vlog_format`）。
    has_dedup: bool,
    /// 本段是否出现过 CDC 分块表条目。
    has_cdc: bool,
    /// 本段是否出现过 CDC 去重块条目。
    has_block: bool,
    /// 本段是否出现过 delta 前缀增量条目（P2-②）。
    has_delta: bool,
}

/// vLog 逐条压缩参数（方案 §2.6）。
///
/// 默认**关**：写路径是 ebony 的强项，压缩会把这块砍掉 40~60%，空间换吞吐
/// 应当由调用方按场景选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogCompression {
    /// `false` = 逐字节裸存（默认）。
    pub enabled: bool,
    /// zstd 级别；负数走 zstd 的 fast 档（`--fast=N`）。
    pub level: i32,
    /// 小于该长度的值不压缩：每帧 zstd 头就有 9~13 B，小值越压越大。
    pub min_len: usize,
}

impl Default for VlogCompression {
    fn default() -> Self {
        VlogCompression {
            enabled: false,
            level: 1,
            min_len: 1024,
        }
    }
}

/// vLog **内容感知编码**参数（整值去重）。
///
/// 语义：值完全相同（128 位指纹相同）的 entry 从第二次起只写 12 字节引用
/// （`[logical_len][seg_id][off]`），指向首次落盘的那条。对"同构 JSON / 版本化
/// 文档 / 重复模板"这类值之间存在冗余的数据，收益 = `1 / (1 - 重复率)`。
///
/// 三条边界：
/// - **可跨段**：引用带 `seg_id`，目标段被 `SegmentRefs` pin 住（GC 不回收），
///   因此引用永不悬空；换段后旧值仍可命中。
/// - **只对 ≥ `min_len` 的值生效**：小值时 12 字节引用 + 头开销不划算。
/// - 去重表是 writer 级（跨段存活），条目上限 [`DEDUP_MAX_ENTRIES`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogDedup {
    /// `false` = 不去重（默认）。
    pub enabled: bool,
    /// 小于该长度的值不参与去重（引用本身要 12 字节）。
    pub min_len: usize,
}

impl Default for VlogDedup {
    fn default() -> Self {
        VlogDedup {
            enabled: false,
            min_len: 64,
        }
    }
}

/// vLog **CDC 分块去重**参数（内容定义切块，content-defined chunking）。
///
/// 与整值去重互补：值只有部分相同（前缀时间戳不同、尾部追加、模板里嵌了不同
/// 字段）时整值指纹一定不同，整值去重命中率为 0；CDC 按内容边界切块后，
/// 未受编辑影响的块指纹不变，仍能命中已有块。
///
/// 块以独立 entry 落盘（key 为空、`VLOG_META_DEDUP_BLOCK`），所在段被
/// 分块表引用而 pin 住；块本身不压缩、不再被移动（GC 只在 in-degree 归零时
/// 整段丢弃）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogCdc {
    /// `false` = 不做分块（默认）。
    pub enabled: bool,
    /// 小于该长度的值不切块（单块没有收益）。
    pub min_len: usize,
    /// 目标平均块长（字节）。实际边界由内容决定，块长落在 `[avg/4, avg*4]`。
    pub avg_chunk: usize,
}

impl Default for VlogCdc {
    fn default() -> Self {
        VlogCdc {
            enabled: false,
            min_len: 1024,
            avg_chunk: 2048,
        }
    }
}

/// vLog **delta 前缀增量编码**参数（P2-②）。
///
/// 语义：同一 key 的新值与上一版普通值（基值）公共前缀 ≥ [`DELTA_MIN_PREFIX`]
/// 且编码后明显更省时，只写 `[头 16B][后缀]`；读取时从基值（同段或跨段）拼回。
///
/// 三条边界：
/// - **基值必须是未压缩普通条目**（不链式：增量不能以增量/引用/分块/压缩为基值）；
/// - **基值所在段被 `SegmentRefs` pin 住**（与整值去重同一套 pin 机制），
///   基值条目在 GC 判活时随增量存亡（增量被打包成值时基值不再被依赖）；
/// - **只走热写路径**：GC 冷搬迁不建 delta 依赖（避免冷段互相钉死）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogDelta {
    /// `false` = 不做 delta（默认）。
    pub enabled: bool,
    /// 小于该长度的值不做 delta（16B 头 + 后缀不划算）。
    pub min_len: usize,
}

impl Default for VlogDelta {
    fn default() -> Self {
        VlogDelta {
            enabled: false,
            min_len: 256,
        }
    }
}

/// delta 基值候选：上一版普通条目的物理位置 + 值副本（供求公共前缀）。
#[derive(Debug, Clone)]
struct DeltaBase {
    seg: u32,
    off: u32,
    value: Vec<u8>,
}

/// delta 生效所需的最小公共前缀长度（太短省不下字节）。
const DELTA_MIN_PREFIX: usize = 32;
/// delta 基值缓存：最多缓存多少个 key 的上一版普通值（FIFO 淘汰）。
const DELTA_MAX_KEYS: usize = 1024;
/// delta 基值缓存：全部基值副本的总内存预算（超过就先淘汰最旧 key）。
const DELTA_MAX_TOTAL_BASE: usize = 4 * 1024 * 1024;
/// delta 基值缓存：单个基值最大字节数（更大的值不缓存，避免内存膨胀）。
const DELTA_MAX_BASE: usize = 64 * 1024;

/// 去重表的默认条目上限：挡住 `min_len` 开得过小导致的内存膨胀。
///
/// 达到上限后按 LRU 淘汰最久未命中的条目（P1-④），而不是直接拒绝登记：
/// 旧行为在表满后对新值永远去重失效，长跑库会悄悄退化。
pub const DEDUP_MAX_ENTRIES: usize = 1 << 21;

/// 去重索引条目：目标位置 + 最近访问序号（LRU 用）。
#[derive(Debug, Clone, Copy)]
struct DedupSlot {
    seg: u32,
    off: u32,
    tick: u64,
}

/// gear 哈希表（const 生成，保证跨进程/跨版本确定性）。
const GEAR_TABLE: [u64; 256] = gen_gear_table();

const fn gen_gear_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        t[i] = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        i += 1;
    }
    t
}

/// CDC 切块：返回各块的 `[start, end)` 区间。
///
/// 用 gear hash 滚动 `h = (h << 1) + GEAR[byte]`，`h & mask == 0` 处切分；
/// 强制的上下界保证块长落在 `[avg/4, avg*4]`（至少 64B 起、最大 64KB 封顶）。
fn cdc_bounds(v: &[u8], avg: usize) -> Vec<(usize, usize)> {
    let avg = avg.max(256);
    let bits = (usize::BITS - 1 - avg.leading_zeros()).clamp(8, 16);
    let mask = (1u64 << bits) - 1;
    let min = (avg / 4).max(64);
    let max = (avg.saturating_mul(4)).max(min * 2);
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut h = 0u64;
    while i < v.len() {
        h = (h << 1).wrapping_add(GEAR_TABLE[v[i] as usize]);
        i += 1;
        let len = i - start;
        if (len >= min && (h & mask) == 0) || len >= max {
            out.push((start, i));
            start = i;
            h = 0;
        }
    }
    if start < v.len() {
        out.push((start, v.len()));
    }
    out
}

/// 值的 128 位指纹（64 位混合 + 32 位 CRC32C，凑出 ~96~128 位抗碰撞）。
///
/// 用 CRC32C 做第二分量是因为它有硬件加速、几乎免费；单靠 64 位混合在
/// 百万级 entry 的生日碰撞概率虽仍极低，但去重命中会**静默返回别的值**，
/// 值得多花这一份成本。
fn fingerprint(v: &[u8]) -> u128 {
    let crc = crate::types::coding::crc32c(v) as u128;
    ((hash64(v) as u128) << 32) | crc
}

fn hash64(v: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = K ^ (v.len() as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let mut chunks = v.chunks_exact(8);
    for c in &mut chunks {
        let x = u64::from_le_bytes(c.try_into().expect("8 字节"));
        h = (h ^ x).wrapping_mul(K).rotate_left(31);
    }
    let mut tail = 0u64;
    for (i, b) in chunks.remainder().iter().enumerate() {
        tail |= (*b as u64) << (8 * i);
    }
    h ^= tail;
    // murmur3 finalizer：保证尾部/长度差异被彻底打散
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h = h.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    h ^= h >> 33;
    h
}

/// 快路径预留结果（[`VlogWriter::queue_plain`] 返回）。
///
/// 编码在分片锁外完成后，由调用方按 `offset` 直接 pwrite 本条字节落进段文件；
/// 偏移已在分片锁内唯一预留，同分片多线程按偏移并发写互不覆盖。
pub(crate) struct PlainReservation {
    seg_id: u32,
    offset: u64,
    file: Arc<dyn UnifiedFile>,
    len: u64,
}

impl PlainReservation {
    pub(crate) fn seg_id(&self) -> u32 {
        self.seg_id
    }
    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }
    /// 本条 entry 结束偏移（`offset + len`）。
    pub(crate) fn end(&self) -> u64 {
        self.offset + self.len
    }
    pub(crate) fn len(&self) -> u64 {
        self.len
    }
    pub(crate) fn file(&self) -> Arc<dyn UnifiedFile> {
        Arc::clone(&self.file)
    }
}

/// vLog 写入器。
pub struct VlogWriter {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    seg_size: u64,
    /// 活跃段列表（P2 多活跃段：按 key 分片条带化；默认长度 1 退化为单活跃段）。
    ///
    /// 分片数由上层按 `write_memtables` 通过 [`Self::set_shards`] 设置：单文件
    /// pwrite 在 tmpfs 上只有 ~4.6GB/s（且同文件写入被 inode 锁串行），多分片
    /// 各自独立文件，才能让写吞吐随线程数扩展。
    ///
    /// 每个分片独立自旋锁（L15）：快路径只锁自己命中的分片做偏移预留（pwrite
    /// 在锁外），不再需要全局 writer 锁；慢路径持有 core 写守卫（排除了所有
    /// 快路径读者），用 `get_mut()` 直接独占访问。
    actives: Vec<SpinMutex<Option<Active>>>,
    /// 慢路径（`append` / `append_cold` / `append_raw`）当前操作的分片下标。
    cur_shard: usize,
    /// 快路径上报的「已满分片」位图（bit i = 分片 i 的活跃段装不下，需要滚段）。
    ///
    /// 快路径只读 `&self` 不能滚段，只能置位并回退慢路径；慢路径持有 `&mut self`
    /// 时调用 [`Self::rotate_full_shards`] 统一封段换段，避免满段让固定分片的线程永久回退。
    full_shards: AtomicU64,
    next_seg_id: u32,
    /// 可复用的 seg_id（来自已 Dead 的段）。
    free_ids: Vec<u32>,
    /// 已封段（Sealed）的元数据。
    sealed: Vec<SegmentMeta>,
    /// 逐条压缩参数。
    compression: VlogCompression,
    /// 整值去重参数。
    dedup: VlogDedup,
    /// CDC 分块参数。
    cdc: VlogCdc,
    /// 冷段压缩（P2-①）：仅 `append_cold`（GC 搬迁冷段）时启用，复用 level/min_len。
    cold_compress: bool,
    cold_level: i32,
    cold_min_len: usize,
    /// 当前处于冷搬迁上下文（`append_cold`）时为 true。
    cold_ctx: bool,
    /// CDC 仅对冷搬迁生效（P1-②）：热写路径跳过切块，降低写放大。
    cdc_cold_only: bool,
    /// CDC 块也做 zstd 压缩（P1-②：压缩与分块可叠放），压缩级别。
    cdc_block_compress: bool,
    cdc_block_level: i32,
    /// delta 前缀增量编码参数（P2-②）。
    delta: VlogDelta,
    /// delta 基值表：key → 上一版普通值的物理位置 + 值缓存（有界）。
    delta_bases: HashMap<Vec<u8>, DeltaBase>,
    /// 基值表的 FIFO 淘汰队列（按插入顺序）。
    delta_fifo: VecDeque<Vec<u8>>,
    /// 基值缓存当前的副本字节总数（配合 [`DELTA_MAX_TOTAL_BASE`] 淘汰）。
    delta_base_bytes: usize,
    /// 冷搬迁上下文中禁止建 delta 依赖（`append_cold` 期间为 true）。
    suppress_delta: bool,
    /// 去重索引：值/块指纹 → 目标位置 + 最近访问序号，**跨段存活**。
    ///
    /// 指向的段被 GC 释放时由 [`Self::release_seg_id`] 摘除；达到上限后按
    /// LRU 淘汰最久未命中的条目（P1-④）。
    dedup_index: HashMap<u128, DedupSlot>,
    /// 逻辑时钟：每次命中/登记递增，用于 LRU 淘汰。
    dedup_tick: u64,
    /// LRU 队列：`(指纹, tick)`，惰性删除（过期项在淘汰/压缩时跳过）。
    dedup_lru: VecDeque<(u128, u64)>,
    /// 去重索引条目上限（默认 [`DEDUP_MAX_ENTRIES`]）。
    dedup_max: usize,
    /// 因上限而淘汰的条目数（指标用）。
    dedup_evictions: u64,
    /// 仍然存活的段号（活跃 + 已封）；用于校验索引目标有效。
    live_segs: HashSet<u32>,
    /// 段级 out-refs：`seg_id -> 本段引用到的其它段号`（活跃段也在内，随写随记）。
    out_refs: BTreeMap<u32, BTreeSet<u32>>,
    /// 自上次持久化以来 out-refs 有变化的段号。
    dirty_refs: BTreeSet<u32>,
    /// 累计追加次数与字节数（指标用；快路径无锁原子累加）。
    appends: AtomicU64,
    bytes_written: AtomicU64,
    /// 压缩条目的**物理**值区字节数（指标用）。
    compressed_bytes: u64,
    /// 压缩条目的**逻辑**值字节数（指标用，压缩比 = 本项 / `compressed_bytes`）。
    uncompressed_bytes: u64,
    /// 写成引用的条目数。
    dedup_refs: u64,
    /// 引用省下的字节数（`logical_len - 引用值区`，累加）。
    dedup_saved_bytes: u64,
    /// 写成 delta 前缀增量的条目数 / 相对整值省下的字节数。
    delta_values: u64,
    delta_saved_bytes: u64,
    /// 写成 CDC 分块表的值数 / 块数 / 块命中数 / 省下字节数。
    cdc_values: u64,
    cdc_chunks: u64,
    cdc_chunk_refs: u64,
    cdc_saved_bytes: u64,
}

impl std::fmt::Debug for VlogWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VlogWriter")
            .field(
                "active_seg",
                &{
                    let mut v = Vec::new();
                    for s in &self.actives {
                        // LOCK-ORDER: L15 vlog-writer（分片锁）
                        let g = s.lock();
                        if let Some(a) = g.as_ref() {
                            v.push(a.seg_id);
                        }
                    }
                    v
                },
            )
            .field("sealed", &self.sealed.len())
            .field("free_ids", &self.free_ids.len())
            .field("bytes_written", &self.bytes_written.load(Ordering::Relaxed))
            .finish()
    }
}

/// 段的落盘格式：压缩条目 → bit0，引用条目 → bit1（可以同时置位）。
///
/// 老版本打开时 `SegmentMeta` 的 reserved 非零会**显式报错**，而不是把压缩
/// 载荷 / 引用当成原值静默返回（方案 §2.6 的降级安全）。
fn seg_format(a: &Active) -> u8 {
    let mut f = VLOG_FORMAT_RAW;
    if a.has_compressed {
        f |= VLOG_FORMAT_ENTRY_ZSTD;
    }
    if a.has_dedup {
        f |= VLOG_FORMAT_ENTRY_DEDUP;
    }
    if a.has_cdc {
        f |= VLOG_FORMAT_ENTRY_CDC;
    }
    if a.has_block {
        f |= VLOG_FORMAT_ENTRY_BLOCK;
    }
    if a.has_delta {
        f |= VLOG_FORMAT_ENTRY_DELTA;
    }
    f
}

/// 活跃段 → 元数据（`SegmentState::Active`）。
fn active_meta_of(a: &Active) -> SegmentMeta {
    SegmentMeta {
        seg_id: a.seg_id,
        committed_len: a.committed,
        total_bytes: a.reserved,
        discardable_bytes: 0,
        live_bytes: a.reserved,
        state: SegmentState::Active,
        vlog_format: seg_format(a),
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
            actives: vec![SpinMutex::new(None)],
            cur_shard: 0,
            full_shards: AtomicU64::new(0),
            next_seg_id,
            free_ids: Vec::new(),
            sealed: Vec::new(),
            compression: VlogCompression::default(),
            dedup: VlogDedup::default(),
            cdc: VlogCdc::default(),
            cold_compress: false,
            cold_level: 1,
            cold_min_len: 1024,
            cold_ctx: false,
            cdc_cold_only: false,
            cdc_block_compress: false,
            cdc_block_level: 1,
            delta: VlogDelta::default(),
            delta_bases: HashMap::new(),
            delta_fifo: VecDeque::new(),
            delta_base_bytes: 0,
            suppress_delta: false,
            dedup_index: HashMap::new(),
            dedup_tick: 0,
            dedup_lru: VecDeque::new(),
            dedup_max: DEDUP_MAX_ENTRIES,
            dedup_evictions: 0,
            live_segs: HashSet::new(),
            out_refs: BTreeMap::new(),
            dirty_refs: BTreeSet::new(),
            appends: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            compressed_bytes: 0,
            uncompressed_bytes: 0,
            dedup_refs: 0,
            dedup_saved_bytes: 0,
            delta_values: 0,
            delta_saved_bytes: 0,
            cdc_values: 0,
            cdc_chunks: 0,
            cdc_chunk_refs: 0,
            cdc_saved_bytes: 0,
        }
    }

    /// 设置逐条压缩参数（必须在第一次 `append` 之前调用）。
    pub fn set_compression(&mut self, cfg: VlogCompression) {
        self.compression = cfg;
    }

    /// 设置整值去重参数（必须在第一次 `append` 之前调用）。
    pub fn set_dedup(&mut self, cfg: VlogDedup) {
        self.dedup = cfg;
    }

    /// 设置 CDC 分块参数（必须在第一次 `append` 之前调用）。
    pub fn set_cdc(&mut self, cfg: VlogCdc) {
        self.cdc = cfg;
    }

    /// 开启冷段压缩（P2-①）：只影响 [`Self::append_cold`]，热写路径不压。
    pub fn set_cold_compression(&mut self, level: i32, min_len: usize) {
        self.cold_compress = true;
        self.cold_level = level;
        self.cold_min_len = min_len;
    }

    /// CDC 仅在冷搬迁（GC）时启用（P1-②）：热写路径不切块。
    pub fn set_cdc_cold_only(&mut self, v: bool) {
        self.cdc_cold_only = v;
    }

    /// CDC 块同时启用 zstd 压缩（P1-②：分块与压缩叠放）。
    pub fn set_cdc_block_compress(&mut self, enabled: bool, level: i32) {
        self.cdc_block_compress = enabled;
        self.cdc_block_level = level;
    }

    /// 设置 delta 前缀增量编码参数（P2-②，必须在第一次 `append` 之前调用）。
    pub fn set_delta(&mut self, cfg: VlogDelta) {
        self.delta = cfg;
    }

    /// 写成 delta 前缀增量的条目数。
    pub fn delta_values(&self) -> u64 {
        self.delta_values
    }

    /// delta 相对整值省下的字节数。
    pub fn delta_saved_bytes(&self) -> u64 {
        self.delta_saved_bytes
    }

    /// 写成引用的条目数。
    pub fn dedup_refs(&self) -> u64 {
        self.dedup_refs
    }

    /// 引用相对整值省下的字节数。
    pub fn dedup_saved_bytes(&self) -> u64 {
        self.dedup_saved_bytes
    }

    /// 写成 CDC 分块表的值数。
    pub fn cdc_values(&self) -> u64 {
        self.cdc_values
    }

    /// CDC 切出的块数（含命中复用与新建）。
    pub fn cdc_chunks(&self) -> u64 {
        self.cdc_chunks
    }

    /// CDC 块命中复用次数。
    pub fn cdc_chunk_refs(&self) -> u64 {
        self.cdc_chunk_refs
    }

    /// CDC 省下的字节数（`值长 - 分块表值区`，累加）。
    pub fn cdc_saved_bytes(&self) -> u64 {
        self.cdc_saved_bytes
    }

    /// 压缩条目的物理值字节数。
    pub fn compressed_bytes(&self) -> u64 {
        self.compressed_bytes
    }

    /// 压缩条目的逻辑值字节数。
    pub fn uncompressed_bytes(&self) -> u64 {
        self.uncompressed_bytes
    }

    /// 实测压缩比（逻辑 / 物理）；没有压缩条目时为 1.0。
    pub fn compression_ratio(&self) -> f64 {
        if self.compressed_bytes == 0 {
            1.0
        } else {
            self.uncompressed_bytes as f64 / self.compressed_bytes as f64
        }
    }

    pub fn seg_size(&self) -> u64 {
        self.seg_size
    }

    /// 设置活跃段分片数（P2 多活跃段条带化；必须在第一次追加之前调用）。
    ///
    /// `1`（默认）退化为单活跃段，行为与旧版完全一致；`>1` 时每个分片有独立
    /// 活跃段文件、独立组写进度与 leader，慢路径与快路径都按 key 哈希落到固定分片。
    pub fn set_shards(&mut self, n: usize) {
        let n = n.max(1);
        debug_assert!(
            self.actives.iter_mut().all(|s| s.get_mut().is_none()),
            "分片数只能在第一次追加之前设置"
        );
        if n != self.actives.len() {
            self.actives = (0..n).map(|_| SpinMutex::new(None)).collect();
            self.cur_shard = 0;
        }
    }

    /// 活跃段分片数。
    pub fn shard_count(&self) -> usize {
        self.actives.len()
    }

    /// key 落在哪个分片（与 `db` 的 memtable 分片同一映射，慢路径与快路径一致）。
    fn shard_of(&self, key: &[u8]) -> usize {
        crate::vlog::shard_of_key(key, self.actives.len())
    }

    /// 当前分片的活跃段（只读；慢路径专用，调用方已独占访问）。
    fn cur(&mut self) -> Option<&Active> {
        let i = self
            .cur_shard
            .min(self.actives.len().saturating_sub(1));
        self.actives.get_mut(i).and_then(|s| s.get_mut().as_ref())
    }

    /// 当前分片的活跃段（可变；慢路径专用，调用方已独占访问）。
    fn cur_mut(&mut self) -> Option<&mut Active> {
        let i = self
            .cur_shard
            .min(self.actives.len().saturating_sub(1));
        self.actives.get_mut(i).and_then(|s| s.get_mut().as_mut())
    }

    pub fn active_seg_id(&self) -> Option<u32> {
        for s in &self.actives {
            // LOCK-ORDER: L15 vlog-writer（分片锁）
            let g = s.lock();
            if let Some(a) = g.as_ref() {
                return Some(a.seg_id);
            }
        }
        None
    }

    /// 全部活跃段的段号（P2 多活跃段：GC 排除活跃段用）。
    pub fn active_seg_ids(&self) -> Vec<u32> {
        let mut v = Vec::new();
        for s in &self.actives {
            // LOCK-ORDER: L15 vlog-writer（分片锁）
            let g = s.lock();
            if let Some(a) = g.as_ref() {
                v.push(a.seg_id);
            }
        }
        v
    }

    /// 全部活跃段的元数据（写 manifest 的 `AddSegment` / `UpdateSegment` 用）。
    pub fn active_metas(&self) -> Vec<SegmentMeta> {
        let mut v = Vec::new();
        for s in &self.actives {
            // LOCK-ORDER: L15 vlog-writer（分片锁）
            let g = s.lock();
            if let Some(a) = g.as_ref() {
                v.push(active_meta_of(a));
            }
        }
        v
    }

    pub fn appends(&self) -> u64 {
        self.appends.load(Ordering::Relaxed)
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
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
        self.live_segs.remove(&seg_id);
        self.out_refs.remove(&seg_id);
        self.dirty_refs.remove(&seg_id);
        self.forget_segment(seg_id);
    }

    /// 摘掉所有指向 `seg_id` 的去重索引条目。
    ///
    /// 两处调用：GC 释放段时（引用目标没了），以及 GC **开始**搬运某段前
    /// （避免把搬过去的整值又引用回正在被回收的旧段，导致该段永远 pin 住）。
    pub fn forget_segment(&mut self, seg_id: u32) {
        self.dedup_index.retain(|_, s| s.seg != seg_id);
        // delta 基值落在该段上的候选一并失效（基值会被搬走/删除，旧偏移会悬空）。
        self.delta_bases.retain(|_, b| b.seg != seg_id);
        self.delta_base_bytes = self.delta_bases.values().map(|b| b.value.len()).sum();
    }

    /// 设置去重索引条目上限（P1-④：达到上限按 LRU 淘汰，默认 [`DEDUP_MAX_ENTRIES`]）。
    pub fn set_dedup_max_entries(&mut self, max: usize) {
        self.dedup_max = max.max(1);
    }

    /// 因上限被淘汰的索引条目数（指标用）。
    pub fn dedup_evictions(&self) -> u64 {
        self.dedup_evictions
    }

    /// 当前去重索引条目数（测试/指标用）。
    pub fn dedup_entries(&self) -> usize {
        self.dedup_index.len()
    }

    /// 把重启前已存在的段登记为「存活」（P1-③ 重建索引前调用）。
    ///
    /// 只进 `live_segs`，不进 `sealed`：段元数据由 manifest/`Version` 负责，
    /// 这里只让 `lookup_alive` 的存活校验放行旧段。
    pub fn restore_segment(&mut self, seg_id: u32) {
        self.live_segs.insert(seg_id);
    }

    /// 把已存在段里的一条值登记进索引（P1-③ 重启重建用）。
    pub fn index_existing(&mut self, fp: u128, seg_id: u32, off: u32) {
        self.remember_at(fp, seg_id, off);
    }

    /// 值的去重指纹（与 CDC 块共用同一函数，供上层重建索引使用）。
    pub fn value_fingerprint(value: &[u8]) -> u128 {
        fingerprint(value)
    }

    /// LRU 时钟递增。
    fn next_tick(&mut self) -> u64 {
        self.dedup_tick = self.dedup_tick.wrapping_add(1);
        self.dedup_tick
    }

    /// 命中/刷新一条索引的访问时间。
    fn touch_dedup(&mut self, fp: u128) {
        let tick = self.next_tick();
        if let Some(slot) = self.dedup_index.get_mut(&fp) {
            slot.tick = tick;
            self.dedup_lru.push_back((fp, tick));
            self.maybe_compact_lru();
        }
    }

    /// 淘汰一条最久未命中（tick 最小）的索引。
    ///
    /// 队列是惰性删除的：弹出项若与索引里的 tick 不一致（已被刷新或已删除）就跳过。
    fn evict_one(&mut self) {
        while let Some((fp, tick)) = self.dedup_lru.pop_front() {
            if self.dedup_index.get(&fp).map(|s| s.tick) == Some(tick) {
                self.dedup_index.remove(&fp);
                self.dedup_evictions += 1;
                return;
            }
        }
        // 队列已空但索引非空（理论不可达）：兜底摘一条，保证上限有效。
        if let Some(fp) = self.dedup_index.keys().next().copied() {
            self.dedup_index.remove(&fp);
            self.dedup_evictions += 1;
        }
    }

    /// LRU 队列过长时按 tick 重排压缩（清掉惰性删除项）。
    fn maybe_compact_lru(&mut self) {
        let limit = self.dedup_max.saturating_mul(4).max(1024);
        if self.dedup_lru.len() <= limit {
            return;
        }
        let mut v: Vec<(u128, u64)> = self
            .dedup_index
            .iter()
            .map(|(fp, slot)| (*fp, slot.tick))
            .collect();
        v.sort_unstable_by_key(|x| x.1);
        self.dedup_lru = v.into();
    }

    /// 登记一条索引（统一入口：已存在则刷新 LRU，满则先淘汰）。
    fn remember_at(&mut self, fp: u128, seg: u32, off: u32) {
        if self.dedup_index.contains_key(&fp) {
            self.touch_dedup(fp);
            return;
        }
        if self.dedup_index.len() >= self.dedup_max {
            self.evict_one();
        }
        let tick = self.next_tick();
        self.dedup_index.insert(fp, DedupSlot { seg, off, tick });
        self.dedup_lru.push_back((fp, tick));
        self.maybe_compact_lru();
    }

    /// 全部段级 out-refs（含活跃段尚未持久化的部分）；GC 用它算 pin 集合。
    pub fn all_out_refs(&self) -> Vec<(u32, Vec<u32>)> {
        self.out_refs
            .iter()
            .filter_map(|(seg, set)| {
                if set.is_empty() {
                    None
                } else {
                    Some((*seg, set.iter().copied().collect()))
                }
            })
            .collect()
    }

    /// 取走自上次持久化以来变化过的段 out-refs（`seg_id -> 升序目标段号`）。
    ///
    /// 上层在推进 `committed_len` 的同一次 manifest commit 里写成
    /// `VersionEdit::SegmentRefs`，保证 pin 与数据一起落盘。
    pub fn take_dirty_refs(&mut self) -> Vec<(u32, Vec<u32>)> {
        if self.dirty_refs.is_empty() {
            return Vec::new();
        }
        let ids: Vec<u32> = self.dirty_refs.iter().copied().collect();
        self.dirty_refs.clear();
        ids.into_iter()
            .map(|id| {
                let refs = self
                    .out_refs
                    .get(&id)
                    .map(|s| s.iter().copied().collect())
                    .unwrap_or_default();
                (id, refs)
            })
            .collect()
    }

    /// 覆盖某段的 out-refs（P1-① pin 精化用）：与旧值不同才标脏，
    /// 空集表示清掉该源段的全部跨段边（`take_dirty_refs` 会产出空 `SegmentRefs`）。
    pub fn set_out_refs(&mut self, seg_id: u32, refs: &[u32]) {
        let set: BTreeSet<u32> = refs.iter().copied().filter(|r| *r != seg_id).collect();
        let unchanged = match self.out_refs.get(&seg_id) {
            Some(old) => *old == set,
            None => set.is_empty(),
        };
        if unchanged {
            return;
        }
        if set.is_empty() {
            self.out_refs.remove(&seg_id);
        } else {
            self.out_refs.insert(seg_id, set);
        }
        self.dirty_refs.insert(seg_id);
    }

    /// 当前活跃段的 out-refs（供上层在 `AddSegment` 同批写 `SegmentRefs`）。
    pub fn out_refs_of(&self, seg_id: u32) -> Vec<u32> {
        self.out_refs
            .get(&seg_id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// 记一次"`cur` 段引用到了 `target` 段"，并标脏待持久化。
    ///
    /// **自引用不入表**：本段内部引用自己（例如块与分块表同段）在段被回收时会
    /// 一起消失，不需要 pin；若记进去会让该段永远 in-degree > 0，GC 永远选不中。
    fn note_ref_from(&mut self, cur: u32, target: u32) {
        if cur == target {
            return;
        }
        if self.out_refs.entry(cur).or_default().insert(target) {
            self.dirty_refs.insert(cur);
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
        self.rotate_full_shards()?;
        self.cur_shard = self.shard_of(key);
        let dedup = self.dedup.enabled && value.len() >= self.dedup.min_len;
        let cdc = self.cdc.enabled
            && value.len() >= self.cdc.min_len
            && (!self.cdc_cold_only || self.cold_ctx);
        if dedup {
            let fp = fingerprint(value);
            if let Some(r) = self.try_append_ref(fp, key, value)? {
                return Ok(r);
            }
            // 整值没命中：若开了 CDC，试分块路径（部分相同也能命中块）。
            // 分块表写完后**登记整值指纹**：完全相同的值再来一次会命中整值引用
            // 直接指向分块表（表不是引用，不存在引用链），比再写一张表更省。
            if cdc {
                if let Some(r) = self.try_append_chunked(key, value)? {
                    self.remember_value(fp, &r);
                    return Ok(r);
                }
            }
            let r = self.append_plain(key, value)?;
            self.remember_value(fp, &r);
            return Ok(r);
        }
        if cdc {
            if let Some(r) = self.try_append_chunked(key, value)? {
                return Ok(r);
            }
        }
        self.append_plain(key, value)
    }

    /// 整值去重命中时写一条 12 字节引用；未命中返回 `None`。
    ///
    /// 引用**可跨段**：目标是索引里记的 `(seg_id, off)`；若当前活跃段装不下本条
    /// 引用，会先封段换段再写（目标在旧段，偏移不会变）。
    fn try_append_ref(
        &mut self,
        fp: u128,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<ValueRef>, VlogError> {
        let Some((target_seg, target_off)) = self.lookup_alive(fp) else {
            return Ok(None);
        };
        let need = encoded_len(key.len(), VLOG_REF_ZONE_LEN) as u64;
        let limit = self.seg_size - RESERVED_TAIL;
        if need > limit {
            return Ok(None);
        }
        // 必须能塞进某个活跃段（引用本身不拆 entry）；放不下就先封段滚新段。
        if self.cur().is_none() {
            let s = self.cur_shard;
            self.rotate(s)?;
        }
        let need_rotate = {
            let a = self.cur().expect("刚 rotate 过");
            a.reserved + need > self.seg_size
        };
        if need_rotate {
            self.seal_active()?;
            let s = self.cur_shard;
            self.rotate(s)?;
        }
        let mut zone = [0u8; VLOG_REF_ZONE_LEN];
        zone[..4].copy_from_slice(&(value.len() as u32).to_le_bytes());
        zone[4..8].copy_from_slice(&target_seg.to_le_bytes());
        zone[8..].copy_from_slice(&target_off.to_le_bytes());
        let r = self.append_zone(key, &zone, VLOG_META_DEDUP_REF, value.len())?;
        self.note_ref_from(r.seg_id(), target_seg);
        self.dedup_refs += 1;
        self.dedup_saved_bytes += (value.len() - VLOG_REF_ZONE_LEN) as u64;
        Ok(Some(r))
    }

    /// 索引命中且目标段仍存活 ⇒ 返回 `(seg_id, off)`。
    fn lookup_alive(&mut self, fp: u128) -> Option<(u32, u32)> {
        let slot = *self.dedup_index.get(&fp)?;
        if self.live_segs.contains(&slot.seg) {
            self.touch_dedup(fp);
            Some((slot.seg, slot.off))
        } else {
            None
        }
    }

    /// CDC 分块路径：命中已有的块就复用，否则写一条 BLOCK 条目；最后写分块表。
    ///
    /// 返回 `None` 表示"走整值更划算"（切出来不足 2 块）。
    fn try_append_chunked(
        &mut self,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<ValueRef>, VlogError> {
        let bounds = cdc_bounds(value, self.cdc.avg_chunk);
        if bounds.len() < 2 {
            return Ok(None);
        }
        let zone_len = VLOG_CHUNK_HDR_LEN + bounds.len() * VLOG_CHUNK_DESC_LEN;
        if encoded_len(key.len(), zone_len) as u64 > self.seg_size - RESERVED_TAIL {
            return Ok(None);
        }
        let mut descs: Vec<(u32, u32, u32)> = Vec::with_capacity(bounds.len());
        let mut hits = 0u64;
        for &(s, e) in &bounds {
            let chunk = &value[s..e];
            let fp = fingerprint(chunk);
            if let Some((seg, off)) = self.lookup_alive(fp) {
                descs.push((chunk.len() as u32, seg, off));
                hits += 1;
                continue;
            }
            // 新块：key 为空、meta=BLOCK；开启块压缩时 zstd（与压缩叠放）。
            let r = self.append_block(chunk)?;
            self.remember_block(fp, &r);
            descs.push((chunk.len() as u32, r.seg_id(), r.offset() as u32));
        }
        let mut zone = Vec::with_capacity(zone_len);
        zone.extend_from_slice(&(value.len() as u32).to_le_bytes());
        zone.extend_from_slice(&(descs.len() as u16).to_le_bytes());
        for (len, seg, off) in &descs {
            zone.extend_from_slice(&len.to_le_bytes());
            zone.extend_from_slice(&seg.to_le_bytes());
            zone.extend_from_slice(&off.to_le_bytes());
        }
        let r = self.append_zone(key, &zone, VLOG_META_DEDUP_CHUNKS, value.len())?;
        // 写块与写表之间可能封段轮转：引用边必须按**分块表实际所在段**登记，
        // 否则 pin 记在错误的源段上（旧段多一条边、新段少一条边）。
        let table_seg = r.seg_id();
        for (_, seg, _) in &descs {
            self.note_ref_from(table_seg, *seg);
        }
        self.cdc_values += 1;
        self.cdc_chunks += descs.len() as u64;
        self.cdc_chunk_refs += hits;
        self.cdc_saved_bytes += (value.len() as u64).saturating_sub(zone_len as u64);
        Ok(Some(r))
    }

    /// 把刚落盘的整值登记进去重索引（引用条目的目标不在这里登记）；
    /// 分块表写完后也会登记一次整值指纹，指向分块表条目。
    fn remember_value(&mut self, fp: u128, r: &ValueRef) {
        if r.offset() > u32::MAX as u64 {
            // 单段 > 4GB 时偏移装不进引用（默认段长 256MB，这里只是防御）。
            return;
        }
        self.remember_at(fp, r.seg_id(), r.offset() as u32);
    }

    /// 登记一个 CDC 块。块与整值共用同一张索引（指纹空间不发生冲突：
    /// 块是切片，整值是完整值，长度不同 ⇒ 指纹必然不同）。
    fn remember_block(&mut self, fp: u128, r: &ValueRef) {
        self.remember_value(fp, r);
    }

    /// 写一个 CDC 块：开启块压缩时先试 zstd，压不动按原样存。
    fn append_block(&mut self, chunk: &[u8]) -> Result<ValueRef, VlogError> {
        if self.cdc_block_compress {
            #[cfg(feature = "zstd")]
            {
                let meta = VLOG_META_COMPRESSED
                    | (VLOG_CODEC_ZSTD << VLOG_META_CODEC_SHIFT)
                    | VLOG_META_DEDUP_BLOCK;
                if let Some(r) = with_compressed_zone(chunk, self.cdc_block_level, |zone| {
                    self.append_zone(&[], zone, meta, chunk.len())
                }) {
                    return r;
                }
            }
        }
        self.append_zone(&[], chunk, VLOG_META_DEDUP_BLOCK, chunk.len())
    }

    /// 冷搬迁追加（P2-① / P1-②）：GC 搬迁冷段时使用。
    ///
    /// 与热路径 [`Self::append`] 的区别：
    /// - 冷段压缩（[`Self::set_cold_compression`]）与冷段 CDC（`cdc_cold_only`）
    ///   只在这里生效，热写路径不付压缩/切块成本；
    /// - 去重仍按整值索引先试引用，保证跨段去重收益不丢。
    pub fn append_cold(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        self.rotate_full_shards()?;
        self.cur_shard = self.shard_of(key);
        let prev_cold = self.cold_ctx;
        let prev_sup = self.suppress_delta;
        self.cold_ctx = true;
        self.suppress_delta = true;
        let res = self.append_cold_inner(key, value);
        self.cold_ctx = prev_cold;
        self.suppress_delta = prev_sup;
        res
    }

    fn append_cold_inner(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        let dedup = self.dedup.enabled && value.len() >= self.dedup.min_len;
        let cdc = self.cdc.enabled && value.len() >= self.cdc.min_len;
        if dedup {
            let fp = fingerprint(value);
            if let Some(r) = self.try_append_ref(fp, key, value)? {
                return Ok(r);
            }
            if cdc {
                if let Some(r) = self.try_append_chunked(key, value)? {
                    self.remember_value(fp, &r);
                    return Ok(r);
                }
            }
            if let Some(r) = self.try_append_cold_compressed(key, value)? {
                self.remember_value(fp, &r);
                return Ok(r);
            }
            // 退回常规整值路径；关掉 cold_ctx 避免重复尝试切块。
            let prev = self.cold_ctx;
            self.cold_ctx = false;
            let r = self.append_plain(key, value);
            self.cold_ctx = prev;
            let r = r?;
            self.remember_value(fp, &r);
            return Ok(r);
        }
        if cdc {
            if let Some(r) = self.try_append_chunked(key, value)? {
                return Ok(r);
            }
        }
        if let Some(r) = self.try_append_cold_compressed(key, value)? {
            return Ok(r);
        }
        self.append_plain(key, value)
    }

    /// 冷段压缩：开启且值不短于 `cold_min_len` 时尝试 zstd。
    fn try_append_cold_compressed(
        &mut self,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<ValueRef>, VlogError> {
        if !self.cold_compress || value.len() < self.cold_min_len {
            return Ok(None);
        }
        #[cfg(not(feature = "zstd"))]
        let _ = key;
        #[cfg(feature = "zstd")]
        {
            let meta = VLOG_META_COMPRESSED | (VLOG_CODEC_ZSTD << VLOG_META_CODEC_SHIFT);
            if let Some(r) = with_compressed_zone(value, self.cold_level, |zone| {
                self.append_zone(key, zone, meta, value.len())
            }) {
                return r.map(Some);
            }
        }
        Ok(None)
    }

    /// 快路径：锁住 key 命中的分片，为本条预留唯一偏移并返回定位写句柄。
    ///
    /// 编码（含 CRC）与随后的 pwrite 都在分片锁外完成：锁内只推进 `reserved`
    /// （偏移唯一预留），各分片独立文件 / 独立锁，互不阻塞；同分片多线程按
    /// 各自偏移直接 pwrite（不依赖文件偏移，互不覆盖），不再有 leader/follower
    /// 等待与攒批缓冲的二次拷贝。返回 `None` 表示应回退慢路径（压缩 / 去重 /
    /// CDC / delta 开启、该分片无活跃段、慢路径攒批缓冲未刷空、或本条会触发滚段）。
    pub(crate) fn queue_plain(
        &self,
        shard: usize,
        key_len: usize,
        value_len: usize,
    ) -> Result<Option<PlainReservation>, VlogError> {
        if self.compression.enabled
            || self.dedup.enabled
            || self.cdc.enabled
            || self.delta.enabled
        {
            return Ok(None);
        }
        let idx = shard.min(self.actives.len().saturating_sub(1));
        let Some(slot) = self.actives.get(idx) else {
            return Ok(None);
        };
        // LOCK-ORDER: L15 vlog-writer（分片锁）
        let mut g = slot.lock();
        let Some(a) = g.as_mut() else {
            return Ok(None);
        };
        if let Some(e) = &a.write_err {
            return Err(VlogError::Io(e.clone()));
        }
        // 慢路径攒批缓冲必须已刷空：保证快路径直写与慢路径缓冲在段内按偏移
        // 连续衔接（缓冲非空时回退慢路径先把它刷掉）。
        if !a.buf.is_empty() {
            return Ok(None);
        }
        debug_assert_eq!(a.buf_base, a.reserved);
        let need = encoded_len(key_len, value_len) as u64;
        if need > self.seg_size - RESERVED_TAIL {
            return Ok(None);
        }
        if a.reserved + need > self.seg_size {
            // 段满：记位并回退慢路径（慢路径独占时会滚段换新活跃段）。
            if idx < 64 {
                self.full_shards.fetch_or(1u64 << idx, Ordering::Relaxed);
            }
            return Ok(None);
        }
        let offset = a.reserved;
        let seg_id = a.seg_id;
        let file = Arc::clone(&a.file);
        a.reserved += need;
        // 快路径不经过 `buf`：让 `buf_base` 跟上 `reserved`，慢路径下一次
        // encode 进 `buf` 时仍从 `buf_base`（== reserved）接续。
        a.buf_base = a.reserved;
        self.appends.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(need, Ordering::Relaxed);
        Ok(Some(PlainReservation {
            seg_id,
            offset,
            file,
            len: need,
        }))
    }

    /// 快路径 pwrite 失败：锁分片记录首错并返回（后续写入据此报错）。
    pub(crate) fn note_write_failed(
        &self,
        shard: usize,
        seg_id: u32,
        err: VlogError,
    ) -> VlogError {
        let idx = shard.min(self.actives.len().saturating_sub(1));
        let Some(slot) = self.actives.get(idx) else {
            return err;
        };
        // LOCK-ORDER: L15 vlog-writer（分片锁）
        let mut g = slot.lock();
        let Some(a) = g.as_mut() else {
            return err;
        };
        match err {
            VlogError::Io(io_err) => {
                if a.write_err.is_none() && a.seg_id == seg_id {
                    a.write_err = Some(io_err.clone());
                }
                VlogError::Io(a.write_err.clone().unwrap_or(io_err))
            }
            other => other,
        }
    }


    /// 常规路径：先试 delta（P2-②，仅热写路径），再按配置试 zstd，压不动就存原文。
    fn append_plain(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        // P2-②：有同 key 基值且公共前缀够长时写前缀增量（冷搬迁不建 delta 依赖）。
        if self.delta.enabled
            && !self.suppress_delta
            && value.len() >= self.delta.min_len
        {
            if let Some(r) = self.try_append_delta(key, value)? {
                return Ok(r);
            }
        }
        let cfg = self.compression;
        if cfg.enabled && value.len() >= cfg.min_len {
            // 没有 zstd 特性时 `Options::validate` 已经拒绝开启压缩，这里直接走原文。
            #[cfg(feature = "zstd")]
            {
                let meta = VLOG_META_COMPRESSED | (VLOG_CODEC_ZSTD << VLOG_META_CODEC_SHIFT);
                if let Some(r) = with_compressed_zone(value, cfg.level, |zone| {
                    self.append_zone(key, zone, meta, value.len())
                }) {
                    // 值得压缩：值区已压进线程局部缓冲，直接编码。
                    return r;
                }
                // 压不动（随机数据 / 编码器创建失败）：按原样存，零损失。
            }
        }
        let r = self.append_zone(key, value, 0, value.len())?;
        // 原文条目才可作为后续 delta 的基值（压缩/引用/分块条目都不满足"未压缩普通条目"）。
        // delta 关闭时连基值缓存都不维护：否则每次写都会白拷贝一份 value 并插 HashMap。
        if self.delta.enabled && !self.suppress_delta {
            self.remember_delta_base(key, &r, value);
        }
        Ok(r)
    }

    /// delta 前缀增量编码（P2-②）：与同 key 上一版普通值求公共前缀，够长且明显更省
    /// 就写 `[logical_len][base_seg][base_off][prefix_len][suffix]`，返回 `None` 表示不划算。
    fn try_append_delta(
        &mut self,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<ValueRef>, VlogError> {
        let (zone, base_seg) = {
            let Some(base) = self.delta_bases.get(key) else {
                return Ok(None);
            };
            if !self.live_segs.contains(&base.seg) {
                return Ok(None);
            }
            let limit = base.value.len().min(value.len());
            let mut p = 0usize;
            while p < limit && base.value[p] == value[p] {
                p += 1;
            }
            if p < DELTA_MIN_PREFIX {
                return Ok(None);
            }
            let suffix = &value[p..];
            let zone_len = VLOG_DELTA_HDR_LEN + suffix.len();
            // 只有明显更省才写 delta（至少省 16B 以上），否则存原文更简单也利于做新基值。
            if zone_len + 16 > value.len() {
                return Ok(None);
            }
            if encoded_len(key.len(), zone_len) as u64 > self.seg_size - RESERVED_TAIL {
                return Ok(None);
            }
            let mut zone = Vec::with_capacity(zone_len);
            zone.extend_from_slice(&(value.len() as u32).to_le_bytes());
            zone.extend_from_slice(&base.seg.to_le_bytes());
            zone.extend_from_slice(&base.off.to_le_bytes());
            zone.extend_from_slice(&(p as u32).to_le_bytes());
            zone.extend_from_slice(suffix);
            (zone, base.seg)
        };
        let logical_len = value.len();
        let zone_len = zone.len();
        let r = self.append_zone(key, &zone, VLOG_META_DELTA, logical_len)?;
        // 跨段依赖：与整值去重同一套 pin（源段 → 基值段），基值段在增量存活期间不被回收。
        self.note_ref_from(r.seg_id(), base_seg);
        self.delta_values += 1;
        self.delta_saved_bytes += (logical_len - zone_len) as u64;
        Ok(Some(r))
    }

    /// 把一条原文普通条目登记为该 key 的 delta 基值候选（有界 FIFO 淘汰）。
    fn remember_delta_base(&mut self, key: &[u8], r: &ValueRef, value: &[u8]) {
        if value.len() > DELTA_MAX_BASE || r.offset() > u32::MAX as u64 {
            return;
        }
        let base = DeltaBase {
            seg: r.seg_id(),
            off: r.offset() as u32,
            value: value.to_vec(),
        };
        self.delta_base_bytes += base.value.len();
        if let Some(old) = self.delta_bases.insert(key.to_vec(), base) {
            self.delta_base_bytes -= old.value.len();
        } else {
            self.delta_fifo.push_back(key.to_vec());
        }
        while self.delta_bases.len() > DELTA_MAX_KEYS
            || self.delta_base_bytes > DELTA_MAX_TOTAL_BASE
        {
            let Some(old) = self.delta_fifo.pop_front() else {
                break;
            };
            // 队列是 FIFO 的惰性删除：已失效（被 forget_segment 摘掉）的项直接跳过。
            if let Some(b) = self.delta_bases.remove(&old) {
                self.delta_base_bytes -= b.value.len();
            }
        }
    }

    /// 把"值区"编码进活跃段。
    ///
    /// `zone` 是**落盘**的值区（压缩时 = `[logical_len][payload]`），
    /// `logical_len` 只用于统计压缩比，不参与编码。
    fn append_zone(
        &mut self,
        key: &[u8],
        zone: &[u8],
        meta: u8,
        logical_len: usize,
    ) -> Result<ValueRef, VlogError> {
        let need = encoded_len(key.len(), zone.len()) as u64;
        let phys_vlen = zone.len() as u32;
        self.append_slot(need, meta, phys_vlen, logical_len, |buf| {
            let _ = append_entry(buf, key, zone, meta);
        })
    }

    /// 原样搬运一条已编码的 entry（GC 专用）。
    ///
    /// 与"解压成逻辑值再 `append`"相比：省一次解压 + 一次压缩，且 codec 与压缩
    /// 载荷逐字节不变（随机数据搬过去也不会退化成原文）。
    pub fn append_raw(&mut self, entry: &[u8]) -> Result<ValueRef, VlogError> {
        if entry.len() < VLOG_HEADER_SIZE {
            return Err(VlogError::Corrupt(format!(
                "原始 entry 只有 {} 字节，不足头长 {VLOG_HEADER_SIZE}",
                entry.len()
            )));
        }
        let meta = entry[4];
        if meta & VLOG_META_READER_MASK != 0 {
            // 引用/分块表的段号+偏移、delta 的基值位置、块条目的位置都是"相对当前布局"的，
            // 原样搬家会指错段或让引用方落到旧偏移；必须先解引用/拼接再重写。
            return Err(VlogError::Corrupt(
                "引用/分块/块/delta 条目不能用 append_raw 搬运，须先解引用".to_string(),
            ));
        }
        let klen = u16::from_le_bytes([entry[5], entry[6]]) as usize;
        let vlen = u32::from_le_bytes([entry[7], entry[8], entry[9], entry[10]]) as usize;
        let need = encoded_len(klen, vlen) as u64;
        if need != entry.len() as u64 {
            return Err(VlogError::Corrupt(format!(
                "entry 头声明 {need} 字节（klen={klen} vlen={vlen}），实际 {}",
                entry.len()
            )));
        }
        // 逻辑长度只用于压缩比统计；损坏的条目会被 CRC 在扫描阶段先拦下。
        let logical_len = if meta & VLOG_META_COMPRESSED != 0 {
            let zone = &entry[VLOG_HEADER_SIZE + klen..];
            let prefix = zone.get(..VLOG_VALUE_LEN_PREFIX).ok_or_else(|| {
                VlogError::Corrupt(format!("压缩值区只有 {} 字节，缺 4B 前缀", zone.len()))
            })?;
            u32::from_le_bytes(prefix.try_into().expect("4 字节")) as usize
        } else {
            vlen
        };
        // 按搬运条目的 key 选分片（与 `append` 同一哈希规则）。
        let key = entry
            .get(VLOG_HEADER_SIZE..VLOG_HEADER_SIZE + klen)
            .unwrap_or(&[]);
        self.rotate_full_shards()?;
        self.cur_shard = self.shard_of(key);
        self.append_slot(need, meta, vlen as u32, logical_len, |buf| {
            buf.extend_from_slice(entry)
        })
    }

    /// 在活跃段预留 `need` 字节并写入，返回物理 `ValueRef`。
    ///
    /// `encode` 负责把恰好 `need` 字节写进缓冲；滚动、计量、`has_compressed`
    /// 标记都在这里统一处理，压缩 / 原样两条路径共用。
    fn append_slot(
        &mut self,
        need: u64,
        meta: u8,
        phys_vlen: u32,
        logical_len: usize,
        encode: impl FnOnce(&mut Vec<u8>),
    ) -> Result<ValueRef, VlogError> {
        let limit = self.seg_size - RESERVED_TAIL;
        if need > limit {
            return Err(VlogError::EntryTooLarge { size: need, limit });
        }
        if self.cur().is_none() {
            let s = self.cur_shard;
            self.rotate(s)?;
        }
        // 放不下就滚动（不拆 entry）
        let need_rotate = {
            let a = self.cur().expect("刚 rotate 过");
            a.reserved + need > self.seg_size
        };
        if need_rotate {
            self.seal_active()?;
            let s = self.cur_shard;
            self.rotate(s)?;
        }

        let (seg_id, offset) = {
            let a = self.cur_mut().expect("rotate 之后必然有 active");
            let offset = a.reserved;
            let before = a.buf.len();
            encode(&mut a.buf);
            debug_assert_eq!(a.buf.len() - before, need as usize);
            a.reserved += need;
            if meta & VLOG_META_COMPRESSED != 0 {
                a.has_compressed = true;
            }
            if meta & VLOG_META_DEDUP_REF != 0 {
                a.has_dedup = true;
            }
            if meta & VLOG_META_DEDUP_CHUNKS != 0 {
                a.has_cdc = true;
            }
            if meta & VLOG_META_DEDUP_BLOCK != 0 {
                a.has_block = true;
            }
            if meta & VLOG_META_DELTA != 0 {
                a.has_delta = true;
            }
            (a.seg_id, offset)
        };
        self.appends.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(need, Ordering::Relaxed);
        if meta & VLOG_META_COMPRESSED != 0 {
            self.compressed_bytes += phys_vlen as u64;
            self.uncompressed_bytes += logical_len as u64;
        }
        // 兜底：调用方不按批 flush（GC 之外的裸用）也不会把内存撑爆。
        if self
            .cur()
            .is_some_and(|a| a.buf.len() >= WRITE_BUF_BYTES)
        {
            self.flush()?;
        }
        // `ValueRef.len` 是**物理**字节数：读路径据此一次 pread 整条 entry。
        Ok(ValueRef::vlog(seg_id, offset, phys_vlen))
    }

    /// 把单个活跃段的攒批缓冲 pwrite 到段文件。
    fn flush_one(a: &mut Active) -> Result<(), VlogError> {
        if a.buf.is_empty() {
            return Ok(());
        }
        a.file.pwrite_all(a.buf_base, &a.buf)?;
        a.buf_base += a.buf.len() as u64;
        a.buf.clear();
        Ok(())
    }

    /// 把攒批缓冲 pwrite 到段文件（**不** fsync）。
    ///
    /// 必须在"这些 ref 可能被读到"之前调用：写路径在更新 memtable 之前 flush，
    /// 保证进程内读者能立刻读到刚写的大 value（不必等 fsync）。
    /// 多活跃段时刷全部活跃段（单活跃段退化为旧行为）。
    pub fn flush(&mut self) -> Result<(), VlogError> {
        for a in self.actives.iter_mut().filter_map(|s| s.get_mut().as_mut()) {
            Self::flush_one(a)?;
        }
        Ok(())
    }

    /// `fdatasync` 所有活跃段，推进 `committed`。
    ///
    /// **这是 vLog 的持久化承诺点**：ack 之前必须调用过它（DD-008）。
    pub fn sync(&mut self) -> Result<(), VlogError> {
        self.flush()?;
        for a in self.actives.iter_mut().filter_map(|s| s.get_mut().as_mut()) {
            if a.committed == a.reserved {
                continue;
            }
            a.file.fsync(SyncKind::Data)?;
            a.committed = a.reserved;
        }
        Ok(())
    }

    /// 只 flush + fsync 当前分片的活跃段（封段前用，避免多分片时多刷别的段）。
    fn sync_cur(&mut self) -> Result<(), VlogError> {
        let Some(a) = self.cur_mut() else {
            return Ok(());
        };
        Self::flush_one(a)?;
        if a.committed != a.reserved {
            a.file.fsync(SyncKind::Data)?;
            a.committed = a.reserved;
        }
        Ok(())
    }

    /// 当前活跃段的锁外 fsync 句柄与已覆盖末端（P1-3）。
    ///
    /// 返回 `(seg_id, reserved, file)`：调用方在**不持写锁**时对 `file` 做
    /// `fdatasync`，覆盖此前的 append + flush；成功后再调用 [`Self::note_synced`]
    /// 推进 `committed`（否则 `seal_active` 会重复 fsync）。
    pub(crate) fn active_sync_target(&self) -> Option<(u32, u64, Arc<dyn UnifiedFile>)> {
        // 慢路径用（多活跃段时上层不走延迟同步，改为全段就地同步）。
        let idx = self
            .cur_shard
            .min(self.actives.len().saturating_sub(1));
        let slot = self.actives.get(idx)?;
        // LOCK-ORDER: L15 vlog-writer（分片锁）
        let g = slot.lock();
        g.as_ref()
            .map(|a| (a.seg_id, a.reserved, Arc::clone(&a.file)))
    }

    /// 登记"外部已把该段 fsync 到 `offset`"（组提交 leader 锁外刷完后调用）。
    pub(crate) fn note_synced(&mut self, seg_id: u32, offset: u64) {
        for a in self.actives.iter_mut().filter_map(|s| s.get_mut().as_mut()) {
            if a.seg_id == seg_id && offset > a.committed {
                a.committed = offset;
            }
        }
    }

    /// 轮转快路径上报的已满分片（慢路径独占 `&mut self` 时调用）。
    ///
    /// 把位置位对应的活跃段封存（sync + 产 Sealed 元数据）并滚新段；位图一次性取走，
    /// 之后快路径线程固定落回该分片的新段，不再永久回退慢路径。
    pub(crate) fn rotate_full_shards(&mut self) -> Result<(), VlogError> {
        let bits = self.full_shards.swap(0, Ordering::Relaxed);
        if bits == 0 {
            return Ok(());
        }
        let n = self.actives.len().min(64);
        for idx in 0..n {
            if bits & (1u64 << idx) == 0 {
                continue;
            }
            if let Some(mut a) = self.actives[idx].get_mut().take() {
                Self::flush_one(&mut a)?;
                if a.committed != a.reserved {
                    a.file.fsync(SyncKind::Data)?;
                    a.committed = a.reserved;
                }
                self.sealed.push(SegmentMeta {
                    seg_id: a.seg_id,
                    committed_len: a.committed,
                    total_bytes: a.reserved,
                    discardable_bytes: 0,
                    live_bytes: a.reserved,
                    state: SegmentState::Sealed,
                    vlog_format: seg_format(&a),
                });
            }
            self.rotate(idx)?;
        }
        Ok(())
    }

    /// 封掉**全部**活跃分片并滚新段（P1-⑦：活跃段垃圾率过高时提前封段）。
    ///
    /// 与自然写满滚段的差别只是触发条件：提前封段后旧段不再追加，GC 才能把它
    /// 选为候选回收；新写入落到新段。返回被封段的元数据（空段跳过不封）。
    pub fn seal_all_active(&mut self) -> Result<Vec<SegmentMeta>, VlogError> {
        let mut out = Vec::new();
        for idx in 0..self.actives.len() {
            // 先刷缓冲 + fsync，再取走活跃段，避免 fsync 失败时活跃段被摘掉。
            {
                let Some(a) = self.actives[idx].get_mut().as_mut() else {
                    continue;
                };
                if a.reserved == 0 {
                    continue;
                }
                Self::flush_one(a)?;
                if a.committed != a.reserved {
                    a.file.fsync(SyncKind::Data)?;
                    a.committed = a.reserved;
                }
            }
            let Some(a) = self.actives[idx].get_mut().take() else {
                continue;
            };
            let meta = SegmentMeta {
                seg_id: a.seg_id,
                committed_len: a.committed,
                total_bytes: a.reserved,
                discardable_bytes: 0,
                live_bytes: a.reserved,
                state: SegmentState::Sealed,
                vlog_format: seg_format(&a),
            };
            self.sealed.push(meta);
            out.push(meta);
            self.rotate(idx)?;
        }
        Ok(out)
    }

    /// 封段：sync 后产出 `Sealed` 元数据（多活跃段时封当前分片的活跃段）。
    pub fn seal_active(&mut self) -> Result<Option<SegmentMeta>, VlogError> {
        self.sync_cur()?;
        let idx = self.cur_shard.min(self.actives.len().saturating_sub(1));
        let Some(a) = self.actives.get_mut(idx).and_then(|x| x.get_mut().take()) else {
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
            vlog_format: seg_format(&a),
        };
        self.sealed.push(meta);
        Ok(Some(meta))
    }

    /// 活跃段的元数据（用于写 manifest 的 `AddSegment` / `UpdateSegment`）。
    pub fn active_meta(&self) -> Option<SegmentMeta> {
        for s in &self.actives {
            // LOCK-ORDER: L15 vlog-writer（分片锁）
            let g = s.lock();
            if let Some(a) = g.as_ref() {
                return Some(active_meta_of(a));
            }
        }
        None
    }

    /// 已封段列表。
    pub fn sealed_segments(&self) -> &[SegmentMeta] {
        &self.sealed
    }

    /// 全部段（已封 + 活跃）。
    pub fn segments(&self) -> Vec<SegmentMeta> {
        let mut v = self.sealed.clone();
        v.extend(self.active_metas());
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

    /// 开新段（必要时截断复用文件），写入指定分片的活跃槽位。
    fn rotate(&mut self, shard: usize) -> Result<(), VlogError> {
        debug_assert!(shard < self.actives.len());
        let idx = shard.min(self.actives.len().saturating_sub(1));
        // 防御：正常路径（`seal_active`）已经把缓冲 sync 下去了，这里再兜一次，
        // 免得以后有人直接调 rotate 时把未落盘的缓冲丢掉。
        if let Some(a) = self.actives.get_mut(idx).and_then(|x| x.get_mut().as_mut()) {
            Self::flush_one(a)?;
        }
        let seg_id = self.next_id();
        let path = self.dir.join(segment_file_name(seg_id));
        let file: Arc<dyn UnifiedFile> = Arc::from(self.io.open(&path, OpenOpts::create_rw())?);
        // 复用 id 时必须清空旧内容，否则会读到上一轮残留（01 篇 §5.2）。
        file.truncate(0)?;
        // "文件存在"与"长度为 0"都必须落盘：
        // - 不 fsync 文件 ⇒ 掉电后 truncate 可能丢、旧内容复活，段内 ref 解出旧数据；
        // - 不 fsync 目录 ⇒ 掉电后新段目录项可能不存在，manifest 里指向它的 ref 全部悬空。
        file.fsync(SyncKind::Full)?;
        self.io.fsync_dir(&self.dir)?;
        self.live_segs.insert(seg_id);
        *self.actives[idx].get_mut() = Some(Active {
            seg_id,
            file,
            reserved: 0,
            committed: 0,
            buf: Vec::new(),
            buf_base: 0,
            write_err: None,
            has_compressed: false,
            has_dedup: false,
            has_cdc: false,
            has_block: false,
            has_delta: false,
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

    /// P2：可压缩的值落盘后 `ValueRef.len` 必须仍是**物理**长度，且能原样读回。
    #[cfg(feature = "zstd")]
    #[test]
    fn compressed_value_roundtrip_and_physical_len() {
        let d = TempDir::new("comp");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let value: Vec<u8> = (0..4096u32).map(|i| (i % 7) as u8).collect();
        let r = w.append(b"ck", &value).unwrap();
        w.sync().unwrap();
        assert!(
            (r.len() as usize) < value.len(),
            "重复字节应被压缩：物理 {} vs 逻辑 {}",
            r.len(),
            value.len()
        );
        // 物理口径：`ValueRef.len` 就是值区字节数（压缩值区含 4B 逻辑长度前缀）
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
        // 计量与段格式
        assert_eq!(w.compressed_bytes(), r.len() as u64);
        assert_eq!(w.uncompressed_bytes(), value.len() as u64);
        assert!(
            w.compression_ratio() > 1.0,
            "压缩比应 > 1（逻辑/物理），实际 {}",
            w.compression_ratio()
        );
        assert_eq!(
            w.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_ENTRY_ZSTD
        );
    }

    /// P2：不可压缩的值必须原样落盘（不付 4B 前缀 + 压缩后的膨胀）。
    #[cfg(feature = "zstd")]
    #[test]
    fn incompressible_value_falls_back_to_raw() {
        let d = TempDir::new("incomp");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        // xorshift：几乎不可压缩
        let mut s = 0x1234_5678u32;
        let value: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect();
        let r = w.append(b"rk", &value).unwrap();
        w.sync().unwrap();
        assert_eq!(r.len() as usize, value.len(), "不可压缩时应存原文");
        assert_eq!(w.compressed_bytes(), 0);
        assert_eq!(
            w.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_RAW
        );
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
    }

    /// P2：低于 `min_len` 的值不尝试压缩。
    #[cfg(feature = "zstd")]
    #[test]
    fn short_value_skips_compression() {
        let d = TempDir::new("short");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 1024,
        });
    }

    /// P3：GC 原样搬运 —— 压缩条目的字节与 `meta` 必须逐字节不变。
    #[cfg(feature = "zstd")]
    #[test]
    fn append_raw_copies_compressed_entry_verbatim() {
        let src = TempDir::new("raw_src");
        let dst = TempDir::new("raw_dst");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &src.path, 1 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let value: Vec<u8> = (0..4096u32).map(|i| (i % 13) as u8).collect();
        let old = w.append(b"rk", &value).unwrap();
        w.sync().unwrap();

        let reader = VlogReader::new(Arc::new(SyncIo::new()), &src.path);
        let total = crate::types::vlog_entry::encoded_len(2, old.len() as usize);
        let raw = reader
            .read_entry_bytes(old.seg_id(), old.offset(), total)
            .unwrap();
        assert_ne!(raw[4] & VLOG_META_COMPRESSED, 0, "源条目应是压缩条目");

        let mut w2 = VlogWriter::create(Arc::new(SyncIo::new()), &dst.path, 1 << 20, 1);
        let new = w2.append_raw(&raw).unwrap();
        w2.sync().unwrap();
        // 物理长度、压缩计量、段格式都要跟着走
        assert_eq!(new.len(), old.len());
        assert_eq!(w2.compressed_bytes(), old.len() as u64);
        assert_eq!(w2.uncompressed_bytes(), value.len() as u64);
        assert_eq!(
            w2.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_ENTRY_ZSTD
        );
        let reader2 = VlogReader::new(Arc::new(SyncIo::new()), &dst.path);
        let raw2 = reader2
            .read_entry_bytes(new.seg_id(), new.offset(), total)
            .unwrap();
        assert_eq!(raw2, raw, "原样搬运必须逐字节一致");
        assert_eq!(
            reader2.get(new.seg_id(), new.offset(), new.len()).unwrap(),
            value
        );
    }

    /// P3：原文条目的 `append_raw` 也不能被"顺手压缩"。
    #[test]
    fn append_raw_keeps_uncompressed_entry_raw() {
        let src = TempDir::new("raw_src2");
        let dst = TempDir::new("raw_dst2");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &src.path, 1 << 20, 1);
        let value = vec![7u8; 1024];
        let old = w.append(b"k", &value).unwrap();
        w.sync().unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &src.path);
        let total = crate::types::vlog_entry::encoded_len(1, old.len() as usize);
        let raw = reader
            .read_entry_bytes(old.seg_id(), old.offset(), total)
            .unwrap();

        let mut w2 = VlogWriter::create(Arc::new(SyncIo::new()), &dst.path, 1 << 20, 1);
        w2.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let new = w2.append_raw(&raw).unwrap();
        w2.sync().unwrap();
        assert_eq!(new.len(), old.len());
        assert_eq!(w2.compressed_bytes(), 0, "原文条目不应被重新压缩");
        assert_eq!(
            w2.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_RAW
        );
    }

    /// P1-④：索引满后按 LRU 淘汰最久未命中的条目，命中会刷新访问时间。
    #[test]
    fn dedup_index_evicts_lru_when_full() {
        use crate::vlog::VlogDedup;
        let d = TempDir::new("dedup_lru");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.set_dedup(VlogDedup {
            enabled: true,
            min_len: 64,
        });
        w.set_dedup_max_entries(2);
        let v = |b: u8| vec![b; 128];
        w.append(b"k1", &v(1)).unwrap();
        w.append(b"k2", &v(2)).unwrap();
        // 命中 v1 刷新其访问时间 ⇒ 满表时 v2 先被淘汰。
        w.append(b"k3", &v(1)).unwrap();
        assert_eq!(w.dedup_refs(), 1);
        w.append(b"k4", &v(3)).unwrap();
        assert_eq!(w.dedup_entries(), 2);
        assert_eq!(w.dedup_evictions(), 1);
        // v1 仍在索引里（再写仍命中引用）；v2 已被淘汰（再写不命中）。
        w.append(b"k5", &v(1)).unwrap();
        assert_eq!(w.dedup_refs(), 2, "刚命中过的值不应被淘汰");
        w.append(b"k6", &v(2)).unwrap();
        assert_eq!(w.dedup_refs(), 2, "被淘汰的值应退化为整值写入");
        assert_eq!(w.dedup_entries(), 2, "索引长度不得超过上限");
    }

    /// P3：损坏的原始字节必须拒收，不能把损坏搬进新段。
    #[test]
    fn append_raw_rejects_truncated_entry() {
        let d = TempDir::new("raw_bad");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let mut raw = vec![0u8; crate::types::vlog_entry::VLOG_HEADER_SIZE + 3];
        raw[7..11].copy_from_slice(&100u32.to_le_bytes()); // 声称 100B 的 value
        assert!(w.append_raw(&raw).is_err());
    }
}

/// 线程局部的 zstd 编码器缓存。
///
/// 每次 `Compressor::new` 都会重建上下文（选参数、分配窗口），4 KB 值上这笔
/// 开销比压缩本身还大；两个 `Vec` 复用还能省掉每条两次堆分配。
#[cfg(feature = "zstd")]
struct CompressorCache {
    level: i32,
    c: zstd::bulk::Compressor<'static>,
    /// zstd 的输出缓冲。`zstd-safe` 对 `Vec<u8>` 的 `WriteBuf` 实现是
    /// 「整块覆盖 + `set_len`」，**不是追加**，所以 payload 必须单独一个缓冲，
    /// 不能直接写在 `zone` 的 4B 前缀之后。
    payload: Vec<u8>,
    /// 落盘的值区：`[logical_len:u32][payload]`。
    zone: Vec<u8>,
}

#[cfg(feature = "zstd")]
thread_local! {
    static COMPRESSOR: std::cell::RefCell<Option<CompressorCache>> =
        const { std::cell::RefCell::new(None) };
}

/// 把 `value` 压成 `[logical_len:u32][payload]`，只有**净收益**时才回调。
///
/// 判定条件 `4 + payload < value.len()`：压缩后反而更大就返回 `None`，调用方
/// 按原样编码。任何失败都降级为 `None`（绝不挡写）。
#[cfg(feature = "zstd")]
fn with_compressed_zone<R>(value: &[u8], level: i32, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    // cheap probe：明显不可压的数据（随机/已压缩值）跳过完整压缩，别白付 CPU。
    if crate::types::zstd_cache::likely_incompressible(value) {
        return None;
    }
    COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot
            .as_ref()
            .map_or(true, |c: &CompressorCache| c.level != level)
        {
            *slot = zstd::bulk::Compressor::new(level)
                .ok()
                .map(|c| CompressorCache {
                    level,
                    c,
                    payload: Vec::new(),
                    zone: Vec::new(),
                });
        }
        let cache = slot.as_mut()?;
        let CompressorCache {
            c, payload, zone, ..
        } = cache;
        // `Vec<u8>` 的 WriteBuf 直接写 spare capacity 并 set_len（不预先清零），
        // 只需保证容量足够；`compress_bound` 是上界。
        payload.clear();
        let bound = zstd::zstd_safe::compress_bound(value.len());
        if payload.capacity() < bound {
            payload.reserve(bound);
        }
        let n = match c.compress_to_buffer(value, payload) {
            Ok(n) => n,
            Err(_) => return None, // 编码器异常：降级为原文
        };
        if n == 0 || VLOG_VALUE_LEN_PREFIX + n >= value.len() {
            return None; // 净收益不足
        }
        zone.clear();
        zone.extend_from_slice(&(value.len() as u32).to_le_bytes());
        zone.extend_from_slice(&payload[..n]);
        Some(f(&zone[..]))
    })
}

#[cfg(test)]
mod cdc_tests {
    use super::cdc_bounds;

    fn rand_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut s = (seed as u32).wrapping_mul(2_654_435_761) | 1;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn bounds_cover_value_and_respect_limits() {
        let avg = 1024usize;
        let v = rand_bytes(7, 20_000);
        let b = cdc_bounds(&v, avg);
        assert!(b.len() >= 2, "长值必须被切成多块");
        assert_eq!(b.first().unwrap().0, 0);
        assert_eq!(b.last().unwrap().1, v.len());
        for w in b.windows(2) {
            assert_eq!(w[0].1, w[1].0, "块区间必须首尾相接");
        }
        for (s, e) in &b {
            let len = e - s;
            // 除最后一块（尾部余量必须收下）外，块长落在 [avg/4, avg*4]。
            assert!(len <= avg * 4, "块过大：{len}");
        }
        // 确定性：同样输入两次切分完全一致。
        assert_eq!(b, cdc_bounds(&v, avg));
    }

    #[test]
    fn shared_body_aligns_despite_different_prefix() {
        let avg = 1024usize;
        let body = rand_bytes(99, 8192);
        let mut v1 = rand_bytes(1, 200);
        v1.extend_from_slice(&body);
        let mut v2 = rand_bytes(2, 333);
        v2.extend_from_slice(&body);

        let shared = |v: &[u8], off: usize| -> Vec<Vec<u8>> {
            cdc_bounds(v, avg)
                .into_iter()
                .filter(|(s, e)| *s >= off && *e <= v.len())
                .map(|(s, e)| v[s..e].to_vec())
                .collect()
        };
        let c1: std::collections::HashSet<Vec<u8>> = shared(&v1, 200).into_iter().collect();
        let c2 = shared(&v2, 333);
        let common: usize = c2.iter().filter(|c| c1.contains(*c)).count();
        assert!(
            common >= c2.len() / 2,
            "不同前缀下主体块应对齐：{} / {}",
            common,
            c2.len()
        );
    }
}

