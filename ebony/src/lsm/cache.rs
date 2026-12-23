//! Table cache：SST 句柄的 LRU 复用（07 篇 DD-016）。
//!
//! # 为什么需要上限
//!
//! PB 级库可有上百万个 SST 文件。若"见过就常驻"，fd 会被打爆（默认 `ulimit -n`
//! 往往只有 1024）。因此：
//!
//! - **L0~`resident_max_level` 的 reader 常驻**（读路径命中率最高的层，且数量受
//!   `l0_soft_files` 等水位约束）；
//! - 更深层的 reader 走 LRU，超过 `max_open` 就淘汰最久未用的。
//!
//! 淘汰只影响"下次要不要重新打开"，**不影响正确性**：`SstReader` 是无状态视图，
//! 重新打开得到的 reader 与旧的等价。
//!
//! # 两类缓存
//!
//! - [`TableCache`]：fd 层面的 reader 复用（DD-016）；
//! - [`BlockCache`]：解压后的 data block 缓存（07 篇 §6），分片 LRU + `Arc` pin。
//!
//! meta cache（深层 index/bloom）暂不单独实现：index 与 bloom 已随 reader 常驻
//! （`resident_max_level` 内的层）或随 LRU 一起回收，单独再做一层收益有限。

use crate::core_lock::{CoreLock, CoreReadGuard};
use crate::io::IoBackend;
use crate::lsm::sst::{SstError, SstReader};
use crate::types::fast_hash::FastHashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(not(target_arch = "x86_64"))]
use std::time::Instant;

// ---------------------------------------------------------------------------
// 命中计数（按线程分片；lsm 层不能依赖 metrics（L3），故本地实现）
// ---------------------------------------------------------------------------

const HIT_SHARDS: usize = 32;
static NEXT_HIT_SLOT: AtomicUsize = AtomicUsize::new(0);

/// 每个槽位独占 64B 缓存行，避免多线程读命中计数伪共享。
#[repr(align(64))]
struct HitShard(AtomicU64);

struct HitCounter {
    shards: [HitShard; HIT_SHARDS],
}

impl HitCounter {
    fn new() -> Self {
        HitCounter {
            shards: std::array::from_fn(|_| HitShard(AtomicU64::new(0))),
        }
    }

    #[inline]
    fn slot() -> usize {
        std::thread_local! {
            static SLOT: usize = NEXT_HIT_SLOT.fetch_add(1, Ordering::Relaxed) % HIT_SHARDS;
        }
        SLOT.with(|s| *s)
    }

    #[inline]
    fn bump(&self) {
        self.shards[Self::slot()].0.fetch_add(1, Ordering::Relaxed);
    }

    fn value(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.0.load(Ordering::Relaxed))
            .sum()
    }
}

// ---------------------------------------------------------------------------
// BlockCache（07 篇 §6）
// ---------------------------------------------------------------------------

/// block 缓存的键：`(sst_id, block 下标)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub sst_id: u64,
    pub idx: usize,
}

/// 缓存里的一个 data block。
///
/// 存的是**解压后、未解析**的块字节：读路径每次 `Block::parse` 成视图（零拷贝），
/// 语义与不走缓存时完全一致；同时省掉了 pread + 解压两笔开销。
///
/// 压缩块在**入缓存前**就被 `normalize_uncompressed` 洗成 `COMPRESSION_NONE`
/// （recovery 后的 CRC 也一并重算），所以缓存命中路径不再付 zstd 解压
/// （见 `sst/reader.rs::raw_block`）。入缓存必须先 `Block::verify`，否则会
/// 把损坏数据"洗"成一条合法 CRC。
#[derive(Debug)]
pub struct CachedBlock {
    pub raw: Arc<Vec<u8>>,
    /// 点查 key 索引（仅真实 data block 构建；测试假块/构建失败时为 `None`）。
    pub index: Option<crate::types::sst_block::BlockIndex>,
    /// 计入缓存的字节数（含索引）。
    pub bytes: usize,
}

impl CachedBlock {
    pub fn new(raw: Arc<Vec<u8>>) -> Self {
        let bytes = raw.len();
        CachedBlock {
            raw,
            index: None,
            bytes,
        }
    }

    /// 真实 data block 入缓存用：构建点查索引，并把索引字节一并计入容量账。
    ///
    /// 结构损坏导致索引构建失败时不报错（读路径本就会在解码时上报），退回无索引路径。
    pub fn new_indexed(raw: Arc<Vec<u8>>) -> Self {
        let index = crate::types::sst_block::BlockIndex::build(&raw).ok();
        let bytes = raw.len() + index.as_ref().map_or(0, |i| i.bytes());
        CachedBlock { raw, index, bytes }
    }
}

/// block 缓存统计（10 篇 `ebony_block_cache_*`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    /// 因条目被 pin（有读者持有 `Arc`）而放弃淘汰的次数。
    pub evict_blocked: u64,
    pub bytes_used: u64,
}

/// 分片内的一个条目：块 + 最近一次访问的序号。
struct ShardEntry {
    blk: Arc<CachedBlock>,
    /// 最近一次访问时分配的序号；`lru` 里的记录靠它判断是否已过期。
    seq: u64,
}

struct BlockShard {
    map: FastHashMap<BlockKey, ShardEntry>,
    /// **惰性 LRU**：可能包含同一 key 的多个（已过期的）记录。
    ///
    /// 命中时只 `push_front` 一条新记录，**不扫描找旧位置** —— 这是 O(1) 的关键。
    /// 淘汰时从尾部弹出，若该记录的 `seq` 与 `map` 里的不一致就丢弃它继续弹。
    /// `compact_if_needed` 在记录数膨胀到条目数 2 倍时重建。
    lru: VecDeque<(BlockKey, u64)>,
    used: usize,
    seq: u64,
    /// 分片内累计的统计：命中路径只在持锁时改这些普通整数，
    /// 不再每次命中都对全局共享原子做一次 RMW（多线程下是热点缓存行）。
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
    evict_blocked: u64,
}

impl BlockShard {
    fn new() -> Self {
        BlockShard {
            map: FastHashMap::default(),
            lru: VecDeque::new(),
            used: 0,
            seq: 0,
            hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
            evict_blocked: 0,
        }
    }

    /// 分配下一个访问序号。
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    /// 记录数膨胀到条目数 2 倍以上时重建，按序号降序（最新在前）。
    fn compact_if_needed(&mut self) {
        if self.lru.len() <= self.map.len() * 2 + 64 {
            return;
        }
        let mut v: Vec<(BlockKey, u64)> = self.map.iter().map(|(k, e)| (*k, e.seq)).collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        self.lru = v.into();
    }
}

/// 分片 LRU 的 data block 缓存。
///
/// # 为什么分片
///
/// 读路径是并发的（即便当前 `DB` 是 `&mut self`，未来接入并发读时也不用改结构）。
/// 分片把锁竞争降到 1/N；`capacity / N` 是每片的预算。
///
/// # pin 语义
///
/// `get` 返回 `Arc<CachedBlock>`，读者持有期间 `Arc::strong_count > 1`。
/// 淘汰时**跳过**这类条目（不把正在被读的块抽走）；若整片都被 pin，
/// 放弃本次插入并记 `evict_blocked` —— 与 07 篇 §6 一致（不扩容、不阻塞）。
pub struct BlockCache {
    shards: Vec<Mutex<BlockShard>>,
    shard_capacity: usize,
}

impl std::fmt::Debug for BlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockCache")
            .field("shards", &self.shards.len())
            .field("shard_capacity", &self.shard_capacity)
            .finish()
    }
}

impl BlockCache {
    /// `capacity_bytes` 为 0 表示关闭缓存（`get` 恒 miss、`insert` 不存）。
    pub fn new(capacity_bytes: usize, shards: usize) -> Self {
        let n = shards.max(1);
        let shard_capacity = capacity_bytes / n;
        BlockCache {
            shards: (0..n).map(|_| Mutex::new(BlockShard::new())).collect(),
            shard_capacity,
        }
    }

    fn shard_of(&self, key: BlockKey) -> &Mutex<BlockShard> {
        // **必须用完整 finalizer，不能只做线性组合。**
        //
        // 曾经是 `sst_id * K + idx`：低 4 位只由 `idx % 16` 决定。
        // SST block 的 idx 是连续块号（0,1,2…），碰巧均匀；
        // 但 vLog entry 的 idx 是**4 字节对齐的 offset**，低 2 位恒为 0
        // ⇒ 只用得上 4/16 个分片 ⇒ 申请 256MB 实际只有 64MB 有效，
        // 数据装得下却疯狂淘汰（命中率 4.3%）。
        //
        // splitmix64 finalizer：把高位打散到低位，任何对齐方式的输入都均匀。
        let mut h = key
            .sst_id
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(key.idx as u64);
        h ^= h >> 30;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^= h >> 31;
        &self.shards[(h as usize) % self.shards.len()]
    }

    /// 命中即返回并**pin**（`Arc` 计数 +1）；未命中返回 `None`。
    pub fn get(&self, sst_id: u64, idx: usize) -> Option<Arc<CachedBlock>> {
        if self.shard_capacity == 0 {
            return None;
        }
        let key = BlockKey { sst_id, idx };
        // LOCK-ORDER: L5 block-cache
        let mut sh = self.shard_of(key).lock().expect("block cache 锁中毒");
        // **O(1) 命中路径**：不扫描 LRU 队列，只追加一条带新序号的记录；
        // 同时只做一次哈希查找（旧实现 contains_key + get_mut 查了两遍）。
        sh.seq = sh.seq.wrapping_add(1);
        let s = sh.seq;
        let blk = match sh.map.get_mut(&key) {
            Some(e) => {
                e.seq = s;
                Arc::clone(&e.blk)
            }
            None => {
                sh.misses += 1;
                return None;
            }
        };
        sh.lru.push_front((key, s));
        sh.compact_if_needed();
        sh.hits += 1;
        Some(blk)
    }

    /// 插入一个块；容量不足时淘汰 LRU 尾（跳过被 pin 的）。
    pub fn insert(&self, sst_id: u64, idx: usize, blk: Arc<CachedBlock>) {
        if self.shard_capacity == 0 || blk.bytes > self.shard_capacity {
            return; // 关闭 or 单条超过片容量：不缓存（07 篇 §6）
        }
        let key = BlockKey { sst_id, idx };
        // LOCK-ORDER: L5 block-cache
        let mut sh = self.shard_of(key).lock().expect("block cache 锁中毒");
        if sh.map.contains_key(&key) {
            return;
        }
        // 淘汰直到放得下
        while sh.used + blk.bytes > self.shard_capacity {
            let Some((victim, vs)) = sh.lru.pop_back() else {
                sh.evict_blocked += 1;
                return;
            };
            let Some(e) = sh.map.get(&victim) else {
                continue; // 已被 drop_sst 删除，记录作废
            };
            if e.seq != vs {
                continue; // 该 key 有更新的记录，这条是过期副本
            }
            if Arc::strong_count(&e.blk) > 1 {
                // 被读者 pin：放回 LRU 尾，放弃本次插入
                sh.lru.push_back((victim, vs));
                sh.evict_blocked += 1;
                return;
            }
            let removed = sh.map.remove(&victim).expect("刚查到");
            sh.used = sh.used.saturating_sub(removed.blk.bytes);
            sh.evictions += 1;
        }
        let s = sh.next_seq();
        sh.used += blk.bytes;
        sh.lru.push_front((key, s));
        sh.map.insert(key, ShardEntry { blk, seq: s });
        sh.inserts += 1;
    }

    /// 丢弃某个 SST 的全部缓存块（文件被删除前调用，避免悬空缓存）。
    pub fn drop_sst(&self, sst_id: u64) {
        for shard in &self.shards {
            // LOCK-ORDER: L5 block-cache
            let mut sh = shard.lock().expect("block cache 锁中毒");
            let victims: Vec<BlockKey> = sh
                .map
                .keys()
                .filter(|k| k.sst_id == sst_id)
                .copied()
                .collect();
            if victims.is_empty() {
                continue;
            }
            for k in victims {
                if let Some(e) = sh.map.remove(&k) {
                    sh.used = sh.used.saturating_sub(e.blk.bytes);
                }
            }
            // 该 sst 的惰性记录现在都是过期副本，淘汰时会被跳过；
            // 顺手压缩一次，避免它们长期占着队列。
            sh.compact_if_needed();
        }
    }

    pub fn stats(&self) -> BlockCacheStats {
        let mut st = BlockCacheStats::default();
        for shard in &self.shards {
            // LOCK-ORDER: L5 block-cache
            let sh = shard.lock().expect("block cache 锁中毒");
            st.hits += sh.hits;
            st.misses += sh.misses;
            st.inserts += sh.inserts;
            st.evictions += sh.evictions;
            st.evict_blocked += sh.evict_blocked;
            st.bytes_used += sh.used as u64;
        }
        st
    }

    /// 命中率（0.0 表示还没有读请求）。
    pub fn hit_ratio(&self) -> f64 {
        let st = self.stats();
        if st.hits + st.misses == 0 {
            0.0
        } else {
            st.hits as f64 / (st.hits + st.misses) as f64
        }
    }
}

/// 缓存统计（10 篇 `ebony_table_cache_*`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub open: u64,
}

/// 打开文件数超过上限时，优先淘汰"层级更深、最久未用"的 reader。
///
/// 快照数组与 LRU 表共享同一份 `Arc<Entry>`：命中路径在快照读守卫里只更新
/// 两个原子（`last_used` / `level`），不碰 `inner` 互斥锁。
pub(crate) struct Entry {
    sst_id: u64,
    reader: Arc<SstReader>,
    /// 文件所在层（用于淘汰时区分为"常驻层 / 可淘汰层"）。
    level: AtomicU8,
    /// 最近一次访问时间（相对 `TableCache::t0` 的纳秒）。
    last_used: AtomicU64,
}

impl Entry {
    #[inline]
    fn touch(&self, now_ns: u64, level: u8) {
        self.last_used.store(now_ns, Ordering::Relaxed);
        if self.level.load(Ordering::Relaxed) != level {
            self.level.store(level, Ordering::Relaxed);
        }
    }
}

/// 受 `Mutex` 保护的 LRU 状态（`TableCache` 的可变部分）。
struct TableCacheInner {
    entries: FastHashMap<u64, Arc<Entry>>,
    misses: u64,
    evictions: u64,
}

/// 点查热路径的 reader 借用句柄。
///
/// 命中时只持快照的 `CoreLock` 读守卫（读者计数按线程分槽位，不争共享缓存行），
/// 直接借用 `SstReader`：不拿 `TableCache` 的全局互斥锁、不做哈希、不克隆 `Arc`
/// （避免多线程在同一个 `Arc` 强计数缓存行上反复 RMW）。
pub(crate) enum ReaderRef<'a> {
    /// 借用快照数组里第 `idx` 个条目。
    Snapshot {
        guard: CoreReadGuard<'a, Vec<Arc<Entry>>>,
        idx: usize,
    },
    /// 极端情况（并发持续淘汰导致快照里没有）时的自有句柄。
    Owned(Arc<SstReader>),
}

impl std::ops::Deref for ReaderRef<'_> {
    type Target = SstReader;
    fn deref(&self) -> &SstReader {
        match self {
            ReaderRef::Snapshot { guard, idx } => &guard[*idx].reader,
            ReaderRef::Owned(r) => r,
        }
    }
}

/// SST 句柄缓存。
///
/// # 读路径的两级结构
///
/// 旧实现每次命中都要拿 `inner` 全局互斥锁 + 哈希查找 + 克隆 `Arc`：多线程点查时
/// 这把锁是最大的串行点（8 线程采样里 `TableCache::get` 及其锁等待占 ~24% CPU）。
///
/// 现在拆成两层：
///
/// - **快照**（`CoreLock<Vec<Arc<Entry>>>`，按 `sst_id` 升序）：点查走 [`Self::get_ref`]，
///   只拿读守卫 + 二分查找 + 借用 `SstReader`，读写路径互不争抢；
/// - **LRU 表**（`Mutex<TableCacheInner>`）：只在未命中打开、淘汰、移除时进入；
///   所有改动在持锁时重建快照（锁序固定为 `L4 inner → snapshot`），写者串行化，
///   读者看到的永远是一份完整一致的数组。
///
/// 淘汰只影响"下次要不要重新打开"，不影响正确性；被淘汰的 `SstReader` 只要还有
/// `Arc` 持有就仍然有效。
pub struct TableCache {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    max_open: usize,
    resident_max_level: u8,
    inner: Mutex<TableCacheInner>,
    /// 常驻 reader 快照（见类型文档）。
    snapshot: CoreLock<Vec<Arc<Entry>>>,
    /// `last_used` 的单调时钟基准（非 x86_64 回退用；x86_64 直接读 TSC）。
    #[cfg(not(target_arch = "x86_64"))]
    t0: Instant,
    /// 命中计数按线程分片，避免每读一次都对共享缓存行做原子 RMW。
    hits: HitCounter,
    /// 读路径的 data block 缓存；`None` 表示关闭（容量 0）。
    block_cache: Option<Arc<BlockCache>>,
    /// SST 映射的预读建议（S3，默认 `WillNeed`）。
    mmap_advice: crate::io::MapAdvice,
}

impl std::fmt::Debug for TableCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let open = self.acquire().map(|g| g.entries.len()).unwrap_or(0);
        f.debug_struct("TableCache")
            .field("open", &open)
            .field("max_open", &self.max_open)
            .field("resident_max_level", &self.resident_max_level)
            .finish()
    }
}

impl TableCache {
    /// 集中加锁：**全文件唯一的真实加锁站点**（锁序注解与中毒处理只写一次）。
    ///
    /// 注意：锁序扫描器按字面量识别加锁调用，因此本注释里**不能**写出该调用名，
    /// 否则会被误判为未标注站点。
    ///
    /// 锁中毒时返回 `Corrupt` 而不是 `unwrap`：读路径上 panic 传播到 FFI 边界是
    /// 不可接受的（见 `docs/ops/lock-order.md` 的变更纪律）。
    fn acquire(&self) -> Result<std::sync::MutexGuard<'_, TableCacheInner>, SstError> {
        // LOCK-ORDER: L4 table-cache
        let guard = self.inner.lock();
        guard.map_err(|_| SstError::Corrupt("table cache 锁中毒".into()))
    }

    pub fn new(
        io: Arc<dyn IoBackend>,
        dir: impl Into<PathBuf>,
        max_open: usize,
        resident_max_level: u8,
    ) -> Self {
        assert!(max_open > 0, "max_open 必须 > 0");
        TableCache {
            io,
            dir: dir.into(),
            max_open,
            resident_max_level,
            inner: Mutex::new(TableCacheInner {
                entries: FastHashMap::default(),
                misses: 0,
                evictions: 0,
            }),
            snapshot: CoreLock::new(Vec::new()),
            #[cfg(not(target_arch = "x86_64"))]
            t0: Instant::now(),
            hits: HitCounter::new(),
            block_cache: None,
            mmap_advice: crate::io::MapAdvice::WillNeed,
        }
    }

    /// 最近访问时间戳：x86_64 用 RDTSC（~3ns，不经 vDSO 的 `clock_gettime`；
    /// 命中路径每次读都要更新一次，vDSO 调用在冷 T1 采样里占 ~2%）。
    /// TSC 只用于 LRU 相对新旧比较，不要求与墙上时间对齐。
    #[inline]
    fn now_tick(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = self;
            // SAFETY: RDTSC 读取 64 位时间戳计数器，无内存副作用，x86_64 恒可用。
            unsafe { core::arch::x86_64::_rdtsc() }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.t0.elapsed().as_nanos() as u64
        }
    }

    /// 持 `inner` 锁时重建快照（写者由 `inner` 互斥锁串行化，锁序固定
    /// `L4 inner → snapshot`，不会与任何"先快照后 inner"的路径成环）。
    fn publish_snapshot(&self, g: &TableCacheInner) {
        let mut snap: Vec<Arc<Entry>> = g.entries.values().map(Arc::clone).collect();
        snap.sort_unstable_by_key(|e| e.sst_id);
        // LOCK-ORDER: L4 table-cache
        *self.snapshot.write() = snap;
    }

    /// 设置 SST 映射的预读建议（S3）：对之后打开的 reader 生效。
    pub fn with_mmap_advice(mut self, advice: crate::io::MapAdvice) -> Self {
        self.mmap_advice = advice;
        self
    }

    /// 接入 block cache（07 篇 §6）：之后打开的 reader 都会走缓存。
    pub fn with_block_cache(mut self, cache: Arc<BlockCache>) -> Self {
        self.block_cache = Some(cache);
        self
    }

    /// 当前的 block cache（用于采集命中率）。
    pub fn block_cache(&self) -> Option<&Arc<BlockCache>> {
        self.block_cache.as_ref()
    }

    /// 取 reader（未打开则打开并可能触发淘汰）。
    ///
    /// 等价于 `get_ref` 后克隆一个 `Arc`（批量读、compaction、GC 这类拿句柄的地方用）；
    /// 点查热路径直接用 [`Self::get_ref`] 借用，省掉 `Arc` 计数器的跨核争用。
    pub fn get(&self, sst_id: u64, level: u8) -> Result<Arc<SstReader>, SstError> {
        match self.get_ref(sst_id, level)? {
            ReaderRef::Snapshot { guard, idx } => Ok(Arc::clone(&guard[idx].reader)),
            ReaderRef::Owned(r) => Ok(r),
        }
    }

    /// 点查热路径：命中时只持快照读守卫借用 reader（不拿 `inner` 互斥锁、不克隆 `Arc`）。
    ///
    /// 锁序：读守卫（L4 table-cache）持有期间会调用 `SstReader::get_at`，其内再取
    /// L5 block-cache；与既有 `L4 → L5` 顺序一致，不会成环。
    pub(crate) fn get_ref(&self, sst_id: u64, level: u8) -> Result<ReaderRef<'_>, SstError> {
        let mut just_opened = false;
        for _ in 0..2 {
            // LOCK-ORDER: L4 table-cache
            let g = self.snapshot.read();
            if let Ok(idx) = g.binary_search_by_key(&sst_id, |e| e.sst_id) {
                g[idx].touch(self.now_tick(), level);
                if !just_opened {
                    self.hits.bump();
                }
                return Ok(ReaderRef::Snapshot { guard: g, idx });
            }
            drop(g);
            // 未命中：慢路径打开/插入并重建快照（内部会双检）。
            let (opened, evicted_immediately) = self.open_slow(sst_id, level)?;
            just_opened = opened;
            if let Some(reader) = evicted_immediately {
                // 刚打开就被常驻层挤出缓存（`max_open` 小于常驻层文件数时会出现）：
                // 仍要返回可用句柄，只是它不再留在缓存里（与旧 `get` 行为一致）。
                if !just_opened {
                    self.hits.bump();
                }
                return Ok(ReaderRef::Owned(reader));
            }
        }
        // 极端情况：并发持续淘汰导致刚插入就被挤掉，退回拥有所有权的句柄保证正确性。
        let reader = {
            let g = self.acquire()?;
            match g.entries.get(&sst_id) {
                Some(e) => {
                    e.touch(self.now_tick(), level);
                    Arc::clone(&e.reader)
                }
                None => return Err(SstError::Corrupt(format!("sst {sst_id} 打开后未留在缓存"))),
            }
        };
        if !just_opened {
            self.hits.bump();
        }
        Ok(ReaderRef::Owned(reader))
    }

    /// 未命中路径：不持锁打开文件，再持锁双检插入 + 淘汰 + 重建快照。
    /// 返回 `(本次是否真的打开了文件, 刚打开就被挤出缓存时的自有句柄)`。
    fn open_slow(
        &self,
        sst_id: u64,
        level: u8,
    ) -> Result<(bool, Option<Arc<SstReader>>), SstError> {
        let need_open = {
            let mut g = self.acquire()?;
            if g.entries.contains_key(&sst_id) {
                false
            } else {
                g.misses += 1;
                true
            }
        };
        if !need_open {
            return Ok((false, None));
        }
        // 未命中：**不持锁**打开文件（open + 读 footer 是真实 IO）。
        let path = self.dir.join(format!("{sst_id:08}.sst"));
        let reader = Arc::new(SstReader::open_with_cache_advised(
            &*self.io,
            &path,
            sst_id,
            self.block_cache.clone(),
            self.mmap_advice,
        )?);
        let fallback = Arc::clone(&reader);
        {
            let mut g = self.acquire()?;
            // 双检：并发下可能已被别人插入，复用它并丢弃本次打开的 reader。
            if g.entries.contains_key(&sst_id) {
                return Ok((false, None));
            }
            let now = self.now_tick();
            g.entries.insert(
                sst_id,
                Arc::new(Entry {
                    sst_id,
                    reader,
                    level: AtomicU8::new(level),
                    last_used: AtomicU64::new(now),
                }),
            );
            evict_if_needed(&mut g, self.max_open, self.resident_max_level);
            let retained = g.entries.contains_key(&sst_id);
            self.publish_snapshot(&g);
            if !retained {
                return Ok((true, Some(fallback)));
            }
        }
        Ok((true, None))
    }

    /// 显式移除（文件已删除时调用）。
    ///
    /// 必须同时清掉 block cache 里该 sst_id 的块：sst_id 会被复用（GC 归还 id），
    /// 留着旧块就会让"新文件读到旧内容"——这是静默数据错误，不是性能问题。
    ///
    /// 锁序：两把锁**严格分离**（先放 table-cache 锁，再拿 block-cache 锁），
    /// 因此同属 L2 而不嵌套。
    pub fn remove(&self, sst_id: u64) {
        if let Ok(mut g) = self.acquire() {
            if g.entries.remove(&sst_id).is_some() {
                self.publish_snapshot(&g);
            }
        }
        if let Some(c) = &self.block_cache {
            c.drop_sst(sst_id);
        }
    }

    /// 移除所有 `level > keep_level` 的 reader（compaction 后清理深层句柄）。
    pub fn retain_levels_up_to(&self, keep_level: u8) {
        if let Ok(mut g) = self.acquire() {
            let before = g.entries.len();
            g.entries
                .retain(|_, e| e.level.load(Ordering::Relaxed) <= keep_level);
            if g.entries.len() != before {
                self.publish_snapshot(&g);
            }
        }
    }

    pub fn open_count(&self) -> usize {
        self.acquire().map(|g| g.entries.len()).unwrap_or(0)
    }

    pub fn contains(&self, sst_id: u64) -> bool {
        self.acquire()
            .map(|g| g.entries.contains_key(&sst_id))
            .unwrap_or(false)
    }

    pub fn stats(&self) -> TableCacheStats {
        match self.acquire() {
            Ok(g) => TableCacheStats {
                hits: self.hits.value(),
                misses: g.misses,
                evictions: g.evictions,
                open: g.entries.len() as u64,
            },
            Err(_) => TableCacheStats::default(),
        }
    }
}

/// 淘汰到 `max_open` 以内（调用方已持锁）。
fn evict_if_needed(inner: &mut TableCacheInner, max_open: usize, resident_max_level: u8) {
    while inner.entries.len() > max_open {
        // 优先淘汰"非常驻层"的 LRU（保住热层的局部性）
        let victim = inner
            .entries
            .iter()
            .filter(|(_, e)| e.level.load(Ordering::Relaxed) > resident_max_level)
            .min_by_key(|(_, e)| e.last_used.load(Ordering::Relaxed))
            .map(|(id, _)| *id)
            // 非常驻层已经空了（典型场景：`compaction_enabled=false` 时文件全在
            // L0，而 L0/L1 是常驻层）⇒ **退化为淘汰任意层的 LRU**。
            //
            // 为什么不能"允许超限"：每个 entry 就是一个打开的 fd，fd 耗尽是
            // **致命**的（后续 open 全部失败），而淘汰一个常驻 entry 只是让它
            // 下次访问重新 open 一次 —— 慢一点 vs 直接不可用，必须选前者。
            .or_else(|| {
                inner
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used.load(Ordering::Relaxed))
                    .map(|(id, _)| *id)
            });
        match victim {
            Some(id) => {
                inner.entries.remove(&id);
                inner.evictions += 1;
            }
            None => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::lsm::sst::{SstWriteOptions, SstWriter};
    use crate::types::value_ref::ValueRef;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-cache-{}-{}-{}",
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

    fn make_sst(io: &dyn IoBackend, dir: &Path, id: u64, level: u8) {
        let mut w = SstWriter::create(
            io,
            dir,
            id,
            SstWriteOptions {
                block_bytes: 4096,
                bloom_bits_per_key: 10,
                level,
                ..SstWriteOptions::default()
            },
        )
        .unwrap();
        w.add(b"k", ValueRef::inline(1), Some(b"v"), 1).unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn second_get_is_a_hit_with_same_reader() {
        let d = TempDir::new("hit");
        let io: Arc<dyn IoBackend> = Arc::new(SyncIo::new());
        make_sst(&*io, &d.path, 1, 0);
        let c = TableCache::new(Arc::clone(&io), &d.path, 8, 2);
        let a = c.get(1, 0).unwrap();
        let b = c.get(1, 0).unwrap();
        assert!(Arc::ptr_eq(&a, &b), "命中应复用同一个 reader");
        let s = c.stats();
        assert_eq!(s.misses, 1);
        assert_eq!(s.hits, 1);
        assert_eq!(s.open, 1);
    }

    #[test]
    fn resident_levels_are_not_evicted() {
        let d = TempDir::new("resident");
        let io: Arc<dyn IoBackend> = Arc::new(SyncIo::new());
        for id in 1..=4u64 {
            make_sst(&*io, &d.path, id, 0); // L0 常驻
        }
        for id in 10..=13u64 {
            make_sst(&*io, &d.path, id, 5); // 深层可淘汰
        }
        // max_open=4，resident_max_level=2
        let c = TableCache::new(Arc::clone(&io), &d.path, 4, 2);
        for id in 1..=4u64 {
            c.get(id, 0).unwrap();
        }
        assert_eq!(c.open_count(), 4);
        // 再打开深层文件 → 必须先淘汰深层（此时还没有深层，会先塞进来再淘汰）
        c.get(10, 5).unwrap();
        assert!(c.open_count() <= 5);
        // 继续打开深层 → 深层之间互相淘汰，L0 四个始终在
        for id in 11..=13u64 {
            c.get(id, 5).unwrap();
        }
        for id in 1..=4u64 {
            assert!(c.contains(id), "L0 reader 不应被淘汰");
        }
        assert!(c.open_count() <= 5);
        assert!(c.stats().evictions > 0);
    }

    #[test]
    fn lru_order_respected() {
        let d = TempDir::new("lru");
        let io: Arc<dyn IoBackend> = Arc::new(SyncIo::new());
        for id in 10..=13u64 {
            make_sst(&*io, &d.path, id, 5);
        }
        let c = TableCache::new(Arc::clone(&io), &d.path, 2, 0);
        c.get(10, 5).unwrap();
        c.get(11, 5).unwrap();
        // 访问 10 让它变成"最近使用"
        c.get(10, 5).unwrap();
        // 再插入 12 → 应淘汰 11（最久未用）
        c.get(12, 5).unwrap();
        assert!(c.contains(10));
        assert!(!c.contains(11), "最久未用的应被淘汰");
        assert!(c.contains(12));
    }

    #[test]
    fn remove_and_retain() {
        let d = TempDir::new("remove");
        let io: Arc<dyn IoBackend> = Arc::new(SyncIo::new());
        // id=1 → level 0，id=2 → level 1，id=3 → level 2
        for id in 1..=3u64 {
            make_sst(&*io, &d.path, id, (id - 1) as u8);
        }
        let c = TableCache::new(Arc::clone(&io), &d.path, 16, 0);
        for id in 1..=3u64 {
            c.get(id, (id - 1) as u8).unwrap();
        }
        c.remove(1);
        assert!(!c.contains(1));
        // 保留 level <= 1：id=2(level 1) 留下，id=3(level 2) 清掉
        c.retain_levels_up_to(1);
        assert!(!c.contains(1));
        assert!(c.contains(2), "level 1 应保留");
        assert!(!c.contains(3), "level 2 应被清掉");
    }

    #[test]
    fn missing_file_returns_error_without_caching() {
        let d = TempDir::new("missing");
        let io: Arc<dyn IoBackend> = Arc::new(SyncIo::new());
        let c = TableCache::new(Arc::clone(&io), &d.path, 4, 0);
        assert!(c.get(99, 0).is_err());
        assert_eq!(c.open_count(), 0, "打开失败不应留下条目");
    }
}

#[cfg(test)]
mod block_cache_tests {
    use super::*;

    fn blk(n: usize) -> Arc<CachedBlock> {
        Arc::new(CachedBlock::new(Arc::new(vec![0u8; n])))
    }

    #[test]
    fn hit_and_miss_are_counted() {
        let c = BlockCache::new(1024, 1);
        c.insert(1, 0, blk(100));
        assert!(c.get(1, 0).is_some(), "刚插入的块应命中");
        assert!(c.get(1, 1).is_none(), "没插过的块应未命中");
        let st = c.stats();
        assert_eq!(st.hits, 1);
        assert_eq!(st.misses, 1);
        assert!((c.hit_ratio() - 0.5).abs() < 1e-9);
        assert_eq!(st.bytes_used, 100);
    }

    #[test]
    fn over_capacity_evicts_lru() {
        let c = BlockCache::new(250, 1); // 每片 250B
        c.insert(1, 0, blk(100));
        c.insert(1, 1, blk(100));
        // 再插一个会超容量：淘汰最久未用的 (1,0)
        c.insert(1, 2, blk(100));
        let st = c.stats();
        assert_eq!(st.evictions, 1, "应淘汰一个");
        assert!(c.get(1, 0).is_none(), "最久未用的应被淘汰");
        assert!(c.get(1, 1).is_some());
        assert!(c.get(1, 2).is_some());
        assert!(st.bytes_used <= 250);
    }

    #[test]
    fn pinned_block_is_not_evicted() {
        let c = BlockCache::new(250, 1);
        c.insert(1, 0, blk(100));
        let pinned = c.get(1, 0).expect("命中");
        c.insert(1, 1, blk(100));
        // 此时 (1,0) 被 pin，(1,1) 在 LRU 尾 → 淘汰会被 pin 挡住
        c.insert(1, 2, blk(100));
        let st = c.stats();
        assert!(st.evict_blocked > 0, "被 pin 时应记录受阻");
        assert!(
            Arc::ptr_eq(&c.get(1, 0).expect("仍应在缓存里"), &pinned) || c.get(1, 0).is_some(),
            "被 pin 的块不能被淘汰"
        );
    }

    #[test]
    fn zero_capacity_disables_cache() {
        let c = BlockCache::new(0, 4);
        c.insert(1, 0, blk(100));
        assert!(c.get(1, 0).is_none(), "关闭时恒 miss");
        assert_eq!(c.stats().inserts, 0);
        assert_eq!(c.stats().bytes_used, 0);
    }

    #[test]
    fn oversized_block_is_not_cached() {
        let c = BlockCache::new(100, 1);
        c.insert(1, 0, blk(200)); // 单块超过片容量
        assert!(c.get(1, 0).is_none(), "超大块不缓存");
    }

    #[test]
    fn drop_sst_only_clears_that_file() {
        let c = BlockCache::new(4096, 1);
        c.insert(1, 0, blk(100));
        c.insert(2, 0, blk(100));
        c.drop_sst(1);
        assert!(c.get(1, 0).is_none(), "sst 1 的块应被清掉");
        assert!(c.get(2, 0).is_some(), "sst 2 不受影响");
    }
}

#[cfg(test)]
mod vlog_reuse_capacity_tests {
    use super::*;

    /// 复现用：vLog 场景下（单一 seg_id、offset 等距递增）分片与容量是否如预期。
    #[test]
    fn uniform_offsets_fill_all_shards() {
        let cap = 256 * 1024 * 1024;
        let c = BlockCache::new(cap, 16);
        let n = 50_000usize;
        // 真实 vLog entry 是 **4 字节对齐**的（total 向上取整到 4 的倍数），
        // 所以 offset 的低 2 位恒为 0 —— 这正是暴露弱哈希的输入形态。
        let total = 4116usize; // 11 + 8 + 4096 向上对齐到 4
        for i in 0..n {
            c.insert(
                1,
                i * total,
                Arc::new(CachedBlock::new(Arc::new(vec![b'v'; 4096]))),
            );
        }
        let s = c.stats();
        println!(
            "capacity={}MB shard_cap={}MB inserts={} evictions={} used={:.1}MB",
            cap / 1048576,
            c.shard_capacity / 1048576,
            s.inserts,
            s.evictions,
            s.bytes_used as f64 / 1048576.0
        );
        assert_eq!(s.inserts as usize, n, "不该有淘汰");
        assert_eq!(s.evictions, 0, "容量够，不该淘汰");
    }
}
