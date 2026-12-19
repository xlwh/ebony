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

use crate::io::IoBackend;
use crate::lsm::sst::{SstError, SstReader};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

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
    /// 计入缓存的字节数。
    pub bytes: usize,
}

impl CachedBlock {
    pub fn new(raw: Arc<Vec<u8>>) -> Self {
        let bytes = raw.len();
        CachedBlock { raw, bytes }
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
    map: HashMap<BlockKey, ShardEntry>,
    /// **惰性 LRU**：可能包含同一 key 的多个（已过期的）记录。
    ///
    /// 命中时只 `push_front` 一条新记录，**不扫描找旧位置** —— 这是 O(1) 的关键。
    /// 淘汰时从尾部弹出，若该记录的 `seq` 与 `map` 里的不一致就丢弃它继续弹。
    /// `compact_if_needed` 在记录数膨胀到条目数 2 倍时重建。
    lru: VecDeque<(BlockKey, u64)>,
    used: usize,
    seq: u64,
}

impl BlockShard {
    fn new() -> Self {
        BlockShard {
            map: HashMap::new(),
            lru: VecDeque::new(),
            used: 0,
            seq: 0,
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
    hits: AtomicU64,
    misses: AtomicU64,
    inserts: AtomicU64,
    evictions: AtomicU64,
    evict_blocked: AtomicU64,
    used: AtomicU64,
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
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            inserts: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            evict_blocked: AtomicU64::new(0),
            used: AtomicU64::new(0),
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
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let key = BlockKey { sst_id, idx };
        // LOCK-ORDER: L5 block-cache
        let mut sh = self.shard_of(key).lock().expect("block cache 锁中毒");
        if !sh.map.contains_key(&key) {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // **O(1) 命中路径**：不扫描 LRU 队列，只追加一条带新序号的记录。
        let s = sh.next_seq();
        let blk = {
            let e = sh.map.get_mut(&key).expect("刚判存在");
            e.seq = s;
            Arc::clone(&e.blk)
        };
        sh.lru.push_front((key, s));
        sh.compact_if_needed();
        self.hits.fetch_add(1, Ordering::Relaxed);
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
                self.evict_blocked.fetch_add(1, Ordering::Relaxed);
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
                self.evict_blocked.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let removed = sh.map.remove(&victim).expect("刚查到");
            sh.used = sh.used.saturating_sub(removed.blk.bytes);
            self.used
                .fetch_sub(removed.blk.bytes as u64, Ordering::Relaxed);
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        let s = sh.next_seq();
        sh.used += blk.bytes;
        self.used.fetch_add(blk.bytes as u64, Ordering::Relaxed);
        sh.lru.push_front((key, s));
        sh.map.insert(key, ShardEntry { blk, seq: s });
        self.inserts.fetch_add(1, Ordering::Relaxed);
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
                    self.used.fetch_sub(e.blk.bytes as u64, Ordering::Relaxed);
                }
            }
            // 该 sst 的惰性记录现在都是过期副本，淘汰时会被跳过；
            // 顺手压缩一次，避免它们长期占着队列。
            sh.compact_if_needed();
        }
    }

    pub fn stats(&self) -> BlockCacheStats {
        BlockCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            inserts: self.inserts.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            evict_blocked: self.evict_blocked.load(Ordering::Relaxed),
            bytes_used: self.used.load(Ordering::Relaxed),
        }
    }

    /// 命中率（0.0 表示还没有读请求）。
    pub fn hit_ratio(&self) -> f64 {
        let h = self.hits.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        if h + m == 0 {
            0.0
        } else {
            h as f64 / (h + m) as f64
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
struct Entry {
    reader: Arc<SstReader>,
    level: u8,
    last_used: u64,
}

/// 受 `Mutex` 保护的 LRU 状态（`TableCache` 的可变部分）。
struct TableCacheInner {
    entries: HashMap<u64, Entry>,
    clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// SST 句柄缓存。
///
/// # 为什么内部加锁（M0 多语言改造）
///
/// 读路径要能 `&self` 并发调用（`DB: Sync`），而 LRU 的 `clock`/`last_used`
/// 每次访问都要更新 ⇒ 不能只给读锁。折中：
///
/// - **命中**：持锁只做一次 `HashMap` 查找 + 更新 `last_used`（约 50ns）；
/// - **未命中**：**不持锁做 I/O**（打开文件可能很慢），插入前重新加锁并**双检**
///   （另一线程可能已打开同一文件），避免重复打开与 fd 泄漏。
///
/// 淘汰只影响"下次要不要重新打开"，不影响正确性；被淘汰的 `SstReader` 只要还有
/// `Arc` 持有就仍然有效。
pub struct TableCache {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    max_open: usize,
    resident_max_level: u8,
    inner: Mutex<TableCacheInner>,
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
                entries: HashMap::new(),
                clock: 0,
                hits: 0,
                misses: 0,
                evictions: 0,
            }),
            block_cache: None,
            mmap_advice: crate::io::MapAdvice::WillNeed,
        }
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
    /// 并发语义：命中路径只持锁做一次查找；未命中路径**先放锁做 I/O**，再重新加锁
    /// 双检插入（另一线程可能已打开同一文件，重复打开会泄漏 fd 并让 LRU 计数虚高）。
    pub fn get(&self, sst_id: u64, level: u8) -> Result<Arc<SstReader>, SstError> {
        {
            let mut g = self.acquire()?;
            g.clock += 1;
            let clock = g.clock;
            if let Some(e) = g.entries.get_mut(&sst_id) {
                e.last_used = clock;
                e.level = level;
                let reader = Arc::clone(&e.reader);
                // 先结束对 `e`（即 `g.entries`）的借用，再改计数器。
                g.hits += 1;
                return Ok(reader);
            }
            g.misses += 1;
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
        {
            let mut g = self.acquire()?;
            // 双检：并发下可能已被别人插入，复用它并丢弃本次打开的 reader。
            if let Some(e) = g.entries.get(&sst_id) {
                return Ok(Arc::clone(&e.reader));
            }
            let clock = g.clock;
            g.entries.insert(
                sst_id,
                Entry {
                    reader: Arc::clone(&reader),
                    level,
                    last_used: clock,
                },
            );
            evict_if_needed(&mut g, self.max_open, self.resident_max_level);
        }
        Ok(reader)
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
            g.entries.remove(&sst_id);
        }
        if let Some(c) = &self.block_cache {
            c.drop_sst(sst_id);
        }
    }

    /// 移除所有 `level > keep_level` 的 reader（compaction 后清理深层句柄）。
    pub fn retain_levels_up_to(&self, keep_level: u8) {
        if let Ok(mut g) = self.acquire() {
            g.entries.retain(|_, e| e.level <= keep_level);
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
                hits: g.hits,
                misses: g.misses,
                evictions: g.evictions,
                open: g.entries.len() as u64,
            },
            Err(_) => TableCacheStats {
                hits: 0,
                misses: 0,
                evictions: 0,
                open: 0,
            },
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
            .filter(|(_, e)| e.level > resident_max_level)
            .min_by_key(|(_, e)| e.last_used)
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
                    .min_by_key(|(_, e)| e.last_used)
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
