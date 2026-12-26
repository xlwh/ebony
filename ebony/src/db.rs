//! `DB`：门面（12 篇 §3 的公共 API、07 篇的读路径、06 篇的恢复编排）。
//!
//! # 能力边界（诚实声明）
//!
//! | 能力 | 状态 |
//! |---|---|
//! | put / delete / get / scan / flush | ✅ 可用 |
//! | WAL + 崩溃恢复 | ✅ 可用（C3 语义已验证） |
//! | L0 → L1+ compaction | ✅ 可用（DD-127：soft 水位以上由后台 worker 接手，写路径只在 Stop 水位兜底） |
//! | vLog（大 value 分离） | ✅ 可用，**默认开**（> `inline_max_bytes` 自动分离） |
//! | 读写解耦 | ✅ 可用（DD-125：`write_mu` 串行化写者，flush / compaction 的 SST IO 在 `core` 写锁之外） |
//! | 后台线程 | ✅ 可用（DD-127：单个 `ebony-compaction` worker；flush 仍在写线程上，但已不阻塞读者） |
//!
//! # 读路径（07 篇 §4 的最小实现）
//!
//! ```text
//! memtable（最新） → L0 文件按 seqno_max 降序（DD-015 R2）→ 命中即返回
//! ```
//!
//! 墓碑在任一层命中即返回"不存在"（R4），不会继续往下找。
//!
//! # 写路径（02 篇 §6.3 的最小实现）
//!
//! ```text
//! 分配 seqno → 追加 WAL → fdatasync → 写 memtable →（锁外）按水位 flush / compaction
//! ```
//!
//! **ack 晚于 fsync**（DD-008）：`sync_writes=true` 时，`put` 返回 `Ok` 之前 WAL 已落盘。
//!
//! **读写不互相阻塞**（DD-125）：写入口持 `write_mu` 串行化写者，`core` 写锁只在
//! "追加 WAL + 写 memtable + 提交 bookkeeping" 内短持；flush 的 SST 落盘与
//! compaction 的重写在释放 `core` 写锁之后执行，读者只在毫秒级以下的短临界区等待。
//!
//! **compaction 有独立线程**（DD-127）：soft 水位以上的积压由 `ebony-compaction`
//! worker 消化（单次唤醒最多 64 轮，请求合并），写者只在 L0 触及 Stop 水位时才等它。
//!
//! 读路径因此是 `mem → imm（新→旧）→ L0`。

use crate::commit::{CommitHandle, CommitState, SyncTarget, VlogSyncTarget};
use crate::io::{
    CrashPoint, IoBackend, IoClass, IoError, IoErrorKind, IoRateLimiter, OpenOpts, RateLimitConfig,
    SyncIo, SyncKind,
};
use crate::lsm::cache::{BlockCache, BlockCacheStats, TableCache, TableCacheStats};
use crate::lsm::compaction::{apply_outcome, run_compaction_parallel};
use crate::lsm::flush::flush_memtable;
use crate::lsm::iter::{MergingIter, MergingIterRev, Row, RowBuf};
use crate::lsm::manifest::{self, Manifest, ManifestError};
use crate::lsm::memtable::skiplist::InsertAtOutcome;
use crate::lsm::memtable::{MemPayload, MemTable};
use crate::lsm::picker::{pick, Compaction, LevelOptions, PickReason, StallLevel};
use crate::lsm::sst::{SstError, SstInfo, SstReader, SstWriteOptions};
use crate::lsm::stall::{StallController, StallEvent};
use crate::lsm::version::Version;
use crate::lsm::wal::{self, SingleOp, WalError, WalWriter};
use crate::lsm::CompactionOutcome;
use crate::metrics::{Counters, MetricsSnapshot};
use crate::perf::{self, PerfCounters};
use crate::types::value_ref::{RefKind, ValueRef, EXPIRY_PREFIX};
use crate::types::version_edit::{FileMeta, SegmentMeta, SegmentState, VersionEdit};
use crate::types::wal_record::{WalOp, WalValue, WriteBatch as WalBatch};
use crate::vlog::gc::{GcOptions, GcOutcome};
use crate::vlog::stats::VlogStats;
use crate::vlog::{
    shard_of_key, PlainReservation, VlogError, VlogReader, VlogWriter,
};
use crate::watch::{Change, ChangeBatch, ChangeKind, Watcher};
use crate::watermark::{WatermarkPin, WatermarkRegistry};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use crate::core_lock::{CoreLock, SpinGuard, SpinMutex};
use std::sync::{Arc, Mutex};
use std::time::Duration;

thread_local! {
    /// 快路径 vLog 编码缓冲（线程局部复用）：避免每 op 分配 4KB 级 `Vec`。
    static VLOG_ENC_BUF: std::cell::RefCell<(Vec<u8>, Vec<u8>)> =
        const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
    /// 快路径 vLog 分片游标：线程首个值由全局原子分配，各线程错开落盘文件。
    static VLOG_SHARD_SEQ: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    /// 快路径每线程已上报过的 `last_write_ms`：毫秒未前进时不碰共享原子。
    static FAST_LAST_WRITE_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 快路径默认时钟的采样节流：`(调用计数, 最近一次采样值)`。
    static FAST_NOW_CACHE: std::cell::Cell<(u32, u64)> =
        const { std::cell::Cell::new((0, 0)) };
}

/// 快路径毫秒采样：默认系统时钟每 16 次取一次，其余复用上次采样值。
///
/// `last_write_ms` 只用于自动 GC 的空闲窗口判据，毫秒级精度足够；逐 op 读时钟
/// 在 8 线程下会放大成 vDSO / 时钟源的共享读开销。注入的假时钟（测试用）
/// **不节流**，保持原有逐 op 语义。
#[inline]
fn fast_now_ms(opts: &Options) -> u64 {
    if opts.clock.is_some() {
        return opts.now_ms();
    }
    FAST_NOW_CACHE.with(|c| {
        let (n, v) = c.get();
        if n & 15 == 0 {
            let now = now_unix_ms();
            c.set((n.wrapping_add(1), now));
            now
        } else {
            c.set((n.wrapping_add(1), v));
            v
        }
    })
}

/// 快路径 vLog 分片选择：每个线程固定占一个分片（按线程创建顺序错开）。
///
/// vLog 条目只靠 `ValueRef` 的 `(seg_id, offset)` 定位，不要求同 key 落同段；
/// 固定分配让并发线程各自写独立段文件、不再抢同一 inode 的写锁（tmpfs 同文件
/// pwrite 串行），线程数不超过分片数时完全无冲突。
fn thread_vlog_shard(n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    VLOG_SHARD_SEQ.with(|c| {
        let v = c.get();
        if v == usize::MAX {
            static SEED: AtomicUsize = AtomicUsize::new(0);
            let s = SEED.fetch_add(1, AtomicOrdering::Relaxed) % n;
            c.set(s);
            s
        } else {
            v
        }
    })
}

/// 扫描结果的一行：`(key, value)`。
pub type KeyValue = (Vec<u8>, Vec<u8>);

/// 一次写入操作：`(key, Some(value))` = put，`(key, None)` = delete。
pub type WriteOp = (Vec<u8>, Option<Vec<u8>>);

/// 点查结果：**值 + 绝对过期时刻**（`None` = 永不过期，DD-122）。
pub type ValueWithExpiry = (Vec<u8>, Option<u64>);

/// [`DB::get_with_expiry`] / [`Core::get_with_expiry`] 的返回：
/// `None` = key 不存在**或已过期**（两者不区分）。
pub type ExpiryLookup = Result<Option<ValueWithExpiry>, Error>;

/// 批量写入（12 篇 §2）。
///
/// 一个 `WriteBatch` 共享**同一个 seqno 区间**：崩溃恢复时整批要么全在、要么全不在
/// （WAL 的一条逻辑记录）。注意 12 篇 §2.1 的披露：单批**非原子可见** —— 批内多 key
/// 可能被并发读者部分看到。
#[derive(Debug, Default, Clone)]
pub struct WriteBatch {
    ops: Vec<WriteOp>,
    /// 与 `ops` 对齐的**相对 TTL 毫秒**（`None` = 不过期，DD-095）。
    ///
    /// 存相对值而不是绝对时间：`WriteBatch` 看不到 `Options::clock`，
    /// 在构造时折成绝对时间会让假时钟测试失效。绝对时间在提交时由
    /// `Core::write_batch` 用 `Options::now_ms()` 现算。
    ttl_ms: Vec<Option<u64>>,
    bytes: usize,
}

impl WriteBatch {
    pub fn new() -> Self {
        WriteBatch::default()
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> &mut Self {
        self.bytes += key.len() + value.len();
        self.ops.push((key.to_vec(), Some(value.to_vec())));
        self.ttl_ms.push(None);
        self
    }

    /// 写入并设置相对 TTL（提交时按 `Options::now_ms()` 折算成绝对过期时间）。
    pub fn put_with_ttl(
        &mut self,
        key: &[u8],
        value: &[u8],
        ttl: std::time::Duration,
    ) -> &mut Self {
        self.bytes += key.len() + value.len();
        self.ops.push((key.to_vec(), Some(value.to_vec())));
        self.ttl_ms.push(Some(ttl.as_millis() as u64));
        self
    }

    pub fn delete(&mut self, key: &[u8]) -> &mut Self {
        self.bytes += key.len();
        self.ops.push((key.to_vec(), None));
        self.ttl_ms.push(None);
        self
    }

    /// 与 [`Self::ops`] 对齐的相对 TTL（毫秒）。
    pub fn ttl_ms(&self) -> &[Option<u64>] {
        &self.ttl_ms
    }

    /// 按 `now`（unix 毫秒）折算成绝对过期时间。
    pub fn expires_at(&self, now: u64) -> Vec<Option<u64>> {
        self.ttl_ms
            .iter()
            .map(|t| t.map(|ms| now.saturating_add(ms)))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// 键值总字节数（用于 `max_batch_bytes` 校验与 WAL 预算）。
    pub fn size_bytes(&self) -> usize {
        self.bytes
    }

    pub fn ops(&self) -> &[WriteOp] {
        &self.ops
    }
}

/// [`DB::drop_range`] / [`DB::drop_prefix`] 的结果（DD-096，ABI 侧渲染成 JSON）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DropOutcome {
    /// 整体被删掉（没有产出新文件）的 SST 数。
    pub files_removed: usize,
    /// 被重写（部分 key 保留）的 SST 数。
    pub files_rewritten: usize,
    /// 重写产出的字节数。
    pub bytes_rewritten: u64,
    /// memtable 里被顺带丢弃的条目数（含同 key 的旧版本）。
    pub memtable_entries_dropped: u64,
}

/// 库级统计（12 篇 `stats()`）。比 [`MetricsSnapshot`] 更偏"当前状态快照"。
#[derive(Debug, Clone, Default)]
pub struct DbStats {
    /// 每层文件数（下标 = 层号）。
    pub level_files: Vec<usize>,
    /// 每层字节数（下标 = 层号）。
    pub level_bytes: Vec<u64>,
    pub sst_bytes: u64,
    pub memtable_bytes: u64,
    pub vlog_live_bytes: u64,
    pub vlog_garbage_bytes: u64,
    pub vlog_segments: usize,
    /// 压缩条目的**物理**值字节数（P2）。
    pub vlog_compressed_bytes: u64,
    /// 压缩条目的**逻辑**值字节数（P2）；两者之比即实测压缩比。
    pub vlog_uncompressed_bytes: u64,
    /// 实测压缩比（逻辑 / 物理）；没有压缩条目时为 1.0。
    pub vlog_compression_ratio: f64,
    /// 写成**引用**的条目数（内容感知编码 / 整值去重，可跨段）。
    pub vlog_dedup_refs: u64,
    /// 引用相对整值省下的字节数（`logical_len - 12`，累加）。
    pub vlog_dedup_saved_bytes: u64,
    /// 写成 **CDC 分块表**的值数。
    pub vlog_cdc_values: u64,
    /// CDC 切出的块数（含命中复用与新建）。
    pub vlog_cdc_chunks: u64,
    /// CDC 块命中复用次数。
    pub vlog_cdc_chunk_refs: u64,
    /// CDC 省下的字节数（`值长 - 分块表值区`，累加）。
    pub vlog_cdc_saved_bytes: u64,
    /// 写成 **delta 前缀增量**的条目数（P2-②）。
    pub vlog_delta_values: u64,
    /// delta 相对整值省下的字节数（累加）。
    pub vlog_delta_saved_bytes: u64,
    /// 解压失败次数（“能过 CRC 但解不开”）。
    pub vlog_decompress_errors: u64,
    pub open_tables: usize,
    pub block_cache: BlockCacheStats,
    /// 已提交的最大 seqno。
    pub seqno: u64,
    /// 存活的扫描快照 / watch 水位数（DD-130）。
    pub snapshot_count: usize,
    /// 最小保留水位：低于它的历史版本可被回收。
    pub min_retained_seqno: u64,
    /// 近似保留版本数（存活 SST 条目总数 + memtable 条目数，至少 1）。
    pub retained_versions: u64,
    /// 存活的 [`crate::Watcher`] 数。
    pub watcher_count: usize,
}

/// 可注入的毫秒时钟（DD-095）：TTL 判定统一走它，测试才能不 sleep 地验证过期。
#[derive(Clone)]
pub struct Clock(pub std::sync::Arc<dyn Fn() -> u64 + Send + Sync>);

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock(..)")
    }
}

/// 当前 unix 毫秒（系统时钟；`Options::clock` 为空时的默认实现）。
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 引擎保留的 key 首字节（M4，DD-109）。
///
/// - `0x00`：引擎内部元数据（自增序列 `\x00ebony/seq/<name>`、命名空间元数据
///   `\x00ebony/ns/<name>`）；
/// - `0x01`：一层前缀命名空间的数据前缀（`[0x01][len][name]`）。
///
/// 用户 key 以这两个字节开头时，公开写接口直接拒绝（见 [`check_user_key`]）。
pub const RESERVED_KEY_BYTES: [u8; 2] = [0x00, 0x01];

/// 自增序列的保留前缀。
pub(crate) const SEQ_PREFIX: &[u8] = b"\x00ebony/seq/";
/// 命名空间元数据的保留前缀。
pub(crate) const NS_META_PREFIX: &[u8] = b"\x00ebony/ns/";

/// 拒绝以保留前缀开头的用户 key（DD-109）。
///
/// 读路径不校验：老库里可能已经有这类 key，读出来总比读不到好；但**新写入**
/// 一律拒绝，避免与序列 / 命名空间抢同一段 key 空间。
fn check_user_key(key: &[u8]) -> Result<(), Error> {
    if let Some(&b) = key.first() {
        if RESERVED_KEY_BYTES.contains(&b) {
            return Err(Error::InvalidOptions(format!(
                "key 首字节 0x{b:02x} 是引擎保留前缀（0x00 = 内部元数据，0x01 = 命名空间数据），用户 key 不能以它开头"
            )));
        }
    }
    Ok(())
}

/// 序列名 ⇒ 内部 key（`\x00ebony/seq/<name>`）。
pub(crate) fn sequence_key(name: &[u8]) -> Result<Vec<u8>, Error> {
    if name.is_empty() {
        return Err(Error::InvalidOptions("序列名不能为空".into()));
    }
    let mut k = Vec::with_capacity(SEQ_PREFIX.len() + name.len());
    k.extend_from_slice(SEQ_PREFIX);
    k.extend_from_slice(name);
    Ok(k)
}

/// 把 8 字节大端值解成 `u64`；长度不对说明数据被外部改坏。
fn decode_u64(v: &[u8]) -> Result<u64, Error> {
    let arr: [u8; 8] = v
        .try_into()
        .map_err(|_| Error::Corrupt(format!("序列值长度应为 8，实得 {}", v.len())))?;
    Ok(u64::from_be_bytes(arr))
}

/// P2-⑧：`write_memtables = 0`（自动）时按可用核数选出的活跃分片数。
///
/// 取不超过 `min(可用核数, 8)` 的最大 2 的幂（1/2/4/8）；单核或拿不到
/// 并行度信息时返回 1，保持历史行为。
pub fn auto_write_memtables() -> usize {
    let n = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1)
        .clamp(1, 8);
    1usize << (usize::BITS - 1 - n.leading_zeros())
}

/// 打开参数（09 篇 §2 的子集，P4 补齐其余字段）。
#[derive(Debug, Clone)]
pub struct Options {
    pub dir: PathBuf,
    /// 目录里没有库时是否自动创建（09 篇 §2.1；默认 true，见 DD-038）。
    pub create_if_missing: bool,
    /// 目录里已有库时是否报错（09 篇 §2.1；默认 false）。
    pub error_if_exists: bool,
    /// 单个 `WriteBatch` 的字节上限（09 篇 §2.1，默认 64MB）。
    pub max_batch_bytes: u64,
    /// mutable memtable 上限（DD-009 口径：Arena 块容量之和）。
    ///
    /// **默认 64MB**（与 RocksDB 默认对齐）：实测 1M×100B 内联写从 256MB 降到
    /// 64MB 后常驻内存 177MB → 80MB、写吞吐 698k → 954k ops/s；再降（32MB）
    /// 吞吐增益趋缓且 L0 文件变碎。多 writer 分片时仍是**总量预算**（各片共享）。
    pub write_buffer_bytes: usize,
    /// WAL 单文件上限。**0 = 按 `write_buffer_bytes` 自动推导**（推荐）。
    ///
    /// 显式设置时不会低于 [`crate::lsm::wal::WAL_FILE_BYTES_MIN`]。
    /// 见 [`Options::wal_limit`] 与 DD-085。
    pub wal_file_bytes: usize,
    pub block_bytes: usize,
    pub bloom_bits_per_key: u8,
    /// 超过该长度的 value 走 vLog（默认 512B）。
    pub inline_max_bytes: usize,
    /// KV 分离开关（**默认开**）：value 长度 > [`Self::inline_max_bytes`] 时只把
    /// `(seg_id, offset, len)` 引用写进 memtable/SST，值本体落在 vLog 段。
    ///
    /// 关掉（`false`）就是纯 LSM：值内联进 skiplist 节点与 SST 块。4KB 值实测
    /// （`docs/bench/2026-12-16-ebony-vs-bbolt-badger-m1m6.md`）：写/读吞吐两者
    /// 在噪声内持平，收益在占用与写放大：
    ///
    /// | 指标 | 内联 | vLog（默认） |
    /// |---|---|---|
    /// | 4KB 批写 | 151k ops/s | 146–153k ops/s |
    /// | 4KB 点查 | 255k ops/s | 251k ops/s |
    /// | 写盘字节 | 626MB | 554MB（−12%） |
    /// | 常驻内存 | 904MB（远端口径） | 64MB |
    /// | `sync_writes=true` 批写 | 44k ops/s | 27k ops/s |
    ///
    /// 唯一的代价在同步写：每次提交要**先** fsync vLog 段、**再** fsync WAL
    /// （DD-008 的顺序要求），fsync 次数翻倍。小 value（< 512B）不受影响，
    /// 那时只写 WAL。
    pub vlog_enabled: bool,
    /// `true` 时每次写都 `fdatasync`（DD-008 的默认行为）。
    pub sync_writes: bool,
    /// 是否合并同组写者的 WAL fsync（组提交 G1，DD-132；默认 `true`）。
    ///
    /// `sync_writes=true` 时，一个写者落盘会顺带覆盖它落盘期间其他写者刚追加
    /// 进 WAL 的批次：`fsync` 次数从"每批一次"降到"每个 fsync 窗口一次"。
    /// 语义不变 —— 每个 `put` 返回时本批仍在 `durable_seqno` 之内，只是
    /// "顺便"把别人也刷了。
    ///
    /// 置 `false` 用于对照实验（每个写者只刷自己的 `SyncTarget`，不扩到最新）。
    /// **注意**：无论开关如何，fsync 都在 `db-write-mu` 之外执行。
    pub group_commit: bool,
    /// flush 是否把 SST 与 manifest **同步落盘**（默认 `true`，与历史行为一致）。
    ///
    /// 置 `false` 后：flush 只把 SST 写进页缓存、把 manifest edit 攒在内存，
    /// WAL 不轮转也不删除 —— 掉电后靠重放这段 WAL 恢复，正确性不变，
    /// 代价是恢复变慢、磁盘上多一份 WAL。攒下的变更在以下时机会一次性
    /// **checkpoint**（补 SST fsync + 一次 manifest fsync + 推进 log_number +
    /// 删旧 WAL，见 `DB::sync` / `close` / WAL 用满 90%）：
    ///
    /// | `sync_writes` | `flush_sync` | 已 ack 写 | 已 flush 数据 | 崩溃后 |
    /// |---|---|---|---|---|
    /// | true | true（默认） | 不丢 | 不丢 | 重放 WAL 尾部 |
    /// | false | true（默认） | 可能丢尾部 | 不丢 | 同上 |
    /// | true | false | 不丢 | **可能丢未 checkpoint 部分** | 重放保留的 WAL，结果一致 |
    /// | false | false | 可能丢 | 可能丢 | 重放保留的 WAL（尾部也可能丢） |
    ///
    /// 即使 `sync_writes=true`，`flush_sync=false` 也只能保证"已 ack 写不丢"，
    /// 不能保证"已经 flush 进 SST 的数据不丢" —— 后者要等 checkpoint。
    pub flush_sync: bool,
    /// compaction 输出的 SST 是否 `fsync`（默认 `true`）。
    ///
    /// compaction 提交 manifest 是立即的，而 manifest 里指向的 SST 若还在页缓存，
    /// 掉电后 manifest 会指向损坏文件 —— 所以默认必须同步落盘。
    ///
    /// 置 `false` 只在"数据可以整库重建"的批量导入场景有意义：写循环变快，
    /// 代价是掉电后 manifest 可能指向上次未落盘的 SST，需要从头重建。
    pub compaction_sync: bool,
    /// 后台 flush（S5，**默认 `false`**）：memtable 到水位后由引擎自己的
    /// `ebony-flush` worker 把 SST 写盘，触发它的那次 `put` 不再为落盘时长买单。
    ///
    /// # 语义变化
    ///
    /// 打开后 `put` 返回时只保证「WAL 已落盘（`sync_writes=true`）或已进
    /// memtable」，**不再保证 SST 已写出** —— 与 `background_compaction=true`
    /// 的取舍相同。需要确定性（"返回时数据必在 SST 里"）的地方用
    /// [`DB::flush`] 显式等待；崩溃恢复不受影响（数据在 WAL 里）。
    ///
    /// # 代价
    ///
    /// 冻结但未落盘的 memtable 最多排队 `2` 个（再写就等一次），因此常驻内存
    /// 上限从 `1 × write_buffer` 变成 `3 × write_buffer`。只读库不启线程。
    pub background_flush: bool,
    /// 分层与 compaction 参数（09 篇 `LevelPolicy` 子集）。
    pub levels: LevelOptions,
    /// 输出文件目标大小（超过就在 key 边界切分）。
    pub target_file_bytes: u64,
    /// 是否在写路径上触发 compaction（DD-032）。
    pub compaction_enabled: bool,
    /// 后台 compaction（DD-127，**默认开**）：L0 到 soft 水位后由引擎自己的
    /// worker 线程接手，写者不再为一次 compaction 的落盘时长买单。
    ///
    /// 关掉它（`false`）就退回"写路径同步 compaction"：只有 L0 到达 **Stop**
    /// 水位时写者才会在 `relieve` 里压缩，那一次写会明显变慢。需要确定性
    /// （故障注入、层次断言）的测试可以关掉它。
    ///
    /// 注意：`compaction_enabled=false` 时本开关无意义；只读库不启线程。
    pub background_compaction: bool,
    /// table cache 的 fd 上限（DD-016）。
    pub table_cache_open_files: usize,
    /// memtable 的分配上限（**故障演练用**，默认 `None` = 不限制）。
    ///
    /// 真实 OOM 无法在测试里稳定复现，用显式上限模拟"分配失败"，
    /// 验证「DB 转只读而不是崩溃」（03 篇 §11）。
    pub arena_limit_bytes: Option<usize>,
    /// data block 缓存预算（07 篇 §6，默认 2GB）；0 = 关闭。
    ///
    /// 这是**预算**不是预分配：实际占用由读到的块数决定。
    pub block_cache_bytes: usize,
    /// **已验证 entry 集合**的条目上限（**默认 0 = 关闭**，开启建议 65536 ≈ 1MB）。
    ///
    /// vLog 段只追加 ⇒ 一条 entry 校验过一次后字节就不会变。记下
    /// `(seg_id, offset)` 就能在后续读里跳过 CRC（4KB 约 375ns），
    /// 而每条记录只占约 16 字节 —— 相比缓存 value 副本（DD-088 实测零收益、
    /// 还多占 195MB）这是正确形态。
    ///
    /// 小值（< 1KB）不查集合：CRC 本身只要约 10ns，查集合反而更亏。
    ///
    /// # 完整性代价（默认关闭的原因）
    ///
    /// 默认路径**每次读都验 CRC**（01 篇 §5.1）。开启后，一条 entry 只在
    /// **首次读**时校验，之后进程生命周期内不再校验 —— 首次读之后发生的位翻转
    /// 就不会被发现。实测收益 4KB 读 1333 → 1083ns（1.23×），是否值得这笔
    /// 完整性折衷由调用方决定。
    pub vlog_verify_entries: usize,
    /// **大文件只读映射的预读建议**（S3，默认 [`MapAdvice::WillNeed`]）。
    ///
    /// 对 vLog 段（默认 512MB）与 SST 都生效。默认值保持历史行为：建映射时
    /// 整文件 `MADV_WILLNEED`。随机点查占主导的库改成 [`MapAdvice::Random`]
    /// 后，内核不再整段预读，4KB 点查的实际盘读从 36.8KB 降到请求本身大小
    /// （`docs/bench/2026-12-19-perf-func-iteration-s3.md`）。
    ///
    /// 注意：`WillNeed` 对**顺序扫描**更友好（整段一次读进来）；用
    /// `Random` 时 seekrandom 这类顺序模式会退化为逐页取数，切换前请先 A/B。
    pub mmap_advice: crate::io::MapAdvice,
    /// vLog 段专用的只读映射预读建议（默认 `None` = 跟随 [`Self::mmap_advice`]）。
    ///
    /// 允许 SST 与 vLog 分开调：例如 SST 以随机点查为主用 `Random`，而 vLog
    /// 以顺序扫描/批量回放为主保留 `WillNeed`（整段预读）。
    pub vlog_mmap_advice: Option<crate::io::MapAdvice>,
    /// vLog reader 同时缓存的段句柄 / mmap 数量上限（默认 256，`0` = 不限）。
    ///
    /// 段数超过上限时按近似 LRU 淘汰最久未打开的段并释放 fd/mmap，避免长跑库
    /// 或段数很多的库把文件描述符/虚拟地址空间撑爆；淘汰后的段下次读自动重开。
    pub vlog_open_segments_max: usize,
    /// 该层及更浅层的 reader 常驻不淘汰。
    pub resident_max_level: u8,
    /// vLog 单段大小（05 篇：默认 512MB）。
    pub vlog_segment_bytes: u64,
    /// GC 触发的单段垃圾率阈值。
    pub vlog_gc_threshold: f64,
    /// GC 触发的全局垃圾量底线。
    pub vlog_gc_min_bytes: u64,
    /// vLog **逐条压缩**（方案 `2026-12-19-vlog-compression-plan.md` §2.6）：
    /// 0 = 关（默认），1 = zstd。
    ///
    /// 这是"拿写吞吐换空间"的交易：4KB 值 zstd-1 约省一半空间，代价是每 op
    /// 多 ~2.5µs 压缩、命中多 1~3µs 解压。不可压数据在写入时自动回退原样存，
    /// 所以打开它不会让随机数据变大。
    pub vlog_compression: u8,
    /// vLog 压缩级别；负数走 zstd 的 `--fast=N` 档（快、但压得少）。
    pub vlog_compression_level: i32,
    /// 小于该长度的值不压缩（每帧 zstd 头 9~13B，小值越压越大）。
    pub vlog_compression_min_len: u32,
    /// vLog **内容感知编码**（整值去重，**可跨段**）：0 = 关（默认），1 = 开。
    ///
    /// 值完全相同的条目，从第二次起只写 12 字节引用（`[logical_len][seg_id][off]`），
    /// 指向首次落盘的那条；目标段会被 pin 住（GC 不回收）。对"同构 JSON /
    /// 版本化文档 / 重复模板"这类值之间存在冗余的数据，收益远高于通用压缩；
    /// 对纯随机值零收益（指纹算完即弃），只多花一次哈希。
    pub vlog_dedup: u8,
    /// 小于该长度的值不参与去重（引用本身要 12 字节）。
    pub vlog_dedup_min_len: u32,
    /// vLog **CDC 分块去重**：0 = 关（默认），1 = 开。
    ///
    /// 值 ≥ `vlog_cdc_min_len` 时按内容定义边界（gear hash）切块，块以独立条目
    /// 落盘并按指纹复用；适用于"大值只有局部不同"（前缀时间戳、尾部追加、
    /// 模板里嵌不同字段）。需要块所在的段被 pin 住，靠 `SegmentRefs` 持久化。
    pub vlog_cdc: u8,
    /// 小于该长度的值不做 CDC 切块。
    pub vlog_cdc_min_len: u32,
    /// CDC 目标平均块长（字节，默认 2048；实际块长落在 `[avg/4, avg*4]`）。
    pub vlog_cdc_chunk: u32,
    /// vLog **冷段压缩**（P2-①）：0 = 关（默认），1 = 开。
    ///
    /// 只在 GC 搬迁冷段时对未压缩条目启用 zstd（复用 `vlog_compression_level`
    /// 与 `vlog_compression_min_len`），热写路径不付压缩成本；保留空间收益
    /// 而消除写路径的压缩代价。
    pub vlog_cold_compression: u8,
    /// CDC 仅对冷数据（GC 搬迁）启用（P1-②）：0 = 关（默认，热路径也切块），
    /// 1 = 热写路径不切块，只在 GC 搬迁冷段时切块去重，降低写放大。
    pub vlog_cdc_cold_only: u8,
    /// CDC 块同时启用 zstd 压缩（P1-②：分块与压缩可叠放）：0 = 关（默认），1 = 开。
    /// 块按 `vlog_compression_level` 压缩，压不动回退原样块。
    pub vlog_cdc_compress: u8,
    /// vLog **delta 前缀增量编码**（P2-②）：0 = 关（默认），1 = 开。
    ///
    /// 同一 key 的新值与上一版普通值（缓存于 writer 内的有界基值表）公共前缀
    /// ≥ 32B 且明显更省时，只写 `[头 16B][后缀]`，读取时拼回基值前缀。
    /// 适用于"版本化值/只改尾部少量字节"的写负载；基值必须是未压缩普通条目
    /// （不链式），基值所在段被 `SegmentRefs` pin 住。
    pub vlog_delta: u8,
    /// delta 编码的最小值长（默认 256B，范围 [64B, 64KB]）。
    pub vlog_delta_min_len: u32,
    /// 常驻后台 vLog GC（P1-④）：后台 worker 自己按空间信号跑 GC。
    ///
    /// 触发条件：开关打开 + 非只读 + 没有任务（flush / compaction）正在读 vLog +
    /// 满足任一空间信号：全局垃圾量 ≥ [`Self::vlog_gc_min_bytes`]、vLog 增长量
    /// （相对上次自动 GC）≥ 同一阈值、或垃圾率 ≥ [`Self::vlog_gc_threshold`] 且
    /// 总量 ≥ `min(vlog_gc_min_bytes, vlog_segment_bytes)`。**不再要求静默空闲**：
    /// 写入活跃时每轮只搬一段就让出写锁，距最近一次写 ≥ [`Self::vlog_gc_idle_ms`]
    /// 时空闲快路径连搬多段。
    ///
    /// **默认关**：它会在后台改变磁盘状态（回收段），需要 A/B 与文档跟得上。
    /// 只读库 / 纯内存库不启线程，自然也不会触发。
    pub vlog_gc_auto: bool,
    /// 自动 GC 的"空闲"判据：距最近一次写入的毫秒数（S5）。
    ///
    /// 同时决定后台 GC 轮询周期：取 `min(vlog_gc_idle_ms, 1000)`，下限 100ms，
    /// 避免把空闲判据调得很大时写者活跃期间的垃圾迟迟不被回收。
    pub vlog_gc_idle_ms: u64,
    /// 是否允许在 v2 目录里继续读 v1 SST 文件（格式 v2，**默认 `true`**）。
    ///
    /// 混合目录读出的结果与"迁移后再读"完全同构：v1 文件的每条 entry 都赋
    /// `meta.seqno_range.max` 作为文件级虚拟 seqno（DD-128）。设为 `false`
    /// 时打开含 v1 文件的目录直接报 `FORMAT_UNSUPPORTED`，主要给测试用来
    /// 强制"目录纯净"。
    pub allow_v1_files_in_v2_dir: bool,
    /// compaction 的归并并行度（S5）：按 key 区间把一个 compaction 拆成
    /// 最多 N 个分片并行归并，一次提交。
    ///
    /// `1` = 单线程（历史行为）。并行分片各自打开输入游标、只扫自己那段 key，
    /// 逻辑结果与单线程一致（输出文件边界可能不同）；N 超过输入文件数时按
    /// 实际可分片数退化。`drop_range` / TTL 这类带过滤钩子的 compaction 同样
    /// 支持（钩子要求 `Sync`）。
    pub compaction_threads: usize,
    /// 活跃 memtable 分片数（P2，**默认 `1` = 历史单 memtable 行为**；`0` = 自动）。
    ///
    /// `N > 1` 时活跃 memtable 拆成 N 个按 key 哈希路由的分片，每个分片一把写锁：
    /// 单 key 写入在分片锁内完成 seqno 分配 + vLog/WAL 追加 + memtable 插入，
    /// 不同分片并行；batch / 维护操作仍走全局 `write_mu` 串行路径。必须是
    /// 2 的幂且 ≤ 16（或 `0` = 自动：按可用核数取不超过 8 的最大 2 的幂）。
    /// 读路径对活跃分片按 key 路由、对 imm 全查。
    ///
    /// **内存上限**：`write_buffer_bytes` 是各分片共享的**总量**预算，调大分片数
    /// 不放大常驻内存上限。默认仍为 1：单线程负载 wm=1 最快（无分片路由/锁开销），
    /// 多写者并发场景请显式设 `min(写线程数, 8)` 或 `0`（自动）。
    pub write_memtables: usize,
    /// 后台 IO 带宽上限（字节/秒）；0 = 关闭限速（08 篇 §6）。
    pub io_rate_limit_bytes_per_sec: u64,
    /// Slow 水位下**每多 1 个 L0 文件**追加的写延迟（微秒），封顶 1ms。
    ///
    /// 这是"用延迟换泄压时间"的旋钮：值越大，写者让出的 CPU/IO 越多，
    /// compaction 越快追上；0 = Slow 只记账不拖慢。默认 50us。
    /// 与 [`LevelOptions`] 的水位一样支持运行时 [`DB::set_options`] 热调。
    pub slow_delay_us: u64,
    /// 每层的 zstd 级别（下标 = 层号，0 = 不压缩）。缺省 L0/L1 不压、L2+ 用 3。
    ///
    /// **未启用 `zstd` 特性**的构建默认是空表（一律不压缩）；此时给任何一层配 > 0
    /// 的级别会被 [`crate::options::validate`] 直接拒绝，而不是等到 compaction
    /// 建块时才失败。
    pub level_compression: Vec<i32>,
    /// 每层的 bloom 位数（空 = 全部沿用 `bloom_bits_per_key`）。
    pub level_bloom_bits: Vec<u8>,
    /// 只读打开（DD-093）：持 `LOCK` 共享锁，绝不写盘、绝不回收。
    ///
    /// 只读打开仍会**在内存里重放 WAL**，因此能读到"已 ack 但尚未 flush"的数据。
    /// 注意：需要目录上有 `LOCK` 文件可写（首次由写者创建）。
    pub read_only: bool,
    /// 纯内存模式（M6，DD-111）：所有文件都在 [`crate::io::MemIo`] 里，
    /// **不落盘、进程退出即消失**，也不抢 `LOCK`。
    ///
    /// `dir` 只当作内部文件名的前缀（不同路径互不干扰），不会被创建。
    /// 需要持久化时用 [`DB::backup`] 导出到磁盘（那条路径本来就写真实文件）。
    ///
    /// **不写 WAL**：`MemIo` 每次 `open` 都是全新的，恢复时永远重放不到任何东西，
    /// 写进去的字节既不会被读、也换不来任何持久性 —— 4KB×10 万实测这条路占
    /// 内存模式写时间约 40%（两次全量 memcpy + 一遍 CRC），直接跳过。
    pub in_memory: bool,
    /// 抢 `LOCK` 的最长等待时间（DD-093）。
    ///
    /// - `Duration::ZERO`（默认）：**立即失败**（与 bbolt 的 `Timeout=0` 表示永久
    ///   等待相反 —— 默认配置下"静默卡住"比"立刻报错"难排查一个数量级）；
    /// - `Duration::MAX`：永久等待；
    /// - 其它值：按该时长轮询，超时返回 `Error::Locked`。
    pub lock_timeout: std::time::Duration,
    /// [`DB::drop_range`] 单次允许重写的字节上限（DD-096，默认 8GB）。
    ///
    /// 超限返回 [`Error::Stalled`] 而不是"慢慢来做"——它会长时间占用写者锁与
    /// compaction 串行锁，必须由调用方分批。
    /// `0` = 不限制。
    pub drop_range_max_bytes: u64,
    /// 快照最长存活时间（毫秒，默认 `None` = 不限制，DD-130）。
    ///
    /// 超龄快照的读一律返回 `SNAPSHOT_TOO_OLD`(14)：宁可报错，也不静默返回
    /// "比请求更新的值"。这是忘记释放快照导致磁盘无限增长时的兜底闸门。
    pub max_snapshot_age: Option<u64>,
    /// `watch(since_seqno)` 窗口补齐的扫描字节上限（默认 256MiB，DD-131）。
    ///
    /// 补齐成本与"窗口内数据量"成正比；超过上限直接报 `SEQNO_TOO_OLD`(16)，
    /// 不返回半份结果。
    pub watch_max_catchup_bytes: u64,
    /// 是否允许**非当前**的历史快照（`snapshot_at(seqno)`，默认 `true`，DD-130）。
    ///
    /// 关掉后 `snapshot_at` 只接受"当前"位置（等价 M0 的 snapshot 语义），
    /// 任何更旧的 seqno 一律返回 `SNAPSHOT_TOO_OLD`(14)。
    pub snapshot_enabled: bool,
    /// 毫秒时钟注入点（DD-095）：`None` = 系统时钟。可在测试里注入假时钟。
    pub clock: Option<Clock>,
}

impl Options {
    /// 第 `level` 层使用的 bloom 位数。
    /// WAL 单文件上限（生效值）。
    ///
    /// `wal_file_bytes == 0` 时按 `write_buffer_bytes` 自动推导，保证
    /// **WAL ≥ 2 × write_buffer**（DD-085）。显式设置时不低于最小值。
    pub fn wal_limit(&self) -> u64 {
        if self.wal_file_bytes > 0 {
            (self.wal_file_bytes as u64).max(crate::lsm::wal::WAL_FILE_BYTES_MIN)
        } else {
            crate::lsm::wal::wal_limit_for(self.write_buffer_bytes)
        }
    }

    /// 当前毫秒时钟（TTL 判定统一走这里，DD-095）。
    pub fn now_ms(&self) -> u64 {
        match &self.clock {
            Some(c) => (c.0)(),
            None => now_unix_ms(),
        }
    }

    pub fn bloom_bits_for(&self, level: u8) -> u8 {
        self.level_bloom_bits
            .get(level as usize)
            .copied()
            .unwrap_or(self.bloom_bits_per_key)
    }

    /// 第 `level` 层使用的压缩方式与级别：`(0=none|1=zstd, level)`。
    ///
    /// `level_compression` 比层数短时，**更深层继承最后一项**，而不是回落到 0：
    /// 否则调大 `levels.max_level`（或只写前几层）会让深层静默变成不压缩，
    /// 磁盘占用随层数悄悄上涨且没有任何报错。空表 = 一律不压缩。
    pub fn compression_for(&self, level: u8) -> (u8, i32) {
        match self
            .level_compression
            .get(level as usize)
            .copied()
            .or_else(|| self.level_compression.last().copied())
            .unwrap_or(0)
        {
            lvl if lvl > 0 => (1, lvl),
            _ => (0, 0),
        }
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Options {
            dir: dir.into(),
            create_if_missing: true,
            error_if_exists: false,
            max_batch_bytes: 64 * 1024 * 1024,
            write_buffer_bytes: 64 * 1024 * 1024,
            // 0 = 自动推导（保证 WAL ≥ 2 × write_buffer，DD-085）
            wal_file_bytes: 0,
            block_bytes: 16 * 1024,
            bloom_bits_per_key: 10,
            inline_max_bytes: 512,
            // 默认按值大小自动分离：> 512B 走 vLog（见字段文档里的实测对比）。
            vlog_enabled: true,
            sync_writes: true,
            group_commit: true,
            flush_sync: true,
            compaction_sync: true,
            // 默认关：保持"put 返回时 SST 已落地"的历史语义（S5 的开关先给
            // 调用方 A/B，改默认值需要同步更新依赖该确定性的测试与文档）。
            background_flush: false,
            levels: LevelOptions::default(),
            target_file_bytes: 32 * 1024 * 1024,
            compaction_enabled: true,
            background_compaction: true,
            arena_limit_bytes: None,
            table_cache_open_files: 1024,
            block_cache_bytes: 2 * 1024 * 1024 * 1024,
            // 默认关闭：默认路径保持"每次读都验 CRC"的完整性语义。
            vlog_verify_entries: 0,
            mmap_advice: crate::io::MapAdvice::WillNeed,
            vlog_mmap_advice: None,
            vlog_open_segments_max: crate::vlog::reader::OPEN_SEGMENTS_MAX,
            resident_max_level: 2,
            vlog_segment_bytes: 512 * 1024 * 1024,
            vlog_gc_threshold: 0.20,
            vlog_gc_min_bytes: 512 * 1024 * 1024,
            // 默认关：写路径是 ebony 的强项，空间换吞吐应由调用方按场景选（方案 §2.7）。
            vlog_compression: 0,
            vlog_compression_level: 1,
            vlog_compression_min_len: 1024,
            // 默认关：去重命中率完全取决于数据分布，样本外的库开它只是白花一次哈希。
            vlog_dedup: 0,
            vlog_dedup_min_len: 1024,
            vlog_cdc: 0,
            vlog_cdc_min_len: 1024,
            vlog_cdc_chunk: 2048,
            // P1-⑤：冷段压缩默认开启（带 zstd 构建）：只在 GC 搬迁时压，热写路径
            // 零成本；无 zstd 构建保持 0 以通过校验。
            vlog_cold_compression: u8::from(cfg!(feature = "zstd")),
            vlog_cdc_cold_only: 0,
            vlog_cdc_compress: 0,
            vlog_delta: 0,
            vlog_delta_min_len: 256,
            // 默认关：自动回收会改变磁盘状态，先给开关做 A/B（S5）。
            vlog_gc_auto: false,
            vlog_gc_idle_ms: 3000,
            // 混合目录：v1 文件的虚拟 seqno 与迁移规则同构，默认可读（DD-128）。
            allow_v1_files_in_v2_dir: true,
            // 默认单线程归并：并行分片是显式开启的优化（S5）。
            compaction_threads: 1,
            write_memtables: 1,
            io_rate_limit_bytes_per_sec: 256 * 1024 * 1024,
            // 每多 1 个 L0 文件加 50us，封顶 1ms（与 StallController 历史默认一致）。
            slow_delay_us: 50,
            // 09 篇：flush 层不压（延迟敏感），深层压（空间敏感）。
            // 未启用 `zstd` 特性的构建没有编码器，默认回退为"一律不压缩"（空表），
            // 由 `Options::validate` 拒绝显式配置的 zstd 级别 —— 而不是拖到深层
            // compaction 时才在建块处失败。
            level_compression: if cfg!(feature = "zstd") {
                vec![0, 0, 3, 3, 3, 3, 3, 3]
            } else {
                Vec::new()
            },
            level_bloom_bits: Vec::new(),
            read_only: false,
            in_memory: false,
            // 默认 fail-fast：拿到锁就开，拿不到立刻报 LOCKED。
            lock_timeout: std::time::Duration::ZERO,
            drop_range_max_bytes: 8 * 1024 * 1024 * 1024,
            // 默认不设硬上限：靠 docs + stats() 提醒调用方及时释放快照。
            max_snapshot_age: None,
            watch_max_catchup_bytes: 256 * 1024 * 1024,
            snapshot_enabled: true,
            clock: None,
        }
    }
}

/// 一组文件的 key 区间并集（空集返回 `(vec![], vec![])`）。
fn plan_range(files: &[FileMeta]) -> (Vec<u8>, Vec<u8>) {
    let mut lo: Option<Vec<u8>> = None;
    let mut hi: Option<Vec<u8>> = None;
    for f in files {
        lo = Some(match lo {
            Some(v) if v <= f.smallest_key => v,
            _ => f.smallest_key.clone(),
        });
        hi = Some(match hi {
            Some(v) if v >= f.largest_key => v,
            _ => f.largest_key.clone(),
        });
    }
    (lo.unwrap_or_default(), hi.unwrap_or_default())
}

/// 文件 key 区间是否与 `[lo, hi]` 相交（**闭区间**，`FileMeta` 存的是 user key）。
///
/// 必须与 `picker::overlapping` 用同一套语义（闭区间）。曾经这里用半开区间
/// `smallest < hi`：当输入文件只含**单个 key**（`lo == hi`）时该条件恒为假，
/// 于是下层"也含这个 key"的文件不会被选进 `overlaps`，压缩后同一个 key 就
/// 出现在同层的两个文件里 —— 破坏 L1 不变量，读路径会返回旧值。
fn file_overlaps(f: &FileMeta, lo: &[u8], hi: &[u8]) -> bool {
    f.largest_key.as_slice() >= lo && f.smallest_key.as_slice() <= hi
}

/// 文件区间与**半开**区间 `[lo, hi)` 相交（`hi = None` 表示上界无穷）。
fn file_overlaps_open(f: &FileMeta, lo: &[u8], hi: Option<&[u8]>) -> bool {
    f.largest_key.as_slice() >= lo && hi.map_or(true, |h| f.smallest_key.as_slice() < h)
}

/// 文件区间**整体落在** `[lo, hi)` 内 ⇒ 可以整文件删除，不必逐键重写。
fn file_fully_inside(f: &FileMeta, lo: &[u8], hi: Option<&[u8]>) -> bool {
    f.smallest_key.as_slice() >= lo && hi.map_or(true, |h| f.largest_key.as_slice() < h)
}

/// `key ∈ [lo, hi)`（`hi = None` 表示上界无穷）。
fn key_in_range(key: &[u8], lo: &[u8], hi: Option<&[u8]>) -> bool {
    key >= lo && hi.map_or(true, |h| key < h)
}

/// 前缀的字典序上界：`b"ab" -> b"ac"`、`b"a\xff" -> b"b"`、全 `0xFF` / 空 → `None`。
pub(crate) fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut v = prefix.to_vec();
    while let Some(last) = v.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(v);
        }
        v.pop();
    }
    None
}

/// GC 探测模式下每轮最多扫描多少个段（成本上限：每段一次全段扫描）。
const PROBE_LIMIT: usize = 4;

/// GC 分批拷贝的单批字节上限（决定 GC 峰值内存，与段大小无关）。
const GC_COPY_BATCH: usize = 8 * 1024 * 1024;

/// GC 第一遍扫描留下的单条元数据：`(段内偏移, 条目总长, key, value 长度)`。
///
/// 只留元数据、不留 value —— 这是 GC 峰值内存与段大小解耦的关键。
type GcEntryMeta = (u64, usize, Vec<u8>, usize);

/// GC 选中的段：`(seg_id, committed_len, 扫描条数, 元数据列表, 存活位图)`。
///
/// 位图与元数据同序，`true` 表示该条目仍是当前版本（S5：判活只做一遍）。
type GcChosen = (u32, u64, u64, Vec<GcEntryMeta>, Vec<bool>);

/// GC 拷贝出一批存活条目后得到的新引用列表。
type GcNewRefs = Vec<(Vec<u8>, ValueRef)>;

/// GC 一批里单个条目的载荷形态。
#[derive(Debug)]
enum GcPayload {
    /// 已编码的整条 entry 字节，可原样搬运（压缩载荷、codec 都不变）。
    Raw(Vec<u8>),
    /// 解引用后的**逻辑值**：引用条目不能原样搬，只能重写。
    Value(Vec<u8>),
}

/// 从一条原始条目（meta + 原始值区）提取它**跨段引用**的目标段号（P1-① / P2-②）。
///
/// 覆盖整值去重引用 `[logical_len][seg][off]`、分块表
/// `[logical_len][count]` + `count×[len][seg][off]` 与 delta
/// `[logical_len][base_seg][base_off][prefix_len]`；普通值/压缩值/块没有跨段引用。
/// 返回 `Err(())` 表示形态异常（调用方必须保守保留原 pin）。
fn entry_out_targets(
    meta: u8,
    zone: &[u8],
    out: &mut std::collections::BTreeSet<u32>,
) -> Result<(), ()> {
    use crate::types::vlog_entry::{
        VLOG_META_DEDUP_CHUNKS, VLOG_META_DEDUP_REF, VLOG_META_DELTA,
    };
    if meta & VLOG_META_DEDUP_REF != 0 {
        if zone.len() < 12 {
            return Err(());
        }
        out.insert(u32::from_le_bytes([zone[4], zone[5], zone[6], zone[7]]));
    } else if meta & VLOG_META_DEDUP_CHUNKS != 0 {
        if zone.len() < 6 {
            return Err(());
        }
        let count = u16::from_le_bytes([zone[4], zone[5]]) as usize;
        if count == 0 || zone.len() < 6 + count * 12 {
            return Err(());
        }
        for i in 0..count {
            let b = 6 + i * 12 + 4;
            out.insert(u32::from_le_bytes([zone[b], zone[b + 1], zone[b + 2], zone[b + 3]]));
        }
    } else if meta & VLOG_META_DELTA != 0 {
        if zone.len() < 16 {
            return Err(());
        }
        out.insert(u32::from_le_bytes([zone[4], zone[5], zone[6], zone[7]]));
    }
    Ok(())
}

/// 单个 vLog 段的精确重算结果（05 篇 §6.2 第 4 步）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogRecount {
    pub seg_id: u32,
    /// 增量计量的记录值（`total - discardable`）。
    pub recorded_live: u64,
    /// 逐条扫描 + `current_ref` 判定得到的权威值。
    pub exact_live: u64,
}

impl VlogRecount {
    /// 相对偏差（精确值为 0 时，记录值也为 0 才算 0）。
    pub fn deviation(&self) -> f64 {
        if self.exact_live == 0 {
            if self.recorded_live == 0 {
                0.0
            } else {
                1.0
            }
        } else {
            let d = self.recorded_live as f64 - self.exact_live as f64;
            d.abs() / self.exact_live as f64
        }
    }
}

/// DB 层错误。
#[derive(Debug)]
pub enum Error {
    Io(IoError),
    Manifest(ManifestError),
    Wal(WalError),
    Sst(SstError),
    Vlog(VlogError),
    Compaction(crate::lsm::compaction::CompactionError),
    /// 结构性不一致（manifest 引用的文件缺失等）。
    Corrupt(String),
    /// 参数非法（见 `options::validate`）。
    InvalidOptions(String),
    /// 库已转为只读（内存耗尽等不可恢复的写入侧故障）。
    ///
    /// 语义（02/03 篇）：一旦 memtable 分配失败，继续写只会反复失败；
    /// 正确做法是**转只读**——读仍可用，写快速失败，数据不丢（WAL 已落盘的部分
    /// 重启后可重放）。绝不允许"崩溃"或"静默丢弃"。
    ReadOnly(String),
    /// 写入被水位拒绝（04 篇 §8 的"stall 写"）。
    ///
    /// 单线程引擎里"停顿"无法用阻塞实现（没有后台 compaction 会来泄压，
    /// 阻塞等于死锁），因此到达 Stop 水位且**泄压失败**时显式拒绝本次写。
    /// 这与"静默把 L0 堆过水位、违反 L6"是两回事：拒绝是可见的、可重试的。
    Stalled(String),
    /// 目录被另一个进程/句柄占用（`LOCK` 文件抢不到，DD-093）。
    ///
    /// **可重试**：占用方关闭后可再次打开。区分它和 IO 错误很重要 —— 运维看到
    /// `LOCKED` 应当查"谁还开着库"，而不是查磁盘。
    Locked(String),
    /// 磁盘上的格式版本高于本引擎支持的能力序号（DD-102）。
    ///
    /// **不可重试**（重试不会变好），也不是数据损坏：需要升级引擎才能打开。
    FormatUnsupported(String),
    /// 请求的快照序号过旧：需要的历史版本已被 flush / compaction 丢弃（DD-130）。
    ///
    /// 调用方应重新取 `snapshot()` 或从头扫全量；这不是数据损坏。
    SnapshotTooOld(String),
    /// `watch(since_seqno)` 的起点早于当前保留水位（DD-131），无法补齐窗口内的变更。
    ///
    /// 调用方应改用 `snapshot()` 做一次全量对齐后再订阅。
    SeqnoTooOld(String),
    /// 数据库已关闭：在 `close` 之后等待一个尚未持久化的提交（DD-132）。
    ///
    /// **不可重试**：句柄已无法再推进。调用方应在关闭前把需要确认的
    /// [`CommitHandle`] 都 `wait()` 完。
    Closed(String),
    /// 在既有错误上补充**进度上下文**（如"已提交到第 3/7 组"）。
    ///
    /// 只改 [`Display`](std::fmt::Display)；[`Error::code`] 与"是否致命写错误"的
    /// 判定全部**透传内层**，跨语言调用方看到的错误码不变。不要用它来分类错误。
    Context(String, Box<Error>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Manifest(e) => write!(f, "manifest: {e}"),
            Error::Wal(e) => write!(f, "wal: {e}"),
            Error::Sst(e) => write!(f, "sst: {e}"),
            Error::Vlog(e) => write!(f, "vlog: {e}"),
            Error::Compaction(e) => write!(f, "compaction: {e}"),
            Error::Corrupt(m) => write!(f, "数据不一致: {m}"),
            Error::InvalidOptions(m) => write!(f, "参数非法: {m}"),
            Error::ReadOnly(m) => write!(f, "库已只读: {m}"),
            Error::Stalled(m) => write!(f, "写入被水位拒绝（可重试）: {m}"),
            Error::Locked(m) => write!(f, "目录被占用（可重试）: {m}"),
            Error::FormatUnsupported(m) => write!(f, "格式版本不受支持（需要升级引擎）: {m}"),
            Error::SnapshotTooOld(m) => write!(f, "快照序号过旧（历史版本已回收）: {m}"),
            Error::SeqnoTooOld(m) => write!(f, "watch 起点过旧（变更窗口不可补齐）: {m}"),
            Error::Closed(m) => write!(f, "数据库已关闭: {m}"),
            Error::Context(ctx, inner) => write!(f, "{ctx}；{inner}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// 给"不可回滚的多步操作"补一句**进度上下文**（如 `drop_range` 已提交到第几组）。
    ///
    /// 用 [`Error::Context`] 包一层：`Display` 变成 `"{进度}；{原错误}"`，
    /// 错误码与致命性判定照旧透传。运维看到 `io: …` 时最需要知道的恰恰是
    /// "前面已经提交了几组、能不能重跑"，而这句话只能由调用点提供。
    pub(crate) fn context(self, ctx: impl std::fmt::Display) -> Self {
        Error::Context(ctx.to_string(), Box::new(self))
    }
}

/// **稳定错误码**（跨 FFI / 跨语言契约）。
///
/// # 规则（破坏即事故）
///
/// - **只增不改**：已发布的码永远不重新编号；
/// - **永不复用**：删掉一个变体后，它的码作废，不能被新变体拿走；
/// - 新增变体只能取**未使用过的新号**。
///
/// 为什么必须这样：Go / Java / Python 侧会按整数码做 `switch`，重新编号会让
/// 已发布的绑定**静默地把 A 错误当成 B 错误处理**。`ebony/tests/api_contract.rs`
/// 里有一张钉死的码表，改动即失败。
///
/// 与 `Display` 的关系：整数码给程序判断，字符串（`Display`）给人看。**不要**让
/// 调用方去解析字符串前缀来分类错误 —— 那是脆弱的。
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// IO 层失败（含 ENOSPC / EIO / 权限）。
    Io = 1,
    /// manifest 编解码或提交失败。
    Manifest = 2,
    /// WAL 读写或校验失败。
    Wal = 3,
    /// SST 读写或校验失败。
    Sst = 4,
    /// vLog 读写或校验失败。
    Vlog = 5,
    /// compaction 失败。
    Compaction = 6,
    /// 结构性不一致（manifest 引用的文件缺失等）。
    Corrupt = 7,
    /// 参数非法（见 `options::validate`）。
    InvalidOptions = 8,
    /// 库已转为只读（不可恢复的写入侧故障）；读仍可用。
    ReadOnly = 9,
    /// 写入被水位拒绝（**可重试**）。
    Stalled = 10,
    /// **只在 C ABI 边界产生**：Rust 侧 panic 被 `catch_unwind` 兜住。
    ///
    /// 引擎自身的 `Error` 永远不会映射到它 —— 它表示"有 bug，但没让宿主进程崩"。
    /// 跨语言调用方看到这个码应当记录日志并上报，而不是重试。
    InternalPanic = 11,
    /// 目录 `LOCK` 抢不到（另一个写者/读者占用中，DD-093）。**可重试**。
    Locked = 12,
    /// 磁盘格式版本高于本引擎支持（DD-102）。**不可重试**，需要升级引擎。
    FormatUnsupported = 13,
    /// 快照序号早于保留水位，历史版本已被回收（DD-130）。**可重试**（重取快照）。
    SnapshotTooOld = 14,
    /// `watch` 的起点序号早于保留水位（DD-131）。**需要全量对齐**，不能重试原参数。
    SeqnoTooOld = 16,
    /// 数据库已关闭，等待的提交无法再推进（DD-132）。**不可重试**。
    Closed = 15,
}

impl ErrorCode {
    /// 转成 FFI 边界的整数。
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// 从整数还原（未知码返回 `None`，调用方应把它当作"未知错误"处理）。
    pub fn from_i32(v: i32) -> Option<Self> {
        Some(match v {
            1 => ErrorCode::Io,
            2 => ErrorCode::Manifest,
            3 => ErrorCode::Wal,
            4 => ErrorCode::Sst,
            5 => ErrorCode::Vlog,
            6 => ErrorCode::Compaction,
            7 => ErrorCode::Corrupt,
            8 => ErrorCode::InvalidOptions,
            9 => ErrorCode::ReadOnly,
            10 => ErrorCode::Stalled,
            11 => ErrorCode::InternalPanic,
            12 => ErrorCode::Locked,
            13 => ErrorCode::FormatUnsupported,
            14 => ErrorCode::SnapshotTooOld,
            15 => ErrorCode::Closed,
            16 => ErrorCode::SeqnoTooOld,
            _ => return None,
        })
    }
}

impl Error {
    /// 该错误的稳定整数码（跨语言封装用）。
    pub fn code(&self) -> ErrorCode {
        match self {
            Error::Io(_) => ErrorCode::Io,
            Error::Manifest(_) => ErrorCode::Manifest,
            Error::Wal(_) => ErrorCode::Wal,
            Error::Sst(_) => ErrorCode::Sst,
            Error::Vlog(_) => ErrorCode::Vlog,
            Error::Compaction(_) => ErrorCode::Compaction,
            Error::Corrupt(_) => ErrorCode::Corrupt,
            Error::InvalidOptions(_) => ErrorCode::InvalidOptions,
            Error::ReadOnly(_) => ErrorCode::ReadOnly,
            Error::Stalled(_) => ErrorCode::Stalled,
            Error::Locked(_) => ErrorCode::Locked,
            Error::FormatUnsupported(_) => ErrorCode::FormatUnsupported,
            Error::SnapshotTooOld(_) => ErrorCode::SnapshotTooOld,
            Error::SeqnoTooOld(_) => ErrorCode::SeqnoTooOld,
            Error::Closed(_) => ErrorCode::Closed,
            Error::Context(_, inner) => inner.code(),
        }
    }
}

/// 该错误是否属于"写入侧不可恢复故障"（08 篇 §8）：一旦出现必须转只读。
///
/// 覆盖三层包装：`Error::Io`、`Error::Wal(WalError::Io)`、`Error::Vlog(VlogError::Io)`。
fn is_fatal_write_error(e: &Error) -> bool {
    match e {
        Error::Io(io) => io.kind.fatal_for_write(),
        Error::Wal(WalError::Io(io)) => io.kind.fatal_for_write(),
        Error::Vlog(VlogError::Io(io)) => io.kind.fatal_for_write(),
        Error::Context(_, inner) => is_fatal_write_error(inner),
        _ => false,
    }
}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Error::Io(e)
    }
}
impl From<ManifestError> for Error {
    fn from(e: ManifestError) -> Self {
        match e {
            // 格式版本高于本引擎：必须与"数据损坏"区分开（DD-102）。
            ManifestError::Unsupported(m) => Error::FormatUnsupported(m),
            other => Error::Manifest(other),
        }
    }
}
impl From<WalError> for Error {
    fn from(e: WalError) -> Self {
        Error::Wal(e)
    }
}
impl From<SstError> for Error {
    fn from(e: SstError) -> Self {
        Error::Sst(e)
    }
}
impl From<VlogError> for Error {
    fn from(e: VlogError) -> Self {
        Error::Vlog(e)
    }
}
impl From<crate::lsm::compaction::CompactionError> for Error {
    fn from(e: crate::lsm::compaction::CompactionError) -> Self {
        Error::Compaction(e)
    }
}

/// 读路径定位到的最新版本：引用 + 可能的内联字节。
///
/// 内联字节只存在于 entry 里（`ValueRef` 不携带），所以定位结果必须带上它；
/// 否则 `get` 还得再走一遍遍历才能拿到内联值。
#[derive(Debug, Clone)]
struct Found {
    value_ref: ValueRef,
    inline: Option<Vec<u8>>,
}

/// 数据库句柄。
///
/// P1 为单线程使用（`&mut self` 写、`&mut self` 读），P2 引入 `Arc<VersionSet>`
/// 与 table cache 后改成 `&self` + 内部锁。
struct Core {
    io: Arc<dyn IoBackend>,
    opts: Options,
    /// 当前版本。用 `Arc` 持有以便**读者拿快照**：写者用 `Arc::make_mut`
    /// 做 COW（无读者持有时原地改，有读者时克隆一份再改）。
    version: Arc<Version>,
    /// SST 号分配器（DD-127）。
    ///
    /// 为什么不能继续用 `version.next_sst_id`：后台 compaction 与 flush 现在
    /// **可以并行**（一个在 worker 线程、一个在写线程），两边都在 `prepare`
    /// 阶段取号、到 `commit` 才写回版本 —— 前者会拿到同一个号，输出文件互相覆盖。
    /// 用原子分配器在 `prepare` 时就**真正占号**，`version.next_sst_id` 只由
    /// `VersionEdit::AddFile` 在提交时取 max，两者单调一致。
    sst_ids: Arc<AtomicU64>,
    manifest: Manifest,
    /// 当前 memtable。用 `Arc` 持有以便**扫描快照**能保住旧 memtable 的身份：
    /// flush 会换成新的 `Arc`，而正在进行的游标仍持有旧的 —— 因此
    /// **flush 中途不会让已经写过的键从扫描结果里消失**（DD-083）。
    /// 当前活跃 memtable 分片（P2）：`Options::write_memtables` 个，按 key 哈希路由。
    mems: Vec<Arc<MemTable>>,
    /// 每个活跃 memtable 分片的写锁（P2，L14）：同 key 写入串行、不同分片并行。
    shard_locks: Vec<SpinMutex<()>>,
    /// 已冻结、尚未 flush 完的 memtable（**最新在前**，DD-125）。
    ///
    /// 为什么需要：flush 的 SST 落盘是写路径上最长的 IO（大批次可达数秒）。
    /// 只有把 memtable 先摘下、放进 `imm`，SST 写盘才能放到**写锁外**做，
    /// 期间读路径按 `mem → imm（新→旧）→ L0` 仍能找到冻结前的数据。
    imm: Vec<Arc<MemTable>>,
    wal: SpinMutex<WalWriter>,
    /// 快路径无锁判 WAL 是否逼近上限（已用 ≥ 90%）的镜像提示。
    ///
    /// 仅在持有 WAL 锁、偏移变化后刷新；快路径读到真值就回退慢路径泄压轮转。
    wal_hot_hint: AtomicBool,
    tables: TableCache,
    /// 被 compaction 淘汰、但因扫描快照仍引用旧版本而**不能立即删除**的 SST。
    ///
    /// 扫描快照（[`ScanSnapshot`]）持有 `Arc<Version>`；旧版本引用到的文件必须
    /// 留在磁盘上，等快照全部释放（`Arc::strong_count == 1`）后再删（DD-108）。
    pending_sst_deletes: Vec<(u64, PathBuf)>,
    /// `flush_sync=false` 期间**尚未写进 manifest** 的 edit（按产生顺序）。
    ///
    /// 数据已经在内存版本里生效（读者看得到），但磁盘上的 manifest 还停在
    /// 上一次 checkpoint。这些 edit 会在 [`Self::checkpoint`] 里过滤掉已被
    /// compaction/drop 取代的项，然后整组提交（一次 fsync）。
    pending_edits: Vec<VersionEdit>,
    /// `flush_sync=false` 期间写出、**尚未 fsync** 的 SST 号。
    ///
    /// checkpoint 按号补 `fdatasync`，再 `fsync_dir` 一次覆盖这批 rename。
    pending_sst_sync: Vec<u64>,
    /// 正在执行 checkpoint（防止 flush 提交在 WAL 热时递归触发 checkpoint）。
    in_checkpoint: bool,
    /// 存活的扫描快照 / watch 的水位注册表（DD-130）。
    ///
    /// 不能用 `Arc::strong_count(&self.version)` 判断：`Arc::make_mut` 在有无快照
    /// 两种情况下都会让 `self.version` 变成唯一引用，事后看不出"还有读者"。
    watermarks: Arc<WatermarkRegistry>,
    /// 已被物理回收的版本下界（DD-130）：`seqno < reclaim_floor` 的历史版本可能
    /// 已被 compaction / vLog GC 丢弃，不能再作为快照 / watch 的起点。
    ///
    /// 只增不减（`fetch_max`）。没有跑过任何 compaction/GC 时保持 0。
    reclaim_floor: Arc<AtomicU64>,
    /// 存活的 [`crate::Watcher`] 数（stats 用）。
    watcher_pins: Arc<AtomicUsize>,
    block_cache: Arc<BlockCache>,
    /// 已转只读（分配失败等不可恢复的写侧故障）。
    read_only: AtomicBool,
    /// vLog 写入器（大 value 分离存储，P3）；P2 起内部按分片自锁支持并行写，
    /// 慢路径持 core 写守卫独占访问（`&mut`），快路径持 core 读守卫只用分片锁。
    vlog_writer: VlogWriter,
    /// vLog 读取器。用 `Arc` 持有：compaction 在**写锁外**跑的时候也要按
    /// `ValueRef` 判 TTL 是否过期（DD-125）。
    vlog_reader: Arc<VlogReader>,
    vlog_stats: ShardedVlogStats,
    /// 上次自动 GC 时的 vLog 总量（S5）：自动触发看的是"自那以后又长了多少"。
    last_auto_gc_bytes: u64,
    /// 自动 GC 是否还有收尾轮次（P1-④）：上一轮实际回收了段就继续探，直到
    /// `gc_once` 返回 `None`；避免保守计量（DD-009）下只收一段就因垃圾率看不见而停。
    auto_gc_continue: bool,
    /// 后台 IO 带宽闸门（前台豁免，GC 优先于 compaction）。
    limiter: IoRateLimiter,
    /// 运行时热调参数（[`DB::set_options`]）；stall 与 limiter 共享同一份。
    rt: Arc<crate::runtime::RuntimeTunables>,
    /// 指标计数器（10 篇 §4）。
    counters: Counters,
    stall: StallController,
    last_stall: Option<StallEvent>,
    seqno: AtomicU64,
    /// 崩溃恢复后 vLog 计量不可信，需要在首次重算时以精确值为准（05 篇 §6.2）。
    ///
    /// 为什么恢复后不可信：重放的批只带回新的 ref，**旧的 ref 早已随 flush 进了
    /// SST**，写路径看不见它，因此无法为旧段扣减 —— 增量计量会偏向"垃圾少算"。
    needs_recount: bool,
    /// 最近一次**已写入 manifest** 的活跃段 id 集合（P2 多活跃段：每分片一段）。
    ///
    /// 为什么要在创建时就登记：段在首次 `flush` 之前不在 manifest 里，而它的
    /// 数据可能已经被 WAL 引用（并且已 ack）。若 `cleanup_dir` 按"不在 manifest
    /// 就是孤儿"来清理，就会**删掉活跃段 ⇒ 已 ack 数据丢失**（DD-069）。
    last_vlog_segs: Vec<u32>,
    /// 目录锁（DD-093）。**必须活到 `Core` 结束**：Drop 时 `flock` 自动释放。
    /// 用 `Option` 只是为了测试注入后端时能显式关闭锁。
    _lock: Option<crate::lock::DirLock>,
    /// 变更订阅者注册表（M5，DD-110）。写路径在**写锁内**非阻塞投递。
    watchers: crate::watch::Registry,
    /// 最近一次写入的时刻（unix 毫秒，S5）：自动 GC 的"空闲窗口"判据。
    last_write_ms: AtomicU64,
    /// 正在**锁外读 vLog** 的长 IO 数（flush/compaction，S5）。
    ///
    /// 自动 GC 会 unlink 段文件、把段 id 还给池子；段 id 复用后，仍在读旧 ref 的
    /// 长 IO 可能读到**新段**的内容。计数在 `*_prepare`（写锁内）自增、任务结束
    /// 随守卫释放，因此 GC 持写锁看到 0 就一定能安全回收。
    vlog_readers: Arc<AtomicUsize>,
    /// 组提交共享状态（DD-132）：`write_async` 的句柄与 `DB` 共用同一份水位。
    commits: Arc<CommitState>,
    /// 本次写操作产生的 WAL 同步点（`write_staged` 在锁外消费它）。
    pending_sync: Option<SyncTarget>,
    /// 当前写入的 WAL 同步模式（由 `DB` 门面按入口设置，见 [`WalSyncMode`]）。
    wal_sync_mode: WalSyncMode,
}

/// WAL 同步模式（DD-132）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalSyncMode {
    /// 传统 `Core` 调用：`sync_writes=true` 时就地 fsync（持有 `Core` 写锁）。
    Inline,
    /// `DB` 门面同步写：只把 WAL 刷进页缓存并登记同步点，fsync 由
    /// `write_staged` 在**锁外**完成（组提交在这里合并）。
    Deferred,
    /// `write_async`：无论 `sync_writes` 如何都刷页缓存、登记同步点，但不 fsync。
    Async,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DB")
            .field("dir", &self.opts.dir)
            .field("seqno", &self.seqno.load(AtomicOrdering::Acquire))
            .field("l0_files", &self.version.l0_count())
            .field("memtable_bytes", &self.mem_bytes())
            .field("open_tables", &self.tables.open_count())
            .field("vlog_live_bytes", &self.vlog_stats.global_live())
            .finish()
    }
}

/// 长 IO 读 vLog 期间的计数守卫（S5）。
///
/// 自动 GC 在回收段（unlink + 归还 seg_id）前要求计数为 0；计数在
/// `flush_prepare` / `compact_prepare` 的**同一把写锁内**自增，所以"GC 持写锁
/// 看到 0"等价于"没有任何长 IO 在读 vLog"。放在任务结构体里随任务 Drop，
/// 失败/中途放弃的路径也不会漏减。
pub(crate) struct VlogReadGuard(Arc<AtomicUsize>);

impl VlogReadGuard {
    fn new(c: &Arc<AtomicUsize>) -> Self {
        c.fetch_add(1, AtomicOrdering::SeqCst);
        VlogReadGuard(Arc::clone(c))
    }
}

impl Drop for VlogReadGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/// 一次 staged flush 的全部输入：`flush_prepare` 在写锁内产出，`flush_run` 在锁外消费。
///
/// 只有 `mem`（冻结的 memtable）、`wopts`、`sst_id`、`segments` 是"冻结时刻"的
/// 快照；`io`/`dir` 是可在锁外使用的克隆句柄。
struct FlushTask {
    mem: Arc<MemTable>,
    /// 该 memtable 是否来自可变位（`true`）还是 `imm` 里的旧冻结块（`false`）。
    ///
    /// 回滚要靠它决定放回哪里：可变位冻结块的**新鲜度比 `imm` 里所有块都高**
    /// （新写只会进新 memtable），而旧冻结块是最旧的，位置不能换 —— 放错会让
    /// 旧值遮住新值。
    from_active: bool,
    sst_id: u64,
    wopts: SstWriteOptions,
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    /// vLog 段元数据快照（冻结时刻**已 fsync** 的可信状态）。
    segments: Vec<SegmentMeta>,
    /// 读 vLog 的计数守卫（S5）：任务活多久，计数就 +1 多久。
    _vlog_read: VlogReadGuard,
    /// 仍在活跃水位以上的版本下界（DD-130）；flush 只为快照保留这么多历史。
    min_seqno: u64,
    /// 水位以下额外保留的最旧版本条数（默认 1）。
    extra_old: usize,
}

/// 一次 staged compaction 的全部输入：`compact_prepare` 在写锁内产出，`compact_run`
/// 在锁外消费。
struct CompactTask {
    plan: Compaction,
    /// SST 号分配器（DD-127）：输出可能不止一个，所以持分配器而不是单个号 ——
    /// 与并行的 flush 共用同一把原子分配器，永不撞号。
    ids: Arc<AtomicU64>,
    wopts: SstWriteOptions,
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    vlog_reader: Arc<VlogReader>,
    target_file_bytes: u64,
    /// 判定 TTL 过期用的当前时刻（unix 毫秒）；在写锁内取一次，锁外保持一致。
    now: u64,
    /// 归并并行度（S5，`Options::compaction_threads`）；写锁内取一次。
    merge_threads: usize,
    /// 仍在活跃水位以上的版本下界（DD-130）；写锁内取一次。
    min_retained_seqno: u64,
    /// 读 vLog 的计数守卫（S5）。
    _vlog_read: VlogReadGuard,
}

/// 一个 vLog 实体在 GC 眼里的角色（DD-130）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RefRole {
    /// 没有任何保留版本引用它 ⇒ 可回收。
    Dead,
    /// 被 key 的**最新**版本引用 ⇒ 可搬移（GC 以新 seqno 回写 put，语义不变）。
    Movable,
    /// 只被锚点或更老的保留版本引用 ⇒ 不能回收，也不能搬移；所在段只能跳过。
    Pinned,
}

/// 单条写快路径的结果（P2）。
enum FastOutcome {
    /// 当前状态不适合快路径：调用方回退到 `DB::write_staged` 慢路径。
    Fallback,
    /// 已完成（WAL / memtable / 计数 / 订阅）：`sync` 是释放 `core` 读守卫后
    /// 交给组提交的同步目标，`need_relieve` 表示写后需要做一次 staged 泄压。
    Done {
        sync: Option<SyncTarget>,
        need_relieve: bool,
    },
}

/// vLog 段级计量分片数（2 的幂）。
///
/// 活跃段数最多 `write_memtables`（≤16），16 分片下各活跃段通常各占一片。
const VLOG_STATS_SHARDS: usize = 16;

/// 分片版 vLog 段级计量（P2）：热路径按 `seg_id` 落分片锁，聚合查询跨分片求和。
///
/// 原先是全局 `SpinMutex<VlogStats>`（L16）：多写线程每次覆盖写都要拿这把锁
/// 上报 total 与旧 ref 垃圾，8 线程下成为明显争用点。段 id 按 `seg_id % SHARDS`
/// 固定映射到分片（同一段的成员始终在同一把锁里，不破坏段内不变量 I4），
/// 不同活跃段则分散到不同锁上；聚合只在 GC/指标等低频路径发生。
struct ShardedVlogStats {
    shards: [SpinMutex<VlogStats>; VLOG_STATS_SHARDS],
}

impl ShardedVlogStats {
    fn new() -> Self {
        ShardedVlogStats {
            shards: std::array::from_fn(|_| SpinMutex::new(VlogStats::new())),
        }
    }

    /// 把恢复阶段构建的合并计量按 `seg_id` 拆进各分片。
    fn from_merged(merged: VlogStats) -> Self {
        let out = Self::new();
        for seg_id in merged.segment_ids() {
            out.set_total(seg_id, merged.total_bytes(seg_id));
            out.set_discardable(seg_id, merged.discardable_bytes(seg_id));
        }
        out
    }

    #[inline]
    fn shard_of(seg_id: u32) -> usize {
        seg_id as usize % VLOG_STATS_SHARDS
    }

    fn with_seg<R>(&self, seg_id: u32, f: impl FnOnce(&mut VlogStats) -> R) -> R {
        // LOCK-ORDER: L16 vlog-stats
        let mut guard = self.shards[Self::shard_of(seg_id)].lock();
        f(&mut guard)
    }

    #[inline]
    fn grow_total(&self, seg_id: u32, total_bytes: u64) {
        self.with_seg(seg_id, |s| s.grow_total(seg_id, total_bytes));
    }

    #[inline]
    fn add_discardable(&self, seg_id: u32, bytes: u64) {
        self.with_seg(seg_id, |s| s.add_discardable(seg_id, bytes));
    }

    fn set_total(&self, seg_id: u32, total: u64) {
        self.with_seg(seg_id, |s| s.set_total(seg_id, total));
    }

    fn set_discardable(&self, seg_id: u32, bytes: u64) {
        self.with_seg(seg_id, |s| s.set_discardable(seg_id, bytes));
    }

    fn forget(&self, seg_id: u32) {
        self.with_seg(seg_id, |s| s.forget(seg_id));
    }

    fn total_bytes(&self, seg_id: u32) -> u64 {
        // 分片锁内读取单段值（该段所有更新都在同一分片）。
        self.with_seg(seg_id, |s| s.total_bytes(seg_id))
    }

    fn discardable_bytes(&self, seg_id: u32) -> u64 {
        self.with_seg(seg_id, |s| s.discardable_bytes(seg_id))
    }

    fn live_bytes(&self, seg_id: u32) -> u64 {
        self.with_seg(seg_id, |s| s.live_bytes(seg_id))
    }

    /// 逐分片加锁汇总（每次只持一把锁，避免多锁嵌套）。
    fn sum_each<R>(&self, mut f: impl FnMut(&VlogStats) -> R, add: impl Fn(R, R) -> R, zero: R) -> R {
        let mut acc = zero;
        for shard in &self.shards {
            // LOCK-ORDER: L16 vlog-stats
            let guard = shard.lock();
            acc = add(acc, f(&guard));
        }
        acc
    }

    fn global_total(&self) -> u64 {
        self.sum_each(|s| s.global_total(), |a, b| a + b, 0)
    }

    fn global_live(&self) -> u64 {
        self.sum_each(|s| s.global_live(), |a, b| a + b, 0)
    }

    /// 所有分片里有记录的段 id，升序合并。
    fn segment_ids(&self) -> Vec<u32> {
        let mut ids = self.sum_each(|s| s.segment_ids(), |mut a, b| {
            a.extend(b);
            a
        }, Vec::new());
        ids.sort_unstable();
        ids
    }

    /// 合并成单个 `VlogStats` 快照（各分片的段 id 集合互不相交）。
    fn snapshot(&self) -> VlogStats {
        let mut merged = VlogStats::new();
        for shard in &self.shards {
            // LOCK-ORDER: L16 vlog-stats
            let guard = shard.lock();
            for seg_id in guard.segment_ids() {
                merged.set_total(seg_id, guard.total_bytes(seg_id));
                merged.set_discardable(seg_id, guard.discardable_bytes(seg_id));
            }
        }
        merged
    }
}

impl Core {
    fn wal_lock(&self) -> SpinGuard<'_, WalWriter> {
        // LOCK-ORDER: L17 wal-writer
        self.wal.lock()
    }

    /// 快路径 vLog 写入（P2）：分片锁内唯一预留偏移，锁外直接 pwrite 本条编码字节。
    ///
    /// 为什么直写而不组写 leader：并发 pwrite 到**同一**段文件会在内核 inode 锁上
    /// 串行化，所以按 key 分片条带化到多个活跃段文件（`write_memtables` 决定段数），
    /// 各分片独立文件互不争 inode 锁；实测 leader 攒批几乎没省下 syscall（每 op 约
    /// 1 次 pwrite），却引入等待者自旋与攒批缓冲的二次拷贝，直写更简单且无等待。
    ///
    /// 返回 `None` 表示应回退慢路径（配置不支持 / 无活跃段 / 本条会触发滚段）。
    fn vlog_reserve_and_write(
        &self,
        shard: usize,
        key_len: usize,
        body_len: usize,
        encoded: &[u8],
    ) -> Result<Option<PlainReservation>, VlogError> {
        let Some(res) = self
            .vlog_writer
            .queue_plain(shard, key_len, body_len)?
        else {
            return Ok(None);
        };
        debug_assert_eq!(res.len() as usize, encoded.len());
        if let Err(e) = res.file().pwrite_all(res.offset(), encoded) {
            let err = self
                .vlog_writer
                .note_write_failed(shard, res.seg_id(), VlogError::Io(e));
            return Err(err);
        }
        Ok(Some(res))
    }

    fn shard_lock(&self, idx: usize) -> SpinGuard<'_, ()> {
        // LOCK-ORDER: L14 mem-shard
        self.shard_locks[idx].lock()
    }

    /// WAL 是否逼近上限（已用 ≥ 90%，需要冻结/轮转）。
    ///
    /// 注意：一次取守护卫再读两个字段，不能写成
    /// `self.wal_lock().offset() ... self.wal_lock().limit()` —— 同一表达式里的
    /// 临时守卫不会提前释放，会自锁。
    fn wal_hot(&self) -> bool {
        let wal = self.wal_lock();
        wal.offset() * 10 >= wal.limit() * 9
    }

    fn alloc_seqno(&self, n: u64) -> u64 {
        self.seqno.fetch_add(n, AtomicOrdering::AcqRel) + 1
    }

    /// 活跃分片 memtable 的总字节数（近似，P2 多分片口径）。
    fn active_mem_bytes(&self) -> usize {
        self.mems.iter().map(|m| m.approximate_size()).sum()
    }

    /// 活跃分片 memtable 总字节数的粗口径（读每片 `size_hint`，8KB 粒度）：
    /// 快路径水位判断用它，避免逐 op 读被其它线程频繁改写的 arena 字段。
    /// 内存模式下没有分片快路径，慢路径仍用精确口径，故这里只在非 in_memory 下用。
    fn active_mem_bytes_approx(&self) -> usize {
        self.mems.iter().map(|m| m.size_hint()).sum()
    }

    /// 活跃 + 冻结 memtable 的总字节数（近似）。
    fn mem_bytes(&self) -> usize {
        self.active_mem_bytes()
            + self.imm.iter().map(|m| m.approximate_size()).sum::<usize>()
    }

    /// 活跃 + 冻结 memtable 的条目总数（近似）。
    fn mem_count(&self) -> u64 {
        self.mems
            .iter()
            .chain(self.imm.iter())
            .map(|m| m.count())
            .sum()
    }

    /// 所有活跃分片都为空。
    fn mems_empty(&self) -> bool {
        self.mems.iter().all(|m| m.is_empty())
    }

    /// 用默认 IO 后端打开（`SyncIo`；`in_memory` 时换成 `MemIo`）。
    pub fn open(opts: Options) -> Result<Self, Error> {
        if opts.in_memory {
            return Self::open_with_io(opts, Arc::new(crate::io::MemIo::new()));
        }
        Self::open_with_io(opts, Arc::new(SyncIo::new()))
    }

    /// 指定 IO 后端打开（测试注入 `FaultyFs` 用）。
    pub fn open_with_io(mut opts: Options, io: Arc<dyn IoBackend>) -> Result<Self, Error> {
        // P2-⑧：`write_memtables = 0`（自动）在打开时解析成确定的分片数，后续
        // 所有代码只看到实际值（>= 1）。
        if opts.write_memtables == 0 {
            opts.write_memtables = auto_write_memtables();
        }
        // 早失败：非法参数在打开时就说清楚，不要等到运行几小时后以"性能异常"暴露。
        crate::options::validate(&opts).map_err(|e| Error::InvalidOptions(e.to_string()))?;
        // 归类必须是 **Io** 而不是 `Corrupt`：路径不可写是环境/权限问题，
        // 报成"数据不一致"会让运维去查数据损坏，方向完全错。
        // 错误码是跨语言契约（Go/Python/Java 都按整数分支），归类错会传导出去。
        // 只在允许创建时才真正建目录：`create_if_missing=false` 或只读打开
        // 都不应该产生"凭空多出一个空目录"的副作用。
        if opts.in_memory {
            // 内存模式**绝不碰真实文件系统**：不建目录、不检查目录是否存在
            // （`dir` 只是内部文件名前缀），也不抢 `LOCK`（没有第二个进程能
            // 看到这份数据，锁毫无意义）。
        } else if !opts.read_only && opts.create_if_missing {
            std::fs::create_dir_all(&opts.dir).map_err(|e| {
                Error::Io(
                    IoError::from_std("create_dir_all", &e)
                        .with_path(&opts.dir)
                        .with_detail(format!("创建目录 {} 失败: {e}", opts.dir.display())),
                )
            })?;
        } else if !opts.dir.is_dir() {
            return Err(Error::Io(
                IoError::new(IoErrorKind::NotFound, "open")
                    .with_path(&opts.dir)
                    .with_detail(format!("库目录不存在：{}", opts.dir.display())),
            ));
        }

        // 目录锁必须先于任何读写：没有它，两个进程会互相覆盖 manifest / WAL，
        // 且在 `cleanup_dir` 阶段把对方正在写的文件当孤儿删掉（DD-093）。
        // 内存模式跳过：数据不在共享文件系统里，锁保护不了任何东西。
        let lock = if opts.in_memory {
            None
        } else {
            Some(crate::lock::acquire(
                &opts.dir,
                if opts.read_only {
                    crate::lock::LockMode::Shared
                } else {
                    crate::lock::LockMode::Exclusive
                },
                opts.lock_timeout,
            )?)
        };

        // 1) 恢复版本元数据（先判 create_if_missing / error_if_exists，DD-038）
        let recovered = manifest::recover(&*io, &opts.dir)?;
        let exists = recovered.is_some();
        if exists && opts.error_if_exists {
            return Err(Error::InvalidOptions(format!(
                "数据库已存在：{}（error_if_exists=true）",
                opts.dir.display()
            )));
        }
        if !exists && opts.read_only {
            return Err(Error::Io(
                IoError::new(IoErrorKind::NotFound, "open")
                    .with_path(&opts.dir)
                    .with_detail(format!("库不存在，无法只读打开：{}", opts.dir.display())),
            ));
        }
        if !exists && !opts.create_if_missing {
            // 归类为 Io 而不是 `InvalidOptions`：这是"目录里没有库"，不是参数写错。
            return Err(Error::Io(
                IoError::new(IoErrorKind::NotFound, "open")
                    .with_path(&opts.dir)
                    .with_detail(format!(
                        "数据库不存在：{}（create_if_missing=false）",
                        opts.dir.display()
                    )),
            ));
        }
        let (version, manifest) = match recovered {
            Some(r) => {
                let mut m = Manifest::open_existing(Arc::clone(&io), &opts.dir, r.number)?;
                // 只读打开**绝不截断**：截断是写操作，会改变目录字节。
                // 同理，格式版本升级（写文件头 2 字节）也只在可写打开时做。
                if !opts.read_only {
                    m.upgrade_format_version()?;
                }
                if r.had_tail_error && !opts.read_only {
                    m.truncate_to(r.valid_end)?;
                }
                (r.version, m)
            }
            None => {
                let v = Version::new();
                let m = Manifest::create(Arc::clone(&io), &opts.dir, 1, &v)?;
                (v, m)
            }
        };

        // 2) 混合目录策略（DD-128）：默认允许 v2 目录里残留 v1 文件（迁移可分批），
        //    但显式关掉时必须当场拒绝，避免"以为在读纯 v2、实际混着 v1"。
        if !opts.allow_v1_files_in_v2_dir && !version.files.is_empty() {
            for f in &version.files {
                let p = opts.dir.join(format!("{:08}.sst", f.sst_id));
                let (fv, _) = crate::lsm::sst::SstReader::read_format_version(&*io, &p)?;
                if fv < crate::types::FORMAT_VERSION {
                    return Err(Error::FormatUnsupported(format!(
                        "目录不允许 v1 文件（allow_v1_files_in_v2_dir=false）：\
                         SST {} 的 format_version={fv}，请先 ebony-migrate --to-v2",
                        f.sst_id
                    )));
                }
            }
        }

        // 3) 清理 `.tmp` 与 manifest 未引用的孤儿 `.sst`（01 篇 §6.8）
        //
        // 只读打开跳过：清理是写操作（删文件），而只读库的承诺是"目录字节不变"。
        if !opts.read_only {
            cleanup_dir(&*io, &opts.dir, &version)?;
        }

        // 4) 重放 WAL：只应用 seqno > 已持久化上界的批
        let log_number = version.log_number.max(1);
        let min = if version.seqno == 0 {
            None
        } else {
            Some(version.seqno)
        };
        let rp = wal::replay(&*io, &opts.dir, log_number, min)?;

        let nmem = opts.write_memtables.max(1);
        let mems: Vec<Arc<MemTable>> = (0..nmem)
            .map(|_| Arc::new(MemTable::with_alloc_limit(log_number, opts.arena_limit_bytes)))
            .collect();
        // 有 WAL 需要重放 ⇒ 上次不是干净关闭 ⇒ vLog 计量可能漏扣旧 ref（见字段注释）
        let recovered_from_wal = !rp.batches.is_empty();
        let mut seqno = version.seqno;
        for b in &rp.batches {
            for (i, op) in b.ops.iter().enumerate() {
                let s = b.seq + i as u64;
                match op {
                    WalOp::Put { key, value } => {
                        let payload = match value {
                            WalValue::Inline(v) => MemPayload::Inline(v.as_slice()),
                            WalValue::InlineTtl { expire_ms, value } => MemPayload::InlineTtl {
                                expire_ms: *expire_ms,
                                value: value.as_slice(),
                            },
                            WalValue::Ref(r) => MemPayload::Ref(*r),
                        };
                        // 重放时分配失败 ⇒ 打开失败：宁可报错，也不要"重放出半个状态"。
                        mems[shard_of_key(key, nmem)]
                            .put(s, key, payload)
                            .map(|_| ())
                            .map_err(|e| Error::ReadOnly(e.to_string()))?;
                    }
                    WalOp::Delete { key } => mems[shard_of_key(key, nmem)]
                        .delete(s, key)
                        .map(|_| ())
                        .map_err(|e| Error::ReadOnly(e.to_string()))?,
                }
                seqno = seqno.max(s);
            }
        }

        // 4) 打开 WAL（续写）并截断撕裂尾部
        // 上限由 Options 推导（DD-085）：保证 WAL ≥ 2 × write_buffer_bytes，
        // 否则 memtable 永远填不满、WAL 先撞上限。
        //
        // 只读打开走 `open_read_only`：**不 create、不 truncate**。重放仍然完整
        // 发生在内存里（上面的步骤 3），因此能读到"已 ack 但尚未 flush"的数据。
        let mut wal = if opts.read_only {
            WalWriter::open_read_only(&*io, &opts.dir, log_number)?
        } else {
            WalWriter::create_with_limit(&*io, &opts.dir, log_number, opts.wal_limit())?
        };
        if rp.needs_truncate() && !opts.read_only {
            wal.truncate(rp.valid_end)?;
        }

        // 07 篇 §6：block cache 分片数 = min(64, cores×2)
        let shards = std::thread::available_parallelism()
            .map(|n| n.get() * 2)
            .unwrap_or(8)
            .clamp(1, 64);
        let block_cache = Arc::new(BlockCache::new(opts.block_cache_bytes, shards));
        let tables = TableCache::new(
            Arc::clone(&io),
            &opts.dir,
            opts.table_cache_open_files,
            opts.resident_max_level,
        )
        .with_block_cache(Arc::clone(&block_cache))
        .with_mmap_advice(opts.mmap_advice);
        let rt = crate::runtime::RuntimeTunables::from_options(&opts);
        let limiter = IoRateLimiter::with_runtime(
            RateLimitConfig {
                bytes_per_sec: opts.io_rate_limit_bytes_per_sec,
                ..RateLimitConfig::default()
            },
            Arc::clone(&rt),
        );
        let stall = StallController::with_runtime(opts.levels.clone(), Arc::clone(&rt));
        // vLog：从 manifest 的段元数据重建计量，段号取 max+1
        let mut vlog_stats = VlogStats::rebuild(&version.segments);
        // 崩溃可能把段登记成 `committed_len = 0`（段刚创建就崩，还没等到 flush 的
        // `UpdateSegment`）。这类段的数据其实还在文件里、也可能被 WAL 引用，但
        // `total = 0` 会让 GC **永远扫不到它**（垃圾率的分母是 0）⇒ 永久泄漏。
        // 用实际文件大小兜底：多算的部分（未同步尾部）被当成 live，方向保守。
        for seg in &version.segments {
            if seg.committed_len == 0 {
                let p = opts.dir.join(crate::vlog::segment_file_name(seg.seg_id));
                if let Ok(f) = io.open(&p, OpenOpts::read_only()) {
                    if let Ok(size) = f.size() {
                        if size > 0 {
                            vlog_stats.set_total(seg.seg_id, size);
                        }
                    }
                }
            }
        }
        let next_seg_id = version
            .segments
            .iter()
            .map(|s| s.seg_id.saturating_add(1))
            .max()
            .unwrap_or(1);
        let mut vlog_writer = VlogWriter::create(
            Arc::clone(&io),
            &opts.dir,
            opts.vlog_segment_bytes,
            next_seg_id,
        );
        // P2 多活跃段：活跃 vLog 段按条带化分片（1 = 单活跃段，旧行为）。
        // 分片数取 `write_memtables` 的 2 倍（仅 >1 时）：tmpfs 上同一文件并发
        // pwrite 会被 inode rwsem 串行，多一倍文件压低同文件冲突；单分片保持 1
        // 个活跃段，不改变默认单线程行为。
        let nmem_shards = opts.write_memtables.max(1);
        vlog_writer.set_shards(if nmem_shards <= 1 {
            1
        } else {
            nmem_shards * 4
        });
        // 逐条目压缩（P2）：默认关；打开后不可压值仍按原样存。
        if opts.vlog_compression != 0 {
            vlog_writer.set_compression(crate::vlog::VlogCompression {
                enabled: true,
                level: opts.vlog_compression_level,
                min_len: opts.vlog_compression_min_len as usize,
            });
        }
        // 内容感知编码（整值去重，可跨段）：默认关；与压缩可叠加（先命中去重，再谈压缩）。
        if opts.vlog_dedup != 0 {
            vlog_writer.set_dedup(crate::vlog::VlogDedup {
                enabled: true,
                min_len: opts.vlog_dedup_min_len as usize,
            });
        }
        // CDC 分块去重：默认关；块索引与整值去重共用（可同时开，也可只开 CDC）。
        if opts.vlog_cdc != 0 {
            vlog_writer.set_cdc(crate::vlog::VlogCdc {
                enabled: true,
                min_len: opts.vlog_cdc_min_len as usize,
                avg_chunk: opts.vlog_cdc_chunk as usize,
            });
            vlog_writer.set_cdc_cold_only(opts.vlog_cdc_cold_only != 0);
            if opts.vlog_cdc_compress != 0 {
                vlog_writer.set_cdc_block_compress(true, opts.vlog_compression_level);
            }
        }
        if opts.vlog_cold_compression != 0 {
            vlog_writer.set_cold_compression(
                opts.vlog_compression_level,
                opts.vlog_compression_min_len as usize,
            );
        }
        // delta 前缀增量编码（P2-②）：默认关。
        if opts.vlog_delta != 0 {
            vlog_writer.set_delta(crate::vlog::VlogDelta {
                enabled: true,
                min_len: opts.vlog_delta_min_len as usize,
            });
        }
        let mut vlog_reader = VlogReader::new(Arc::clone(&io), &opts.dir);
        vlog_reader.set_verified_capacity(opts.vlog_verify_entries);
        vlog_reader.set_map_advice(opts.vlog_mmap_advice.unwrap_or(opts.mmap_advice));
        vlog_reader.set_open_segments_max(opts.vlog_open_segments_max);
        let read_only = opts.read_only;
        // 自动 GC 的增长阀门从打开时的 vLog 总量起跳（S5）。
        let vlog_total0 = vlog_stats.global_total();
        // 打开时刻（自动 GC 的空闲计时起点）：必须在 `opts` 移进 `Core` 之前取。
        let open_ms = opts.now_ms();
        // 先从版本取号起点，再把 `version` 移进 `Core`
        let sst_ids = Arc::new(AtomicU64::new(version.next_sst_id));
        // 组提交水位（DD-132）：恢复完成时 `seqno` 已全部落盘（SST 或 WAL 回放后
        // 的既有字节都在上次运行 fsync 过），因此它是初始 durable。
        let commits = Arc::new(CommitState::new(
            seqno,
            opts.group_commit,
            opts.in_memory,
            SyncTarget {
                seqno,
                offset: wal.offset(),
                log_number: wal.log_number(),
                file: if opts.in_memory {
                    None
                } else {
                    Some(wal.file_handle())
                },
                vlog: None,
            },
        ));
        let wal_hot0 = wal.offset() * 10 >= wal.limit() * 9;
        let mut db = Core {
            io,
            opts,
            version: Arc::new(version),
            sst_ids,
            manifest,
            mems,
            shard_locks: (0..nmem).map(|_| SpinMutex::new(())).collect(),
            imm: Vec::new(),
            wal: SpinMutex::new(wal),
            wal_hot_hint: AtomicBool::new(wal_hot0),
            tables,
            pending_sst_deletes: Vec::new(),
            pending_edits: Vec::new(),
            pending_sst_sync: Vec::new(),
            in_checkpoint: false,
            watermarks: Arc::new(WatermarkRegistry::new()),
            reclaim_floor: Arc::new(AtomicU64::new(0)),
            watcher_pins: Arc::new(AtomicUsize::new(0)),
            block_cache,
            read_only: AtomicBool::new(read_only),
            vlog_writer,
            vlog_reader: Arc::new(vlog_reader),
            vlog_stats: ShardedVlogStats::from_merged(vlog_stats),
            // 自动 GC 的增长阀门从当前 vLog 总量起跳（S5）。
            last_auto_gc_bytes: vlog_total0,
            auto_gc_continue: false,
            limiter,
            rt,
            counters: Counters::default(),
            stall,
            last_stall: None,
            seqno: AtomicU64::new(seqno),
            needs_recount: recovered_from_wal,
            last_vlog_segs: Vec::new(),
            _lock: lock,
            watchers: crate::watch::Registry::default(),
            last_write_ms: AtomicU64::new(open_ms),
            vlog_readers: Arc::new(AtomicUsize::new(0)),
            commits,
            pending_sync: None,
            wal_sync_mode: WalSyncMode::Inline,
        };
        // 恢复后**同步一次已有 vLog 段**（DD-074）。
        //
        // 为什么必须在 open 做：`sync_writes=false` 时写路径不 fsync vLog，而 WAL
        // 重放会把**旧段的 `ValueRef`** 重新放回 memtable；这些 ref 之后会被 flush
        // 写进 SST（持久结构）。但 `VlogWriter::sync()` 只同步**活跃段**，旧段的尾部
        // 可能永远没落盘 —— 崩溃后 SST 就引用了不存在的偏移（实测：seg1 被截断到
        // 5844 而 SST 引用 seg1@7980，重开直接 `entry 头不足（0 字节）`）。
        // 每段一次 fsync，open 时才发生，代价可忽略。
        //
        // 只读打开不做：fsync 是写操作。
        if !db.read_only.load(AtomicOrdering::Acquire) {
            db.sync_all_vlog_segments()?;
        }
        // P1-03：重启后 writer 的进程内去重索引是空的；从已有段重建，
        // 否则跨重启的重复值全部退化为整值写入（长跑库的跨段去重只在单次进程内有效）。
        db.rebuild_vlog_dedup_index();
        Ok(db)
    }

    /// 重启后重建去重索引（P1-03）。
    ///
    /// 只在开启去重或 CDC 时扫描；跳过 Dead 段与 `committed_len == 0` 的段。
    /// 扫描失败（损坏段）不阻断打开：读路径本身会报错，这里只是少了几个索引命中。
    fn rebuild_vlog_dedup_index(&mut self) {
        if !self.opts.vlog_enabled
            || (self.opts.vlog_dedup == 0 && self.opts.vlog_cdc == 0)
        {
            return;
        }
        let segs: Vec<(u32, u64)> = self
            .version
            .segments
            .iter()
            .filter(|s| s.state != SegmentState::Dead && s.committed_len > 0)
            .map(|s| (s.seg_id, s.committed_len))
            .collect();
        let reader = Arc::clone(&self.vlog_reader);
        for (seg_id, committed) in segs {
            let w = &mut self.vlog_writer;
            w.restore_segment(seg_id);
            let _ = reader.scan_segment_for_index(seg_id, committed, |off, _meta, _key, val| {
                if off <= u32::MAX as u64 {
                    let fp = VlogWriter::value_fingerprint(val);
                    w.index_existing(fp, seg_id, off as u32);
                }
                Ok(())
            });
        }
    }

    /// 把所有非 Dead 的 vLog 段 fsync 到当前长度（DD-074，仅 open 时调用）。
    fn sync_all_vlog_segments(&mut self) -> Result<(), Error> {
        if !self.opts.vlog_enabled {
            return Ok(());
        }
        for seg in self.version.segments.clone() {
            if seg.state == SegmentState::Dead {
                continue;
            }
            let path = self
                .opts
                .dir
                .join(crate::vlog::segment::segment_file_name(seg.seg_id));
            if !self.io.exists(&path) {
                continue;
            }
            let f = self.io.open(&path, OpenOpts::read_write())?;
            f.fsync(SyncKind::Data)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 写
    // ------------------------------------------------------------------

    /// 写入一批操作：`Some(value)` = put，`None` = delete。
    ///
    /// # 可见性（12 篇 §2.1，**必须在 API 文档里写明**）
    ///
    /// **单 batch 非原子可见**：并发读者可能看到批内的**部分** key 已经生效。
    /// 本实现的主路径是 `&mut self`（单线程），因此不存在并发读者，批内对同一
    /// 线程是"一次生效"的；但**不要把这一点当成契约**——一旦将来引入并发读
    /// （DD-046 的快照），就必须按"非原子可见"来处理。
    ///
    /// # 持久性（DD-008）
    ///
    /// `sync_writes = true`（默认）时，返回 `Ok` 之前 WAL 已 `fsync`；
    /// `sync_writes = false` 时返回 `Ok` 只代表已进入页缓存，掉电可能丢失
    /// 最后若干批。
    ///
    /// # 错误
    ///
    /// - 库已转只读（memtable 分配失败、WAL 轮转失败）→ [`Error::ReadOnly`]，
    ///   此时**读仍可用**，写快速失败；
    /// - L0 到停止水位且无法泄压 → [`Error::Stalled`]（本次写**完全没有生效**，
    ///   可重试）；
    /// - 单批超过 `max_batch_bytes` → [`Error::InvalidOptions`]。
    pub fn write(&mut self, ops: &[WriteOp]) -> Result<(), Error> {
        self.write_ttl(ops, None)
    }

    /// 同 [`Self::write`]，但可以给每条 op 指定绝对过期时间（`None` = 不过期）。
    ///
    /// `ttls.len()` 必须等于 `ops.len()`。
    pub fn write_ttl(
        &mut self,
        ops: &[WriteOp],
        ttls: Option<&[Option<u64>]>,
    ) -> Result<(), Error> {
        self.write_checked(ops, ttls, false)
    }

    /// 引擎内部写入（序列/命名空间元数据/前缀编码 key）：**跳过保留前缀校验**。
    ///
    /// 公开写接口会拒绝首字节为 `0x00`/`0x01` 的 key（DD-109），而这些内部 key
    /// 恰好用这两个字节做保留前缀，因此必须走这条不带校验的入口。
    pub(crate) fn write_internal(
        &mut self,
        ops: &[WriteOp],
        ttls: Option<&[Option<u64>]>,
    ) -> Result<(), Error> {
        self.write_checked(ops, ttls, true)
    }

    fn write_checked(
        &mut self,
        ops: &[WriteOp],
        ttls: Option<&[Option<u64>]>,
        internal: bool,
    ) -> Result<(), Error> {
        debug_assert!(ttls.map_or(true, |t| t.len() == ops.len()));
        // key 长度上限：格式里所有 key 长度字段都是 u16，内部 key 还要拼 9 字节
        // tag。不在这里拦住，第一次编码时就会 panic（或把长度截断成错误值）。
        // 内部写入同样要查 —— 命名空间 key 是"前缀 + 用户 key"，一样受同一上限约束。
        for (k, _) in ops {
            if k.len() > crate::types::internal_key::MAX_USER_KEY_BYTES {
                return Err(Error::InvalidOptions(format!(
                    "key 过长（{} > {} 字节）",
                    k.len(),
                    crate::types::internal_key::MAX_USER_KEY_BYTES
                )));
            }
        }
        if !internal {
            for (k, _) in ops {
                check_user_key(k)?;
            }
        }
        let r = self.write_inner(ops, ttls);
        // 08 篇 §8 的 fail-stop：不可恢复的写入侧 IO 错误（ENOSPC / EIO /
        // 权限）必须**转只读**，而不是让调用方反复重试同一个必然失败的操作。
        //
        // 为什么必须在**这一层**做：错误可能来自 vLog 追加、WAL 追加、WAL fsync
        // 或任何崩溃点，逐个调用点处理容易漏（`fatal_for_write` 定义了很久却
        // 从未被调用过，就是这么漏的）。在这里统一兜住，读路径不受影响。
        if let Err(e) = &r {
            if is_fatal_write_error(e) {
                self.read_only.store(true, AtomicOrdering::Release);
            }
        }
        r
    }

    /// 把当前活跃段登记进 manifest（仅当段 id 变化时）。
    ///
    /// 每滚一次段只多一次 manifest 追加（默认 512MB 一次），代价可忽略；
    /// 换来的是"manifest 认识所有**可能被 WAL 引用**的段"，这样
    /// `cleanup_dir` 按"不在 manifest 即孤儿"清理才是安全的（DD-069）。
    fn record_active_segment(&mut self) -> Result<(), Error> {
        let metas: Vec<_> = self
            .vlog_writer
            .active_metas()
            .into_iter()
            // 空活跃段（刚 rotate/早封出来、还没写过数据）没有 WAL 引用，不必登记。
            .filter(|m| m.total_bytes > 0)
            .collect();
        // 只保留仍是活跃段的 id（封段 / 释放后自然清掉，避免集合无限增长）。
        self.last_vlog_segs
            .retain(|id| metas.iter().any(|m| m.seg_id == *id));
        let mut added = false;
        for meta in metas {
            if self.last_vlog_segs.contains(&meta.seg_id) {
                continue;
            }
            let edit = VersionEdit::AddSegment(meta.clone());
            self.manifest.append(&edit)?;
            Arc::make_mut(&mut self.version).apply(&edit);
            // 统计分母用**已写入长度**（见 `refresh_vlog_stats` 的说明，DD-074）。
            // 注意 manifest 里的 `AddSegment` 仍然携带 `committed_len`（已落盘长度）——
            // 那是恢复时唯一可信的量，两者用途不同，不能混。
            self.vlog_stats
                .set_total(meta.seg_id, meta.total_bytes);
            self.last_vlog_segs.push(meta.seg_id);
            added = true;
        }
        if added {
            // 新活跃段可能已经带着引用（本批写进去的）被登记 ⇒ 同批补一条
            // `SegmentRefs`，否则"已提交的引用"没有对应的 pin，GC 会删掉目标段。
            self.persist_dirty_seg_refs()?;
        }
        Ok(())
    }

    /// P1-⑦：活跃段死字节比例过高时**提前封段**，让 GC 能回收它。
    ///
    /// 自然滚段要等写满 `vlog_segment_bytes`（默认 512MB）；覆盖写场景垃圾在
    /// 活跃段里快速累积，不提前封段就只能"写满一整段再回收一整段"，空间放大
    /// 锯齿大且 GC 单轮代价高。这里在写路径慢路径（持写锁）里检查各活跃段：
    /// 段总字节 ≥ `max(min(seg/16, vlog_gc_min_bytes), max(seg/64, 4KB))` 且
    /// 垃圾率 ≥ `max(vlog_gc_threshold, 0.5)` 时封掉并立刻把 `committed_len`
    /// 写进 manifest（GC / 崩溃恢复都看到最新长度），新写入滚到新段。
    fn maybe_seal_garbage_active(&mut self) -> Result<(), Error> {
        if !self.opts.vlog_enabled || self.opts.in_memory {
            return Ok(());
        }
        let active = self.vlog_writer.active_seg_ids();
        if active.is_empty() {
            return Ok(());
        }
        let seg = self.opts.vlog_segment_bytes;
        let min_bytes = (seg / 16)
            .min(self.opts.vlog_gc_min_bytes)
            .max((seg / 64).max(4096));
        let ratio = self.opts.vlog_gc_threshold.max(0.5);
        let mut hit = false;
        for id in &active {
            let total = self.vlog_stats.total_bytes(*id);
            if total < min_bytes {
                continue;
            }
            let dead = self.vlog_stats.discardable_bytes(*id);
            if dead as f64 / total as f64 >= ratio {
                hit = true;
                break;
            }
        }
        if !hit {
            return Ok(());
        }
        let sealed = self.vlog_writer.seal_all_active()?;
        if sealed.is_empty() {
            return Ok(());
        }
        let edits: Vec<VersionEdit> = sealed
            .iter()
            .map(|m| VersionEdit::UpdateSegment {
                seg_id: m.seg_id,
                committed_len: m.committed_len,
                discardable_bytes: self.vlog_stats.discardable_bytes(m.seg_id),
            })
            .collect();
        self.manifest.append_many(&edits)?;
        let v = Arc::make_mut(&mut self.version);
        for e in &edits {
            v.apply(e);
        }
        Ok(())
    }

    /// 把 writer 里尚未落盘的段级 out-refs 写成 `SegmentRefs`（一次 manifest 提交）。
    ///
    /// 只写"版本里已经认识的段"以及指向已知段的边，避免留下悬空引用。
    fn persist_dirty_seg_refs(&mut self) -> Result<(), Error> {
        let dirty = self.vlog_writer.take_dirty_refs();
        if dirty.is_empty() {
            return Ok(());
        }
        let mut edits = Vec::new();
        for (seg_id, refs) in dirty {
            let seg_known = self.version.segments.iter().any(|s| s.seg_id == seg_id);
            if !seg_known {
                continue;
            }
            let refs: Vec<u32> = refs
                .into_iter()
                .filter(|r| {
                    *r != seg_id && self.version.segments.iter().any(|s| s.seg_id == *r)
                })
                .collect();
            // 空 refs 且版本里本来就没有边 ⇒ 不必写；否则要写一条空 `SegmentRefs`
            // 把旧边清掉（P1-① pin 精化会清掉陈旧边）。
            if !refs.is_empty() || self.version.segment_out_refs(seg_id).is_some() {
                edits.push(VersionEdit::SegmentRefs { seg_id, refs });
            }
        }
        if edits.is_empty() {
            return Ok(());
        }
        self.manifest.append_many(&edits)?;
        let v = Arc::make_mut(&mut self.version);
        for e in &edits {
            v.apply(e);
        }
        Ok(())
    }

    fn ensure_writable(&self, what: &str) -> Result<(), Error> {
        if self.read_only.load(AtomicOrdering::Acquire) {
            return Err(self.read_only_error(what));
        }
        Ok(())
    }

    /// 只读库上的写/维护操作统一错误（DD-093）。
    ///
    /// 区分两种来源：显式 `read_only` 打开（可预期，文档口径）与写侧故障降级
    /// （需要重启），便于运维判断该不该换一个目录重开。
    fn read_only_error(&self, what: &str) -> Error {
        if self.opts.read_only {
            Error::ReadOnly(format!("库以只读方式打开（read_only=true），{what}不可用"))
        } else {
            Error::ReadOnly(format!(
                "库已因写入侧故障转为只读，{what}不可用；请重启后由 WAL 恢复"
            ))
        }
    }

    fn write_inner(&mut self, ops: &[WriteOp], ttls: Option<&[Option<u64>]>) -> Result<(), Error> {
        if ops.is_empty() {
            return Ok(());
        }
        // 已转只读：写快速失败（读仍然可用），不要反复尝试分配
        if self.read_only.load(AtomicOrdering::Acquire) {
            return Err(self.read_only_error("写入"));
        }
        // 单批字节上限（09 篇 §2.1）：超限直接拒绝，避免一条 WriteBatch 把
        // memtable 一次撑爆（flush 抖动 + 崩溃重放时间不可控）。
        let batch_bytes: u64 = ops
            .iter()
            .map(|(k, v)| (k.len() + v.as_ref().map_or(0, |x| x.len())) as u64)
            .sum();
        if batch_bytes > self.opts.max_batch_bytes {
            return Err(Error::InvalidOptions(format!(
                "单批 {} 字节超过 max_batch_bytes={}",
                batch_bytes, self.opts.max_batch_bytes
            )));
        }
        // 写入门禁（04 篇 §8 / L6）：`DB` 门面在进入写路径前已尝试过**锁外**泄压
        // （staged flush + compaction，DD-125）。这里只剩"泄压也救不了"的退化配置
        // （如 `compaction_enabled=false`）——L0 已到 Stop 就直接拒绝本次写，别让它
        // 静默堆过水位。
        //
        // 必须**在写入生效之前**判断：拒绝时 WAL 与 memtable 都不碰，否则调用方拿到
        // Err 却已经有部分数据落盘。
        if self.stall.should_stop(&self.version, 0) {
            let after = self.stall.event(&self.version, 0);
            Counters::inc(&self.counters.stall_stop);
            self.last_stall = Some(after);
            return Err(Error::Stalled(format!(
                "L0 文件数 {} 已达停止水位 {}，且无法通过 compaction 泄压（compaction_enabled={}）",
                self.version.level_file_count(0),
                self.opts.levels.l0_stop_files,
                self.opts.compaction_enabled
            )));
        }
        let base = self.alloc_seqno(ops.len() as u64);
        let mut batch = WalBatch::new(base);
        // 内存模式不写 WAL（见 `Options::in_memory`）：连 `WalBatch` 的 value 副本
        // 都不必造，省掉一次全量拷贝 + 一次全量释放。
        let wal_enabled = !self.opts.in_memory;
        // 每条 op 的值形态：`None` = delete，`Some(None)` = 内联，`Some(Some(ref))` = vLog
        let mut shapes: Vec<Option<Option<ValueRef>>> = Vec::with_capacity(ops.len());
        // 每条 op 的过期时间（DD-095）：None = 不过期。
        let mut expires: Vec<Option<u64>> = Vec::with_capacity(ops.len());
        for (i, (k, v)) in ops.iter().enumerate() {
            let expire = ttls.and_then(|t| t.get(i).copied().flatten());
            match v {
                None => {
                    if wal_enabled {
                        batch.delete(k.clone());
                    }
                    shapes.push(None);
                    expires.push(None);
                }
                Some(val) => {
                    // 旧 ref 失效 → 计入其所在段的垃圾（DD-009 的保守口径）。
                    //
                    // 只查 memtable：零 IO、O(log n)。已 flush 到 SST 的旧 ref 这里
                    // 数不到（**少估**，方向安全），GC 逐条探测后会精确校正。
                    if self.opts.vlog_enabled {
                        let shard = shard_of_key(k, self.mems.len());
                        if let Some(e) = self.mems[shard].get(k) {
                            let r = e.value_ref;
                            if !r.is_tombstone() && r.is_vlog() {
                                self.vlog_stats.add_discardable(
                                    r.seg_id(),
                                    u64::from(r.len()) + k.len() as u64,
                                );
                            }
                        }
                    }
                    let use_vlog = self.opts.vlog_enabled && val.len() > self.opts.inline_max_bytes;
                    if use_vlog {
                        let r = match expire {
                            // TTL：vLog 实体写成 `[expire][value]`，引用长度含前缀。
                            Some(ms) => {
                                let mut body = Vec::with_capacity(8 + val.len());
                                body.extend_from_slice(&ms.to_le_bytes());
                                body.extend_from_slice(val);
                                let r = self.vlog_writer.append(k, &body)?;
                                ValueRef::expire_vlog(r.seg_id(), r.offset(), r.len())
                            }
                            None => self.vlog_writer.append(k, val)?,
                        };
                        // 端到端写放大必须计入 vLog 落盘量（09 篇 §4.2）。
                        Counters::add(
                            &self.counters.vlog_write_bytes,
                            crate::types::vlog_entry::encoded_len(k.len(), r.len() as usize) as u64,
                        );
                        batch.put(k.clone(), WalValue::Ref(r));
                        shapes.push(Some(Some(r)));
                    } else {
                        if wal_enabled {
                            match expire {
                                Some(ms) => {
                                    batch.put(
                                        k.clone(),
                                        WalValue::InlineTtl {
                                            expire_ms: ms,
                                            value: val.clone(),
                                        },
                                    );
                                }
                                None => {
                                    batch.put(k.clone(), WalValue::Inline(val.clone()));
                                }
                            }
                        }
                        shapes.push(Some(None));
                    }
                    expires.push(expire);
                }
            }
        }

        // 0) **WAL 上限与容量水位的泄压已上移到 `DB` 门面**（DD-125）。
        //
        // 原因：flush 会把 memtable 写成 SST，是这条路径上最长的 IO。若在 `write_inner`
        // 里（**仍持写锁**）同步 flush，写锁会横跨整个 SST 落盘过程，所有读者被阻塞数秒
        // （全量重建索引那种大批次尤其明显）。现在改成门面在**锁外**跑 staged flush，
        // `write_inner` 只做"追加 WAL + 写 memtable"这两件快事。
        //
        // 直接调用 `Core::put/write`（绕过 `DB` 门面）的只有测试与内部维护路径，
        // 它们自行负责 flush（见 `Core::flush`）。

        // 1) vLog 先落盘：WAL 里的 ref 绝不能指向未落盘的 vLog 位置（DD-008）
        let mut pending_vlog: Option<VlogSyncTarget> = None;
        if shapes.iter().any(|s| matches!(s, Some(Some(_)))) {
            // **先 pwrite 攒批缓冲**：条目在 append 时只进了内存缓冲，
            // 不 flush 会有两个问题：① C1 的语义（"已写、未 fsync"）不成立；
            // ② 进程内读者在 memtable 更新后读同一段会读到空洞。
            self.vlog_writer.flush()?;
            // C1：vLog 数据已 append、尚未 fsync
            self.io.crash_point(CrashPoint::BeforeVlogSync)?;
            // **只在承诺持久化时 fsync**（DD-074）。
            //
            // 原实现无条件 fsync：`sync_writes=false` 的语义是"返回 Ok 只代表进了
            // 页缓存，掉电可能丢"（见 `put` 的文档），但每个带 vLog 的 put 仍然
            // fdatasync 一次 —— 实测 4KB×2 万：走 vLog 3094 ops/s vs 全内联 15856 ops/s，
            // 相差 5 倍，全部来自这一次多余的 fsync。
            //
            // 安全性由两处保证：① flush 在写 SST 之前会 sync vLog（SST 里的 ref
            // 必须指向已落盘数据）；② GC 的 `copy_batch` 在回写 ref 之前会 sync。
            //
            // P1-3：`Deferred` / `Async` 的 vLog fsync 不在 core 写锁内做，而是登记
            // 同步目标交给锁外组提交（leader 先刷 vLog 再刷 WAL）。`Inline`（直接调
            // `Core::write` 的测试 / 维护路径）与内存模式保持就地 fsync。
            // P2 多活跃段：慢路径一批可能写进多个活跃段，而 `VlogSyncTarget`
            // 只带一个段（组提交合并时保留最新一份会漏刷别的段）⇒ 多分片时
            // 不走延迟同步，改为在写锁内同步全部活跃段（单分片行为不变）。
            let defer_vlog_sync = !self.opts.in_memory
                && self.wal_sync_mode != WalSyncMode::Inline
                && (self.opts.sync_writes || self.wal_sync_mode == WalSyncMode::Async)
                && self.mems.len() <= 1;
            if self.opts.sync_writes && !defer_vlog_sync {
                self.sync_vlog()?;
            }
            self.refresh_vlog_stats();
            // 活跃段垃圾率过高时提前封段（P1-⑦），再登记本批滚出的新活跃段。
            self.maybe_seal_garbage_active()?;
            // 段可能刚滚出来：**立刻**写进 manifest，否则崩溃后它就是"孤儿"
            // （manifest 不认识它，但 WAL 里的 ref 指着它）。
            self.record_active_segment()?;
            if defer_vlog_sync {
                pending_vlog = self.vlog_writer.active_sync_target().map(|(seg_id, offset, file)| {
                    VlogSyncTarget {
                        token: self.commits.next_vlog_token(),
                        seg_id,
                        offset,
                        file,
                    }
                });
            } else {
                // C2：vLog 已落盘、WAL 还没落盘（就地路径在写锁内触发；
                // 延迟路径由锁外组提交在 vLog fsync 与 WAL fsync 之间触发）
                self.io
                    .crash_point(CrashPoint::AfterVlogSyncBeforeWalSync)?;
            }
        }
        // 2) WAL 落盘（ack 承诺点）；内存模式没有 WAL，也就没有承诺点
        self.pending_sync = None;
        if wal_enabled {
            {
                // LOCK-ORDER: L17 wal-writer（追加后刷新快路径热提示）
                let mut wal = self.wal_lock();
                wal.add_batch(&batch)?;
                self.note_wal_offset(&wal);
            }
            let last = base + ops.len() as u64 - 1;
            // `Deferred` / `Async` 都不在本函数里 fsync：同步点交给 `DB` 门面在
            // `db-write-mu` 之外完成（DD-132，组提交）。`Async` 还要在
            // `sync_writes=false` 时也刷页缓存 —— 这是 `write_async` 的语义。
            let want_flush = match self.wal_sync_mode {
                WalSyncMode::Inline | WalSyncMode::Deferred => self.opts.sync_writes,
                WalSyncMode::Async => true,
            };
            if want_flush {
                let target = {
                    let mut wal = self.wal_lock();
                    wal.flush_to_os()?;
                    SyncTarget {
                        seqno: last,
                        offset: wal.offset(),
                        log_number: wal.log_number(),
                        file: Some(wal.file_handle()),
                        vlog: pending_vlog,
                    }
                };
                self.commits.note_appended(&target);
                if self.wal_sync_mode == WalSyncMode::Inline {
                    // 绕过 `DB` 门面的直接调用（测试 / 内部维护路径）保持旧语义：
                    // 返回 Ok 之前就地 fsync。
                    self.sync_target(&target)?;
                }
                self.pending_sync = Some(target);
            } else {
                // 没有 fsync（`sync_writes=false`，也没有异步写的页缓存 flush）：
                // 仍按旧语义在 WAL 追加后触发 C3 崩溃点（此刻没有更强的承诺）。
                self.io.crash_point(CrashPoint::AfterWalSync)?;
            }
        }
        // 3) 再进 memtable（可见性）
        //
        // 分配失败 ⇒ **转只读**：WAL 里已有的这条记录在重启后仍会重放，
        // 所以"不写 memtable"不会丢数据；继续写只会反复失败（03 篇 §11）。
        let nmem = self.mems.len();
        for (i, (k, v)) in ops.iter().enumerate() {
            let s = base + i as u64;
            let shard = shard_of_key(k, nmem);
            let mem = &mut self.mems[shard];
            let r = match (&shapes[i], v) {
                (None, _) => mem.delete(s, k),
                (Some(Some(r)), _) => mem.put(s, k, MemPayload::Ref(*r)),
                (Some(None), Some(val)) => match expires[i] {
                    Some(ms) => mem.put(
                        s,
                        k,
                        MemPayload::InlineTtl {
                            expire_ms: ms,
                            value: val,
                        },
                    ),
                    None => mem.put(s, k, MemPayload::Inline(val)),
                },
                (Some(None), None) => unreachable!("delete 已在上面处理"),
            };
            if let Err(e) = r {
                self.read_only.store(true, AtomicOrdering::Release);
                return Err(Error::ReadOnly(e.to_string()));
            }
        }
        // 内存模式：没有 WAL，写进 memtable 就算持久（进程内语义）。
        if !wal_enabled {
            self.commits.advance_durable(self.seqno.load(AtomicOrdering::Acquire));
        }

        // 指标：写入量与被删/被写的 key 数
        //
        // 口径（09 篇 §4.2 / DD-065）：**逻辑写入字节 = key + value**。
        // 只算 value 会让 `write_amp()` 的分母偏小、WA 虚高，且与代价模型
        // （按 key+value 记账）不可比 —— 两项必须同口径才能互相验证。
        let written: u64 = ops
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| (k.len() + v.len()) as u64))
            .sum();
        Counters::add(&self.counters.bytes_written, written);
        for (_, v) in ops {
            if v.is_some() {
                Counters::inc(&self.counters.puts);
            } else {
                Counters::inc(&self.counters.deletes);
            }
        }

        // 4) 容量水位与停顿控制（04 篇 §8）只**记账**，不在这里 flush / compaction：
        // 真正把 memtable 落盘、把 L0 压下去由 `DB` 门面在锁外做（DD-125）。
        //
        // 快照只在真进入 soft/slow/stop 时覆盖：把 `None` 也记进去，压力一消退
        // `last_stall_event()` 就会立刻"忘掉"上一次停顿，事后无法复盘。
        self.record_stall_event(true);

        // 5) 变更订阅（M5，DD-110）：写锁内**非阻塞**投递，队列满则丢最旧。
        //
        // 放在最后：只有整批都真正进了 WAL + memtable（即调用方会拿到 Ok）才
        // 产生事件。失败路径不能发事件 —— 否则订阅方会看到"从未发生"的写。
        //
        // `seqno` 是**落盘序号**（DD-130）：订阅方可以把它记下来当 `watch(since)`
        // 的起点，重启后仍成立。
        self.watchers.publish(base, base + ops.len() as u64 - 1, ops);
        Ok(())
    }

    /// 单条写入快路径（P2）：锁外编码 → vLog 预留并直写 → WAL 追加 → 分片锁插入
    /// memtable → 锁外计量，全程只持 `core` **读守卫**；与慢路径（`&mut self`，持
    /// `core` 写锁）天然互斥，因此不需要额外的暂停协议。
    ///
    /// 返回 [`FastOutcome::Fallback`] 时尚未做任何可见修改；资格检查覆盖：
    /// 内存模式/只读、存在变更订阅者（投递需按 seqno 串行）、
    /// 停顿水位非 None、imm 队列满、内存预算到、WAL 逼近上限、多分片+承诺持久化
    /// （单段 vLog 同步目标无法覆盖多活跃段），以及 vLog 不能原地追加（压缩/去重/
    /// CDC/delta 开启、无活跃段或剩余空间不足，需慢路径滚动新段并登记 manifest）。
    ///
    /// 订阅相关说明：`DB::subscribe`/`watch` 持 `core` **写守卫**注册订阅，本
    /// 路径持 `core` **读守卫**，两者天然互斥；注册完成后本路径的
    /// `has_subscribers()` 必为真并回退慢路径，因此快路径不必（也不会）投递事件。
    fn write_one_fast(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        expire: Option<u64>,
    ) -> Result<FastOutcome, Error> {
        let r = self.write_one_fast_inner(key, value, expire);
        if let Err(e) = &r {
            if is_fatal_write_error(e) {
                self.read_only.store(true, AtomicOrdering::Release);
            }
        }
        r
    }

    fn write_one_fast_inner(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        expire: Option<u64>,
    ) -> Result<FastOutcome, Error> {
        // 与慢路径 write_checked / write_inner 保持同一校验顺序：
        // key 上限 → 保留前缀 → 只读 → 单批字节上限。
        if key.len() > crate::types::internal_key::MAX_USER_KEY_BYTES {
            return Err(Error::InvalidOptions(format!(
                "key 过长（{} > {} 字节）",
                key.len(),
                crate::types::internal_key::MAX_USER_KEY_BYTES
            )));
        }
        check_user_key(key)?;
        if self.read_only.load(AtomicOrdering::Acquire) {
            return Err(self.read_only_error("写入"));
        }
        let batch_bytes = (key.len() + value.map_or(0, |v| v.len())) as u64;
        if batch_bytes > self.opts.max_batch_bytes {
            return Err(Error::InvalidOptions(format!(
                "单批 {} 字节超过 max_batch_bytes={}",
                batch_bytes, self.opts.max_batch_bytes
            )));
        }
        let nmem = self.mems.len();
        if nmem == 0
            || self.opts.in_memory
            || self.opts.read_only
            || self.watchers.has_subscribers()
            || self.imm.len() >= bg_flush::QUEUE_DEPTH
            || self.stall.evaluate(&self.version, self.imm.len()) != StallLevel::None
            || self.active_mem_bytes_approx() >= self.opts.write_buffer_bytes
            || self.wal_hot_hint.load(AtomicOrdering::Acquire)
            || (self.opts.sync_writes && nmem > 1)
        {
            // 承诺持久化 + 多分片的组合回退慢路径：`VlogSyncTarget` 只带一个段，
            // 多活跃段下组提交合并会漏刷其它段的 vLog（见慢路径 `defer_vlog_sync`）。
            return Ok(FastOutcome::Fallback);
        }
        let shard = shard_of_key(key, nmem);
        let mut vlog_ref: Option<ValueRef> = None;
        let mut pending_vlog: Option<VlogSyncTarget> = None;
        // 本次 vLog 条目的段级计量：（段号，写入结束偏移）。
        let mut vlog_stat: Option<(u32, u64)> = None;
        if let Some(val) = value {
            let use_vlog = self.opts.vlog_enabled && val.len() > self.opts.inline_max_bytes;
            if use_vlog {
                let body_len = match expire {
                    Some(_) => 8 + val.len(),
                    None => val.len(),
                };
                // 1) 锁外编码（CRC + 拷贝可并行），不占任何全局锁；缓冲线程局部复用。
                let enc = VLOG_ENC_BUF.with(|cell| -> Result<Option<PlainReservation>, Error> {
                    let mut g = cell.borrow_mut();
                    let (encoded, body) = &mut *g;
                    encoded.clear();
                    encoded.reserve(crate::types::vlog_entry::encoded_len(key.len(), body_len));
                    match expire {
                        Some(ms) => {
                            body.clear();
                            body.extend_from_slice(&ms.to_le_bytes());
                            body.extend_from_slice(val);
                            crate::types::vlog_entry::append_entry(encoded, key, body, 0);
                        }
                        None => {
                            crate::types::vlog_entry::append_entry(encoded, key, val, 0);
                        }
                    }
                    // 2) 分片锁内预留唯一偏移，锁外直接 pwrite 本条字节（不能原地追加就
                    //    回退慢路径，此时未改计量）。线程轮转分片，错开并发落盘文件。
                    let vlog_shard = thread_vlog_shard(self.vlog_writer.shard_count());
                    self.vlog_reserve_and_write(vlog_shard, key.len(), body_len, encoded)
                        .map_err(Error::from)
                })?;
                let Some(res) = enc else {
                    return Ok(FastOutcome::Fallback);
                };
                Counters::add(&self.counters.vlog_write_bytes, res.len());
                // C1：vLog 数据已写、尚未 fsync
                self.io.crash_point(CrashPoint::BeforeVlogSync)?;
                // Deferred 语义：承诺持久化时交给锁外组提交（leader 先刷 vLog 再刷
                // WAL）；否则按旧语义在 vLog 追加后触发 C2。
                if self.opts.sync_writes {
                    pending_vlog = Some(VlogSyncTarget {
                        token: self.commits.next_vlog_token(),
                        seg_id: res.seg_id(),
                        offset: res.end(),
                        file: res.file(),
                    });
                } else {
                    self.io
                        .crash_point(CrashPoint::AfterVlogSyncBeforeWalSync)?;
                }
                vlog_ref = Some(match expire {
                    Some(_) => ValueRef::expire_vlog(res.seg_id(), res.offset(), body_len as u32),
                    None => ValueRef::vlog(res.seg_id(), res.offset(), body_len as u32),
                });
                vlog_stat = Some((res.seg_id(), res.end()));
            }
        }
        // 4) WAL 追加：放在分片锁之外，避免持 L14 等全局 L17 形成锁雪崩。
        //    seqno 在 WAL 锁内分配，保证追加顺序与 seqno 单调一致
        //   （组提交标记只能前进）。单条走借用编码（`add_single`），不做
        //   key/value 的堆分配与 `WalOp` 中转，显著缩短 L17 临界区。
        // 单条借用编码的元信息在锁外备好（纯栈上枚举，不含 seq），进一步缩短 L17
        // 临界区里除「分配 seqno + 追加记录」之外的工作。
        let single = match (value, vlog_ref, expire) {
            (None, _, _) => SingleOp::Delete { key },
            (Some(_), Some(r), _) => SingleOp::PutRef {
                key,
                value_ref: r,
            },
            (Some(v), None, Some(ms)) => SingleOp::PutInline {
                key,
                value: v,
                expire_ms: Some(ms),
            },
            (Some(v), None, None) => SingleOp::PutInline {
                key,
                value: v,
                expire_ms: None,
            },
        };
        let (seq, sync_target, wal_pos): (u64, Option<SyncTarget>, (u64, u64)) = {
            // LOCK-ORDER: L17 wal-writer
            let mut wal = self.wal_lock();
            let seq = self.alloc_seqno(1);
            match wal.add_single(seq, single) {
                Ok(_) => {}
                // 极窄边界：WAL 在 90%~100% 之间被并发写满。回退慢路径泄压轮转后重试
                //（vLog 已预留的字节成为无引用空洞，下次刷新/GC 自然回收）。
                Err(WalError::TooLarge { .. }) => return Ok(FastOutcome::Fallback),
                Err(e) => return Err(e.into()),
            }
            let pos = (wal.offset(), wal.limit());
            let mut target = None;
            if self.opts.sync_writes {
                wal.flush_to_os()?;
                let t = SyncTarget {
                    seqno: seq,
                    offset: wal.offset(),
                    log_number: wal.log_number(),
                    file: Some(wal.file_handle()),
                    vlog: pending_vlog.take(),
                };
                self.commits.note_appended(&t);
                target = Some(t);
            }
            (seq, target, pos)
        };
        // 热提示读取/翻转放在 L17 之外，不占 WAL 临界区。
        self.note_wal_hot(wal_pos.0, wal_pos.1);
        if !self.opts.sync_writes {
            // C3：WAL 已追加、未 fsync（与慢路径同位置：memtable 生效之前）
            self.io.crash_point(CrashPoint::AfterWalSync)?;
        }
        // 5) 分片锁只包「校验位置 + 挂链」：跳表检索移到锁外做只读遍历（乐观插入），
        //    同 key 顺序由 seqno 定序（skiplist 按 (key, seq 降序) 排列，插入先后不影响
        //    可见版本）。锁内校验失败（位置被并发插入改动）时回退完整搜索插入。
        //    被覆盖的旧版本 `ValueRef` 由插入本身顺带返回，省掉锁内第二次查找。
        //    内部 key 编码、count/max_seqno 更新与 vLog 计量都在锁外，缩短 L14 临界区。
        let kind = if value.is_none() {
            crate::types::internal_key::ValueKind::Deletion
        } else {
            crate::types::internal_key::ValueKind::Value
        };
        let mut stack = [0u8; 80];
        let need = crate::types::internal_key::ikey_len(key.len());
        let mut heap;
        let ikey: &[u8] = if need <= stack.len() {
            let n = crate::types::internal_key::encode_into_slice(&mut stack, key, seq, kind);
            &stack[..n]
        } else {
            heap = Vec::with_capacity(need);
            crate::types::internal_key::append_into(&mut heap, key, seq, kind);
            &heap
        };
        let payload = match (value, vlog_ref) {
            (None, _) => MemPayload::Tombstone,
            (Some(_), Some(r)) => MemPayload::Ref(r),
            (Some(val), None) => match expire {
                Some(ms) => MemPayload::InlineTtl {
                    expire_ms: ms,
                    value: val,
                },
                None => MemPayload::Inline(val),
            },
        };
        // 锁外只读遍历定位插入点：跳表检索（随机指针追逐、缓存缺失重）不再占着分片锁。
        let pos = self.mems[shard].search_insert_pos(ikey);
        let old_ref = {
            let shard_guard = self.shard_lock(shard);
            let ins = match self.mems[shard].insert_encoded_at(&pos, ikey, payload) {
                Ok(InsertAtOutcome::Done(old)) => Ok(old),
                Ok(InsertAtOutcome::Retry) => self.mems[shard].insert_encoded(ikey, payload),
                Err(e) => Err(e),
            };
            drop(shard_guard);
            match ins {
                Ok(old) => {
                    self.mems[shard].note_written(seq);
                    old.filter(|r| !r.is_tombstone() && r.is_vlog())
                }
                Err(e) => {
                    self.read_only.store(true, AtomicOrdering::Release);
                    return Err(Error::ReadOnly(e.to_string()));
                }
            }
        };
        // 6) 旧 ref 垃圾计量与本次段 total 分片上报（放在分片锁外，缩短 L14 临界区）。
        if let Some((seg_id, end)) = vlog_stat {
            self.vlog_stats.grow_total(seg_id, end);
        }
        if let Some(r) = old_ref {
            self.vlog_stats
                .add_discardable(r.seg_id(), u64::from(r.len()) + key.len() as u64);
        }
        let written = value.map_or(0, |v| (key.len() + v.len()) as u64);
        Counters::add(&self.counters.bytes_written, written);
        if value.is_some() {
            Counters::inc(&self.counters.puts);
        } else {
            Counters::inc(&self.counters.deletes);
        }
        // 毫秒级时间戳先与本线程上次上报值比较：同一毫秒内的其余写不再读共享原子。
        let now = fast_now_ms(&self.opts);
        FAST_LAST_WRITE_MS.with(|c| {
            if now > c.get() {
                c.set(now);
                if now > self.last_write_ms.load(AtomicOrdering::Relaxed) {
                    self.last_write_ms.store(now, AtomicOrdering::Release);
                }
            }
        });
        // 快路径不投递变更事件：存在订阅者时入口已回退慢路径（见
        // `write_one_fast` 注释），因此此处无需再放分片锁去 publish。
        let need_relieve = self.flush_needed_fast();
        Ok(FastOutcome::Done {
            sync: sync_target,
            need_relieve,
        })
    }

    /// 刷新停顿现场快照（10 篇 §5）。
    ///
    /// `count` = 是否同时记指标：写入路径记（`ebony_stall_*_total` 的口径是
    /// "写入观测到该水位的次数"），flush 落盘后只刷新现场、不重复计数。
    ///
    /// 只在真正进入 soft/slow/stop 时覆盖：把 `None` 也写进去会让
    /// `last_stall_event()` 在压力消退后立刻丢掉上一次停顿的现场。
    fn record_stall_event(&mut self, count: bool) {
        let event = self.stall.event(&self.version, self.imm.len());
        if event.level == StallLevel::None {
            return;
        }
        if count {
            match event.level {
                StallLevel::Slow => Counters::inc(&self.counters.stall_slow),
                StallLevel::Stop => Counters::inc(&self.counters.stall_stop),
                _ => {}
            }
        }
        self.last_stall = Some(event);
    }

    /// vLog fsync（P1-3）：先把锁外组提交已刷到的 `(seg_id, offset)` 回填到
    /// `VlogWriter.committed`，避免重复 fsync；再执行 `sync()`。
    fn sync_vlog(&mut self) -> Result<(), VlogError> {
        let (seg, off) = self.commits.vlog_synced();
        self.vlog_writer.note_synced(seg, off);
        self.vlog_writer.sync()
    }

    /// 同步点 fsync（DD-132）：leader 合并同组写者；失败即 fail-stop。
    fn sync_target(&mut self, target: &SyncTarget) -> Result<(), Error> {
        match self.commits.commit(target) {
            Ok(()) => {
                // C3：WAL 已落盘 —— 此后崩溃必须能重放出这批。
                self.io.crash_point(CrashPoint::AfterWalSync)?;
                Ok(())
            }
            Err(e) => {
                if is_fatal_write_error(&e) {
                    self.read_only.store(true, AtomicOrdering::Release);
                }
                Err(e)
            }
        }
    }

    /// WAL 轮转 / checkpoint 后的组提交排空点：等在飞 leader 结束，换新标记，
    /// 并把水位推进到 `self.seqno`（`flush_sync=true` 时 SST 已 fsync）。
    fn rebind_wal_sync(&mut self) {
        if self.opts.in_memory {
            return;
        }
        let advance_to = self.opts.flush_sync.then_some(self.seqno.load(AtomicOrdering::Acquire));
        let (offset, log_number, file) = {
            let wal = self.wal_lock();
            (wal.offset(), wal.log_number(), wal.file_handle())
        };
        self.commits.rebind(
            SyncTarget {
                seqno: self.seqno.load(AtomicOrdering::Acquire),
                offset,
                log_number,
                file: Some(file),
                vlog: None,
            },
            advance_to,
        );
    }

    /// 只写 ref（GC 回写用）：走标准 WAL + memtable 路径，但不重新决定 inline/vLog。
    fn write_refs_direct(&mut self, refs: &[(Vec<u8>, ValueRef)]) -> Result<(), Error> {
        if refs.is_empty() {
            return Ok(());
        }
        let base = self.alloc_seqno(refs.len() as u64);
        let mut batch = WalBatch::new(base);
        for (k, r) in refs {
            batch.put(k.clone(), WalValue::Ref(*r));
        }
        {
            // LOCK-ORDER: L17 wal-writer（追加后刷新快路径热提示）
            let mut wal = self.wal_lock();
            wal.add_batch(&batch)?;
            self.note_wal_offset(&wal);
        }
        let synced = self.opts.sync_writes;
        if synced {
            self.wal_lock().sync()?;
        }
        let nmem = self.mems.len();
        for (i, (k, r)) in refs.iter().enumerate() {
            let shard = shard_of_key(k, nmem);
            if let Err(e) = self.mems[shard].put(base + i as u64, k, MemPayload::Ref(*r)) {
                self.read_only.store(true, AtomicOrdering::Release);
                return Err(Error::ReadOnly(e.to_string()));
            }
        }

        if synced {
            // 这次 fsync 覆盖到 `self.seqno`，水位可以直接推进。
            self.commits.advance_durable(self.seqno.load(AtomicOrdering::Acquire));
        }
        Ok(())
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.write(&[(key.to_vec(), Some(value.to_vec()))])
    }

    /// 写入并设置相对 TTL（DD-095）：`now + ttl` 之后读路径视同不存在。
    ///
    /// `ttl = 0` 等价于"立刻过期"（写入成功但立刻不可见），不是"永不过期"。
    pub fn put_with_ttl(
        &mut self,
        key: &[u8],
        value: &[u8],
        ttl: std::time::Duration,
    ) -> Result<(), Error> {
        let expire = self.opts.now_ms().saturating_add(ttl.as_millis() as u64);
        self.write_ttl(
            &[(key.to_vec(), Some(value.to_vec()))],
            Some(&[Some(expire)]),
        )
    }

    /// 给已存在的 key 设置绝对过期时间（unix 毫秒）；`at_unix_ms = 0` 表示清除 TTL。
    ///
    /// key 不存在时是无操作（不产生墓碑）；清除 TTL 需要重写当前值，
    /// 因此会消耗一次写入与一段 vLog（若走 vLog）。
    pub fn expire_at(&mut self, key: &[u8], at_unix_ms: u64) -> Result<(), Error> {
        let Some(v) = self.get(key)? else {
            return Ok(());
        };
        if at_unix_ms == 0 {
            self.put(key, &v)?;
        } else {
            self.write_ttl(&[(key.to_vec(), Some(v))], Some(&[Some(at_unix_ms)]))?;
        }
        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
        self.write(&[(key.to_vec(), None)])
    }

    // ---- 自增序列（M4，DD-109） ----

    /// 取一个自增序列的下一个值：`当前值 + step`，并立即持久化。
    ///
    /// 序列值就是普通 key（保留前缀 `\x00ebony/seq/`），因此 WAL / flush /
    /// compaction / 备份 / 恢复全都自动覆盖，不需要第五种文件格式。
    /// 写锁内 read-modify-write ⇒ 单写者下无并发丢失。
    ///
    /// 崩溃语义与普通写一致（DD-008）：`sync_writes = true` 时不跳号不重号；
    /// `false` 时可能回退到最后一次已 fsync 的批之前。
    pub fn next_sequence(&mut self, name: &[u8], step: u64) -> Result<u64, Error> {
        let key = sequence_key(name)?;
        let cur = match self.get(&key)? {
            Some(v) => decode_u64(&v)?,
            None => 0,
        };
        let next = cur.checked_add(step).ok_or_else(|| {
            Error::InvalidOptions(format!("序列 {name:?} 溢出（{cur} + {step}）"))
        })?;
        if step > 0 {
            self.write_internal(&[(key, Some(next.to_be_bytes().to_vec()))], None)?;
        }
        Ok(next)
    }

    /// 直接把序列设为 `value`（用于迁移/回滚；不影响已发出的号）。
    pub fn set_sequence(&mut self, name: &[u8], value: u64) -> Result<(), Error> {
        let key = sequence_key(name)?;
        self.write_internal(&[(key, Some(value.to_be_bytes().to_vec()))], None)
    }

    /// 读序列当前值；不存在返回 `0`（与 `next_sequence` 的起点一致）。
    pub fn get_sequence(&self, name: &[u8]) -> Result<u64, Error> {
        let key = sequence_key(name)?;
        match self.get(&key)? {
            Some(v) => decode_u64(&v),
            None => Ok(0),
        }
    }

    /// 提交一个 [`WriteBatch`]（12 篇 §2）。整批一个 WAL 记录、一个 seqno 区间。
    pub fn write_batch(&mut self, batch: &WriteBatch) -> Result<(), Error> {
        let expires = batch.expires_at(self.opts.now_ms());
        self.write_ttl(batch.ops(), Some(&expires))
    }

    /// 批量读（12 篇 `multi_get`）：逐 key 返回，单个 key 出错不影响其余。
    ///
    /// 与逐条 [`Self::get`] 的差别只有一处：**先把本版本要用的 SST 句柄取出来**，
    /// 整批共用。旧实现每个 key 每层都走一次 `TableCache::get`（互斥锁 + 哈希 +
    /// Arc 克隆），256 个 key × 2~4 层 = 上千次加锁；句柄在同一版本内不会变，
    /// 完全没必要重复取。
    pub fn multi_get(&self, keys: &[&[u8]]) -> Vec<Result<Option<Vec<u8>>, Error>> {
        let Some(readers) = self.version_readers() else {
            // 句柄表都取不出来（IO 错）时退回逐条 get：错误按 key 逐个上报，
            // 与旧行为一致。
            return keys.iter().map(|k| self.get(k)).collect();
        };
        let resolve = |sst_id: u64, _level: u8| -> Result<Arc<SstReader>, Error> {
            match readers.binary_search_by_key(&sst_id, |(id, _)| *id) {
                Ok(i) => Ok(Arc::clone(&readers[i].1)),
                Err(_) => Err(Error::Corrupt(format!("manifest 未引用 sst {sst_id}"))),
            }
        };
        let mut out = Vec::with_capacity(keys.len());
        let read_seq = self.seqno.load(AtomicOrdering::Acquire);
        for k in keys {
            Counters::inc(&self.counters.gets);
            let r = self
                .lookup_inner_via(k, read_seq, &resolve)
                .and_then(|(found, probed)| {
                    self.counters.get_levels.record(probed);
                    match found {
                        None => Ok(None),
                        Some(f) => self.resolve_found(f),
                    }
                });
            out.push(r);
        }
        out
    }

    /// 当前版本引用的全部 SST 句柄（按 `sst_id` 升序，供批量读做二分查找）。
    fn version_readers(&self) -> Option<Vec<(u64, Arc<SstReader>)>> {
        let mut readers = Vec::new();
        for level in 0..=self.opts.levels.max_level {
            for f in self.version.files_at_level(level) {
                readers.push((f.sst_id, self.tables.get(f.sst_id, f.level).ok()?));
            }
        }
        readers.sort_unstable_by_key(|(id, _)| *id);
        Some(readers)
    }

    /// 强制压缩 `[lo, hi)` 区间（12 篇 `compact_range`）。
    ///
    /// 语义：把该区间涉及的文件逐层往下压一级，返回参与压缩的输入文件数。
    /// 用途是运维/测试（例如压掉大量墓碑、让区间数据落到深层），**不改变可见性**。
    ///
    /// 与自动 compaction 的区别：不参与评分、不受 stall 水位影响，但**仍受限速**。
    pub fn compact_range(&mut self, lo: &[u8], hi: &[u8]) -> Result<usize, Error> {
        self.ensure_writable("compact_range")?;
        if lo >= hi {
            return Ok(0);
        }
        // 先把 memtable 落盘：否则区间内的最新数据还在内存里，压了也白压。
        self.flush()?;
        let max_level = self.opts.levels.max_level;
        let mut compacted = 0usize;
        for level in 0..max_level {
            let inputs: Vec<FileMeta> = self
                .version
                .files_at_level(level)
                .into_iter()
                .filter(|f| file_overlaps(f, lo, hi))
                .cloned()
                .collect();
            if inputs.is_empty() {
                continue;
            }
            let output_level = level + 1;
            // 关键：重叠必须按**输入文件的实际区间**算，而不是请求区间 `[lo, hi)`。
            //
            // 单个输入文件的区间可能远宽于请求区间（例如请求压 [k010,k020)，
            // 但 L6 的某个文件覆盖 k000..k999）。若按请求区间选重叠，输出
            // （k000..k999）就会与 L+1 里"没被选中"的文件区间重叠 —— 直接破坏
            // L1「层内 key range 不相交」，读路径会开始返回旧值。
            let (in_lo, in_hi) = plan_range(&inputs);
            let overlaps: Vec<FileMeta> = self
                .version
                .files_at_level(output_level)
                .into_iter()
                .filter(|f| file_overlaps(f, &in_lo, &in_hi))
                .cloned()
                .collect();
            let plan = Compaction {
                level,
                output_level,
                inputs,
                overlaps,
                grandparents: Vec::new(),
                max_grandparent_overlap_bytes: self.opts.levels.max_grandparent_overlap_bytes,
                is_trivial_move: false,
                is_bottommost: output_level == max_level,
                drop_inputs: false,
                reason: PickReason::Manual,
            };
            let n = plan.inputs.len();
            if !self.limiter.acquire_blocking(
                plan.input_bytes(),
                IoClass::Compaction,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_secs(5),
            ) {
                break; // 拿不到带宽就先停，已压的部分已经提交
            }
            self.run_and_commit(&plan)?;
            compacted += n;
        }
        Ok(compacted)
    }

    /// 物理删除 `[lo, hi)` 区间内的所有键（DD-096）。
    ///
    /// 与 [`Self::compact_range`] 的区别：本方法**真的丢数据**——它把每一层
    /// 与该区间相交的 SST 重写一遍，区间内的 entry 一个不留（连同墓碑）。
    /// 语义与 badger 的 `DropPrefix` / bbolt 的 `DeleteBucket` 对齐。
    ///
    /// # 代价与保护
    ///
    /// 单次调用会重写**整个相交文件**（而不是只删区间内的字节），因此可能
    /// 触达远超区间本身的数据量。超过 `drop_range_max_bytes` 时返回
    /// [`Error::Stalled`]，调用方应分批删除（它会长时间占用写者锁与
    /// compaction 串行锁，没有"慢慢在后台做"这个选项）。
    ///
    /// # 崩溃语义
    ///
    /// 每个层一次 manifest 原子提交：崩溃后最多是"部分层已删、部分层未删"，
    /// 库始终可打开、可读，重跑本方法即可收敛。
    pub fn drop_range(&mut self, lo: &[u8], hi: &[u8]) -> Result<DropOutcome, Error> {
        self.ensure_writable("drop_range")?;
        if lo >= hi {
            return Ok(DropOutcome::default());
        }
        self.drop_range_inner(lo, Some(hi))
    }

    /// 删除某前缀下的全部键（`drop_range(prefix, next_prefix)` 的便捷形态）。
    ///
    /// 空前缀 = 清空整库（等价于删除所有 key，但**不删文件**，库结构保留）。
    pub fn drop_prefix(&mut self, prefix: &[u8]) -> Result<DropOutcome, Error> {
        self.ensure_writable("drop_prefix")?;
        match prefix_upper_bound(prefix) {
            Some(hi) => self.drop_range_inner(prefix, Some(&hi)),
            None => self.drop_range_inner(prefix, None),
        }
    }

    fn drop_range_inner(&mut self, lo: &[u8], hi: Option<&[u8]>) -> Result<DropOutcome, Error> {
        let mut out = DropOutcome::default();
        // 先统计 memtable 里会被删掉的条数（flush 之后就看不见原始数据了）。
        for e in self.mems.iter().flat_map(|m| m.iter()) {
            if key_in_range(crate::lsm::memtable::entry_user_key(&e), lo, hi) {
                out.memtable_entries_dropped += 1;
            }
        }
        // 先把 memtable 落盘：否则区间内的最新值还在内存里，重写 SST 也删不掉它。
        self.flush()?;

        let max_level = self.opts.levels.max_level;
        // 先估总量再动手：重写到一半才发现超限，调用方既拿不到回滚也拿不到
        // 确定性结果。上限按"输入文件字节数"计（保守上界）。
        let limit = self.opts.drop_range_max_bytes;
        if limit > 0 {
            let mut affected = 0u64;
            for level in 0..=max_level {
                for f in self.version.files_at_level(level) {
                    if file_overlaps_open(f, lo, hi) {
                        affected += f.file_size;
                    }
                }
            }
            if affected > limit {
                return Err(Error::Stalled(format!(
                    "drop_range 区间过大：涉及 {affected} 字节 > drop_range_max_bytes={limit}，\
                     请分批删除或调大上限"
                )));
            }
        }

        let keep = |k: &[u8]| !key_in_range(k, lo, hi);
        // 提前数好"有活要干的层数"，只为出错时能说清**已提交到第几组**。
        // drop_range 是逐层提交的，部分提交不可回滚；没有这个数字，运维看到
        // 一句 "IO error" 根本不知道该不该重跑。
        let total_groups = (0..=max_level)
            .filter(|&level| {
                self.version
                    .files_at_level(level)
                    .iter()
                    .any(|f| file_overlaps_open(f, lo, hi))
            })
            .count();
        let mut done_groups = 0usize;
        for level in 0..=max_level {
            let inputs: Vec<FileMeta> = self
                .version
                .files_at_level(level)
                .into_iter()
                .filter(|f| file_overlaps_open(f, lo, hi))
                .cloned()
                .collect();
            if inputs.is_empty() {
                continue;
            }
            // 整文件都落在区间内 ⇒ 直接从 manifest 摘掉（连同物理文件），
            // 一个字节都不用读。旧实现把这些文件也整体重写一遍：删 10 万个
            // 4KB 键时白读白写了数百 MB。
            let (fully, partial): (Vec<FileMeta>, Vec<FileMeta>) = inputs
                .into_iter()
                .partition(|f| file_fully_inside(f, lo, hi));
            if !fully.is_empty() {
                let edits: Vec<VersionEdit> = fully
                    .iter()
                    .map(|f| VersionEdit::DelFile {
                        level: f.level,
                        sst_id: f.sst_id,
                    })
                    .collect();
                self.manifest.append_many(&edits).map_err(|e| {
                    Error::from(e).context(format!(
                        "drop_range 在 L{level}（第 {}/{total_groups} 组）摘除整文件时失败，已提交部分不可回滚",
                        done_groups + 1
                    ))
                })?;
                let v = Arc::make_mut(&mut self.version);
                for e in &edits {
                    v.apply(e);
                }
                self.delete_sst_files(fully.iter().map(|f| f.sst_id));
                out.files_removed += fully.len();
            }
            if partial.is_empty() {
                done_groups += 1;
                continue;
            }
            let n = partial.len();
            let plan = Compaction {
                level,
                // 输出留在本层：范围删除不改变"数据该在哪一层"的语义。
                output_level: level,
                inputs: partial,
                overlaps: Vec::new(),
                grandparents: Vec::new(),
                max_grandparent_overlap_bytes: 0,
                is_trivial_move: false,
                is_bottommost: level == max_level,
                drop_inputs: false,
                reason: PickReason::Manual,
            };
            if !self.limiter.acquire_blocking(
                plan.input_bytes(),
                IoClass::Compaction,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_secs(5),
            ) {
                return Err(Error::Stalled(
                    "drop_range 未获得 IO 带宽，已删除的部分已提交，请重试".into(),
                ));
            }
            let outcome = self.run_and_commit_filtered(&plan, Some(&keep)).map_err(|e| {
                e.context(format!(
                    "drop_range 在 L{level}（第 {}/{total_groups} 组）重写部分文件时失败，已提交部分不可回滚",
                    done_groups + 1
                ))
            })?;
            if outcome.outputs.is_empty() {
                out.files_removed += n;
            } else {
                out.files_rewritten += n;
                out.bytes_rewritten += outcome.output_bytes;
            }
            done_groups += 1;
        }
        Ok(out)
    }

    /// 库级统计快照（12 篇 `stats()`）。
    pub fn stats(&self) -> DbStats {
        let max_level = self.opts.levels.max_level;
        let mut level_files = Vec::with_capacity(max_level as usize + 1);
        let mut level_bytes = Vec::with_capacity(max_level as usize + 1);
        for level in 0..=max_level {
            level_files.push(self.version.level_file_count(level));
            level_bytes.push(self.version.level_bytes(level));
        }
        let (vlog_live, vlog_garbage) = {
            let s = self.vlog_stats.snapshot();
            let live = s.global_live();
            let total = s.global_total();
            (live, total.saturating_sub(live))
        };
        let (
            vlog_compressed_bytes,
            vlog_uncompressed_bytes,
            vlog_compression_ratio,
            vlog_dedup_refs,
            vlog_dedup_saved_bytes,
            vlog_cdc_values,
            vlog_cdc_chunks,
            vlog_cdc_chunk_refs,
            vlog_cdc_saved_bytes,
            vlog_delta_values,
            vlog_delta_saved_bytes,
        ) = {
            let w = &self.vlog_writer;
            (
                w.compressed_bytes(),
                w.uncompressed_bytes(),
                w.compression_ratio(),
                w.dedup_refs(),
                w.dedup_saved_bytes(),
                w.cdc_values(),
                w.cdc_chunks(),
                w.cdc_chunk_refs(),
                w.cdc_saved_bytes(),
                w.delta_values(),
                w.delta_saved_bytes(),
            )
        };
        DbStats {
            level_files,
            level_bytes,
            sst_bytes: self.total_sst_bytes(),
            memtable_bytes: self.mem_bytes() as u64,
            vlog_live_bytes: vlog_live,
            vlog_garbage_bytes: vlog_garbage,
            vlog_segments: self.version.segments.len(),
            vlog_compressed_bytes,
            vlog_uncompressed_bytes,
            vlog_compression_ratio,
            vlog_dedup_refs,
            vlog_dedup_saved_bytes,
            vlog_cdc_values,
            vlog_cdc_chunks,
            vlog_cdc_chunk_refs,
            vlog_cdc_saved_bytes,
            vlog_delta_values,
            vlog_delta_saved_bytes,
            vlog_decompress_errors: self.vlog_reader.decompress_errors(),
            open_tables: self.tables.open_count(),
            block_cache: self.block_cache.stats(),
            seqno: self.seqno.load(AtomicOrdering::Acquire),
            snapshot_count: self.watermarks.count(),
            min_retained_seqno: self.min_retained_seqno(),
            retained_versions: self.retained_versions(),
            watcher_count: self.watcher_pins.load(AtomicOrdering::Relaxed),
        }
    }

    /// 近似保留版本数（DD-130）：存活 SST 的条目总数 + memtable 条目数，至少 1。
    ///
    /// 不精确（compaction 后未重算、忽略已冻结 imm），只用于观测"历史版本堆了
    /// 多少"，不参与任何正确性判定。
    fn retained_versions(&self) -> u64 {
        let mut n: u64 = self.mem_count();
        for level in 0..=self.opts.levels.max_level {
            for f in self.version.files_at_level(level) {
                n = n.saturating_add(f.entry_count);
            }
        }
        n.max(1)
    }

    // ------------------------------------------------------------------
    // 读
    // ------------------------------------------------------------------

    /// 点查。
    ///
    /// # 返回值语义（12 篇 §2.1）
    ///
    /// - `Ok(Some(v))`：存在，`v` 是 value 的**拥有所有权的副本**（DD-045：v1 不做
    ///   零拷贝，每次读多一次 memcpy）；
    /// - `Ok(None)`：**不存在**，包含"从未写入"与"已被删除"两种情况 —— 调用方
    ///   不需要也无法区分它们；
    /// - `Err(_)`：**故障**（IO 错误、vLog 段缺失、数据损坏等），绝不能当成"不存在"。
    ///
    /// 换句话说：`Ok(None)` 是权威的"没有"，`Err` 是"不知道"。
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        Counters::inc(&self.counters.gets);
        perf::total(|| match self.lookup(key)? {
            None => Ok(None),
            Some(found) => self.resolve_found(found),
        })
    }

    /// 点查并**追加**进 `out`（不 `clear`，由调用方决定落点）；`true` 表示存在。
    ///
    /// 与 [`Self::get`] 的唯一区别是省掉"每查一次分配一个 `Vec`"：
    /// 批处理、订阅、GC 判活这类热路径复用同一块缓冲即可。
    /// 语义与 `get` 一致：`false` 权威表示"不存在"（含已删除、TTL 过期）。
    pub fn get_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<bool, Error> {
        Counters::inc(&self.counters.gets);
        perf::total(|| match self.lookup(key)? {
            None => Ok(false),
            Some(found) => self.resolve_found_into(found, out),
        })
    }

    /// 在给定快照上点查（DD-130）:与 [`Self::get`] 同语义，只是可见性上界是
    /// `snapshot.read_seq`，因此能读到该 seqno 当时的值（含已被覆盖的旧版本）。
    ///
    /// 快照过期（早于回收下界且超过 `max_snapshot_age`）返回
    /// [`crate::Error::SnapshotTooOld`]；返回"更新的值"是最坏的失败模式，所以宁可报错。
    pub fn get_at(&self, snapshot: &ScanSnapshot, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        Counters::inc(&self.counters.gets);
        perf::total(|| {
            self.check_snapshot_age(snapshot)?;
            let (found, _) = self.lookup_inner_via(key, snapshot.read_seq, &|id, lv| {
                Ok(self.tables.get_ref(id, lv)?)
            })?;
            match found {
                None => Ok(None),
                Some(found) => self.resolve_found(found),
            }
        })
    }

    /// 该 key 当前最新版本的引用（GC 判活用，不解析 value 实体）。
    pub fn current_ref(&self, key: &[u8]) -> Result<Option<ValueRef>, Error> {
        Ok(self.lookup(key)?.map(|f| f.value_ref))
    }

    /// `old` 这个 vLog 引用在 GC 眼里的角色（DD-130）。
    ///
    /// 保留版本与 compaction 的保留规则一一对应：
    ///   - `seqno >= min_retained_seqno` 的全部版本；
    ///   - **全局最新**那一条（每个 key 至少留一条）；
    ///   - 水位视图可见的"锚点"（`seqno <= min` 的最大者）。
    ///
    /// 判活口径必须**严于等于** compaction 的保留口径，漏了锚点就会出现
    /// "SST 里留着版本、vLog 却被回收"的悬空引用。
    ///
    /// 但"不能回收"不等于"可以搬移"：GC 搬移的收尾是 `write_refs_direct`，
    /// 它把该值当成一次**新写**（新 seqno）回写，因此只有最新版本的引用能搬；
    /// 锚点/更老的版本一旦搬移就等于把老值复活成最新值（io_throttle 用例抓到）。
    /// 这类段只能整段跳过。
    fn ref_role(&self, key: &[u8], old: ValueRef) -> Result<RefRole, Error> {
        let min = self.retention_floor();
        // 先收集全部版本的 (seqno, ref)：同 key 版本数很少（水位兜底 1 条 + 活跃水位
        // 以上），一次收集不构成负担，换来"全局最新"判定的直白实现。
        let mut versions: Vec<(u64, ValueRef)> = Vec::new();
        // ① memtable + 冻结 imm（同 key 按 seqno 降序）。
        for m in self.mems.iter().chain(self.imm.iter()).map(|m| &**m) {
            for e in m.iter_from(key) {
                if e.user_key() != key {
                    break;
                }
                versions.push((e.seqno(), e.value_ref));
            }
        }
        // ② 各层 SST。
        for level in 0..=self.opts.levels.max_level {
            for f in self.version.files_at_level(level) {
                if key < f.smallest_key.as_slice() || key > f.largest_key.as_slice() {
                    continue;
                }
                let reader = self.tables.get(f.sst_id, level)?;
                for v in reader.versions(key)? {
                    versions.push((v.seqno, v.value_ref));
                }
            }
        }
        let newest_seq = versions.iter().map(|(s, _)| *s).max().unwrap_or(0);
        // 最新版本的引用：只有它能被 GC 搬移（搬移 = 以新 seqno 回写一次 put）。
        if let Some((_, r)) = versions.iter().find(|(s, _)| *s == newest_seq) {
            if *r == old && !old.is_tombstone() {
                return Ok(RefRole::Movable);
            }
        }
        // 水位视图的锚点：`seqno <= min` 的最大者（没有就与 newest 合并）。
        let anchor = versions
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| *s < min)
            .max()
            .unwrap_or(newest_seq);
        let live = versions
            .iter()
            .any(|(seq, r)| !r.is_tombstone() && *r == old && (*seq >= min || *seq == anchor));
        Ok(if live { RefRole::Pinned } else { RefRole::Dead })
    }

    /// 点查并**同时返回过期时刻**（DD-122）：`Some((value, Some(unix_ms)))`
    /// 表示该 key 带 TTL；`Some((value, None))` 表示永不过期；`None` 同 [`Self::get`]。
    ///
    /// 过期时刻是**写入时折算好的绝对值**，语义与 [`Self::get`] 相同：已过期的
    /// key 一律返回 `None`，不会把"过期的 at"交给调用方去判断。
    pub fn get_with_expiry(&self, key: &[u8]) -> ExpiryLookup {
        Counters::inc(&self.counters.gets);
        match self.lookup(key)? {
            None => Ok(None),
            Some(found) => self.resolve_found_with_expiry(found),
        }
    }

    /// 读路径的"定位"部分：按 memtable → L0（新→旧）→ L1..Ln 找到最新版本。
    ///
    /// 返回 [`Found`]（ref + 可能的内联字节），由调用方决定是否去 vLog 取实体。
    fn lookup(&self, key: &[u8]) -> Result<Option<Found>, Error> {
        let (found, levels_probed) = self.lookup_inner(key)?;
        // 07 篇 §9：点查探测层数的分布（中位数 ≤ 2 是 bloom 与层剪枝有效性的验收）
        self.counters.get_levels.record(levels_probed);
        Ok(found)
    }

    /// [`Self::lookup`] 的本体：额外返回"实际打开过文件的层数"。
    fn lookup_inner(&self, key: &[u8]) -> Result<(Option<Found>, u64), Error> {
        let read_seq = self.seqno.load(AtomicOrdering::Acquire);
        self.lookup_inner_via(key, read_seq, &|sst_id, level| {
            Ok(self.tables.get_ref(sst_id, level)?)
        })
    }

    /// [`Self::lookup_inner`] 的通用版：`read_seq` 是快照可见性上界（DD-130），
    /// SST 句柄由 `resolve` 提供。
    ///
    /// 点查传 `TableCache::get_ref`（热路径只借用快照里的 reader）；批量读传一张
    /// "本版本句柄表"，省掉每 key 每层的查找。
    fn lookup_inner_via<F, R>(
        &self,
        key: &[u8],
        read_seq: u64,
        resolve: &F,
    ) -> Result<(Option<Found>, u64), Error>
    where
        F: Fn(u64, u8) -> Result<R, Error>,
        R: std::ops::Deref<Target = SstReader>,
    {
        // ① memtable：只认 `seqno <= read_seq` 的版本。
        if let Some(e) = self.mems[shard_of_key(key, self.mems.len())].get_at(key, read_seq) {
            if perf::enabled() {
                perf::add(|p| p.memtable_hits += 1);
            }
            let found = if e.is_deletion() {
                None
            } else {
                Some(Found {
                    value_ref: e.value_ref,
                    inline: e.inline.map(|v| v.to_vec()),
                })
            };
            return Ok((found, 0));
        }
        // ①' 已冻结的 memtable（DD-125）：比 L0 新、比 `mem` 旧，按冻结顺序（新→旧）找。
        for m in &self.imm {
            if let Some(e) = m.get_at(key, read_seq) {
                if perf::enabled() {
                    perf::add(|p| p.imm_hits += 1);
                }
                let found = if e.is_deletion() {
                    None
                } else {
                    Some(Found {
                        value_ref: e.value_ref,
                        inline: e.inline.map(|v| v.to_vec()),
                    })
                };
                return Ok((found, 0));
            }
        }
        let mut probed = 0u64;
        // ② L0：新文件优先（DD-015 R2）。
        // M2：走 Version 的预排序索引 —— 旧实现每次 get 都
        // filter+collect+sort 再克隆 FileMeta，未命中读里占 ~28%（perf 实测，
        // 见 docs/plans/2026-12-09-extreme-perf-plan.md M2）。
        let mut touched_l0 = false;
        for &i in self.version.level_idx(0) {
            let f = self.version.file_at(i);
            if key < f.smallest_key.as_slice() || key > f.largest_key.as_slice() {
                continue; // key 区间裁剪，省一次文件打开
            }
            if !touched_l0 {
                touched_l0 = true;
                probed += 1;
            }
            if perf::enabled() {
                perf::add(|p| p.l0_files_probed += 1);
            }
            let r = resolve(f.sst_id, f.level)?;
            if let Some(v) = r.get_at(key, read_seq)? {
                let found = if v.value_ref.is_tombstone() {
                    None // R4：墓碑即终点
                } else {
                    Some(Found {
                        value_ref: v.value_ref,
                        inline: v.inline,
                    })
                };
                return Ok((found, probed));
            }
        }
        // ③ L1..Ln：层内文件按 smallest_key 升序且互不重叠（l_invariants），
        // 先二分定位"最后一个 smallest_key <= key"的文件，只查它；未命中直接去下一层。
        // 旧实现是整层线性扫 + 两次 slice 比较/file，miss 路径每层白跑一遍文件表。
        for level in 1..=self.opts.levels.max_level {
            let idxs = self.version.level_idx(level);
            if idxs.is_empty() {
                continue;
            }
            // 契约外（区间重叠）时的兜底：从候选位置向前多查几个，命中语义不变。
            let mut pos =
                idxs.partition_point(|&i| self.version.file_at(i).smallest_key.as_slice() <= key);
            let mut touched = false;
            while pos > 0 {
                pos -= 1;
                let f = self.version.file_at(idxs[pos]);
                if key > f.largest_key.as_slice() {
                    break; // 该文件结束于 key 之前，更早的文件同样不可能命中
                }
                if !touched {
                    touched = true;
                    probed += 1;
                }
                if perf::enabled() {
                    perf::add(|p| p.level_files_probed += 1);
                }
                let r = resolve(f.sst_id, f.level)?;
                if let Some(v) = r.get_at(key, read_seq)? {
                    let found = if v.value_ref.is_tombstone() {
                        None
                    } else {
                        Some(Found {
                            value_ref: v.value_ref,
                            inline: v.inline,
                        })
                    };
                    return Ok((found, probed));
                }
            }
        }
        Ok((None, probed))
    }

    /// 全量扫描：用 [`MergingIter`] 流式归并 memtable 与所有层。
    ///
    /// 来源顺序即新鲜度顺序（07 篇 §7）：memtable → L0（新→旧）→ L1..Ln（层内 seqno 降序）。
    /// 内存占用 = 来源数 × 单 block，与总数据量无关。
    ///
    /// # 一致性（12 篇 §2.1）
    ///
    /// **文件集合是时点的**（扫描开始时确定的那些 SST），但 **memtable 部分是活的**：
    /// 扫描过程中新写入的 key 可能出现在结果里（07 篇 §7.2 已披露的限制）。
    /// 需要严格一致的视图只能靠快照，而 v1 没有快照（DD-046）。
    ///
    /// 结果**物化**成 `Vec<KeyValue>` 返回（DD-056）：没有迭代器逃逸，
    /// 因此不存在"迭代器持有旧文件"的引用计数问题。
    /// 半开区间 `[lo, hi)` 的有序扫描（键升序）。
    ///
    /// 归并顺序本身就是键升序，因此 `hi` 一旦命中即可**提前结束**，
    /// 不会把整个键空间都读一遍（W3 范围扫描的吞吐就靠这一点）。
    pub fn scan_range(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        self.scan_inner(Some(lo), Some(hi))
    }

    /// 取"此刻"的扫描快照（版本 + memtable 身份 + 读序号）。
    fn snapshot_now(&self) -> ScanSnapshot {
        let read_seq = self.seqno.load(AtomicOrdering::Acquire);
        ScanSnapshot {
            version: Arc::clone(&self.version),
            mems: self.mems.clone(),
            imm: self.imm.clone(),
            read_seq,
            _pin: self.watermarks.pin(read_seq),
            expires_at: None,
            historical: false,
        }
    }

    /// 快照存活期校验（DD-130）：超过 `max_snapshot_age` 后任何快照读都返回 14。
    ///
    /// 内部 `snapshot_now` 的 `expires_at` 恒为 `None`，因此普通读写不受影响。
    /// 历史快照还要复核回收下界（见 [`ScanSnapshot::historical`]）。
    fn check_snapshot_age(&self, snap: &ScanSnapshot) -> Result<(), Error> {
        if let Some(exp) = snap.expires_at {
            if self.opts.now_ms() > exp {
                return Err(Error::SnapshotTooOld(format!(
                    "快照已超过 max_snapshot_age（过期时刻 {exp}）"
                )));
            }
        }
        if snap.historical {
            let floor = self.reclaim_floor.load(AtomicOrdering::Relaxed);
            if snap.read_seq < floor {
                return Err(Error::SnapshotTooOld(format!(
                    "快照 seqno {} 已被回收（下界 {floor}）",
                    snap.read_seq
                )));
            }
        }
        Ok(())
    }

    /// 取指定 seqno 的历史快照（DD-130）。
    ///
    /// - `seqno >= 当前` ⇒ 取当前（没有任何新数据）；
    /// - `seqno < reclaim_floor` ⇒ 其版本可能已被回收，返回 `SNAPSHOT_TOO_OLD`(14)；
    /// - `snapshot_enabled=false` ⇒ 只接受"当前"，更旧的一律 14。
    fn snapshot_at(&self, seqno: u64) -> Result<ScanSnapshot, Error> {
        let now = self.seqno.load(AtomicOrdering::Acquire);
        let read_seq = seqno.min(now);
        if read_seq < now {
            if !self.opts.snapshot_enabled {
                return Err(Error::SnapshotTooOld(format!(
                    "snapshot_enabled=false：只允许当前快照（请求 {seqno}，当前 {now}）"
                )));
            }
            let floor = self.reclaim_floor.load(AtomicOrdering::Relaxed);
            if read_seq < floor {
                return Err(Error::SnapshotTooOld(format!(
                    "seqno {read_seq} 早于回收下界 {floor}，历史版本可能已被丢弃"
                )));
            }
        }
        Ok(ScanSnapshot {
            version: Arc::clone(&self.version),
            mems: self.mems.clone(),
            imm: self.imm.clone(),
            read_seq,
            _pin: self.watermarks.pin(read_seq),
            expires_at: self
                .opts
                .max_snapshot_age
                .map(|age| self.opts.now_ms().saturating_add(age)),
            historical: read_seq < now,
        })
    }

    /// 最小保留水位（DD-130）：min(活跃快照/watch 的水位, 当前 seqno)。
    ///
    /// 没有读者时等于当前 seqno ⇒ `snapshot_at(seqno)` 仍合法（回收下界不能越过
    /// 当前 seqno），但**保留版本的下界**必须用 [`Self::retention_floor`]。
    fn min_retained_seqno(&self) -> u64 {
        self.watermarks.min().unwrap_or(self.seqno.load(AtomicOrdering::Acquire)).min(self.seqno.load(AtomicOrdering::Acquire))
    }

    /// 写侧必须保留的版本下界（`seqno >= floor` 全部保留，另加一条锚点）。
    ///
    /// 没有读者时是 `seqno + 1`（比所有已写版本都大）⇒ 只留最新版本一条，
    /// 与 v1 的空间放大持平。不能直接用 [`Self::min_retained_seqno`]：无读者时它
    /// 等于 `seqno`，会把"最新之外的所有版本"都当成锚点钉住，compaction 不回收、
    /// vLog GC 也无从下手（io_throttle / cost_model 用例各抓到一次）。
    fn retention_floor(&self) -> u64 {
        self.watermarks.min().unwrap_or(self.seqno.load(AtomicOrdering::Acquire) + 1)
    }

    fn scan_inner(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Result<Vec<KeyValue>, Error> {
        Ok(self
            .scan_page(&self.snapshot_now(), lo, None, hi, None, false)?
            .0)
    }

    /// 建一个变更订阅（M5，DD-110）。注册表本身线程安全，因此读锁足够。
    fn subscription(
        &self,
        buffer: usize,
        include_values: bool,
        prefix: Option<&[u8]>,
    ) -> crate::Subscription {
        self.watchers.subscribe(buffer, include_values, prefix)
    }

    /// 建一个带历史补齐的变更游标（DD-131，`DB::watch`）。
    ///
    /// 顺序：先注册实时订阅（不漏后续写）→ 扫描 `(since, now]` 净变更 → 返回。
    /// `since == u64::MAX` 或大于当前 seqno 视为"只看新写"。
    fn watch(
        &self,
        since_seqno: u64,
        buffer: usize,
        include_values: bool,
    ) -> Result<Watcher, Error> {
        // 1) 先订阅：扫描窗口期间的写也会进队列（之后按 up_to_seqno 去重）。
        let sub = self.watchers.subscribe(buffer, include_values, None);
        let now = self.seqno.load(AtomicOrdering::Acquire);
        let since = if since_seqno == u64::MAX || since_seqno > now {
            now
        } else {
            since_seqno
        };
        // 2) 过旧检查：窗口内的墓碑可能已因"更深的旧版本早被回收"而丢失。
        let floor = self.reclaim_floor.load(AtomicOrdering::Relaxed);
        if since < floor {
            return Err(Error::SeqnoTooOld(format!(
                "watch 起始 seqno {since} 早于回收下界 {floor}，窗口内历史版本可能已被丢弃"
            )));
        }
        // 3) 窗口补齐。
        let (pending, up_to) = self.watch_catchup(since, now)?;
        let pin = self.watermarks.pin(since);
        self.watcher_pins.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Watcher::new(
            sub,
            Arc::clone(&self.watermarks),
            pin,
            since,
            up_to,
            pending,
            Arc::clone(&self.watcher_pins),
        ))
    }

    /// 扫描 `(since, now]` 的净变更：同 key 取窗口内最大版本；墓碑 ⇒ `Delete`。
    ///
    /// 只读"当前文件集合 + seqno 过滤"，因此**不依赖历史版本保留**（除墓碑判定，
    /// 见 `watch` 的回收下界检查）。返回 `(补齐批次, up_to=now)`，批次里 `value`
    /// 恒为 `None`（只给 key + 增删）。
    fn watch_catchup(
        &self,
        since: u64,
        now: u64,
    ) -> Result<(VecDeque<Arc<ChangeBatch>>, u64), Error> {
        if now <= since {
            return Ok((VecDeque::new(), now));
        }
        let snap = self.snapshot_now();
        let ssts = self.scan_ssts(&snap, None, None, None)?;
        let mut it = MergingIter::new(None, ssts);
        for m in &snap.mems {
            it.add_mem(m.iter());
        }
        for m in &snap.imm {
            it.add_mem(m.iter());
        }
        it.set_read_seq(Some(now));
        // 墓碑也要吐出来（否则"窗口内被删掉的 key"会从补齐里消失）。
        it.set_emit_tombstones(true);
        let mut buf = RowBuf::default();
        let mut out: Vec<Change> = Vec::new();
        let mut scanned: u64 = 0;
        while let Some(row) = it.next_row(&mut buf)? {
            let seq = it.last_seqno();
            if seq <= since {
                continue;
            }
            scanned += row.key.len() as u64 + 16;
            if scanned > self.opts.watch_max_catchup_bytes {
                return Err(Error::SeqnoTooOld(format!(
                    "watch 补齐窗口超过 {} 字节上限（up_to={now}）",
                    self.opts.watch_max_catchup_bytes
                )));
            }
            let kind = if row.value_ref.is_tombstone() {
                ChangeKind::Delete
            } else {
                ChangeKind::Put
            };
            out.push(Change {
                key: row.key.to_vec(),
                kind,
                value: None,
                seqno: seq,
            });
        }
        if out.is_empty() {
            return Ok((VecDeque::new(), now));
        }
        let mut q = VecDeque::new();
        q.push_back(Arc::new(ChangeBatch {
            seqno: now,
            up_to_seqno: now,
            changes: out,
        }));
        Ok((q, now))
    }

    /// 分页扫描：`lo` 含、`after` **不含**、`hi` 不含；`limit=None` 表示不限。
    ///
    /// 返回 `(rows, has_more)`。`has_more=true` 表示"还有至少一行没取"，
    /// 供 [`ScanCursor`] 判断是否该继续。
    ///
    /// 为什么把它做成"有界一次扫"而不是"返回一个逃逸的迭代器"：迭代器会借用
    /// memtable（`SkipIter<'a>`），而游标要能独立于锁存活 ⇒ 只能让游标持有
    /// `(lo, hi, after)` 并在每批重新定位。代价是每批一次 O(log n) 定位，
    /// 收益是**批与批之间不持锁**（长扫描不再阻塞写）。
    fn scan_page(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: Option<usize>,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        Counters::inc(&self.counters.scans);
        self.check_snapshot_age(snap)?;
        // 续扫起点：`after`（不含）优先于 `lo`（含）—— 游标续扫时 after 恒 ≥ lo。
        let start = after.or(lo);
        let ssts = self.scan_ssts(snap, lo, after, hi)?;
        // memtable 用 `iter_from(start)` 直接定位（`SkipIter` 构造后无法原位 seek），
        // SST 侧用 `MergingIter::seek(start)`。
        let mut it = MergingIter::new(None, ssts);
        for m in &snap.mems {
            it.add_mem(match start {
                Some(s) => m.iter_from(s),
                None => m.iter(),
            });
        }
        if let Some(s) = start {
            it.seek(s)?;
        }
        // 已冻结的 memtable 参与归并（DD-125）：`snap.imm` 已按新→旧排列，
        // 逐个插到 L0 之前，保证同键时更新的来源先赢。
        for m in &snap.imm {
            it.add_mem(match start {
                Some(s) => m.iter_from(s),
                None => m.iter(),
            });
        }
        it.set_read_seq(Some(snap.read_seq));
        it.set_key_only(key_only);
        // 物化 API 也走归并行（`next_row`）：值只往输出里落**一次**
        // （`next_entry` 会先在 `RowBuf` 装一遍、再拷进结果集，等于每行多一次 memcpy）。
        let mut buf = RowBuf::default();
        let mut value = Vec::new();
        let mut stage = Vec::new();
        let mut out = Vec::new();
        let mut has_more = false;
        while let Some(row) = it.next_row(&mut buf)? {
            if let Some(h) = hi {
                if row.key >= h {
                    break; // 键升序 ⇒ 后续都不在区间内
                }
            }
            if let Some(l) = lo {
                if row.key < l {
                    continue;
                }
            }
            if let Some(a) = after {
                if row.key <= a {
                    continue; // 上一批已经返回过
                }
            }
            // 满一批就先停下，并标记"还有下一行"（游标据此续扫）。
            if let Some(n) = limit {
                if out.len() >= n {
                    has_more = true;
                    break;
                }
            }
            // TTL 过期的行按 `get` 同一口径丢弃（DD-095）。
            value.clear();
            if self
                .row_payload_into(&row, &mut value, &mut stage, key_only)?
                .is_none()
            {
                continue;
            }
            // `mem::take` 把缓冲的所有权交给结果集（空 Vec 不分配，下一行重新按需扩容）。
            out.push((row.key.to_vec(), std::mem::take(&mut value)));
        }
        Ok((out, has_more))
    }

    /// 正向扫描的公共循环；行按 `[klen][vlen][key][value]` 帧**直写** `out`。
    ///
    /// 语义与 [`Self::scan_page`] 一致（`lo` 含、`after` 不含、`hi` 不含），
    /// 返回 `(行数, has_more)`。`last_key` 非空时记下**最后一行**的 key（游标续扫用），
    /// 避免调用方为了一个 key 再解析一遍整批输出缓冲。
    fn scan_rows(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: Option<usize>,
        key_only: bool,
        with_expiry: bool,
        out: &mut Vec<u8>,
        mut last_key: Option<&mut Vec<u8>>,
    ) -> Result<(usize, bool), Error> {
        Counters::inc(&self.counters.scans);
        self.check_snapshot_age(snap)?;
        // 续扫起点：`after`（不含）优先于 `lo`（含）—— 游标续扫时 after 恒 ≥ lo。
        let start = after.or(lo);
        let ssts = self.scan_ssts(snap, lo, after, hi)?;
        // memtable 用 `iter_from(start)` 直接定位（`SkipIter` 构造后无法原位 seek），
        // SST 侧用 `MergingIter::seek(start)`。
        let mut it = MergingIter::new(None, ssts);
        for m in &snap.mems {
            it.add_mem(match start {
                Some(s) => m.iter_from(s),
                None => m.iter(),
            });
        }
        if let Some(s) = start {
            it.seek(s)?;
        }
        // 已冻结的 memtable 参与归并（DD-125），见 `scan_page` 的说明。
        for m in &snap.imm {
            it.add_mem(match start {
                Some(s) => m.iter_from(s),
                None => m.iter(),
            });
        }
        it.set_read_seq(Some(snap.read_seq));
        it.set_key_only(key_only);
        let mut buf = RowBuf::default();
        let mut stage = Vec::new();
        let mut count = 0usize;
        let mut has_more = false;
        while let Some(row) = it.next_row(&mut buf)? {
            if let Some(h) = hi {
                if row.key >= h {
                    break; // 键升序 ⇒ 后续都不在区间内
                }
            }
            if let Some(l) = lo {
                if row.key < l {
                    continue;
                }
            }
            if let Some(a) = after {
                if row.key <= a {
                    continue; // 上一批已经返回过
                }
            }
            // 满一批就先停下，并标记"还有下一行"（游标据此续扫）。
            if let Some(n) = limit {
                if count >= n {
                    has_more = true;
                    break;
                }
            }
            // TTL 过期的行按 `get` 同一口径丢弃（DD-095）。
            let emitted = if with_expiry {
                self.emit_row_v2(out, &row, &mut stage, key_only)?
            } else {
                self.emit_row(out, &row, &mut stage)?
            };
            if emitted {
                count += 1;
                if let Some(l) = last_key.as_deref_mut() {
                    l.clear();
                    l.extend_from_slice(row.key);
                }
            }
        }
        Ok((count, has_more))
    }

    /// 把一行按 C ABI 批量帧写进 `out`（v1 帧：`[klen][vlen][key][value]`）；
    /// 返回 `false` 表示该行被 TTL 过滤。
    fn emit_row(
        &self,
        out: &mut Vec<u8>,
        row: &Row<'_>,
        stage: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        // 值**直接**写进输出缓冲：vLog 值一次 `get_into`，内联值一次拷贝，
        // 中间不再有 `RowBuf.value` 那次中转（4KB 值下每行省 4KB memcpy）。
        let start = out.len();
        out.extend_from_slice(&[0u8; 8]); // klen/vlen 占位
        out.extend_from_slice(row.key);
        if self.row_payload_into(row, out, stage, false)?.is_none() {
            out.truncate(start); // 过期行整行回滚
            return Ok(false);
        }
        let vlen = (out.len() - start - 8 - row.key.len()) as u32;
        out[start..start + 4].copy_from_slice(&(row.key.len() as u32).to_le_bytes());
        out[start + 4..start + 8].copy_from_slice(&vlen.to_le_bytes());
        Ok(true)
    }

    /// v2 帧（DD-122）：`[u32 klen][u32 vlen][u64 expires_at][key][value]`。
    ///
    /// - `expires_at = 0`：该 key 无 TTL（unix 毫秒 0 不可能成为有效过期时刻）；
    /// - `key_only = true`：不写值体（`vlen = 0`），但 TTL 判定照做，`expires_at` 仍然有效。
    fn emit_row_v2(
        &self,
        out: &mut Vec<u8>,
        row: &Row<'_>,
        stage: &mut Vec<u8>,
        key_only: bool,
    ) -> Result<bool, Error> {
        let start = out.len();
        out.extend_from_slice(&[0u8; 16]); // klen/vlen/expires 占位
        out.extend_from_slice(row.key);
        let expires_at = match self.row_payload_into(row, out, stage, key_only)? {
            Some(t) => t.unwrap_or(0),
            None => {
                out.truncate(start);
                return Ok(false);
            }
        };
        let vlen = (out.len() - start - 16 - row.key.len()) as u32;
        out[start..start + 4].copy_from_slice(&(row.key.len() as u32).to_le_bytes());
        out[start + 4..start + 8].copy_from_slice(&vlen.to_le_bytes());
        out[start + 8..start + 16].copy_from_slice(&expires_at.to_le_bytes());
        Ok(true)
    }

    /// 正向扫描的来源收集：按新鲜度排序 + 按 key range 剪枝（DD-076）。
    fn scan_ssts(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
    ) -> Result<Vec<Arc<SstReader>>, Error> {
        // 1) 先按新鲜度收集 SST 句柄
        let mut ordered: Vec<FileMeta> = snap.version.l0_sorted().into_iter().cloned().collect();
        for level in 1..=self.opts.levels.max_level {
            let mut files: Vec<FileMeta> = snap
                .version
                .files_at_level(level)
                .into_iter()
                .cloned()
                .collect();
            files.sort_by_key(|f| std::cmp::Reverse(f.seqno_max));
            ordered.extend(files);
        }
        // 1.5) **按 key range 剪枝**（DD-076）：范围扫描只打开与 `[lo, hi)` 相交的文件。
        //
        // 不做这一步的话，即使下面 seek 了，也要对**每个**文件各做一次二分 —— 1M 键、
        // 250 个 SST 时仍是 O(文件数) 的固定开销。
        //
        // 比较用**内部 key**（user_key ‖ 9B tag）与 user key 的字面比较，方向保守：
        // - `largest_key < lo` ⇒ 该文件的 user key 全 < lo，可跳过；
        // - `smallest_key > hi` ⇒ 该文件的 user key 全 ≥ hi（`[lo,hi)` 右开），可跳过。
        if lo.is_some() || hi.is_some() || after.is_some() {
            ordered.retain(|f| {
                // 游标续扫：文件的最大 key 都 ≤ after ⇒ 整文件已扫过。
                if let Some(a) = after {
                    if f.largest_key.as_slice() <= a {
                        return false;
                    }
                }
                if let Some(l) = lo {
                    if f.largest_key.as_slice() < l {
                        return false;
                    }
                }
                if let Some(h) = hi {
                    if f.smallest_key.as_slice() > h {
                        return false;
                    }
                }
                true
            });
        }
        let mut ssts: Vec<Arc<SstReader>> = Vec::with_capacity(ordered.len());
        for f in ordered {
            // 用**快照版本里的层号**查表缓存：compaction 可能已经把该文件从活版本
            // 摘掉（延迟删除期间仍在磁盘上），此时不能走活版本的 `file()`（DD-108）。
            ssts.push(self.tables.get(f.sst_id, f.level)?);
        }
        Ok(ssts)
    }

    /// 解析一行的值并写入 `value`；返回 `None` 表示该行已过期。
    ///
    /// `Some(at)`：值体已（或按 `key_only` 故意未）写入，`at` 为绝对过期时刻。
    /// `key_only = true` 时**不复制值体**；唯一的额外读是 TTL 值在 vLog 里时
    /// 读一次以判定过期（内联 TTL 已在迭代器里解出 8B 前缀）。
    fn row_payload_into(
        &self,
        row: &Row<'_>,
        value: &mut Vec<u8>,
        stage: &mut Vec<u8>,
        key_only: bool,
    ) -> Result<Option<Option<u64>>, Error> {
        if !row.value_ref.is_expire() {
            if key_only {
                return Ok(Some(None));
            }
            return match row.value {
                Some(inline) => {
                    value.extend_from_slice(inline);
                    Ok(Some(None))
                }
                None => Ok(self
                    .append_ref_value(row.value_ref, value, stage)?
                    .then_some(None)),
            };
        }
        let now = self.opts.now_ms();
        if key_only {
            if let Some(at) = row.expires_at {
                return Ok((now < at).then_some(Some(at)));
            }
            if row.value.is_some() {
                // 内联 TTL 但前缀不足 8B：按损坏处理，等价于过期。
                return Ok(None);
            }
            // vLog TTL：必须读一次（DD-123 已披露该例外）。
            stage.clear();
            self.vlog_reader
                .get_into(
                    row.value_ref.seg_id(),
                    row.value_ref.offset(),
                    row.value_ref.len(),
                    stage,
                )
                .map_err(|e| map_vlog_error(e, row.value_ref))?;
            let Some(at) = expire_of(stage) else {
                return Ok(None);
            };
            return Ok((now < at).then_some(Some(at)));
        }
        // 普通模式：`row.value` 是完整内联值（含 8B 前缀）或值在 vLog。
        let Some(inline) = row.value else {
            stage.clear();
            self.vlog_reader
                .get_into(
                    row.value_ref.seg_id(),
                    row.value_ref.offset(),
                    row.value_ref.len(),
                    stage,
                )
                .map_err(|e| map_vlog_error(e, row.value_ref))?;
            let Some(at) = expire_of(stage) else {
                return Ok(None);
            };
            if now >= at {
                return Ok(None);
            }
            value.extend_from_slice(&stage[EXPIRY_PREFIX..]);
            return Ok(Some(Some(at)));
        };
        let Some(at) = expire_of(inline) else {
            return Ok(None);
        };
        if now >= at {
            return Ok(None);
        }
        value.extend_from_slice(&inline[EXPIRY_PREFIX..]);
        Ok(Some(Some(at)))
    }

    /// 把 vLog 引用的值追加进 `value`；`stage` 只为"带 TTL 的 vLog 值"做去前缀中转。
    fn append_ref_value(
        &self,
        r: ValueRef,
        value: &mut Vec<u8>,
        stage: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        if r.kind() == RefKind::Delete {
            return Ok(false);
        }
        if r.is_expire() {
            stage.clear();
            self.vlog_reader
                .get_into(r.seg_id(), r.offset(), r.len(), stage)
                .map_err(|e| map_vlog_error(e, r))?;
            match ttl_body(stage, self.opts.now_ms()) {
                Some(body) => {
                    value.extend_from_slice(body);
                    Ok(true)
                }
                None => Ok(false),
            }
        } else {
            self.vlog_reader
                .get_into(r.seg_id(), r.offset(), r.len(), value)
                .map_err(|e| map_vlog_error(e, r))?;
            Ok(true)
        }
    }

    /// 反向流式扫描（M3）：语义见 [`Self::scan_page_rev`]，返回 `(行数, has_more)`。
    fn scan_rows_rev(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: Option<usize>,
        key_only: bool,
        with_expiry: bool,
        out: &mut Vec<u8>,
        mut last_key: Option<&mut Vec<u8>>,
    ) -> Result<(usize, bool), Error> {
        Counters::inc(&self.counters.scans);
        self.check_snapshot_age(snap)?;
        let upper = before.or(hi);
        let ssts = self.scan_ssts_rev(snap, lo, before, hi)?;
        // 归并（降序）。memtable 反向迭代器在构造时定位，SST 用 `seek_before`。
        let mut it = MergingIterRev::new(None, ssts);
        for m in &snap.mems {
            it.add_mem(match upper {
                Some(u) => m.iter_before(u),
                None => m.iter_rev(),
            });
        }
        it.seek_before(upper)?;
        // 已冻结的 memtable 参与归并（DD-125），顺序同正向：新→旧。
        for m in &snap.imm {
            it.add_mem(match upper {
                Some(u) => m.iter_before(u),
                None => m.iter_rev(),
            });
        }
        it.set_read_seq(Some(snap.read_seq));
        it.set_key_only(key_only);
        let mut buf = RowBuf::default();
        let mut stage = Vec::new();
        let mut count = 0usize;
        let mut has_more = false;
        while let Some(row) = it.next_row(&mut buf)? {
            // 键降序 ⇒ 一旦 < lo 就可以整体结束。
            if let Some(l) = lo {
                if row.key < l {
                    break;
                }
            }
            // 防御：`seek_before` 已保证严格小于 `before`，这里兜住 `hi` 边界。
            if let Some(u) = upper {
                if row.key >= u {
                    continue;
                }
            }
            if let Some(n) = limit {
                if count >= n {
                    has_more = true;
                    break;
                }
            }
            let emitted = if with_expiry {
                self.emit_row_v2(out, &row, &mut stage, key_only)?
            } else {
                self.emit_row(out, &row, &mut stage)?
            };
            if emitted {
                count += 1;
                if let Some(l) = last_key.as_deref_mut() {
                    l.clear();
                    l.extend_from_slice(row.key);
                }
            }
        }
        Ok((count, has_more))
    }

    /// 反向扫描的来源收集：按新鲜度排序 + 按 key range 剪枝。
    fn scan_ssts_rev(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
    ) -> Result<Vec<Arc<SstReader>>, Error> {
        let upper = before.or(hi);
        // 1) 按新鲜度收集 SST 句柄（顺序与正向完全一致）。
        let mut ordered: Vec<FileMeta> = snap.version.l0_sorted().into_iter().cloned().collect();
        for level in 1..=self.opts.levels.max_level {
            let mut files: Vec<FileMeta> = snap
                .version
                .files_at_level(level)
                .into_iter()
                .cloned()
                .collect();
            files.sort_by_key(|f| std::cmp::Reverse(f.seqno_max));
            ordered.extend(files);
        }
        // 2) 范围剪枝：反向的续扫上界用 `smallest_key >= upper` 剪掉整文件。
        if lo.is_some() || hi.is_some() || before.is_some() {
            ordered.retain(|f| {
                if let Some(u) = upper {
                    if f.smallest_key.as_slice() >= u {
                        return false;
                    }
                }
                if let Some(l) = lo {
                    if f.largest_key.as_slice() < l {
                        return false;
                    }
                }
                true
            });
        }
        let mut ssts: Vec<Arc<SstReader>> = Vec::with_capacity(ordered.len());
        for f in ordered {
            // 同正向：用快照版本的层号，文件可能已被 compaction 从活版本摘掉（DD-108）。
            ssts.push(self.tables.get(f.sst_id, f.level)?);
        }
        Ok(ssts)
    }

    /// 反向分页扫描（M3）：按键**降序**，`hi` 不含（区间上界）、`before` **不含**
    /// （续扫上界，语义上是"只取 `< before`"）、`lo` 含。
    ///
    /// 返回 `(rows, has_more)`；`rows` 内部仍是降序。`before` 优先于 `hi`
    /// （游标续扫时 `before` 恒 ≤ `hi`，取更紧的那个由调用方保证）。
    fn scan_page_rev(
        &self,
        snap: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: Option<usize>,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        Counters::inc(&self.counters.scans);
        self.check_snapshot_age(snap)?;
        let upper = before.or(hi);
        let ssts = self.scan_ssts_rev(snap, lo, before, hi)?;
        // 归并（降序）。memtable 反向迭代器在构造时定位，SST 用 `seek_before`。
        let mut it = MergingIterRev::new(None, ssts);
        for m in &snap.mems {
            it.add_mem(match upper {
                Some(u) => m.iter_before(u),
                None => m.iter_rev(),
            });
        }
        it.seek_before(upper)?;
        // 已冻结的 memtable 参与归并（DD-125），顺序同正向：新→旧。
        for m in &snap.imm {
            it.add_mem(match upper {
                Some(u) => m.iter_before(u),
                None => m.iter_rev(),
            });
        }
        it.set_read_seq(Some(snap.read_seq));
        it.set_key_only(key_only);
        let mut buf = RowBuf::default();
        let mut value = Vec::new();
        let mut stage = Vec::new();
        let mut out = Vec::new();
        let mut has_more = false;
        while let Some(row) = it.next_row(&mut buf)? {
            // 键降序 ⇒ 一旦 < lo 就可以整体结束。
            if let Some(l) = lo {
                if row.key < l {
                    break;
                }
            }
            // 防御：`seek_before` 已保证严格小于 `before`，这里兜住 `hi` 边界。
            if let Some(u) = upper {
                if row.key >= u {
                    continue;
                }
            }
            if let Some(n) = limit {
                if out.len() >= n {
                    has_more = true;
                    break;
                }
            }
            value.clear();
            if self
                .row_payload_into(&row, &mut value, &mut stage, key_only)?
                .is_none()
            {
                continue;
            }
            out.push((row.key.to_vec(), std::mem::take(&mut value)));
        }
        Ok((out, has_more))
    }

    // ------------------------------------------------------------------
    // 维护
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // 备份 / 恢复（M2，DD-106）
    // ------------------------------------------------------------------

    /// 目录式备份：`dst/ebony-<seqno>/`，可直接 `DB::open` 打开。
    ///
    /// 全程持写锁（备份点之后没有写），先 `flush` 保证 WAL 里没有"只存在于
    /// memtable"的数据。
    pub fn backup_to(&mut self, dst: &Path) -> Result<crate::backup::BackupReport, Error> {
        self.ensure_writable("backup")?;
        self.flush()?;
        crate::backup::write_dir_backup(
            &*self.io,
            &self.opts.dir,
            self.manifest.number(),
            &self.version,
            self.seqno.load(AtomicOrdering::Acquire),
            dst,
        )
    }

    /// 流式备份：`EBONY-BACKUP v1` 容器写到 `w`。
    pub fn backup_to_writer(
        &mut self,
        w: &mut dyn std::io::Write,
    ) -> Result<crate::backup::BackupReport, Error> {
        self.ensure_writable("backup")?;
        self.flush()?;
        crate::backup::write_stream_backup(
            &*self.io,
            &self.opts.dir,
            self.manifest.number(),
            &self.version,
            self.seqno.load(AtomicOrdering::Acquire),
            w,
        )
    }

    /// 把当前 memtable 落成 L0 SST 并提交 manifest（**全程持写锁**，维护路径用）。
    ///
    /// 写路径的门面走 `flush_prepare → 锁外 flush_run → flush_commit`，在 SST
    /// 落盘期间释放写锁，读者不被阻塞（DD-125）。见 [`Self::flush_prepare`]。
    pub fn flush(&mut self) -> Result<(), Error> {
        loop {
            let Some(task) = self.flush_prepare()? else {
                break;
            };
            match Self::flush_run(&task) {
                Ok(info) => self.flush_commit(task, info)?,
                Err(e) => {
                    self.flush_rollback(task);
                    return Err(e);
                }
            }
        }
        // 只落 memtable，**不**在这里 compaction（DD-127）：L0 的整理归 DB 层
        // ——有后台 worker 就交给它，没有就由 `DB::flush` / `relieve` 同步兜底。
        // 维护路径（compact_range / drop_range / backup / close）各自决定要不要压。
        Ok(())
    }

    /// 现在是否**必须**做一次 flush（容量或 WAL 水位；`imm` 非空表示上次失败
    /// 回滚的残块也要补落盘）。
    ///
    /// 写路径的 `relieve` 与后台 flush worker 共用这一条判据：worker 每轮都要
    /// 重新判定，否则会在 memtable 未满时也反复冻结（S5）。
    fn flush_needed(&self) -> bool {
        let wal_hot = !self.opts.in_memory && self.wal_hot();
        !self.imm.is_empty()
            || (self.mems.iter().any(|m| !m.is_empty())
                && (self.active_mem_bytes() >= self.opts.write_buffer_bytes || wal_hot))
    }

    /// 快路径泄压判定（无锁）：WAL 热提示读原子镜像，不抢 WAL 锁。
    ///
    /// 容量比较用分片 `size_hint` 粗口径（8KB 粒度），并且只在绝对必要时才扫
    /// `is_empty`：原式 `any(!empty) && size >= buffer` 在 `size >= buffer` 时
    /// 必然已有非空分片，因此常规路径完全不碰 `count`（写入方每 op 更新的共享行）。
    fn flush_needed_fast(&self) -> bool {
        if !self.imm.is_empty() {
            return true;
        }
        if self.active_mem_bytes_approx() >= self.opts.write_buffer_bytes {
            return true;
        }
        let wal_hot = !self.opts.in_memory && self.wal_hot_hint.load(AtomicOrdering::Acquire);
        wal_hot && self.mems.iter().any(|m| !m.is_empty())
    }

    /// 持有 WAL 锁、偏移变化后刷新快路径热提示。
    fn note_wal_offset(&self, wal: &WalWriter) {
        self.note_wal_hot(wal.offset(), wal.limit());
    }

    /// 按（锁内取出的）WAL 偏移/上限刷新快路径热提示；仅在状态翻转时写共享原子。
    #[inline]
    fn note_wal_hot(&self, offset: u64, limit: u64) {
        let hot = offset * 10 >= limit * 9;
        // 仅状态翻转时写共享原子：热提示几乎恒为 false，逐 op store 会让所有
        // 线程读它的缓存行反复失效。
        if self
            .wal_hot_hint
            .load(AtomicOrdering::Relaxed)
            != hot
        {
            self.wal_hot_hint.store(hot, AtomicOrdering::Release);
        }
    }

    /// 冻结 memtable：摘到 `imm`、装一个空的新 memtable，并备好 flush 所需参数。
    ///
    /// 返回 `None` 表示没有要 flush 的数据。**必须在写锁内调用**。
    fn flush_prepare(&mut self) -> Result<Option<FlushTask>, Error> {
        self.ensure_writable("flush")?;
        self.reap_pending_sst_deletes();
        // 挑一个 memtable 冻结：优先当前 memtable（最新），`mem` 为空时再取 `imm`
        // 里最旧的那一个 —— 后者只在 flush 失败回滚后出现（见 [`Self::flush_rollback`]）。
        // **必须先清旧再清新**：`imm` 里更旧的仍未落盘时不能轮转 WAL。
        let (frozen, from_active) = if self.opts.write_memtables > 1 {
            // P2 多分片：把所有非空的活跃分片一起冻结进 `imm`（同一波次），
            // 然后按 FIFO 取最旧的一块落盘；后续 prepare 会把同波次的其余块
            // 逐块消费掉，WAL 轮转判据要求全部分片都为空。
            let log_number = self.wal_lock().log_number();
            for m in self.mems.iter_mut() {
                if !m.is_empty() {
                    let frozen = std::mem::replace(
                        m,
                        Arc::new(MemTable::with_alloc_limit(
                            log_number,
                            self.opts.arena_limit_bytes,
                        )),
                    );
                    self.imm.insert(0, frozen);
                }
            }
            if let Some(oldest) = self.imm.pop() {
                (oldest, false)
            } else {
                return Ok(None);
            }
        } else if !self.mems[0].is_empty() {
            let log_number = self.wal_lock().log_number();
            let frozen = std::mem::replace(
                &mut self.mems[0],
                Arc::new(MemTable::with_alloc_limit(
                    log_number,
                    self.opts.arena_limit_bytes,
                )),
            );
            self.imm.insert(0, Arc::clone(&frozen));
            (frozen, true)
        } else if let Some(oldest) = self.imm.pop() {
            (oldest, false)
        } else {
            return Ok(None);
        };
        // **SST 里的 ref 必须指向已落盘的 vLog 数据**（DD-074）。
        //
        // 每批写只在 `sync_writes=true` 时 fsync vLog，所以这里必须补一次：
        // 否则 SST（已 fsync + 已提交 manifest）会引用只存在于页缓存的 vLog 位置，
        // 崩溃后段文件比 ref 指向的偏移更短 ⇒ 不是"丢尾部"而是**读出错值/无法打开**，
        // 违反 11 篇 §4「契约内可丢，但绝不出现错值或无法启动」。
        // 无新数据时 `sync` 是空操作，代价可忽略。
        //
        // `flush_sync=false` 跳过：SST 与 manifest 都还没落盘，这些 ref 也不会
        // 被任何**已提交**的结构引用；checkpoint 会在提交 manifest 之前补 vLog sync。
        if self.opts.flush_sync {
            self.sync_vlog()?;
        }
        // 号在 prepare 就**真正占用**：后台 compaction 可能同时在跑，两边都读
        // `version.next_sst_id` 会撞号（DD-127）。
        let sst_id = self.alloc_sst_id();
        let (comp, comp_level) = self.opts.compression_for(0);
        let wopts = SstWriteOptions {
            block_bytes: self.opts.block_bytes,
            bloom_bits_per_key: self.opts.bloom_bits_for(0),
            level: 0,
            compression: comp,
            compression_level: comp_level,
            sync: self.opts.flush_sync,
        };
        // 段元数据在冻结时刻快照：这是**已 fsync** 的可信状态；flush 期间新滚出
        // 的段不在快照里，而它们的 ref 也不在本次 SST 中（在新 memtable 里）。
        let segments = self.vlog_writer.segments();
        Ok(Some(FlushTask {
            mem: frozen,
            from_active,
            sst_id,
            wopts,
            io: Arc::clone(&self.io),
            dir: self.opts.dir.clone(),
            segments,
            _vlog_read: VlogReadGuard::new(&self.vlog_readers),
            min_seqno: self.retention_floor(),
            extra_old: 1,
        }))
    }

    /// **锁外**执行：把冻结的 memtable 写成 SST（最长的 IO 不持写锁）。
    fn flush_run(task: &FlushTask) -> Result<SstInfo, Error> {
        flush_memtable(
            &*task.io,
            &task.dir,
            &task.mem,
            task.sst_id,
            task.wopts,
            task.min_seqno,
            task.extra_old,
        )?
        .ok_or_else(|| Error::Corrupt("空 memtable 不应 flush".into()))
    }

    /// 提交一次 flush：写 manifest（单次 fsync）、发布内存版本、删旧 WAL、换新 WAL。
    ///
    /// **必须在写锁内调用**。仅当 `imm` 清空后才轮转 WAL：多 imm 时更早的 WAL
    /// 仍被更旧的 imm 依赖，推进 `log_number` 会丢数据。
    fn flush_commit(&mut self, task: FlushTask, info: SstInfo) -> Result<(), Error> {
        self.flush_commit_more(task, info, false)
    }

    /// 同 [`Self::flush_commit`]，`more_pending` 表示本批还有未提交的冻结块
    /// （批量并行 flush 路径）：此时即使 `imm` 已被全部取出，也不能轮转 WAL——
    /// 后续块的数据还只存在于旧 WAL 里，提前推进 `log_number` 并删旧 WAL 会丢数据。
    fn flush_commit_more(
        &mut self,
        task: FlushTask,
        info: SstInfo,
        more_pending: bool,
    ) -> Result<(), Error> {
        Counters::inc(&self.counters.flushes);
        Counters::add(&self.counters.flush_output_bytes, info.file_size);
        let fm = info.to_file_meta();

        // 整组 edit（AddFile + SetSeqno + 各段元数据 + SetLogNumber）**只 fsync 一次**：
        // APFS 上单次 fsync 约 4~12ms，逐条 append 会让一次 flush 付 4 次以上的等待，
        // 而这个等待最终摊到触发 flush 的那次写入上（4KB 单键写的尖刺来源之一）。
        let mut edits = Vec::with_capacity(4 + task.segments.len());
        edits.push(VersionEdit::AddFile(fm));
        // 写"当前已分配到的最大 seqno"，而不是冻结时刻的取值：多 imm 时按
        // "旧 → 新"落盘会让旧值把 manifest 的 seqno 带回去，重启后新写复用
        // 已存在于 SST 的 seqno，L0 新鲜度判定就乱了。
        edits.push(VersionEdit::SetSeqno(self.seqno.load(AtomicOrdering::Acquire)));

        // vLog 段元数据：新段 AddSegment，已有段 UpdateSegment（05 篇 §4）。
        for m in &task.segments {
            let known = self.version.segments.iter().any(|s| s.seg_id == m.seg_id);
            edits.push(if known {
                VersionEdit::UpdateSegment {
                    seg_id: m.seg_id,
                    committed_len: m.committed_len,
                    discardable_bytes: self.vlog_stats.discardable_bytes(m.seg_id),
                }
            } else {
                VersionEdit::AddSegment(*m)
            });
        }

        // vLog 段级 pin：把本批写出来的 out-refs 并进同一组 edit（和 AddSegment 一起
        // 提交），保证"已提交的跨段引用"一定有对应的 pin 落盘。只保留指向已知段的边。
        let dirty_refs = self.vlog_writer.take_dirty_refs();
        for (seg_id, refs) in dirty_refs {
            let seg_known = self.version.segments.iter().any(|s| s.seg_id == seg_id)
                || task.segments.iter().any(|s| s.seg_id == seg_id);
            if !seg_known {
                continue;
            }
            let refs: Vec<u32> = refs
                .into_iter()
                .filter(|r| {
                    *r != seg_id
                        && (self.version.segments.iter().any(|s| s.seg_id == *r)
                            || task.segments.iter().any(|s| s.seg_id == *r))
                })
                .collect();
            if !refs.is_empty() {
                edits.push(VersionEdit::SegmentRefs { seg_id, refs });
            }
        }

        // 判据是"除本次要落盘的这块之外没有别的 memtable"（`imm` 的摘除在
        // manifest 提交之后，所以这里按身份排除它）。
        let rotate = !self.opts.in_memory
            && !more_pending
            && self.mems_empty()
            && self.imm.iter().all(|m| Arc::ptr_eq(m, &task.mem));

        if self.opts.flush_sync {
            // 默认路径：整组落盘**之后**才动内存版本——提交失败时磁盘与内存仍一致，
            // 不会出现"内存已认为 flush 完成、manifest 里却没有"的状态。
            let new_log = rotate.then(|| self.wal_lock().log_number() + 1);
            if let Some(nl) = new_log {
                edits.push(VersionEdit::SetLogNumber(nl));
            }
            self.manifest.append_many(&edits)?;
            for e in &edits {
                Arc::make_mut(&mut self.version).apply(e);
            }
        } else {
            // `flush_sync=false`：SST 与 edit 都还只在页缓存/内存里。
            //
            // **不碰 manifest、不轮转、不删 WAL**：崩溃后从 checkpoint 之后保留的
            // WAL 全量重放即可恢复（此时 manifest 仍指向 checkpoint 时的状态，
            // 绝不会引用一个还没 fsync 的 SST）。
            for e in &edits {
                Arc::make_mut(&mut self.version).apply(e);
            }
            self.pending_sst_sync.push(task.sst_id);
            self.pending_edits.extend(edits);
        }

        // 统计分母用已写入长度（DD-074）；manifest 里的 edit 仍是 committed_len。
        for m in &task.segments {
            self.vlog_stats.set_total(m.seg_id, m.total_bytes);
        }

        // 摘掉对应的 imm 项（按身份匹配，避免误删其它冻结 memtable）。
        if let Some(pos) = self.imm.iter().position(|m| Arc::ptr_eq(m, &task.mem)) {
            self.imm.remove(pos);
        }

        // 这次 flush 新增了 L0 文件 ⇒ 按新版本刷新停顿现场（DD-125 把 flush 挪到
        // 锁外之后，写入侧记到的是 flush **之前**的 L0 数，不刷新就会一直停在旧水位）。
        self.record_stall_event(false);

        if self.opts.flush_sync {
            // 轮转 WAL + 删旧 WAL。
            //
            // **回滚点**：此刻 manifest 已提交 `SetLogNumber(new_log)`，但内存里的 WAL
            // 还是旧的。如果新 WAL 创建失败后继续把写追加到**旧** WAL，重启时会按
            // `new_log` 开始重放 —— 旧 WAL 不再被引用，那些写就**丢了**。因此这里必须
            // fail-stop：转只读，让调用方重启（冻结数据已在 SST 里，安全）。
            if let Some(nl) = rotate.then(|| self.wal_lock().log_number() + 1) {
                let old_log = self.wal_lock().log_number();
                let rotated = match WalWriter::create_with_limit(
                    &*self.io,
                    &self.opts.dir,
                    nl,
                    self.opts.wal_limit(),
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        self.read_only.store(true, AtomicOrdering::Release);
                        return Err(Error::ReadOnly(format!(
                            "flush 后轮转 WAL（log {nl}）失败，已转只读以免后续写入落到旧 WAL：{e}"
                        )));
                    }
                };
                {
                    // LOCK-ORDER: L17 wal-writer（轮转后刷新快路径热提示）
                    let mut wal = self.wal_lock();
                    *wal = rotated;
                    self.note_wal_offset(&wal);
                }
                // 轮转前必须"排空"组提交（计划 §6 约束 5）：等在飞的 leader
                // fsync 完旧文件，再把水位整体推到 `seqno`（此时所有 ≤ seqno 的
                // 数据已在 fsync 过的 SST 里），最后换上新 WAL 的标记。
                self.rebind_wal_sync();
                let _ = self
                    .io
                    .remove(&self.opts.dir.join(crate::lsm::wal::wal_file_name(old_log)));
            }

            // 每 1024 条 edit 滚动一次快照。
            if self.manifest.should_roll() {
                self.manifest.roll(&self.version)?;
            }
        } else if !self.in_checkpoint && self.wal_hot() {
            // WAL 用掉 90%：不 checkpoint 就没法轮转，下一次写会撞 WAL 上限。
            // 这里立即做一次（摊到每 ~230MB 写入上，可忽略）。
            self.checkpoint()?;
        }
        Ok(())
    }

    /// flush 写入失败时回滚冻结：把持有未落盘数据的 memtable 放回可读位置，下次再 flush。
    ///
    /// 放回而不是丢弃（数据虽然仍在 WAL 里，但丢掉会让它**在本次进程内不可读**）：
    /// 当前 memtable 还空着就放回 `mem`，否则放到 `imm` 尾部（最旧位）等后续 flush。
    fn flush_rollback(&mut self, task: FlushTask) {
        if let Some(pos) = self.imm.iter().position(|m| Arc::ptr_eq(m, &task.mem)) {
            self.imm.remove(pos);
        }
        if !task.from_active {
            // 旧冻结块：原样回到最旧位。
            self.imm.push(task.mem);
        } else if self.mems[0].is_empty() {
            self.mems[0] = task.mem;
        } else {
            // 冻结后已有新写：它比 `imm` 里所有块都新，放回最新位。
            self.imm.insert(0, task.mem);
        }
    }

    /// 把 `flush_sync=false` 期间攒下的 SST 与 manifest 变更**一次性落盘**，然后
    /// 轮转 WAL、删旧 WAL。
    ///
    /// 顺序（每一步都是下一步的前提）：
    ///
    /// ```text
    /// 全部 memtable → SST（只写页缓存）
    ///   → vLog fsync            （SST 里的 ref 必须指向已落盘的段数据，DD-074）
    ///   → 逐文件 fsync SST      （数据先于目录项/再先于 manifest）
    ///   → fsync dir             （一次覆盖这批 rename）
    ///   → manifest 整组 append + fsync（AddFile… + SetSeqno + SetLogNumber）
    ///   → 建新 WAL、删旧 WAL
    /// ```
    ///
    /// 任何一步失败都不会让磁盘出现"manifest 指向未落盘 SST"的状态：manifest
    /// 只在前面全部成功后才写；旧 WAL 只在 manifest fsync 之后才删。
    fn checkpoint(&mut self) -> Result<(), Error> {
        self.ensure_writable("checkpoint")?;
        if self.opts.in_memory {
            return Ok(());
        }
        // ① memtable 必须先全部落成 SST：轮转 WAL 时要删的旧 WAL 里有它们的数据。
        self.in_checkpoint = true;
        let flushed = self.flush();
        self.in_checkpoint = false;
        flushed?;

        // ② vLog 先于 manifest：已 ack 的写可能带着 vLog ref（DD-008）。
        self.sync_vlog()?;

        if self.pending_edits.is_empty() {
            // 默认路径（`flush_sync=true`）：flush 已逐次持久化并轮转过 WAL。
            return Ok(());
        }

        // ③ 补 fsync 这批只写进页缓存的 SST。
        for id in std::mem::take(&mut self.pending_sst_sync) {
            // 已被 compaction / drop 取代的文件不必再同步（也不会被提交）。
            if self.version.file(id).is_none() {
                continue;
            }
            let path = self.opts.dir.join(format!("{id:08}.sst"));
            let f = self.io.open(&path, OpenOpts::read_write())?;
            f.fsync(SyncKind::Data)?;
        }
        // 这批文件当初只做了 rename（`SstWriteOptions::sync=false`），目录项一起补。
        self.io.fsync_dir(&self.opts.dir)?;

        // ④ 过滤掉已被后续 compaction / drop 摘掉的文件与段：否则会把已删文件
        //    重新"复活"进 manifest。
        let mut edits = std::mem::take(&mut self.pending_edits);
        edits.retain(|e| match e {
            VersionEdit::AddFile(fm) => self.version.file(fm.sst_id).is_some(),
            VersionEdit::AddSegment(m) => {
                self.version.segments.iter().any(|s| s.seg_id == m.seg_id)
            }
            VersionEdit::UpdateSegment { seg_id, .. } => {
                self.version.segments.iter().any(|s| s.seg_id == *seg_id)
            }
            // 源段已不在版本里（被 GC/丢弃）：这条 pin 已无意义，留下会指向空段。
            VersionEdit::SegmentRefs { seg_id, .. } => {
                self.version.segments.iter().any(|s| s.seg_id == *seg_id)
            }
            _ => true,
        });
        if edits.is_empty() {
            return Ok(());
        }
        let new_log = self.wal_lock().log_number() + 1;
        edits.push(VersionEdit::SetSeqno(self.seqno.load(AtomicOrdering::Acquire)));
        edits.push(VersionEdit::SetLogNumber(new_log));
        self.manifest.append_many(&edits)?;
        Arc::make_mut(&mut self.version).apply(&VersionEdit::SetLogNumber(new_log));

        // ⑤ 轮转 WAL。顺序：先建新、再删旧 —— 中途失败最多留一个空 WAL。
        let old_log = self.wal_lock().log_number();
        let rotated = match WalWriter::create_with_limit(
            &*self.io,
            &self.opts.dir,
            new_log,
            self.opts.wal_limit(),
        ) {
            Ok(w) => w,
            Err(e) => {
                self.read_only.store(true, AtomicOrdering::Release);
                return Err(Error::ReadOnly(format!(
                    "checkpoint 后轮转 WAL（log {new_log}）失败，已转只读以免后续写入落到旧 WAL：{e}"
                )));
            }
        };
        {
            // LOCK-ORDER: L17 wal-writer（轮转后刷新快路径热提示）
            let mut wal = self.wal_lock();
            *wal = rotated;
            self.note_wal_offset(&wal);
        }
        // 同 flush 的轮转：排空组提交后再删旧 WAL。
        self.rebind_wal_sync();
        let _ = self
            .io
            .remove(&self.opts.dir.join(crate::lsm::wal::wal_file_name(old_log)));

        if self.manifest.should_roll() {
            self.manifest.roll(&self.version)?;
        }
        Ok(())
    }

    /// 回收被延迟删除的 SST（DD-108）：快照全部释放（`strong_count == 1`）后才动手。
    fn reap_pending_sst_deletes(&mut self) {
        if self.pending_sst_deletes.is_empty() || self.watermarks.count() > 0 {
            return;
        }
        for (id, path) in std::mem::take(&mut self.pending_sst_deletes) {
            self.tables.remove(id);
            let _ = self.io.remove(&path);
        }
    }

    /// 选一个 compaction 计划并备好锁外执行所需的全部输入（**写锁内**）。
    ///
    /// 限速配额在这里申请：前台用 `IoClass::Foreground`（**立即放行**，I5），
    /// 后台 worker 用 [`Self::compact_prepare_background`] 走非阻塞的 `Compaction`
    /// 配额 —— 后台若在**持写锁**时睡等配额，读者/写者都会被拖住。
    fn compact_prepare(&mut self) -> Result<Option<CompactTask>, Error> {
        self.compact_prepare_inner(false)
    }

    /// 后台 worker 用的版本（DD-127）：配额拿不到就本轮放弃，交给下一次唤醒重试。
    fn compact_prepare_background(&mut self) -> Result<Option<CompactTask>, Error> {
        self.compact_prepare_inner(true)
    }

    fn compact_prepare_inner(&mut self, background: bool) -> Result<Option<CompactTask>, Error> {
        self.reap_pending_sst_deletes();
        if !self.opts.compaction_enabled {
            return Ok(None);
        }
        let Some(plan) = pick(&self.version, &self.opts.levels) else {
            return Ok(None);
        };
        let want = plan.input_bytes();
        let granted = if background {
            // 非阻塞：拿不到配额就返回，**绝不持锁睡**。
            self.limiter.try_acquire(want, IoClass::Compaction)
        } else {
            self.limiter.acquire_blocking(
                want,
                IoClass::Foreground,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_secs(5),
            )
        };
        if !granted {
            return Ok(None); // 逃逸：本轮不再压，留给下次
        }
        let (comp, comp_level) = self.opts.compression_for(plan.output_level);
        let wopts = SstWriteOptions {
            block_bytes: self.opts.block_bytes,
            bloom_bits_per_key: self.opts.bloom_bits_for(plan.output_level),
            level: plan.output_level,
            compression: comp,
            compression_level: comp_level,
            // compaction 提交 manifest 是**立即**的，输出文件必须自己先落盘
            // （`Options::compaction_sync=false` 时由调用方承担重建代价）。
            sync: self.opts.compaction_sync,
        };
        let floor = self.min_retained_seqno();
        // 只要这次 compaction 真的会动文件，就把回收下界推到当前保留水位：
        // 水位以下的历史版本可能被丢弃，之后 `snapshot_at` / `watch` 不能再从那里起。
        self.note_reclaim_floor(floor);
        Ok(Some(CompactTask {
            plan,
            ids: Arc::clone(&self.sst_ids),
            wopts,
            io: Arc::clone(&self.io),
            dir: self.opts.dir.clone(),
            vlog_reader: Arc::clone(&self.vlog_reader),
            target_file_bytes: self.opts.target_file_bytes,
            now: self.opts.now_ms(),
            merge_threads: self.opts.compaction_threads,
            min_retained_seqno: self.retention_floor(),
            _vlog_read: VlogReadGuard::new(&self.vlog_readers),
        }))
    }

    /// 推进"历史版本回收下界"（只增不减，DD-130）。
    fn note_reclaim_floor(&self, floor: u64) {
        self.reclaim_floor.fetch_max(floor, AtomicOrdering::Relaxed);
    }

    /// 从原子分配器取一个 SST 号（DD-127）。
    fn alloc_sst_id(&self) -> u64 {
        self.sst_ids.fetch_add(1, AtomicOrdering::Relaxed)
    }

    /// **锁外**执行一次 compaction（读输入、写输出，最长的 IO 不持写锁）。
    fn compact_run(task: &CompactTask) -> Result<CompactionOutcome, Error> {
        let reader = &task.vlog_reader;
        let now = task.now;
        // 保守取向：读不到 expire 前缀（vLog 读失败/长度不足）时**不丢**，
        // 让读路径把错误如实报出来，而不是在 compaction 里静默删数据。
        let expired = move |_k: &[u8], r: ValueRef, inline: Option<&[u8]>| -> bool {
            if !r.is_expire() {
                return false;
            }
            // 内联 TTL 直接读前缀；vLog TTL 要回读实体。两处都走 `expiry_of`
            // 的长度检查，读不到就当"没有过期时间"——绝不 panic。
            let expire = match inline.and_then(crate::types::value_ref::expiry_of) {
                Some(t) => t,
                None => match reader.get(r.seg_id(), r.offset(), r.len()) {
                    Ok(v) => match crate::types::value_ref::expiry_of(&v) {
                        Some(t) => t,
                        None => return false,
                    },
                    Err(_) => return false,
                },
            };
            now >= expire
        };
        Ok(run_compaction_parallel(
            &*task.io,
            &task.dir,
            &task.plan,
            &task.ids,
            task.wopts,
            task.target_file_bytes,
            crate::lsm::compaction::CompactHooks {
                keep: None,
                expired: Some(&expired),
                min_retained_seqno: task.min_retained_seqno,
            },
            task.merge_threads,
        )?)
    }

    /// 提交 manifest 前保证 vLog 数据已落盘（`Options::flush_sync=false` 专用）。
    ///
    /// `flush_sync=false` 时 flush 不再 sync vLog（它的 manifest 提交也推迟了），
    /// 但 compaction / drop_range 仍会**立即**提交 manifest 并指向已 fsync 的新 SST。
    /// 这些 SST 里的 ref 必须指向已落盘的段数据，否则崩溃后段文件偏短 ⇒ 读出错值。
    fn sync_vlog_before_manifest(&mut self) -> Result<(), Error> {
        if !self.opts.flush_sync {
            self.sync_vlog()?;
        }
        Ok(())
    }

    /// 提交一次 compaction（**写锁内**）：manifest 原子追加 → 发布版本 → 删旧文件。
    fn compact_commit(
        &mut self,
        plan: &Compaction,
        background: bool,
        outcome: CompactionOutcome,
    ) -> Result<(), Error> {
        Counters::inc(&self.counters.compactions);
        if background {
            Counters::inc(&self.counters.bg_compactions);
        }
        Counters::add(&self.counters.compaction_input_bytes, outcome.input_bytes);
        Counters::add(&self.counters.compaction_output_bytes, outcome.output_bytes);

        // 一次 compaction 会产出 4~6 条 edit（各层 Remove + Add），逐条 append
        // 就是 4~6 次 fsync；组提交把它压成 1 次。
        self.sync_vlog_before_manifest()?;
        self.manifest.append_many(&outcome.edits)?;
        apply_outcome(Arc::make_mut(&mut self.version), &outcome);

        // 计量（05 篇 §5）：manifest 已提交，被丢弃的旧版本正式作废 →
        // 把它们的 vLog 字节还给对应旧段。必须放在提交**之后**。
        for (seg_id, bytes) in &outcome.dropped_vlog {
            self.vlog_stats.add_discardable(*seg_id, *bytes);
        }

        // 旧 SST 通常已无任何版本引用；trivial move 与活着的快照除外（DD-108）。
        if !plan.is_trivial_move {
            let ids = plan
                .inputs
                .iter()
                .chain(plan.overlaps.iter())
                .map(|f| f.sst_id);
            self.delete_sst_files(ids);
        }
        if self.manifest.should_roll() {
            self.manifest.roll(&self.version)?;
        }
        Ok(())
    }

    /// 执行一次 compaction 并原子提交（手动维护路径共用）。
    ///
    /// 写路径与后台 worker 不走这里：它们用 `compact_prepare → 锁外
    /// compact_run → compact_commit` 三段式，把长 IO 挪出 `core` 写锁（DD-125）。
    fn run_and_commit(&mut self, plan: &Compaction) -> Result<CompactionOutcome, Error> {
        self.run_and_commit_filtered(plan, None)
    }

    /// [`Self::run_and_commit`] 的可过滤版本（供 `drop_range` 使用）。
    ///
    /// 同时挂上 TTL 回收钩子（DD-095）：compaction 是所有层的公共汇合点，
    /// 过期项只有在这里才会真正从磁盘上消失。后台 worker 走
    /// [`Self::compact_run`]，那里挂着同一套过期钩子（DD-127）。
    fn run_and_commit_filtered(
        &mut self,
        plan: &Compaction,
        filter: Option<crate::lsm::compaction::KeepHook<'_>>,
    ) -> Result<CompactionOutcome, Error> {
        let now = self.opts.now_ms();
        let reader = &self.vlog_reader;
        // 保守取向：读不到 expire 前缀（vLog 读失败/长度不足）时**不丢**，
        // 让读路径把错误如实报出来，而不是在 compaction 里静默删数据。
        let expired = move |_k: &[u8], r: ValueRef, inline: Option<&[u8]>| -> bool {
            if !r.is_expire() {
                return false;
            }
            // 内联 TTL 直接读前缀；vLog TTL 要回读实体。两处都走 `expiry_of`
            // 的长度检查，读不到就当"没有过期时间"——绝不 panic。
            let expire = match inline.and_then(crate::types::value_ref::expiry_of) {
                Some(t) => t,
                None => match reader.get(r.seg_id(), r.offset(), r.len()) {
                    Ok(v) => match crate::types::value_ref::expiry_of(&v) {
                        Some(t) => t,
                        None => return false,
                    },
                    Err(_) => return false,
                },
            };
            now >= expire
        };
        let min_retained = self.retention_floor();
        self.note_reclaim_floor(self.min_retained_seqno());
        let outcome = run_compaction_parallel(
            &*self.io,
            &self.opts.dir,
            plan,
            &self.sst_ids,
            {
                let (comp, comp_level) = self.opts.compression_for(plan.output_level);
                SstWriteOptions {
                    block_bytes: self.opts.block_bytes,
                    bloom_bits_per_key: self.opts.bloom_bits_for(plan.output_level),
                    level: plan.output_level,
                    compression: comp,
                    compression_level: comp_level,
                    // 同 compact_prepare：manifest 立即提交，输出必须先落盘。
                    sync: self.opts.compaction_sync,
                }
            },
            self.opts.target_file_bytes,
            crate::lsm::compaction::CompactHooks {
                keep: filter,
                expired: Some(&expired),
                min_retained_seqno: min_retained,
            },
            self.opts.compaction_threads,
        )?;

        Counters::inc(&self.counters.compactions);
        Counters::add(&self.counters.compaction_input_bytes, outcome.input_bytes);
        Counters::add(&self.counters.compaction_output_bytes, outcome.output_bytes);

        // 先提交 manifest（原子），再删除旧文件。
        //
        // 一次 compaction 会产出 4~6 条 edit（各层 Remove + Add），逐条 append
        // 就是 4~6 次 fsync；组提交把它压成 1 次（实测尖刺里 21 次 trivial move
        // 各 2~3 条 edit，合计约 0.25s 纯 fsync 等待）。
        self.sync_vlog_before_manifest()?;
        self.manifest.append_many(&outcome.edits)?;
        apply_outcome(Arc::make_mut(&mut self.version), &outcome);

        // 计量（05 篇 §5）：manifest 已提交，被丢弃的旧版本正式作废 →
        // 把它们的 vLog 字节还给对应旧段。必须放在提交**之后**：提交失败时
        // 那些旧版本仍然有效，统计不能提前变。
        for (seg_id, bytes) in &outcome.dropped_vlog {
            self.vlog_stats.add_discardable(*seg_id, *bytes);
        }

        // 旧 SST 通常已无任何版本引用（单写者，无并发读者），可立即删除。
        //
        // 但两种情况必须留下：
        // 1. **trivial move**：只是把同一个物理文件改层号（sst_id 不变），
        //    新版本仍然引用这个文件，删了就会 `Sst(NotFound)`；
        // 2. **有扫描快照活着**：快照持有旧 `Arc<Version>`，旧版本仍引用这些文件
        //    ⇒ 延迟到快照释放后再删（DD-108）。否则长扫描会在批间报
        //    `manifest 未引用 sst N`。
        if !plan.is_trivial_move {
            let ids = plan
                .inputs
                .iter()
                .chain(plan.overlaps.iter())
                .map(|f| f.sst_id);
            self.delete_sst_files(ids);
        }
        if self.manifest.should_roll() {
            self.manifest.roll(&self.version)?;
        }
        Ok(outcome)
    }

    /// 删除不再被当前版本引用的 SST 文件。
    ///
    /// 有扫描快照活着时必须延后（DD-108）：快照持有的旧 `Arc<Version>` 仍引用
    /// 这些文件，立刻删会让长扫描在批间报 `manifest 未引用 sst N`。
    fn delete_sst_files(&mut self, sst_ids: impl IntoIterator<Item = u64>) {
        let pinned = self.watermarks.count() > 0;
        for sst_id in sst_ids {
            let path = self.opts.dir.join(format!("{sst_id:08}.sst"));
            if pinned {
                self.pending_sst_deletes.push((sst_id, path));
                continue;
            }
            self.tables.remove(sst_id);
            let _ = self.io.remove(&path);
        }
    }

    /// 用 vLog 写入器的当前段状态刷新计量（`total` 取 `committed_len`）。
    fn refresh_vlog_stats(&mut self) {
        for m in self.vlog_writer.segments() {
            // 防御：manifest 里已经 DropSegment 的段不再登记（正常路径下
            // `release_seg_id` 已把它从 writer 摘掉，这里只是兜底）。
            if self
                .version
                .segments
                .iter()
                .any(|s| s.seg_id == m.seg_id && s.state == SegmentState::Dead)
            {
                continue;
            }
            // 用**已写入长度**（`total_bytes`）而不是已落盘长度（`committed_len`）
            // 做分母（DD-074）。`committed_len` 只在 fsync 后推进，而
            // `sync_writes=false` 时写路径不 fsync ⇒ 若拿它当分母，垃圾率会被
            // 高估（分母偏小），GC 触发时机失真；`total_bytes` 才是段内的实际内容。
            self.vlog_stats.set_total(m.seg_id, m.total_bytes);
        }
    }

    /// 把一批存活条目搬到活跃段（**只拷贝，不回写 ref**），返回 `(新 ref, 搬移字节)`。
    ///
    /// 分成一批一批做，是为了让 GC 的峰值内存与段大小解耦：否则 512MB 的段
    /// 会把存活数据一次性读进内存（长稳实测 RSS 3MB → 331MB）。
    ///
    /// 拷贝与回写分成两个阶段（05 篇 §6 的阶段③/④），是为了让崩溃点 C9
    /// （"拷贝完、ref 未回写"）有明确的落点：此时原段仍然被引用，绝不能删。
    fn copy_batch(&mut self, batch: &[(Vec<u8>, GcPayload)]) -> Result<(GcNewRefs, u64), Error> {
        if batch.is_empty() {
            return Ok((Vec::new(), 0));
        }
        // 带宽按**物理**字节申请：压缩条目搬的就是落盘的那几十字节/几 KB。
        let bytes: u64 = batch
            .iter()
            .map(|(_, p)| match p {
                GcPayload::Raw(raw) => raw.len() as u64,
                GcPayload::Value(v) => v.len() as u64,
            })
            .sum();
        // 按 GC 类别申请带宽：拿不到就跳过这一批（逃逸优于卡死写路径）。
        if !self.limiter.acquire_blocking(
            bytes,
            IoClass::Gc,
            std::time::Duration::from_millis(1),
            std::time::Duration::from_secs(5),
        ) {
            return Ok((Vec::new(), 0));
        }
        // P3：原样搬运整条 entry —— 不解压、不重新压缩，codec 与载荷逐字节不变。
        let mut new_refs: GcNewRefs = Vec::with_capacity(batch.len());
        for (key, payload) in batch {
            let r = match payload {
                GcPayload::Raw(raw) => self.vlog_writer.append_raw(raw)?,
                // 引用/冷数据条目不能原样搬（引用目标指向**旧段**，冷数据可能需压缩/
                // 分块），走 `append_cold`：热路径不压不切块，冷搬迁按配置启用。
                GcPayload::Value(v) => self.vlog_writer.append_cold(key, v)?,
            };
            new_refs.push((key.clone(), r));
        }
        // 新位置必须先落盘，才能回写指向它的 ref。
        self.sync_vlog()?;
        // 搬迁量 = 新位置的物理值字节数（`ValueRef.len` 已是物理口径）。
        let moved_bytes: u64 = new_refs.iter().map(|(_, r)| r.len() as u64).sum();
        Ok((new_refs, moved_bytes))
    }

    /// 执行一轮 vLog GC（05 篇 §6 的五阶段）。
    ///
    /// 复用 `ebony-vlog::gc` 的阶段函数（选段 / 拷贝），但"判活"与"ref 回写"
    /// 由 DB 自己完成 —— 因为它们需要 `&mut self` 走标准读写路径。
    ///
    /// 返回 `Ok(None)` 表示当前没有值得回收的段（垃圾量或垃圾率未达阈值）。
    /// 精确重算所有 **sealed** 段的 `live_bytes`（05 篇 §6.2 第 4 步）。
    ///
    /// 增量计量是**保守**的（DD-009）：写路径只有在 memtable 里能看见旧 ref 时才
    /// 扣减，旧版本一旦随 flush 进了 SST，后续覆盖就数不到那段垃圾 —— 于是
    /// `live_bytes` 偏高、`discardable` 偏低。这里逐条扫描段文件，用
    /// `current_ref` 判定存活，得到权威值 `exact_live`：
    ///
    /// - 偏差累加进 `ebony_vlog_live_error_bytes`（健康库应长期为 0）；
    /// - `needs_recount` 置位时（崩溃恢复后计量不可信）以 `exact_live` 覆盖记录值。
    ///
    /// 返回每个段的对比结果，供 `ebony-inspect` 与测试直接断言偏差。
    pub fn recount_vlog(&mut self) -> Result<Vec<VlogRecount>, Error> {
        self.ensure_writable("recount_vlog")?;
        let active = self.vlog_writer.active_seg_ids();
        let mut out = Vec::new();
        let seg_ids = self.vlog_stats.segment_ids();
        for seg_id in seg_ids {
            if active.contains(&seg_id) {
                continue; // 活跃段还在追加，不是 GC 候选（I1）
            }
            let committed = self.vlog_stats.total_bytes(seg_id);
            if committed == 0 {
                continue;
            }
            let mut metas: Vec<GcEntryMeta> = Vec::new();
            // 流式扫描：峰值内存与段大小解耦（DD-043）
            match self.vlog_reader.scan_segment_streaming(
                seg_id,
                committed,
                |off, total, vlen, key, _value| {
                    metas.push((off, total, key.to_vec(), vlen as usize));
                    Ok(())
                },
            ) {
                Ok(_) => {}
                // 段文件已不在（GC 刚回收）：跳过而不是让整个重算失败
                Err(_) => continue,
            }
            let exact_live = self.exact_live_of(seg_id, &metas)?;
            let before = self.vlog_stats.live_bytes(seg_id);
            if before != exact_live {
                Counters::add(
                    &self.counters.vlog_live_error_bytes,
                    before.abs_diff(exact_live),
                );
                if self.needs_recount {
                    // 崩溃后计量不可信：以权威值为准
                    let garbage = committed.saturating_sub(exact_live);
                    self.vlog_stats.set_discardable(seg_id, garbage);
                }
            }
            out.push(VlogRecount {
                seg_id,
                // 报告**修正后**的记录值：needs_recount 时它应等于 exact_live，
                // 否则调用方会看到"重算过了但偏差还在"的假象。
                recorded_live: self.vlog_stats.live_bytes(seg_id),
                exact_live,
            });
        }
        if self.needs_recount {
            self.needs_recount = false;
        }
        Ok(out)
    }

    /// 给定一段的条目元数据，算出**精确存活字节**（按 `phys_len` 口径）。
    fn exact_live_of(&mut self, seg_id: u32, metas: &[GcEntryMeta]) -> Result<u64, Error> {
        let mut live = 0u64;
        for (off, total, key, vlen) in metas {
            let old = ValueRef::vlog(seg_id, *off, *vlen as u32);
            if self.ref_role(key, old)? != RefRole::Dead {
                live += *total as u64;
            }
        }
        Ok(live)
    }

    /// 当前是否处于写入空闲窗口（P1-④：只决定后台一轮连搬多少段，不再是触发前提）。
    fn gc_idle_now(&self) -> bool {
        self.opts.now_ms().saturating_sub(self.last_write_ms.load(AtomicOrdering::Relaxed))
            >= self.opts.vlog_gc_idle_ms
    }

    /// 自动 GC 是否该跑（P1-④：常驻后台，**不要求静默空闲**）。
    ///
    /// 条件：开关打开、非只读、没有长 IO 在读 vLog（`vlog_readers == 0`，回收会
    /// unlink 段并把 seg_id 还给池子），并且满足下面**任一**空间信号：
    /// - 计量里的全局垃圾量 ≥ `vlog_gc_min_bytes`（原有 discardable 阀门）；
    /// - vLog 自上次自动 GC 以来又长了 ≥ `vlog_gc_min_bytes`（原有 grown 阀门：
    ///   DD-009 的垃圾计量是保守的，覆盖写落在 memtable 里时旧 value 还在 SST，
    ///   账上看不见垃圾，用增长量兜底探一轮，由 `gc_once` 用实测垃圾率把关）；
    /// - 全局垃圾率 ≥ `vlog_gc_threshold` 且总量 ≥ `min(vlog_gc_min_bytes,
    ///   vlog_segment_bytes)`（空间放大目标，小/中库也能按比例回收）。
    ///
    /// 空闲与否只影响后台一轮连搬几段（见 `bg::rounds`）：空闲时连搬到不达阈值，
    /// 写入活跃时每轮只搬一段就让出写锁，避免长时间连续抢锁阻塞写路径。
    fn gc_auto_due(&self) -> bool {
        if !self.opts.vlog_gc_auto || self.opts.read_only {
            return false;
        }
        if self.vlog_readers.load(AtomicOrdering::SeqCst) != 0 {
            return false;
        }
        if self.auto_gc_continue {
            return true;
        }
        let (total, discardable) = {
            let s = self.vlog_stats.snapshot();
            (s.global_total(), s.global_discardable())
        };
        if total == 0 {
            return false;
        }
        let grown = total.saturating_sub(self.last_auto_gc_bytes);
        let floor = self
            .opts
            .vlog_gc_min_bytes
            .min(self.opts.vlog_segment_bytes)
            .max(1);
        let ratio_due = total >= floor
            && discardable as f64 / total as f64 >= self.opts.vlog_gc_threshold;
        grown >= self.opts.vlog_gc_min_bytes
            || discardable >= self.opts.vlog_gc_min_bytes
            || ratio_due
    }

    /// 段级 pin 精化（P1-①）：清掉已无存活引用条目支撑的跨段边。
    ///
    /// out-refs 是**段级**记录：源段里的引用条目可能已经全部被覆盖（死引用），
    /// 但仍把目标段钉死，目标段永远进不了 GC 候选。这里对每个有 out-refs 的
    /// 非活跃源段：
    /// 1. `scan_segment_raw` 扫出所有引用条目（整值去重引用 / 分块表），
    ///    解析它们指向的目标段号；
    /// 2. 逐条用 `ref_role` 判活，只保留**存活条目**的目标；
    /// 3. 目标集合变了就 `set_out_refs` 并落盘（空集也会写一条空 `SegmentRefs`
    ///    清掉旧边，next round 不再重复扫）。
    ///
    /// 活跃段仍在追加，不扫（保守保留它的全部边）；源段已不在版本里则直接清边；
    /// 扫描或解析异常时保守保留原边（宁可多 pin，不能误删活数据）。
    fn refine_seg_pins(&mut self, active_ids: &[u32]) -> Result<bool, Error> {
        let mut by_src: std::collections::BTreeMap<u32, std::collections::BTreeSet<u32>> =
            std::collections::BTreeMap::new();
        for (src, refs) in &self.version.seg_refs {
            by_src
                .entry(*src)
                .or_default()
                .extend(refs.iter().copied());
        }
        for (src, refs) in self.vlog_writer.all_out_refs() {
            by_src.entry(src).or_default().extend(refs.into_iter());
        }
        if by_src.is_empty() {
            return Ok(false);
        }
        let known: std::collections::BTreeSet<u32> =
            self.version.segments.iter().map(|s| s.seg_id).collect();
        let mut changed = false;
        for (src, targets) in by_src {
            if active_ids.contains(&src) {
                continue; // 活跃段还在追加：保守保留
            }
            if !known.contains(&src) {
                self.vlog_writer.set_out_refs(src, &[]);
                changed = true;
                continue;
            }
            let committed = self.vlog_stats.total_bytes(src);
            if committed == 0 {
                continue; // 段长未知：不冒险清边
            }
            // 只存引用条目的轻量元数据，闭包内不碰 self。
            let mut refs: Vec<(u64, u32, Vec<u8>, Vec<u32>)> = Vec::new();
            let mut malformed = false;
            {
                use crate::types::vlog_entry::VLOG_META_READER_MASK;
                let scan = self.vlog_reader.scan_segment_raw(
                    src,
                    committed,
                    |off, _total, meta, key, zone| {
                        if meta & VLOG_META_READER_MASK == 0 {
                            return Ok(());
                        }
                        let mut set = std::collections::BTreeSet::new();
                        if entry_out_targets(meta, zone, &mut set).is_err() {
                            malformed = true;
                            return Ok(());
                        }
                        if !set.is_empty() {
                            refs.push((
                                off,
                                zone.len() as u32,
                                key.to_vec(),
                                set.into_iter().collect(),
                            ));
                        }
                        Ok(())
                    },
                );
                if scan.is_err() {
                    continue; // 保守：扫描失败保留原边
                }
            }
            if malformed {
                continue; // 保守：解析异常保留原边
            }
            let mut live_targets: std::collections::BTreeSet<u32> =
                std::collections::BTreeSet::new();
            for (off, vlen, key, targets) in &refs {
                let old = ValueRef::vlog(src, *off, *vlen);
                if self.ref_role(key, old)? != RefRole::Dead {
                    live_targets.extend(targets.iter().copied());
                }
            }
            let new_targets: Vec<u32> = live_targets
                .into_iter()
                .filter(|r| *r != src && known.contains(r))
                .collect();
            let old_targets: Vec<u32> = targets
                .into_iter()
                .filter(|r| *r != src && known.contains(r))
                .collect();
            if new_targets != old_targets {
                self.vlog_writer.set_out_refs(src, &new_targets);
                changed = true;
            }
        }
        if changed {
            self.persist_dirty_seg_refs()?;
        }
        Ok(changed)
    }

    pub fn gc_once(&mut self) -> Result<Option<GcOutcome>, Error> {
        self.ensure_writable("vlog_gc")?;
        // P1-⑦：活跃段垃圾率过高时先提前封段，否则它永远不是 GC 候选。
        self.maybe_seal_garbage_active()?;
        // vLog 实体一旦回收，更早的快照就可能缺值：把回收下界推到当前保留水位。
        self.note_reclaim_floor(self.min_retained_seqno());
        let gc_opts = GcOptions {
            threshold_ratio: self.opts.vlog_gc_threshold,
            min_garbage_bytes: self.opts.vlog_gc_min_bytes,
            probe_when_stale: true,
        };
        // 活跃段 + 所有被引用的段（版本里的 pin ∪ 内存里尚未落盘的 out-refs）都不能回收：
        // 被引用段的字节还活着，删了等于把别处的值一起删掉。
        //
        // P1-①：先做 pin 精化，死引用条目支撑的陈旧边不再 pin 目标段。
        let active_ids = self.vlog_writer.active_seg_ids();
        self.refine_seg_pins(&active_ids)?;
        let mut exclude: Vec<u32> = active_ids;
        let mut pinned: std::collections::BTreeSet<u32> = self.version.pinned_segments();
        for (_src, refs) in self.vlog_writer.all_out_refs() {
            pinned.extend(refs);
        }
        for id in pinned {
            if !exclude.contains(&id) {
                exclude.push(id);
            }
        }

        // ① 选段
        //
        // 统计口径（DD-009）是保守的：它只在写路径能看见旧 ref 时增长。旧 value
        // 一旦随 flush 进了 SST，后续覆盖写就数不到那段垃圾。因此统计选不出候选时
        // 必须**探测兜底**——否则"覆盖写大 value"这类最典型的 KV 分离负载永远
        // 选不到候选，空间只增不减。
        let (selected, candidates): (Option<u32>, Vec<u32>) = {
            let stats = self.vlog_stats.snapshot();
            let selected = crate::vlog::gc::select_segment(&stats, &gc_opts, &exclude);
            let candidates = match selected {
                Some(s) => vec![s],
                None => stats
                    .segment_ids()
                    .into_iter()
                    .filter(|id| !exclude.contains(id))
                    .take(PROBE_LIMIT)
                    .collect(),
            };
            (selected, candidates)
        };
        let from_probe = selected.is_none();
        if candidates.is_empty() {
            return Ok(None);
        }

        // ② 第一遍：流式扫描，只留**元数据**（off / 键 / 长度），不把整段读进内存
        //
        // 探测模式下**最多试 PROBE_LIMIT 段**：只看最老段会饿死——如果它恰好
        // 大部分仍存活，GC 就永远放弃，垃圾只增不减（W5 场景实测踩到）。
        //
        // 注意：`scan_segment` 会把整段 key+value 收进 Vec（512MB 段 = 512MB 峰值
        // 内存，长稳实测 RSS 3MB → 331MB），这里必须用流式版本。
        let mut chosen: Option<GcChosen> = None;
        for seg_id in candidates {
            let committed = self.vlog_stats.total_bytes(seg_id);
            let mut metas: Vec<GcEntryMeta> = Vec::new();
            // 块条目单独收：它们没有 key、不能单独搬（随分块表重写），只用于
            // CDC 陈旧块回收统计（P1-①）。
            let mut blocks: Vec<(u64, usize)> = Vec::new();
            // 分块表条目的块描述符（与 `metas` 下标对齐），用于判定块存活性。
            let mut chunk_descs: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
            self.vlog_reader.scan_segment_raw(
                seg_id,
                committed,
                |off, total, meta, key, zone| {
                    use crate::types::vlog_entry::{
                        VLOG_META_DEDUP_BLOCK, VLOG_META_DEDUP_CHUNKS,
                    };
                    if meta & VLOG_META_DEDUP_BLOCK != 0 {
                        blocks.push((off, total));
                        return Ok(());
                    }
                    if meta & VLOG_META_DEDUP_CHUNKS != 0 && zone.len() >= 6 {
                        let count = u16::from_le_bytes([zone[4], zone[5]]) as usize;
                        if count > 0 && zone.len() >= 6 + count * 12 {
                            let descs: Vec<(u32, u32)> = (0..count)
                                .map(|i| {
                                    let b = 6 + i * 12 + 4;
                                    (
                                        u32::from_le_bytes([
                                            zone[b],
                                            zone[b + 1],
                                            zone[b + 2],
                                            zone[b + 3],
                                        ]),
                                        u32::from_le_bytes([
                                            zone[b + 4],
                                            zone[b + 5],
                                            zone[b + 6],
                                            zone[b + 7],
                                        ]),
                                    )
                                })
                                .collect();
                            chunk_descs.push((metas.len(), descs));
                        }
                    }
                    metas.push((off, total, key.to_vec(), zone.len()));
                    Ok(())
                },
            )?;
            let scanned = metas.len() as u64;
            // 判活只做一遍：结果放进 `live` 位图，②③ 两遍共用（S5）。
            //
            // 旧实现②③各探一次 `current_ref`，同一条目被查两次 LSM。段里条目数
            // 与 DB 规模无关（512MB 段、4KB value ≈ 13 万条），一次探测几微秒，
            // 多探一遍就是整轮 GC 时间的一半。位图还顺带让"候选段被拒"时能拿到
            // **实测**垃圾量写回计量（DD-009 的保守计数被逐步纠偏）。
            //
            // 口径必须与 `committed_len` 一致：都是 `phys_len`（05 篇 §5）。
            // 用 `key.len() + vlen` 会漏掉 11B 头与 4B 对齐填充，使实测垃圾率
            // 系统性偏低 → 探测模式会误拒本该回收的段。
            let mut live: Vec<bool> = Vec::with_capacity(metas.len());
            let mut garbage_bytes = 0u64;
            let mut has_pinned = false;
            for (off, total, key, vlen) in &metas {
                let old = ValueRef::vlog(seg_id, *off, *vlen as u32);
                let role = self.ref_role(key, old)?;
                let alive = role != RefRole::Dead;
                if role == RefRole::Pinned {
                    has_pinned = true;
                }
                live.push(alive);
                if !alive {
                    garbage_bytes += *total as u64;
                }
            }
            // CDC 陈旧块回收（P1-①）：块没有 key，存活性取决于是否被**存活的**
            // 分块表引用（同段；跨段引用由 pin 保护目标段，目标段不会被选中）。
            // 存活分块表指向的块随表一起重写（算活字节，避免把活数据当垃圾反复搬）；
            // 其余块是陈旧块，计入垃圾字节，本段回收时一并释放。
            let mut live_block_offs: std::collections::BTreeSet<u64> =
                std::collections::BTreeSet::new();
            for (idx, descs) in &chunk_descs {
                if !live.get(*idx).copied().unwrap_or(false) {
                    continue;
                }
                for (belong_seg, boff) in descs {
                    if *belong_seg == seg_id {
                        live_block_offs.insert(*boff as u64);
                    }
                }
            }
            for (off, total) in &blocks {
                if !live_block_offs.contains(off) {
                    garbage_bytes += *total as u64;
                }
            }
            // 实测垃圾量回写计量：即使这一段这轮不回收，下一轮 select 也有据可依。
            self.vlog_stats.set_discardable(seg_id, garbage_bytes);
            // 段里有锚点/更老的保留版本：搬不动（搬移 = 以新 seqno 回写，等于复活
            // 老值），也删不得（老快照要读），只能整段跳过（DD-130）。
            if has_pinned {
                continue;
            }
            // 探测模式要用**实测**垃圾率把关，否则会白搬一遍数据。
            if from_probe {
                let ratio = if committed == 0 {
                    0.0
                } else {
                    garbage_bytes as f64 / committed as f64
                };
                if ratio < self.opts.vlog_gc_threshold {
                    continue;
                }
            }
            chosen = Some((seg_id, committed, scanned, metas, live));
            break;
        }
        let Some((seg_id, committed, scanned, metas, live)) = chosen else {
            return Ok(None);
        };

        // ③ 第二遍：分批把存活条目搬到活跃段（每批 ≤ GC_COPY_BATCH，峰值内存有界）。
        // 存活判定直接用 ② 的位图，不再重探（S5）。
        //
        // 搬运前先让 writer 忘掉本段：否则搬过去的整值/块可能又命中本段里的旧索引
        // 写回指向本段的引用，结果本段被自己 pin 住、永远回收不掉。
        self.vlog_writer.forget_segment(seg_id);
        let mut moved_bytes = 0u64;
        let mut new_refs: GcNewRefs = Vec::new();
        let mut batch: Vec<(Vec<u8>, GcPayload)> = Vec::new();
        let mut batch_bytes = 0usize;
        for (i, (off, total, key, _vlen)) in metas.iter().enumerate() {
            if !live[i] {
                continue; // 垃圾，跳过
            }
            // P3：读**原始字节**而不是解压后的逻辑值，直接原样搬。
            let raw = self.vlog_reader.read_entry_bytes(seg_id, *off, *total)?;
            // 冷数据优化（P2-① 冷段压缩 / P1-② 冷段 CDC）：未压缩、非引用/分块/块的
            // 普通条目转走逻辑值路径，由 `append_cold` 决定是否压缩/切块；
            // 已压缩条目仍原样搬运（不重压，保持 P3 的零重写收益）。
            let cold_rewrite = {
                use crate::types::vlog_entry::{VLOG_META_COMPRESSED, VLOG_META_READER_MASK};
                let meta = raw.get(4).copied().unwrap_or(0);
                let vlen = if raw.len() >= 11 {
                    u32::from_le_bytes([raw[7], raw[8], raw[9], raw[10]]) as usize
                } else {
                    0
                };
                let cold_cdc = self.opts.vlog_cdc != 0 && self.opts.vlog_cdc_cold_only != 0;
                let cold_comp = self.opts.vlog_cold_compression != 0;
                if (cold_cdc || cold_comp)
                    && meta & (VLOG_META_COMPRESSED | VLOG_META_READER_MASK) == 0
                {
                    let mut min_len = usize::MAX;
                    if cold_comp {
                        min_len = min_len.min(self.opts.vlog_compression_min_len as usize);
                    }
                    if cold_cdc {
                        min_len = min_len.min(self.opts.vlog_cdc_min_len as usize);
                    }
                    vlen >= min_len
                } else {
                    false
                }
            };
            // 引用条目的字节里只有 8 字节 `[logical_len][target_off]`，原样搬会指错段。
            let payload = if crate::types::vlog_entry::is_dedup_ref_raw(&raw) || cold_rewrite {
                let (_k, v) = self.vlog_reader.read_entry_raw(seg_id, *off, *total)?;
                GcPayload::Value(v)
            } else {
                GcPayload::Raw(raw)
            };
            let size = match &payload {
                GcPayload::Raw(r) => r.len(),
                GcPayload::Value(v) => v.len(),
            };
            batch_bytes += size;
            batch.push((key.clone(), payload));
            if batch_bytes >= GC_COPY_BATCH {
                let (mut refs, b) = self.copy_batch(&batch)?;
                new_refs.append(&mut refs);
                moved_bytes += b;
                batch.clear();
                batch_bytes = 0;
            }
        }
        if !batch.is_empty() {
            let (mut refs, b) = self.copy_batch(&batch)?;
            new_refs.append(&mut refs);
            moved_bytes += b;
        }
        self.refresh_vlog_stats();
        let moved_entries = new_refs.len() as u64;

        // C9：存活条目已拷到新位置、ref 尚未回写 —— 崩溃后原段仍被引用，绝不能删。
        self.io.crash_point(CrashPoint::DuringGcCopy)?;

        // ④ ref 回写（走标准 WAL + memtable 路径）
        if !new_refs.is_empty() {
            self.write_refs_direct(&new_refs)?;
        }
        // 搬运可能滚出新段、也可能产生新的跨段引用：登记活跃段并把 pin 落盘，
        // 否则下一轮 GC 会把刚被引用的段当垃圾收掉。
        self.record_active_segment()?;
        self.persist_dirty_seg_refs()?;

        // C10：ref 已回写、`DropSegment` 未提交 —— 崩溃后原段仍是 GcSource，GC 重做。
        self.io.crash_point(CrashPoint::AfterGcRefRewrite)?;

        // ⑤ 回收：先 manifest 提交（DropSegment），再删文件、归还 seg_id
        let edit = VersionEdit::DropSegment(seg_id);
        self.manifest.append(&edit)?;
        Arc::make_mut(&mut self.version).apply(&edit);
        self.vlog_reader.drop_segment(seg_id);
        let _ = self
            .io
            .remove(&self.opts.dir.join(crate::vlog::segment_file_name(seg_id)));
        Counters::inc(&self.counters.gc_runs);
        Counters::add(&self.counters.vlog_gc_moved_bytes, moved_bytes);
        self.vlog_writer.release_seg_id(seg_id);
        // 段已不存在，必须从计量里**彻底移除**：否则下一轮 select_candidate 会再次
        // 选中它（垃圾率 100%），而 scan_segment 打不开文件 → SegmentMissing。
        self.vlog_stats.forget(seg_id);

        Ok(Some(GcOutcome {
            seg_id,
            scanned_entries: scanned,
            moved_entries,
            moved_bytes,
            freed_bytes: committed,
            dead: true,
        }))
    }

    /// block cache 统计（07 篇 §6；命中率、占用字节、淘汰/受阻次数）。
    pub fn block_cache_stats(&self) -> BlockCacheStats {
        self.block_cache.stats()
    }

    /// block cache 命中率（0.0 = 还没有读请求）。
    pub fn block_cache_hit_ratio(&self) -> f64 {
        self.block_cache.hit_ratio()
    }

    /// 采集一次指标快照（计数器 + 当前 gauge）。
    pub fn metrics(&self) -> MetricsSnapshot {
        let bcs = self.block_cache.stats();
        let (vlog_live_bytes, vlog_garbage_bytes) = {
            let s = self.vlog_stats.snapshot();
            (s.global_live(), s.global_discardable())
        };
        MetricsSnapshot {
            puts: Counters::get(&self.counters.puts),
            deletes: Counters::get(&self.counters.deletes),
            gets: Counters::get(&self.counters.gets),
            scans: Counters::get(&self.counters.scans),
            flushes: Counters::get(&self.counters.flushes),
            compactions: Counters::get(&self.counters.compactions),
            bg_compactions: Counters::get(&self.counters.bg_compactions),
            bg_compaction_errors: Counters::get(&self.counters.bg_compaction_errors),
            gc_runs: Counters::get(&self.counters.gc_runs),
            gc_auto_runs: Counters::get(&self.counters.gc_auto_runs),
            gc_auto_errors: Counters::get(&self.counters.gc_auto_errors),
            bytes_written: Counters::get(&self.counters.bytes_written),
            compaction_input_bytes: Counters::get(&self.counters.compaction_input_bytes),
            compaction_output_bytes: Counters::get(&self.counters.compaction_output_bytes),
            flush_output_bytes: Counters::get(&self.counters.flush_output_bytes),
            vlog_write_bytes: Counters::get(&self.counters.vlog_write_bytes),
            get_levels_probed_median: self.counters.get_levels.median(),
            stall_slow: Counters::get(&self.counters.stall_slow),
            stall_stop: Counters::get(&self.counters.stall_stop),
            vlog_live_error_bytes: Counters::get(&self.counters.vlog_live_error_bytes),
            vlog_gc_moved_bytes: Counters::get(&self.counters.vlog_gc_moved_bytes),
            l0_files: self.version.l0_count() as u64,
            sst_bytes: self.version.total_bytes(),
            memtable_bytes: self.mem_bytes() as u64,
            vlog_live_bytes,
            vlog_garbage_bytes,
            open_tables: self.tables.open_count() as u64,
            // `Version` 由 DB 独占持有 ⇒ 恒为 1（无泄漏可能，见字段注释）
            live_versions: 1,
            block_cache_hits: bcs.hits,
            block_cache_misses: bcs.misses,
            block_cache_bytes: bcs.bytes_used,
        }
    }

    /// 后台 IO 限速统计：`(被拒绝次数, GC 放行字节, compaction 放行字节)`。
    pub fn io_throttle_stats(&self) -> (u64, u64, u64) {
        let (gc, comp) = self.limiter.granted();
        (self.limiter.throttled(), gc, comp)
    }

    /// vLog 统计（live / discardable / 垃圾率）。
    pub fn vlog_stats(&self) -> VlogStats {
        self.vlog_stats.snapshot()
    }

    /// 关闭数据库。
    ///
    /// **行为**：flush 活跃 memtable → **checkpoint**（补齐 `flush_sync=false` 期间
    /// 攒下的 SST fsync / manifest 提交 / WAL 轮转）→ 同步 WAL → 释放资源。
    ///
    /// 注意这与 12 篇 §2.1 的表述有偏差：设计写的是"**不** flush 活跃 memtable
    /// （不改变持久性契约），未 flush 数据靠 WAL 恢复"。本实现选择 **flush**，
    /// 理由是：① 不改变持久性契约（数据本来就已通过 WAL 落盘，flush 只是把
    /// 重放成本前移）；② 让"关闭后目录里没有待重放的尾巴"，便于运维与备份。
    /// 代价是 `close()` 可能比"直接 drop"慢一次 flush。已登记为 **DD-064**。
    ///
    /// 直接 `drop` 不做 flush：未 flush 的数据靠 WAL 重放恢复（与设计一致）。
    pub fn close(mut self) -> Result<(), Error> {
        // 只读库没有需要落盘的状态：完成一次 flush/WAL sync 会违反"目录字节不变"。
        if self.read_only.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        self.flush()?;
        self.checkpoint()?;
        self.wal_lock().sync()?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // 观测
    // ------------------------------------------------------------------

    pub fn seqno(&self) -> u64 {
        self.seqno.load(AtomicOrdering::Acquire)
    }

    pub fn l0_file_count(&self) -> usize {
        self.version.l0_count()
    }

    pub fn memtable_bytes(&self) -> usize {
        self.mem_bytes()
    }

    /// 最近一次写路径上的停顿评估结果（含上下文，10 篇 §5）。
    pub fn last_stall_event(&self) -> Option<StallEvent> {
        self.last_stall.clone()
    }

    /// table cache 统计（命中率/fd 使用）。
    pub fn table_cache_stats(&self) -> TableCacheStats {
        self.tables.stats()
    }

    /// 当前版本的总字节数（各层之和）。
    pub fn total_sst_bytes(&self) -> u64 {
        self.version.total_bytes()
    }

    // ------------------------------------------------------------------
    // 内部
    // ------------------------------------------------------------------

    fn resolve_found(&self, found: Found) -> Result<Option<Vec<u8>>, Error> {
        // 快路径：内联且非 TTL —— entry 里的 `Vec` 直接 move 出去（零拷贝）。
        // 不能走 `resolve_found_into`：那条路必须"拷进调用方缓冲"，等于多一次分配 + 一次 memcpy。
        if !found.value_ref.is_expire() {
            if let Some(v) = found.inline {
                return Ok(Some(v));
            }
        } else if let Some(v) = &found.inline {
            return Ok(ttl_body(v, self.opts.now_ms()).map(<[u8]>::to_vec));
        }
        if found.value_ref.kind() == RefKind::Delete {
            return Ok(None);
        }
        let mut out = Vec::new();
        let mut stage = Vec::new();
        Ok(
            if self.append_ref_value(found.value_ref, &mut out, &mut stage)? {
                Some(out)
            } else {
                None
            },
        )
    }

    /// 把 [`Found`] 解析成 value 实体并**追加**进 `out`；`true` 表示存在。
    ///
    /// 供 [`Self::get_into`]（复用调用方缓冲）使用；[`Self::get`] 走上面的
    /// 零拷贝快路径，不经过这里。
    fn resolve_found_into(&self, found: Found, out: &mut Vec<u8>) -> Result<bool, Error> {
        let mut stage = Vec::new();
        if let Some(v) = found.inline {
            // 内联 TTL：payload = [expire_ms][value]（DD-095）。
            if found.value_ref.is_expire() {
                return Ok(match ttl_body(&v, self.opts.now_ms()) {
                    Some(body) => {
                        out.extend_from_slice(body);
                        true
                    }
                    None => false,
                });
            }
            out.extend_from_slice(&v);
            return Ok(true);
        }
        self.append_ref_value(found.value_ref, out, &mut stage)
    }

    /// [`Self::get_with_expiry`] 的解析部分：值体 + 绝对过期时刻。
    fn resolve_found_with_expiry(&self, found: Found) -> ExpiryLookup {
        if found.value_ref.kind() == RefKind::Delete {
            return Ok(None);
        }
        let now = self.opts.now_ms();
        if let Some(v) = found.inline {
            if found.value_ref.is_expire() {
                let Some(at) = expire_of(&v) else {
                    return Ok(None);
                };
                if now >= at {
                    return Ok(None);
                }
                // 内联值带 8B 前缀：先把值体 move 出来再去前缀，只搬一次。
                let mut body = v;
                body.drain(..EXPIRY_PREFIX);
                return Ok(Some((body, Some(at))));
            }
            return Ok(Some((v, None)));
        }
        // vLog：读全文；带 TTL 时先解前缀再判过期。
        let mut value = Vec::new();
        self.vlog_reader
            .get_into(
                found.value_ref.seg_id(),
                found.value_ref.offset(),
                found.value_ref.len(),
                &mut value,
            )
            .map_err(|e| map_vlog_error(e, found.value_ref))?;
        if found.value_ref.is_expire() {
            let Some(at) = expire_of(&value) else {
                return Ok(None);
            };
            if now >= at {
                return Ok(None);
            }
            value.drain(..EXPIRY_PREFIX);
            return Ok(Some((value, Some(at))));
        }
        Ok(Some((value, None)))
    }
}

/// TTL 判定 + 去前缀（DD-095）：`now >= expire_ms` ⇒ `None`，否则返回值体。
///
/// 返回的切片借用入参，扫描热路径因此可以把它直接追加进输出缓冲，不复制两次。
fn ttl_body(payload: &[u8], now_ms: u64) -> Option<&[u8]> {
    let at = expire_of(payload)?;
    if now_ms >= at {
        None
    } else {
        Some(&payload[EXPIRY_PREFIX..])
    }
}

/// 从 TTL 值前缀解出绝对过期时刻（小端 u64，DD-095）。
///
/// **只读 8 字节**，不做完整值校验：调用方拿到 `at` 后自行决定是否再去读值体。
fn expire_of(payload: &[u8]) -> Option<u64> {
    let head: [u8; EXPIRY_PREFIX] = payload.get(..EXPIRY_PREFIX)?.try_into().ok()?;
    Some(u64::from_le_bytes(head))
}

/// vLog 读错误 → 引擎错误（段文件缺失时补上引用坐标，便于定位）。
fn map_vlog_error(e: VlogError, r: ValueRef) -> Error {
    match e {
        VlogError::SegmentMissing(id) => Error::Corrupt(format!(
            "vLog 段 {id} 缺失（ref seg={} off={} len={}）",
            r.seg_id(),
            r.offset(),
            r.len()
        )),
        e => Error::Vlog(e),
    }
}

/// 清理 `.tmp` 与孤儿 `.sst`（manifest 未引用）。
fn cleanup_dir(io: &dyn IoBackend, dir: &Path, version: &Version) -> Result<(), Error> {
    for name in io.list_dir(dir).map_err(Error::Io)? {
        let path = dir.join(&name);
        if name.ends_with(".tmp") {
            let _ = io.remove(&path);
            continue;
        }
        if let Some(id) = parse_sst_name(&name) {
            if version.file(id).is_none() {
                let _ = io.remove(&path);
            }
            continue;
        }
        // 05 篇 §9 R6：`DropSegment` 已提交、unlink 之前崩溃 ⇒ 段文件还在，
        // 但 manifest 已经不引用它。不清理就是**永久泄漏一整个段**
        // （默认 512MB），而且 `next_seg_id = max+1` 也不会复用它。
        //
        // 安全性：打开时活跃段尚未创建，所有"合法"段（含上次的活跃段）
        // 都已在 `version.segments` 里，所以凡是不在其中的 `.vlog` 都是孤儿。
        if let Some(seg_id) = crate::vlog::segment::parse_segment_file_name(&name) {
            if !version.segments.iter().any(|s| s.seg_id == seg_id) {
                let _ = io.remove(&path);
            }
        }
    }
    Ok(())
}

fn parse_sst_name(name: &str) -> Option<u64> {
    name.strip_suffix(".sst")?.parse::<u64>().ok()
}

// ---------------------------------------------------------------------------
// 流式扫描游标（M0.3）：解决 `scan_range` 全量物化的问题
// ---------------------------------------------------------------------------

/// 扫描快照：**版本 + memtable 身份**一起冻结。
///
/// # 为什么必须冻结两者
///
/// 只冻结版本（文件集合）是不够的：扫描中途 flush 会把键从 memtable 搬到**快照外**
/// 的新 SST，剩余批次既看不到新 SST、也看不到已清空的 memtable ⇒ **键凭空消失**。
/// 反过来只冻结 memtable 也不够：compaction 会让文件集合漂移。
///
/// 因此快照持有 `Arc<MemTable>`：flush 换的是 `Core.mems` 里的指针，旧 memtable
/// 对象因为被快照引用而继续存活，里面**仍保有已 flush 的全部键** ⇒ 不丢键。
///
/// 口径（与 12 篇 §2.1 一致）：快照创建后新写入的键**可能**可见（写进同一个
/// memtable 的话），但**绝不会丢**已存在的键。
#[derive(Clone)]
pub struct ScanSnapshot {
    /// 文件集合快照。
    pub version: Arc<Version>,
    /// 活跃 memtable 分片身份快照（flush 后旧对象仍存活，P2 多分片）。
    pub mems: Vec<Arc<MemTable>>,
    /// 已冻结 memtable 的身份快照（DD-125）。
    ///
    /// 快照必须把它一起钉住：否则 flush 的 SST 落盘窗口里（数据既不在 `mem`、
    /// 也还不在 `version` 的任何 SST 里）创建的快照会**看不到这批键**。
    pub imm: Vec<Arc<MemTable>>,
    /// 读序号（DD-130）：只返回 `seqno <= read_seq` 的版本。
    ///
    /// 这是快照读一致性的核心 —— 文件集合与 memtable 冻结只保证"键不丢"，
    /// 不保证"看到的版本不变"。冻结 `read_seq` 后，后来写入的新版本（seqno 更大）
    /// 一律被读路径过滤掉。
    pub read_seq: u64,
    /// 存活期引脚：钉住 `read_seq` 这把水位，compaction / vLog GC 据此保留历史版本。
    pub(super) _pin: WatermarkPin,
    /// 快照过期时刻（unix 毫秒，`None` = 不过期，DD-130）。
    ///
    /// 仅由 `snapshot_at` 按 `Options::max_snapshot_age` 设置；内部 `snapshot_now`
    /// 恒为 `None`。所有走快照的读（`scan_page*` / `scan_rows*`）都会先查它：
    /// 超过就不读，直接返回 `SNAPSHOT_TOO_OLD`(14)。
    pub expires_at: Option<u64>,
    /// 是否为"历史时点"快照（`read_seq` 早于创建时刻的 seqno，DD-130）。
    ///
    /// 历史快照的每次读都要复核回收下界：并发 compaction 可能在"检查下界 →
    /// 钉水位"之间完成一轮回收（它算 `min_retained` 时还没有这把水位）。
    /// 一旦发现 `read_seq < reclaim_floor`，立即返回 14 —— **宁可报错，也不返回
    /// 更新的值**（静默读到新值是最坏的失败模式）。
    pub historical: bool,
}

impl ScanSnapshot {
    /// 快照可见性上界（DD-130）：之后写入的版本（`seqno > 本值`）一律不可见。
    pub fn seqno(&self) -> u64 {
        self.read_seq
    }
}

/// 流式扫描游标：按批返回，**峰值内存与批大小成正比，与范围大小无关**。
///
/// # 为什么需要它
///
/// `scan_range` 把整个区间物化成 `Vec<KeyValue>`。跨语言封装（FFI）时这既没法
/// 流式返回，调用方也无法控制内存 —— 一次全库扫描会在 Rust 堆里分配数 GB。
///
/// # 设计取舍：不逃逸迭代器
///
/// 归并迭代器借用 memtable（`SkipIter<'a>`），而游标要能独立于锁存活，因此**不能**
/// 持有迭代器（自引用在安全 Rust 里做不到）。改为游标持有 `(lo, hi, after)`，
/// 每批重新定位：
///
/// - 代价：每批一次 O(log n) 定位 + 一次文件剪枝；
/// - 收益：**批与批之间不持锁** —— 长扫描完全不会阻塞写（比"全程持读锁"更好）。
///
/// # 一致性
///
/// 与 `scan_range` 相同的口径（12 篇 §2.1）：文件集合是每批时点的，memtable 是活的。
/// 游标保证**不会重复返回同一个 key**（靠 `after` 排他下界）。
pub struct ScanCursor<'a> {
    db: &'a DB,
    /// 创建游标时的扫描快照：文件集合与 memtable 身份都冻结。
    snapshot: ScanSnapshot,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
    /// 上一批最后一个 key（排他下界）。
    after: Option<Vec<u8>>,
    /// [`ScanCursor::seek`] 设置的**含**起点（`None` = 从 `lo` 开始）。
    at: Option<Vec<u8>>,
    done: bool,
}

impl<'a> ScanCursor<'a> {
    /// 取下一批（最多 `n` 条）。返回空 `Vec` 表示已扫完。
    ///
    /// `n` 会被夹到 ≥1：传 0 没有意义，且会让"还有下一行"的判定退化成死循环。
    pub fn next_batch(&mut self, n: usize) -> Result<Vec<KeyValue>, Error> {
        if self.done {
            return Ok(Vec::new());
        }
        // seek 的含起点与 `lo` 取较大者：seek 不能把游标带出创建时给的区间。
        let lo_eff: Option<Vec<u8>> = match (&self.at, &self.lo) {
            (Some(a), Some(l)) => Some(if a > l { a.clone() } else { l.clone() }),
            (Some(a), None) => Some(a.clone()),
            (None, Some(l)) => Some(l.clone()),
            (None, None) => None,
        };
        let (rows, has_more) = self.db.scan_page_with(
            &self.snapshot,
            lo_eff.as_deref(),
            self.after.as_deref(),
            self.hi.as_deref(),
            n.max(1),
        )?;
        if let Some((k, _)) = rows.last() {
            self.after = Some(k.clone());
        }
        if !has_more {
            self.done = true;
        }
        Ok(rows)
    }

    /// 定位到第一个 `>= key` 的键（M3）；`key` 小于创建时的 `lo` 时仍从 `lo` 开始。
    ///
    /// seek 之后 `after` 被清空，游标从新位置继续；已 `done` 的游标会被重新激活。
    pub fn seek(&mut self, key: &[u8]) {
        self.after = None;
        self.at = Some(key.to_vec());
        self.done = false;
    }

    /// 是否已扫完（最后一页已经取过）。
    pub fn is_done(&self) -> bool {
        self.done
    }
}

// ---------------------------------------------------------------------------
// 反向游标（M3）
// ---------------------------------------------------------------------------

/// `[lo, hi)` 的**反向**流式游标：按键降序返回，逐批物化。
///
/// 与 [`ScanCursor`] 同一套取舍（不逃逸迭代器、批间不持锁）：游标持有
/// `(lo, hi, before)`，每批重新定位。`before` 是**排他上界**，取上一批的最后一个
/// （最小）key 即可保证**不重复返回**同一个 key。
///
/// 一致性口径与 `scan_range_rev` 相同：文件集合冻结在创建时点，memtable 是活的。
pub struct RevScanCursor<'a> {
    db: &'a DB,
    snapshot: ScanSnapshot,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
    /// 上一批最后一个 key（排他上界）。
    before: Option<Vec<u8>>,
    done: bool,
}

impl<'a> RevScanCursor<'a> {
    /// 取下一批（最多 `n` 条，键降序）。返回空 `Vec` 表示已扫完。
    pub fn next_batch(&mut self, n: usize) -> Result<Vec<KeyValue>, Error> {
        if self.done {
            return Ok(Vec::new());
        }
        let (rows, has_more) = self.db.scan_page_rev_with(
            &self.snapshot,
            self.lo.as_deref(),
            self.before.as_deref(),
            self.hi.as_deref(),
            n.max(1),
        )?;
        if let Some((k, _)) = rows.last() {
            self.before = Some(k.clone());
        }
        if !has_more {
            self.done = true;
        }
        Ok(rows)
    }

    /// 定位到最后一个 `< key` 的键（M3，反向语义）；已 `done` 的游标会被重新激活。
    pub fn seek(&mut self, key: &[u8]) {
        self.before = Some(key.to_vec());
        self.done = false;
    }

    /// 是否已扫完（最后一页已经取过）。
    pub fn is_done(&self) -> bool {
        self.done
    }
}

// ---------------------------------------------------------------------------
// 对外门面：`DB` 包装 `RwLock<Core>`，使其 `Send + Sync`
// ---------------------------------------------------------------------------

/// 对外门面（12 篇 §3）。
///
/// # 并发模型（DD-125 / DD-127）
///
/// 内部是 `Arc<CoreLock<Core>>` + 两把编排锁：
///
/// - **读**（`get`/`multi_get`/`scan`/`scan_range`/各类统计）：取读锁 ⇒ **多读并发**；
/// - **写**（`put`/`delete`/`write`）：先取 `write_mu` 串行化写者，`core` 写锁只在
///   "追加 WAL + 写 memtable + 提交 bookkeeping" 的短临界区里取；flush 的 SST 落盘在
///   锁外执行（DD-125）；
/// - **compaction**：由后台 worker（线程名 `ebony-compaction`）执行，每轮持
///   `compact_mu`，只在 prepare / commit 短临界区取 `core` 写锁（DD-127）；
///   手动维护（`compact_range` / `drop_range` / `gc_once` / `backup_to` 等）
///   同样走 `compact_mu`，与 worker 互斥。
///
/// 为什么不是"在 FFI 层套一把 `Mutex<DB>`"：那会把读也串起来，`scan` 持锁期间其它
/// 读全部阻塞。用 `RwLock` 后多读互不阻塞；写只在毫秒级以下的短临界区里挡住读者
/// （长 IO 都在锁外，见 `docs/ops/lock-order.md`）。
///
/// # 锁中毒
///
/// 某线程 panic 导致锁中毒时，本层用 `into_inner()` **继续工作**而不是永久报错：
/// 数据在磁盘上、重启可恢复；把整个库变成"永久不可用"比继续服务更糟。
/// 快照 / 游标持有的**独立读句柄**（DD-130）。
///
/// 只持 `core` 的一个 `Arc`，不再借 `DB`：因此 C ABI 的快照与游标可以比
/// `ebony_db_t` 活得久（`ebony_db_free` 只关后台线程与 WAL；已打开的 SST 句柄、
/// 版本链与 memtable 仍在 `core` 里，直到最后一个句柄释放）。这样 C 侧只需要
/// 记住一条规则：**快照/游标各自归还，不必先归还 db**。
#[derive(Clone)]
pub struct ReadHandle {
    core: Arc<CoreLock<Core>>,
}

impl ReadHandle {
    fn r(&self) -> crate::core_lock::CoreReadGuard<'_, Core> {
        // LOCK-ORDER: L3 db-core
        self.core.read()
    }

    /// 见 [`DB::get_at`]。
    pub fn get_at(&self, snapshot: &ScanSnapshot, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.r().get_at(snapshot, key)
    }

    /// 见 [`DB::scan_page_with`]。
    pub fn scan_page_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page(snapshot, lo, after, hi, Some(limit.max(1)), false)
    }

    /// 见 [`DB::scan_page_rev_with`]。
    pub fn scan_page_rev_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page_rev(snapshot, lo, before, hi, Some(limit.max(1)), false)
    }

    /// 见 [`DB::scan_page_key_only_with`]。
    pub fn scan_page_key_only_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page(snapshot, lo, after, hi, Some(limit.max(1)), key_only)
    }

    /// 见 [`DB::scan_page_rev_key_only_with`]。
    pub fn scan_page_rev_key_only_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page_rev(snapshot, lo, before, hi, Some(limit.max(1)), key_only)
    }

    /// 流式一批扫描并**直接序列化**进 `out`（C ABI 批量游标的底层）。
    ///
    /// 布局（小端）：`[u32 n_rows]` + 每行 `[u32 klen][u32 vlen][key…][value…]`。
    /// `out` 由调用方跨批复用（只做一次 `clear`），因此每批的开销是
    /// "值从 vLog/SST 直接落到 `out`"这一次拷贝，没有中转缓冲、没有逐行分配。
    ///
    /// 返回 `(行数, has_more)`；`last_key` 若给出则被覆写为**最后一行**的 key
    /// （游标据此续扫，省掉解析整批缓冲）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_serialize_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        reverse: bool,
        out: &mut Vec<u8>,
        last_key: Option<&mut Vec<u8>>,
    ) -> Result<(usize, bool), Error> {
        let limit = Some(limit.max(1));
        out.clear();
        out.extend_from_slice(&0u32.to_le_bytes()); // 行数占位
        let (count, has_more) = if reverse {
            self.r()
                .scan_rows_rev(snapshot, lo, after, hi, limit, false, false, out, last_key)
        } else {
            self.r()
                .scan_rows(snapshot, lo, after, hi, limit, false, false, out, last_key)
        }?;
        out[0..4].copy_from_slice(&(count as u32).to_le_bytes());
        Ok((count, has_more))
    }

    /// 流式一批扫描并按 **v2 帧**序列化（DD-122 / DD-123）。
    ///
    /// 布局（小端）：`[u32 n_rows]` + 每行
    /// `[u32 klen][u32 vlen][u64 expires_at][key…][value…]`。
    ///
    /// - `expires_at = 0` 表示无 TTL；
    /// - `key_only = true` 时 `vlen = 0`，值体不读（TTL 值在 vLog 里时仍需读一次判过期）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_serialize_v2(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        reverse: bool,
        key_only: bool,
        out: &mut Vec<u8>,
        last_key: Option<&mut Vec<u8>>,
    ) -> Result<(usize, bool), Error> {
        let limit = Some(limit.max(1));
        out.clear();
        out.extend_from_slice(&0u32.to_le_bytes());
        let (count, has_more) = if reverse {
            self.r().scan_rows_rev(
                snapshot, lo, after, hi, limit, key_only, true, out, last_key,
            )
        } else {
            self.r().scan_rows(
                snapshot, lo, after, hi, limit, key_only, true, out, last_key,
            )
        }?;
        out[0..4].copy_from_slice(&(count as u32).to_le_bytes());
        Ok((count, has_more))
    }

    /// 流式迭代器（F4），见 [`DB::stream_iter`]。
    pub fn stream_iter(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Result<StreamIter, Error> {
        // 极短读锁：只取快照句柄与按区间剪枝后的 SST（不搬数据）。
        let (snapshot, ssts) = {
            let core = self.r();
            let snapshot = core.snapshot_now();
            let ssts = core.scan_ssts(&snapshot, lo, None, hi)?;
            (snapshot, ssts)
        };
        // `MergingIter<'static>`：来源里没有借用 memtable 的游标（mem 侧用自有游标）。
        let mut merge = MergingIter::new(None, ssts);
        merge.set_read_seq(Some(snapshot.read_seq));
        // 新鲜度顺序与 `scan_page` 相同：mem → 冻结 memtable → L0 → L1…。
        // mem 来源之间由 seqno 决胜负（`read_seq` 已钉住），插入顺序不影响结果。
        for m in &snapshot.mems {
            merge.add_owned_mem(m.owned_iter(lo));
        }
        for m in &snapshot.imm {
            merge.add_owned_mem(m.owned_iter(lo));
        }
        if let Some(l) = lo {
            // SST 侧的起点；mem 侧在 `owned_iter(lo)` 里已定位。
            merge.seek(l)?;
        }
        Ok(StreamIter {
            handle: self.clone(),
            snapshot,
            merge,
            buf: RowBuf::default(),
            key_out: Vec::new(),
            value: Vec::new(),
            stage: Vec::new(),
            lo: lo.map(<[u8]>::to_vec),
            hi: hi.map(<[u8]>::to_vec),
        })
    }
}

/// 流式迭代器吐出的一行：只在 `next()` 的调用栈内有效。
///
/// 不复用 `(Vec<u8>, Vec<u8>)` 是为了**零拷贝出栈**：`key` / `value` 直接指向
/// 迭代器的复用缓冲，下一次 `next()` 会覆写它们。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRef<'a> {
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// 流式迭代器（F4）：**一次**建归并器，逐行前进。
///
/// 解决的问题：`ScanCursor` 每批都要重建归并器 —— 每个参与归并的 SST 都要
/// 解析索引、载入 block、核对校验和。实测（200k 行、6 个 L7 文件）每次重定位
/// ≈15µs，批大小 16 时每行成本 1.16µs vs 大批 0.22µs（5.4×）；批大小 1 时 74×。
///
/// 与游标相比的取舍：
/// - 不再借用 `&DB`，持 `ReadHandle`（`Arc`）+ 快照，因此可以比 `DB` 活得久；
/// - 每行在一次**极短**读锁内解值（只为读 vLog 与判 TTL），批间不持锁；
/// - 内存与区间无关：每个来源最多驻留一个 block，加两个复用缓冲；
/// - 只支持正向，且语义按快照（`scan_range` 同口径：TTL 过期行丢弃、墓碑不返回）。
pub struct StreamIter {
    /// 读句柄：每行短暂取读锁解值；也让迭代器在 `DB` 关闭后继续把已打开的
    /// 快照读完（与游标同一条契约：句柄各自归还，不必先归还 db）。
    handle: ReadHandle,
    /// 建迭代器时的快照：水位一旦被 compaction/vLog GC 越过就返回 `SNAPSHOT_TOO_OLD`。
    snapshot: ScanSnapshot,
    /// 自有归并器（不含借用 memtable 的游标）。
    merge: MergingIter<'static>,
    buf: RowBuf,
    /// 当前行的 key（`Row` 的借用不能跨迭代，故拷进这里）。
    key_out: Vec<u8>,
    value: Vec<u8>,
    /// vLog 解压等用的中转缓冲（与 `scan_page` 同一套复用策略）。
    stage: Vec<u8>,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
}

impl StreamIter {
    /// 下一行；`None` 表示读完（此后可继续调用，仍返回 `None`）。
    ///
    /// 返回的 [`EntryRef`] 借用 `self`，下一次调用即失效 —— 需要跨行保留就自行
    /// `to_vec()`。
    ///
    /// 不实现 `Iterator`：`Item` 必须从 `&mut self` 借出（`EntryRef<'_>`），
    /// 而 trait 要求 `Item` 与借用无关；改名又会背离"迭代器"的直觉。
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<EntryRef<'_>>, Error> {
        if !self.advance()? {
            return Ok(None);
        }
        Ok(Some(EntryRef {
            key: self.key_out.as_slice(),
            value: self.value.as_slice(),
        }))
    }

    /// 前进到下一行**可返回**的行（跳过墓碑、TTL 过期行与区间外的行）；
    /// `false` 表示读完。行内容留在 `key_out` / `value` 里。
    ///
    /// 单独成函数是为了让 `Row` 对 `buf` 的借用**不跨迭代**：`next` 若把
    /// `row.key` 直接返回出去，借用就活过 `&mut self` 的整个生命周期，
    /// 下一轮再借 `buf` 会被拒绝。代价是每行多一次 key 拷贝（user key 通常 <32B）。
    fn advance(&mut self) -> Result<bool, Error> {
        loop {
            let Some(row) = self.merge.next_row(&mut self.buf)? else {
                return Ok(false);
            };
            if let Some(h) = &self.hi {
                if row.key >= h.as_slice() {
                    return Ok(false); // 键升序 ⇒ 后续都不在区间内
                }
            }
            if let Some(l) = &self.lo {
                if row.key < l.as_slice() {
                    continue; // 只用 SST 剪枝时首行可能早于 lo
                }
            }
            self.value.clear();
            {
                // LOCK-ORDER: L3 db-core（只为解值与判 TTL，取锁时间与单行同量级）
                let core = self.handle.r();
                core.check_snapshot_age(&self.snapshot)?;
                if core
                    .row_payload_into(&row, &mut self.value, &mut self.stage, false)?
                    .is_none()
                {
                    continue; // TTL 过期（DD-095）
                }
            }
            self.key_out.clear();
            self.key_out.extend_from_slice(row.key);
            return Ok(true);
        }
    }

    /// 本次迭代钉住的读水位（快照 seqno）。
    pub fn read_seq(&self) -> u64 {
        self.snapshot.read_seq
    }
}

pub struct DB {
    /// 后台 flush worker（S5）。**同样必须声明在 `core` 之前**（Drop 顺序）。
    bg_flush: Option<bg_flush::Worker>,
    /// 后台 compaction worker（DD-127）。**必须声明在 `core` 之前**：字段按声明
    /// 顺序 Drop，线程要先 join（它会读 `core`），否则可能在 `Core` 已销毁后
    /// 访问它。`close` 里也先把它置 `None` 再取走 `core`。
    bg: Option<bg::Worker>,
    /// 用 `Arc` 而不是裸 `RwLock`：后台 worker 需要一份独立于 `DB` 的句柄。
    core: Arc<CoreLock<Core>>,
    /// 目录副本：`dir()` 要返回 `&Path`，而引用无法穿过锁守卫。
    dir: PathBuf,
    /// **写者串行化锁**（DD-125）：与 `core` 的写锁是两把独立的锁。
    ///
    /// 写者先拿它 → 再短持 `core` 写锁只做"追加 WAL + 写 memtable" → 释放 `core`
    /// 写锁后，在**锁外**跑 flush / compaction 的长 IO。这样读者只会在那些短的
    /// 临界区里等，不会因为一次全量落盘被阻塞整个 SST 写入过程。
    write_mu: Mutex<()>,
    /// **compaction 串行化锁**（L2，DD-127）：后台 worker 与手动维护
    /// （`compact_range` / `drop_range` / `gc_once` / 显式 `flush`）不能同时改版本
    /// —— 两边都按 prepare 时的版本挑计划，交叉提交会重复删文件。
    ///
    /// worker 一整轮（prepare → 锁外 run → commit）都持它，因此手动维护要等一次
    /// compaction 做完；反过来 worker 不持 `write_mu`，写者不会被它拖住。
    compact_mu: Arc<Mutex<()>>,
    /// 组提交共享状态（DD-132）：与 `Core` 共用；`CommitHandle` 也持一份，
    /// 因此句柄可以比 `DB` 活得久（关闭后等待返回 `CLOSED`）。
    commits: Arc<CommitState>,
    /// 与 `Core` 同一个 IO 后端：锁外 fsync 之后要触发 C3 崩溃点（DD-028）。
    io: Arc<dyn IoBackend>,
    /// 单条写是否启用快路径（P2）：非内存模式/非只读（单分片同样走快路径）。
    fast_write: bool,
}

impl std::fmt::Debug for DB {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // LOCK-ORDER: L3 db-core
        let g = self.core.read();
        std::fmt::Debug::fmt(&*g, f)
    }
}

impl DB {
    /// 用默认 IO 后端打开（`SyncIo`）。
    pub fn open(opts: Options) -> Result<Self, Error> {
        Self::from_core(Core::open(opts)?)
    }

    /// 用指定 IO 后端打开（故障注入、io_uring 等）。
    pub fn open_with_io(opts: Options, io: Arc<dyn IoBackend>) -> Result<Self, Error> {
        Self::from_core(Core::open_with_io(opts, io)?)
    }

    /// 包一层门面并按需启动后台 compaction worker（DD-127）。
    ///
    /// 只在「允许写入 + 开了 compaction + 开了 `background_compaction`」时启动：
    /// 只读库不需要（也不能碰盘），`compaction_enabled=false` 时无人消费请求。
    /// 线程创建失败（fd/内存耗尽）**不致命**：退回 DD-125 的同步路径，写者仍能
    /// 在 Stop 水位自己压。
    fn from_core(core: Core) -> Result<Self, Error> {
        let dir = core.opts.dir.clone();
        let want_bg =
            core.opts.background_compaction && core.opts.compaction_enabled && !core.opts.read_only;
        let want_bg_flush = core.opts.background_flush && !core.opts.read_only;
        let commits = Arc::clone(&core.commits);
        let io = Arc::clone(&core.io);
        let fast_write = !core.opts.in_memory && !core.opts.read_only;
        let core = Arc::new(CoreLock::new(core));
        let compact_mu = Arc::new(Mutex::new(()));
        let bg = if want_bg {
            bg::Worker::start(Arc::clone(&core), Arc::clone(&compact_mu))
        } else {
            None
        };
        // 后台 flush 复用 compaction worker 的唤醒句柄：新 L0 落盘后要叫醒压缩方。
        let bg_flush = if want_bg_flush {
            bg_flush::Worker::start(Arc::clone(&core), bg.as_ref().map(bg::Worker::waker))
        } else {
            None
        };
        Ok(DB {
            bg_flush,
            bg,
            core,
            dir,
            write_mu: Mutex::new(()),
            compact_mu,
            commits: Arc::clone(&commits),
            io,
            fast_write,
        })
    }

    /// 取读锁（中毒时继续）。
    fn r(&self) -> crate::core_lock::CoreReadGuard<'_, Core> {
        // LOCK-ORDER: L3 db-core
        self.core.read()
    }

    /// 取写锁（中毒时继续）。
    fn w(&self) -> crate::core_lock::CoreWriteGuard<'_, Core> {
        // LOCK-ORDER: L3 db-core
        self.core.write()
    }

    // ---- 写入编排（DD-125：锁外 flush / compaction） ----

    /// 所有写入的统一入口：串行化写者 → 锁外泄压 → 短锁应用写 → 锁外泄压。
    ///
    /// 关键点：写者用**独立的** `write_mu` 串行化，`core` 写锁只在"追加 WAL +
    /// 写 memtable"这种快操作里短持；flush / compaction 的长 IO 在释放 `core`
    /// 写锁之后跑，读者不被长时间阻塞。
    fn write_staged<T, F>(&self, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Core) -> Result<T, Error>,
    {
        self.write_staged_mode(WalSyncMode::Deferred, f)
    }

    /// 同 [`Self::write_staged`]，但指定 WAL 同步模式（`write_async` 用 `Async`）。
    ///
    /// # 锁与 fsync（DD-132）
    ///
    /// 应用写只在 `db-write-mu` + `db-core` 短临界区内完成；随后**释放两把锁**
    /// 再 fsync（组提交 leader 可合并同组写者）。因此 fsync 期间不持有任何
    /// 写路径的锁（计划 §6 约束 2/3）。
    fn write_staged_mode<T, F>(&self, mode: WalSyncMode, f: F) -> Result<T, Error>
    where
        F: FnOnce(&mut Core) -> Result<T, Error>,
    {
        // 0) `Slow` 水位的真实背压（04 篇 §8）：在**拿写锁之前**睡一小段。
        //
        // 必须放在 `write_mu` 之前：拿到写锁再睡会把所有写者串成一条队，
        // N 个写者各睡 1ms 就变成 N ms 的串行停顿（RocksDB 同样在取写互斥前 delay）。
        // 延迟只读一次 core（短读锁），不采集 stall 现场、不分配。
        let delay = {
            let core = self.r();
            core.stall.slow_delay(&core.version, core.imm.len())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        // LOCK-ORDER: L1 db-write-mu → L3 db-core（L3 只在短临界区内取）
        let writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        // 1) 写前泄压：WAL 逼近上限 / memtable 超限 / L0 到 Stop 时先做 staged 维护。
        self.relieve()?;
        // 2) 应用写入（短持写锁，不含长 IO）。
        let (out, target) = {
            let mut core = self.w();
            core.wal_sync_mode = mode;
            let r = f(&mut core);
            core.wal_sync_mode = WalSyncMode::Inline;
            let out = r?;
            // 自动 GC 的空闲判据（S5）：任何一次成功写入都算"忙"。
            core.last_write_ms
                .store(core.opts.now_ms(), AtomicOrdering::Release);
            (out, core.pending_sync.take())
        };
        // 3) 锁外 fsync：组提交在这里合并（`Async` 没有同步点，直接跳过）。
        drop(writer);
        if mode != WalSyncMode::Async {
            if let Some(t) = target {
                self.drive_sync(&t)?;
            }
        }
        // 4) 写后泄压：memtable 可能已超写缓冲 ⇒ staged flush（必要时连带 compaction）。
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.relieve()?;
        Ok(out)
    }

    /// 锁外消费同步点：leader 失败时让写路径 fail-stop（转只读）。
    fn drive_sync(&self, target: &SyncTarget) -> Result<(), Error> {
        // P1-3：leader 先刷 vLog，再在两次 fsync 之间触发 C2 崩溃点，最后刷 WAL。
        let after_vlog = || -> Result<(), Error> {
            self.io.crash_point(CrashPoint::AfterVlogSyncBeforeWalSync)?;
            Ok(())
        };
        match self.commits.commit_with(target, &after_vlog) {
            Ok(()) => {
                // C3：WAL 已落盘（可能是 leader 顺带刷的组）—— 此后崩溃必须能重放。
                self.io.crash_point(CrashPoint::AfterWalSync)?;
                Ok(())
            }
            Err(e) => {
                if is_fatal_write_error(&e) {
                    self.w().read_only.store(true, AtomicOrdering::Release);
                }
                Err(e)
            }
        }
    }

    /// 按水位做 staged flush / compaction（**不持 `core` 写锁执行长 IO**）。
    fn relieve(&self) -> Result<(), Error> {
        // 容量 / WAL 水位 → flush（把 memtable 落成 L0，锁外写 SST）
        loop {
            let (need, hard) = {
                let core = self.r();
                let wal_hot = !core.opts.in_memory && core.wal_hot();
                // `hard`：写者必须等 flush 做完才能继续的条件 —— WAL 逼近上限
                // （要轮转）或冻结块已经排到队列上限（再多就超内存预算）。
                let hard = wal_hot || core.imm.len() >= bg_flush::QUEUE_DEPTH;
                (core.flush_needed(), hard)
            };
            if !need {
                break;
            }
            match &self.bg_flush {
                Some(fw) => {
                    // 交给后台 worker；不 hard 时写者直接继续（S5 的核心收益）。
                    fw.request();
                    if !hard {
                        break;
                    }
                    fw.wait_idle()?;
                }
                None => self.flush_staged_batch()?,
            }
        }
        // L0 到 Stop 水位 → compaction（必要时先把 memtable 落下去）
        loop {
            let stop = {
                let core = self.r();
                // 用 `should_stop` 而不是 `event`：后者要按层分配 `level_bytes`，
                // 而这里只关心等级，免得把一次分配压到每次写上。
                core.stall.should_stop(&core.version, core.imm.len())
            };
            if !stop {
                break;
            }
            let has_pending = {
                let core = self.r();
                !core.mems_empty() || !core.imm.is_empty()
            };
            if has_pending {
                self.flush_pending()?;
            }
            // DD-127：先让后台 worker 压（它会顺带处理 soft 水位以上的积压）。
            // 持 `write_mu` 等它是安全的 —— worker 从不取 `write_mu`，所以不存在
            // 互相等待；这也是"后台压不动时"唯一能把错误带回写者的地方。
            if let Some(bg) = &self.bg {
                bg.request();
                bg.wait_idle()?;
            }
            // 后台没压够（或被限速配额挡住）才同步兜底：Stop 水位必须在这里被
            // 消掉，否则下面的写入门禁会拒绝本次写。
            let rounds = self.compact_staged()?;
            if rounds == 0 {
                break; // 无法再压（如 compaction_enabled=false），交给写入门禁拒绝
            }
        }
        Ok(())
    }

    /// 把残留 memtable 全部落成 SST。
    ///
    /// 有后台 flush worker 时**先等它**（避免同一次冻结被两边各写一个 SST），
    /// worker 消化完 `imm` 后再由调用方补齐"未到水位但显式要求落盘"的部分。
    /// 调用方必须持 `write_mu`（写者不会在等待期间新增 memtable）。
    fn flush_pending(&self) -> Result<(), Error> {
        if let Some(fw) = &self.bg_flush {
            fw.request();
            fw.wait_idle()?;
        }
        while {
            let core = self.r();
            !core.mems_empty() || !core.imm.is_empty()
        } {
            self.flush_staged_batch()?;
        }
        Ok(())
    }

    /// 等后台 flush worker 空下来（维护路径在直接操作 `Core` 之前调用）。
    fn wait_flush_worker(&self) -> Result<(), Error> {
        match &self.bg_flush {
            Some(fw) => fw.wait_idle(),
            None => Ok(()),
        }
    }

    /// 一次 staged flush：`prepare`（短锁）→ `run`（锁外）→ `commit`（短锁）。
    fn flush_staged(&self) -> Result<(), Error> {
        let Some(task) = self.w().flush_prepare()? else {
            return Ok(());
        };
        match Core::flush_run(&task) {
            Ok(info) => {
                self.w().flush_commit(task, info)?;
                // 新 L0 文件可能已把该层推过 soft 水位：叫醒后台 worker（非阻塞）。
                // 写者不等它 —— 这正是 DD-127 的目的；真要等（Stop 水位 / 显式
                // flush）会在调用点 `request + wait_idle`。
                if let Some(bg) = &self.bg {
                    bg.request();
                }
                Ok(())
            }
            Err(e) => {
                self.w().flush_rollback(task);
                Err(e)
            }
        }
    }

    /// 批量 staged flush（P2 多分片写扩展性）：把当前所有可冻结的 memtable 一次
    /// 取出，**锁外并行**写各自的 SST，再按旧 → 新顺序逐个提交。
    ///
    /// 只有 `write_memtables > 1` 才走并行：`write_memtables == 1` 只有单块，
    /// 直接退回逐块串行的 [`Self::flush_staged`]。
    fn flush_staged_batch(&self) -> Result<(), Error> {
        if self.r().opts.write_memtables <= 1 {
            return self.flush_staged();
        }
        // 1) 短写锁内把所有待落盘块取出（旧 → 新）。
        let mut tasks = Vec::new();
        {
            let mut core = self.w();
            loop {
                match core.flush_prepare() {
                    Ok(Some(t)) => tasks.push(t),
                    Ok(None) => break,
                    Err(e) => {
                        // 取出失败：把已取出的块按新 → 旧放回 imm，恢复原顺序。
                        for t in tasks.into_iter().rev() {
                            core.flush_rollback(t);
                        }
                        return Err(e);
                    }
                }
            }
        }
        let n = tasks.len();
        if n == 0 {
            return Ok(());
        }
        // 2) 锁外执行 SST 写盘：每个块写独立文件，块间不共享可变状态。
        let results: Vec<Result<SstInfo, Error>> = if n == 1 {
            vec![Core::flush_run(&tasks[0])]
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                for (i, task) in tasks.iter().enumerate() {
                    let tx = tx.clone();
                    scope.spawn(move || {
                        let _ = tx.send((i, Core::flush_run(task)));
                    });
                }
            });
            drop(tx);
            let mut slots: Vec<Option<Result<SstInfo, Error>>> = (0..n).map(|_| None).collect();
            for (i, r) in rx.iter() {
                slots[i] = Some(r);
            }
            slots
                .into_iter()
                .map(|o| o.expect("并行 flush 工作线程必须回传每个块的结果"))
                .collect()
        };
        // 3) 短写锁内按旧 → 新提交；失败块及后续块按新 → 旧放回 imm。
        let mut core = self.w();
        let mut iter = tasks.into_iter().zip(results);
        let mut committed = 0usize;
        while let Some((task, res)) = iter.next() {
            match res {
                Ok(info) => {
                    // 还有后续块（或后续会回滚回 imm）时禁止轮转 WAL：旧 WAL 里
                    // 仍有未落盘块的数据，提前轮转并删旧 WAL 会丢数据。
                    let more = committed + 1 < n;
                    match core.flush_commit_more(task, info, more) {
                        Ok(()) => committed += 1,
                        Err(e) => {
                            let mut rest: Vec<FlushTask> = iter.map(|(t, _)| t).collect();
                            for t in rest.drain(..).rev() {
                                core.flush_rollback(t);
                            }
                            return Err(e);
                        }
                    }
                }
                Err(e) => {
                    // 本块写 SST 失败：前序已提交（提交时 more=true，未轮转 WAL），
                    // 本块及后续块按新 → 旧放回 imm。
                    let mut rest = vec![task];
                    rest.extend(iter.map(|(t, _)| t));
                    for t in rest.drain(..).rev() {
                        core.flush_rollback(t);
                    }
                    return Err(e);
                }
            }
        }
        drop(core);
        if let Some(bg) = &self.bg {
            bg.request();
        }
        Ok(())
    }
    ///
    /// 返回本轮执行的 compaction 次数（0 表示没有可压的计划）。
    ///
    /// 全程持 `compact_mu`（L2）：版本只能有一个推进者 —— 后台 worker 若在用
    /// prepare 时的旧版本做计划，两边交叉提交会重复删文件（DD-127）。
    fn compact_staged(&self) -> Result<usize, Error> {
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut rounds = 0usize;
        loop {
            let Some(task) = self.w().compact_prepare()? else {
                break;
            };
            rounds += 1;
            if rounds > 100 {
                break;
            }
            let outcome = Core::compact_run(&task)?;
            self.w().compact_commit(&task.plan, false, outcome)?;
        }
        Ok(rounds)
    }

    // ---- 读（并发） ----

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.r().get(key)
    }

    /// 在快照上点查（DD-130）：`snapshot_at` 取到的时间点视图 + [`Self::get`] 的语义。
    pub fn get_at(&self, snapshot: &ScanSnapshot, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.r().get_at(snapshot, key)
    }

    /// 点查并返回过期时刻（DD-122）：`Some((value, Some(unix_ms)))` = 带 TTL。
    ///
    /// 语义与 [`Self::get`] 完全一致：已过期的 key 返回 `None`，不暴露"已过期的
    /// 过期时刻"。`None` 的第二项表示该 key 永久有效。
    pub fn get_with_expiry(&self, key: &[u8]) -> ExpiryLookup {
        self.r().get_with_expiry(key)
    }

    /// 点查并**追加**进 `out`（不 `clear`）；`true` 表示存在。
    pub fn get_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<bool, Error> {
        self.r().get_into(key, out)
    }

    pub fn current_ref(&self, key: &[u8]) -> Result<Option<ValueRef>, Error> {
        self.r().current_ref(key)
    }

    pub fn multi_get(&self, keys: &[&[u8]]) -> Vec<Result<Option<Vec<u8>>, Error>> {
        self.r().multi_get(keys)
    }

    /// 扫全库（按 key 字节序），物化成 `Vec<KeyValue>`。
    ///
    /// # 一致性（12 篇 §2.1）
    ///
    /// **文件集合是时点的**：进入时取一次 version 快照，之后只在这个快照上扫；
    /// 期间 flush / compaction 产出的新文件不会进入结果。但 **memtable 部分是活的** ——
    /// 扫描分块进行，块与块之间会重新取 memtable，所以扫描过程中新写入的 key
    /// 可能出现在结果里（07 篇 §7.2 已披露的限制）。需要严格一致的视图只能靠
    /// 快照，而 v1 没有快照（DD-046）。
    ///
    /// **不长时间持读锁**：每块最多 8192 行，块间释放读锁再续扫，
    /// 避免一次全库扫描把写者饿住（大库首次启动的预热扫描尤其明显）。
    pub fn scan(&self) -> Result<Vec<KeyValue>, Error> {
        self.scan_chunked(None, None)
    }

    /// 扫 `[lo, hi)`（`lo` 含、`hi` 不含），语义与 [`DB::scan`] 相同：
    /// 文件集合是**时点**的、memtable 部分活着、分块释放读锁。
    pub fn scan_range(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        self.scan_chunked(Some(lo), Some(hi))
    }

    /// 零逐行分配的区间扫描（P2-⑨）：对 `[lo, hi)` 每行调用 `f(key, value)`，
    /// 回调返回 `false` 提前停止。
    ///
    /// 与 [`Self::scan_range`] 语义相同（时点文件集合 + 活 memtable、TTL 过期行
    /// 丢弃、墓碑不返回），但**不构造每行的 `Vec<KeyValue>`**：引擎按批（最多
    /// 4096 行）把行序列化进复用的帧缓冲，再按帧把 `&[u8]` 切片借给回调，每批
    /// 只复用同一块内存。回调里的切片只在本次调用内有效，需要留存请自行拷贝。
    /// 块间释放读锁（与 `scan` 相同），适合大范围扫描/统计/FFI 桥接。
    pub fn scan_range_each<F>(&self, lo: &[u8], hi: &[u8], mut f: F) -> Result<(), Error>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        const CHUNK_ROWS: usize = 4096;
        let snap = self.scan_snapshot();
        let rh = self.read_handle();
        let mut frame: Vec<u8> = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        let mut last_key: Vec<u8> = Vec::new();
        loop {
            let (count, has_more) = rh.scan_serialize_with(
                &snap,
                Some(lo),
                after.as_deref(),
                Some(hi),
                CHUNK_ROWS,
                false,
                &mut frame,
                Some(&mut last_key),
            )?;
            // 帧布局：`[u32 n_rows]` + 每行 `[u32 klen][u32 vlen][key][value]`。
            let mut p = 4usize;
            for _ in 0..count {
                if p + 8 > frame.len() {
                    break;
                }
                let klen =
                    u32::from_le_bytes(frame[p..p + 4].try_into().expect("4 字节")) as usize;
                let vlen =
                    u32::from_le_bytes(frame[p + 4..p + 8].try_into().expect("4 字节")) as usize;
                p += 8;
                let k = &frame[p..p + klen];
                p += klen;
                let v = &frame[p..p + vlen];
                p += vlen;
                if !f(k, v) {
                    return Ok(());
                }
            }
            if count == 0 || !has_more {
                return Ok(());
            }
            after = Some(last_key.clone());
        }
    }

    /// 分块物化 `[lo, hi)`（`lo` 含、`hi` 不含）。
    ///
    /// 每块重新取一次读锁再放开：大库全量扫描可能持续几百毫秒，若全程占着读锁
    /// 会把写者整段堵住。快照在循环前固定（文件集合 + memtable 身份都不漂移），
    /// 所以分块只改变"锁的持有粒度"，不改变结果。
    fn scan_chunked(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Result<Vec<KeyValue>, Error> {
        const CHUNK_ROWS: usize = 8192;
        let snap = self.scan_snapshot();
        let mut out: Vec<KeyValue> = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let (rows, has_more) =
                self.r()
                    .scan_page(&snap, lo, after.as_deref(), hi, Some(CHUNK_ROWS), false)?;
            // 续扫边界必须在 `extend` 之前取：之后 `rows` 已被移走。
            let next_after = rows.last().map(|(k, _)| k.clone());
            out.extend(rows);
            match next_after {
                // 没有新行、或已经到底 ⇒ 结束（同时也兜住空页死循环）。
                Some(k) if has_more => after = Some(k),
                _ => break,
            }
        }
        Ok(out)
    }

    /// 半开区间 `[lo, hi)` 的流式游标（推荐用于大范围扫描与 FFI）。
    pub fn scan_cursor(&self, lo: &[u8], hi: &[u8]) -> ScanCursor<'_> {
        ScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: Some(lo.to_vec()),
            hi: Some(hi.to_vec()),
            after: None,
            at: None,
            done: false,
        }
    }

    /// 反向遍历 `[lo, hi)`：按键**降序**返回全部结果（M3）。
    pub fn scan_range_rev(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        // 快照必须在取读锁**之前**拿：`ScanSnapshot` 自己也要一次读锁，若嵌在
        // `self.r()` 的参数里就会同一线程递归读锁 —— 写者在中间排队时互等。
        let snap = self.scan_snapshot();
        self.r()
            .scan_page_rev(&snap, Some(lo), None, Some(hi), None, false)
            .map(|(rows, _)| rows)
    }

    /// 反向流式游标：按键降序，逐批物化（M3）。
    pub fn scan_cursor_rev(&self, lo: &[u8], hi: &[u8]) -> RevScanCursor<'_> {
        RevScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: Some(lo.to_vec()),
            hi: Some(hi.to_vec()),
            before: None,
            done: false,
        }
    }

    /// 全库反向游标（等价于 `scan_range_rev(MIN, MAX)` 的流式版本）。
    pub fn scan_cursor_rev_all(&self) -> RevScanCursor<'_> {
        RevScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: None,
            hi: None,
            before: None,
            done: false,
        }
    }

    /// 反向游标原语：一次有界扫描。`lo` 含、`before` **不含**、`hi` 不含。
    ///
    /// 与 [`Self::scan_page_with`] 对称，是 C ABI 反向游标的底层。
    pub fn scan_page_rev_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page_rev(snapshot, lo, before, hi, Some(limit.max(1)), false)
    }

    /// [`Self::scan_page_with`] 的 key-only 版本（DD-123）：值列一律为空 `Vec`，
    /// 引擎不读 vLog、不复制值体；TTL 行仍会判定过期。
    pub fn scan_page_key_only_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page(snapshot, lo, after, hi, Some(limit.max(1)), key_only)
    }

    /// [`Self::scan_page_rev_with`] 的 key-only 版本（DD-123）。
    pub fn scan_page_rev_key_only_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        before: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
        key_only: bool,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page_rev(snapshot, lo, before, hi, Some(limit.max(1)), key_only)
    }

    /// 游标原语：一次有界扫描。`lo` 含、`after` **不含**、`hi` 不含。
    ///
    /// 返回 `(rows, has_more)`。这是 [`ScanCursor`] 的底层，也直接暴露给 C ABI
    /// 使用 —— C 侧的游标只保存 `(lo, hi, after)` 三个字节串，每批调用本方法，
    /// 因此**不需要在 FFI 层做生命周期 transmute**（那是最容易写出 UB 的地方）。
    pub fn scan_page_with(
        &self,
        snapshot: &ScanSnapshot,
        lo: Option<&[u8]>,
        after: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        self.r()
            .scan_page(snapshot, lo, after, hi, Some(limit.max(1)), false)
    }

    /// 取快照/游标用的独立读句柄（DD-130）：句柄只持 `core`，可以比 `DB` 活得久。
    pub fn read_handle(&self) -> ReadHandle {
        ReadHandle {
            core: Arc::clone(&self.core),
        }
    }

    /// 扫描快照（O(1)：两次 `Arc` 引用计数 +1）。
    ///
    /// 用途：游标用它保证**跨批视图稳定** —— 文件集合不漂移，且 flush 中途
    /// 不会让已存在的键消失（见 [`ScanSnapshot`]）。
    pub fn scan_snapshot(&self) -> ScanSnapshot {
        self.r().snapshot_now()
    }

    /// 取指定 seqno 的历史快照（DD-130）。
    ///
    /// `seqno >= 当前` 取当前；`seqno` 早于回收下界返回
    /// [`crate::Error::SnapshotTooOld`]（C ABI 码 14）。持锁时间与 `scan_snapshot` 相同
    /// （只克隆句柄 + 钉水位）。
    pub fn snapshot_at(&self, seqno: u64) -> Result<ScanSnapshot, Error> {
        self.r().snapshot_at(seqno)
    }

    /// 取当前 seqno（快照 / watch 的基准位置）。
    pub fn snapshot_seqno(&self) -> u64 {
        self.r().seqno()
    }

    /// 带历史补齐的变更游标（DD-131）。
    ///
    /// `since_seqno == u64::MAX` 表示"只看新写"（等价 `subscribe`）。
    /// 起始位置早于回收下界返回 [`crate::Error::SeqnoTooOld`]（码 16）。
    pub fn watch(&self, since_seqno: u64) -> Result<crate::Watcher, Error> {
        // 取 `core` 写守卫：与 P2 快路径（读守卫）互斥，保证"注册订阅"与
        // "快路径判定无订阅"之间不会互相漏看。
        self.w().watch(since_seqno, 1024, true)
    }

    /// 订阅本库的变更（M5，DD-110）：只收**订阅之后**发生的写。
    ///
    /// - `buffer`：每个订阅的队列容量（批次数），满则丢最旧并计入
    ///   [`crate::Subscription::dropped_events`]；0 按 1 处理。
    /// - `include_values`：是否携带写值（大 value 场景关掉可以省一次拷贝）。
    ///
    /// 投递发生在**写路径内**且永不阻塞；回调请由调用方在自己的线程上拉取
    /// （C ABI 层就是这么做的）。`Subscription` `Drop` 后自动注销。
    pub fn subscribe(&self, buffer: usize, include_values: bool) -> crate::Subscription {
        // 取写守卫（同 `watch`）：与快路径互斥，避免订阅期间的并发快写漏投递。
        self.w().subscription(buffer, include_values, None)
    }

    /// 带**前缀过滤**的订阅（DD-124）：只投递 key 以 `prefix` 开头的变更。
    ///
    /// 过滤在引擎内完成：一条都没命中的写**不会**出现在队列里，因此
    /// [`crate::Subscription::dropped_events`] 的语义与不过滤时一致
    /// （仍是"因队列满丢掉的批次"）——这也是不能放在 Go 侧过滤的原因。
    ///
    /// 空前缀等价于不过滤。
    pub fn subscribe_prefix(
        &self,
        buffer: usize,
        include_values: bool,
        prefix: &[u8],
    ) -> crate::Subscription {
        let p = (!prefix.is_empty()).then_some(prefix);
        self.w().subscription(buffer, include_values, p)
    }

    /// 全库流式游标（等价于 `scan()` 的流式版本）。
    pub fn scan_cursor_all(&self) -> ScanCursor<'_> {
        ScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: None,
            hi: None,
            after: None,
            at: None,
            done: false,
        }
    }

    pub fn stats(&self) -> DbStats {
        self.r().stats()
    }

    /// 运行时热调参数（对齐 RocksDB `DB::SetOptions`），**只接受不用重写数据的子集**。
    ///
    /// 支持键（其余键直接报 [`Error::InvalidOptions`]，不做静默忽略）：
    ///
    /// | 键 | 含义 |
    /// |---|---|
    /// | `l0_soft_files` | 触发 compaction 的 L0 文件数 |
    /// | `l0_slow_files` | 开始拖慢写入的 L0 文件数 |
    /// | `l0_stop_files` | 写入等到泄压的 L0 文件数 |
    /// | `slow_delay_us` | Slow 每多 1 个文件的延迟（微秒，<= 1000000） |
    /// | `io_rate_limit_bytes_per_sec` | 后台 IO 限速（0 = 不限） |
    ///
    /// 三项水位要求 `soft <= slow < stop`：不满足则**整批不改**（现网一个笔误
    /// 就能让写入永久卡在 Stop，所以宁可让调用方拿到错误）。
    ///
    /// ```no_run
    /// # use ebony::{Options, DB};
    /// # let db = DB::open(Options::new("/tmp/x")).unwrap();
    /// db.set_options(&[("l0_stop_files", 48), ("io_rate_limit_bytes_per_sec", 64 << 20)])
    ///     .unwrap();
    /// ```
    pub fn set_options(&self, kv: &[(&str, u64)]) -> Result<(), Error> {
        self.r().rt.apply(kv)
    }

    /// 当前生效的运行时参数（排障/告警阈值复核用）。
    pub fn runtime_options(&self) -> Vec<(&'static str, u64)> {
        let rt = &self.r().rt;
        vec![
            ("l0_soft_files", rt.l0_soft() as u64),
            ("l0_slow_files", rt.l0_slow() as u64),
            ("l0_stop_files", rt.l0_stop() as u64),
            (
                "slow_delay_us",
                rt.slow_delay_us.load(std::sync::atomic::Ordering::Relaxed),
            ),
            ("io_rate_limit_bytes_per_sec", rt.rate_bytes_per_sec()),
        ]
    }

    /// 打开**当前线程**的逐操作性能上下文（对齐 RocksDB
    /// `set_perf_context_level` / `get_perf_context`）。
    ///
    /// 关闭时读路径埋点只读一次线程局部布尔（1~2ns），打开后按线程累计
    /// "命中在哪一层、开了几个文件、bloom 挡掉多少、解压花了多久"。排障用法：
    ///
    /// ```no_run
    /// # use ebony::{Options, DB};
    /// # let db = DB::open(Options::new("/tmp/x")).unwrap();
    /// db.perf_enable();
    /// for k in [b"a".as_slice(), b"b".as_slice()] {
    ///     let _ = db.get(k).unwrap();
    /// }
    /// let p = db.perf_context(); // 取快照并清零
    /// eprintln!("{} 次读共 {}ns，L1+ 打开 {} 个文件",
    ///     p.gets, p.get_total_ns, p.level_files_probed);
    /// ```
    ///
    /// 注意 PerfContext 是**线程局部**的：多线程各自开关、各自取数。
    pub fn perf_enable(&self) {
        perf::set_enabled(true);
    }

    /// 关闭当前线程的 PerfContext（已有计数保留，可继续用 `perf_context()` 取）。
    pub fn perf_disable(&self) {
        perf::set_enabled(false);
    }

    /// 清零当前线程的计数（不改变开关状态）。
    pub fn perf_reset(&self) {
        perf::reset();
    }

    /// 取当前线程的 PerfContext 快照**并清零**。
    pub fn perf_context(&self) -> PerfCounters {
        perf::take()
    }

    /// 流式迭代器（F4）：拿一次快照后**不再按批重定位**。
    ///
    /// 与 [`Self::scan_cursor`] 的差别：游标每批都要重建归并器（每个 SST 都要
    /// 解析索引 + 载入 block），而 `StreamIter` 只建一次归并器，之后逐行前进。
    /// 代价是它持有一部分读句柄（`Arc`），不能像游标那样借用 `&DB`，
    /// 但可以比 `DB` 活得久。
    ///
    /// - `lo` 含、`hi` 不含，`None` 表示不限；
    /// - 语义与 [`Self::scan_range`] 逐条一致（快照隔离、TTL 过期行丢弃、墓碑不返回）；
    /// - 内存占用与区间大小无关：只有每来源一个 block（≈128KB 上限）+ 两个复用缓冲；
    /// - 每行在一次**极短**读锁内解出值（只为读 vLog 与判 TTL），批间不持锁。
    pub fn stream_iter(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Result<StreamIter, Error> {
        self.read_handle().stream_iter(lo, hi)
    }

    /// 一致性校验（DD-094）：对**磁盘上的当前状态**跑 10 项检查，只读。
    ///
    /// 持有读锁再检查：否则一次并发 flush 可能在"检查 manifest 引用的文件"和
    /// "打开该文件"之间换掉版本，产生假失败。
    pub fn verify(&self) -> crate::verify::VerifyReport {
        let core = self.core.read();
        // 用**本库自己的** IO 后端，而不是写死 `SyncIo`：内存库（`MemIo`）和
        // 故障注入后端（`FaultyFs`）才能真正检查到自己的"磁盘视图"。写死
        // `SyncIo` 时，内存库会去读一个不存在的目录，报出一串与真实状态无关
        // 的失败。
        crate::verify::verify_dir(&*core.io, &self.dir)
    }

    pub fn block_cache_stats(&self) -> BlockCacheStats {
        self.r().block_cache_stats()
    }

    pub fn block_cache_hit_ratio(&self) -> f64 {
        self.r().block_cache_hit_ratio()
    }

    pub fn metrics(&self) -> MetricsSnapshot {
        self.r().metrics()
    }

    pub fn io_throttle_stats(&self) -> (u64, u64, u64) {
        self.r().io_throttle_stats()
    }

    pub fn vlog_stats(&self) -> VlogStats {
        self.r().vlog_stats()
    }

    /// 因已验证而**跳过 CRC** 的次数（DD-088）。
    pub fn vlog_crc_skipped(&self) -> u64 {
        self.r().vlog_reader.crc_skipped()
    }

    /// 已验证集合的条目数。
    pub fn vlog_verified_len(&self) -> usize {
        self.r().vlog_reader.verified_len()
    }

    pub fn seqno(&self) -> u64 {
        self.r().seqno()
    }

    pub fn l0_file_count(&self) -> usize {
        self.r().l0_file_count()
    }

    pub fn memtable_bytes(&self) -> usize {
        self.r().memtable_bytes()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn last_stall_event(&self) -> Option<StallEvent> {
        self.r().last_stall_event()
    }

    pub fn table_cache_stats(&self) -> TableCacheStats {
        self.r().table_cache_stats()
    }

    pub fn total_sst_bytes(&self) -> u64 {
        self.r().total_sst_bytes()
    }

    // ---- 写（串行 / P2 快路径） ----
    //
    // 单条 put/put_with_ttl/delete 先试快路径（`core` 读守卫 + 分片锁，与慢路径
    // 的写锁天然互斥）；不适合时回退 `write_staged`：写者用独立的 `write_mu`
    // 串行化，flush / compaction 的长 IO 在释放 `core` 写锁后执行，读者不被阻塞
    // （DD-125）。`write_memtables == 1` 同样是快路径（单 memtable 分片），避免
    // 多线程写者在全局 `write_mu` + `core` 写锁上串行退化。

    /// 单条写快路径（P2）：`Ok(true)` = 已完成，`Ok(false)` = 回退 `write_staged`。
    fn try_fast_write(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        ttl: Option<std::time::Duration>,
    ) -> Result<bool, Error> {
        if !self.fast_write {
            return Ok(false);
        }
        let outcome = {
            let core = self.r();
            let expire = ttl.map(|t| core.opts.now_ms().saturating_add(t.as_millis() as u64));
            core.write_one_fast(key, value, expire)?
        };
        match outcome {
            FastOutcome::Fallback => Ok(false),
            FastOutcome::Done {
                sync,
                need_relieve,
            } => {
                if let Some(t) = sync {
                    self.drive_sync(&t)?;
                }
                if need_relieve {
                    // LOCK-ORDER: L1 db-write-mu
                    let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
                    self.relieve()?;
                }
                Ok(true)
            }
        }
    }

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        if self.try_fast_write(key, Some(value), None)? {
            return Ok(());
        }
        self.write_staged(|core| core.put(key, value))
    }

    /// 写入并设置相对 TTL（DD-095）。
    pub fn put_with_ttl(
        &self,
        key: &[u8],
        value: &[u8],
        ttl: std::time::Duration,
    ) -> Result<(), Error> {
        if self.try_fast_write(key, Some(value), Some(ttl))? {
            return Ok(());
        }
        self.write_staged(|core| core.put_with_ttl(key, value, ttl))
    }

    /// 设置绝对过期时间（unix 毫秒）；`0` = 清除 TTL（DD-095）。
    pub fn expire_at(&self, key: &[u8], at_unix_ms: u64) -> Result<(), Error> {
        self.write_staged(|core| core.expire_at(key, at_unix_ms))
    }

    pub fn delete(&self, key: &[u8]) -> Result<(), Error> {
        if self.try_fast_write(key, None, None)? {
            return Ok(());
        }
        self.write_staged(|core| core.delete(key))
    }

    pub fn write(&self, ops: &[WriteOp]) -> Result<(), Error> {
        self.write_staged(|core| core.write(ops))
    }

    pub fn write_batch(&self, batch: &WriteBatch) -> Result<(), Error> {
        self.write_staged(|core| core.write_batch(batch))
    }

    // ---- 组提交（F3 / DD-132） ----

    /// 异步写：只把 WAL 写进页缓存，**不做 fsync**，返回一个可以等待的句柄。
    ///
    /// 返回即表示数据已可见（memtable 生效）、且已进入 OS 页缓存；真正的
    /// 持久化由后续的 `handle.wait()` / 同步写 / `flush` 合并完成（组提交）。
    /// `sync_writes=false` 时同样会 flush 到页缓存 —— 这是异步写的语义下限。
    pub fn write_async(&self, batch: &WriteBatch) -> Result<CommitHandle, Error> {
        let seqno = self.write_staged_mode(WalSyncMode::Async, |core| {
            let before = core.seqno.load(AtomicOrdering::Acquire);
            core.write_batch(batch)?;
            Ok(core.seqno.load(AtomicOrdering::Acquire).max(before))
        })?;
        Ok(CommitHandle::new(Arc::clone(&self.commits), seqno))
    }

    /// 已持久化的最大 seqno（`<= seqno` 的写即使掉电也一定能恢复）。
    pub fn durable_seqno(&self) -> u64 {
        self.commits.durable()
    }

    /// 等到 `seqno` 持久化；超时返回 `Ok(false)`，`None` 表示一直等。
    ///
    /// `seqno` 超过已分配范围返回 `INVALID_OPTIONS`（写错了句柄）；DB 已关闭
    /// 返回 `CLOSED`（可跨关等待的句柄语义）。
    pub fn wait_durable(&self, seqno: u64, timeout: Option<Duration>) -> Result<bool, Error> {
        {
            let core = self.r();
            let allocated = core.seqno.load(AtomicOrdering::Acquire);
            if seqno > allocated {
                return Err(Error::InvalidOptions(format!(
                    "等待的 seqno {seqno} 超过已分配范围 {allocated}"
                )));
            }
        }
        self.commits.wait_durable(seqno, timeout)
    }

    // ---- 自增序列（M4，DD-109） ----

    /// 取序列 `name` 的下一个值（`当前值 + step`，并持久化）。
    ///
    /// 序列首次使用从 `1` 开始（空 ⇒ 0，加 1）。`step` 传 `0` 只读不写。
    pub fn next_sequence(&self, name: &[u8], step: u64) -> Result<u64, Error> {
        self.write_staged(|core| core.next_sequence(name, step))
    }

    /// 把序列设为 `value`（迁移/回滚用；不会回收已发出的号）。
    pub fn set_sequence(&self, name: &[u8], value: u64) -> Result<(), Error> {
        self.write_staged(|core| core.set_sequence(name, value))
    }

    /// 读序列当前值；不存在返回 `0`。
    pub fn get_sequence(&self, name: &[u8]) -> Result<u64, Error> {
        self.r().get_sequence(name)
    }

    // ---- 一层前缀命名空间（M4，DD-109） ----

    /// 打开（不存在则创建）命名空间 `name`。
    ///
    /// 命名空间只是一层 key 前缀（`[0x01][len][name]`），所有操作都复用普通
    /// 读写路径 ⇒ WAL / flush / compaction / TTL / 备份语义全部继承。
    /// 同名重复调用是幂等的（元数据已存在时不重写）。
    pub fn namespace(&self, name: &[u8]) -> Result<crate::namespace::Namespace<'_>, Error> {
        crate::namespace::Namespace::open(self, name)
    }

    /// 命名空间是否已创建（只看元数据，不做全量扫描）。
    pub fn namespace_exists(&self, name: &[u8]) -> Result<bool, Error> {
        let meta = crate::namespace::meta_key(name)?;
        Ok(self.r().get(&meta)?.is_some())
    }

    /// 列出所有命名空间名（按字节序）。
    pub fn list_namespaces(&self) -> Result<Vec<Vec<u8>>, Error> {
        let hi = crate::namespace::prefix_upper(crate::db::NS_META_PREFIX);
        let rows = match hi {
            Some(h) => self.r().scan_range(crate::db::NS_META_PREFIX, &h)?,
            None => self.r().scan_range(crate::db::NS_META_PREFIX, &[0xFF; 8])?,
        };
        Ok(rows
            .into_iter()
            .filter_map(|(k, _)| {
                k.strip_prefix(crate::db::NS_META_PREFIX)
                    .map(|n| n.to_vec())
            })
            .collect())
    }

    /// 引擎内部写（跳过保留前缀校验）：命名空间数据用 `0x01` 开头。
    pub(crate) fn put_internal(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.write_staged(|core| core.write_internal(&[(key.to_vec(), Some(value.to_vec()))], None))
    }

    /// 引擎内部删（跳过保留前缀校验）。
    pub(crate) fn delete_internal(&self, key: &[u8]) -> Result<(), Error> {
        self.write_staged(|core| core.write_internal(&[(key.to_vec(), None)], None))
    }

    /// 内部读（不含保留前缀校验，读路径本来就不校验）。
    pub(crate) fn get_internal(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.r().get(key)
    }

    /// 内部区间读（命名空间扫描用）。
    pub(crate) fn scan_internal(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        self.r().scan_range(lo, hi)
    }

    // ---- 维护（整把写锁，且持 `write_mu` 与写入串行） ----

    pub fn compact_range(&self, lo: &[u8], hi: &[u8]) -> Result<usize, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        // 后台 flush 可能正在写某个冻结块；Core 内部还要 flush，先等它空下来。
        self.wait_flush_worker()?;
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().compact_range(lo, hi)
    }

    /// 物理删除 `[lo, hi)` 区间内的所有键（DD-096，见 [`Core::drop_range`]）。
    pub fn drop_range(&self, lo: &[u8], hi: &[u8]) -> Result<DropOutcome, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.wait_flush_worker()?;
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().drop_range(lo, hi)
    }

    /// 物理删除某前缀下的所有键（DD-096）。
    pub fn drop_prefix(&self, prefix: &[u8]) -> Result<DropOutcome, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.wait_flush_worker()?;
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().drop_prefix(prefix)
    }

    /// 目录式备份到 `dst`（产物 `dst/ebony-<seqno>/`，只读库返回 `READ_ONLY`）。
    pub fn backup_to(&self, dst: &Path) -> Result<crate::backup::BackupReport, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.wait_flush_worker()?;
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().backup_to(dst)
    }

    /// 流式备份到任意 writer（`EBONY-BACKUP v1`）。
    pub fn backup_to_writer(
        &self,
        w: &mut dyn std::io::Write,
    ) -> Result<crate::backup::BackupReport, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.wait_flush_worker()?;
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().backup_to_writer(w)
    }

    /// 从目录式备份恢复到 `dst`（`dst` 必须不存在或为空目录）。
    pub fn restore_from_dir(src: &Path, dst: &Path) -> Result<crate::backup::RestoreReport, Error> {
        let io = SyncIo::new();
        crate::backup::restore_from_dir(&io, src, dst)
    }

    /// 从流式备份恢复到 `dst`。
    pub fn restore_from_reader(
        r: &mut dyn std::io::Read,
        dst: &Path,
    ) -> Result<crate::backup::RestoreReport, Error> {
        let io = SyncIo::new();
        crate::backup::restore_from_reader(&io, r, dst)
    }

    /// 把 memtable 落盘并**等待 compaction 收尾**（staged：SST 落盘不持 `core` 写锁）。
    ///
    /// 语义仍是"返回时数据已落到 SST、L0 压力已处理"（测试与运维都依赖这个
    /// 确定性），只是 compaction 的活由后台 worker 做，而这里等它做完（DD-127）。
    /// 后台失败会把错误带回调用者，而不是静默留在 worker 里。
    pub fn flush(&self) -> Result<(), Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        // 只读库上 `flush` 必须立刻报 ReadOnly：此时 memtable 必为空，
        // 下面的 staged 循环不会触发 `flush_prepare`，也就没人做这项检查。
        self.r().ensure_writable("flush")?;
        self.relieve()?;
        // 显式 flush 也要把残留 memtable 落下（即使未达容量水位）；
        // `imm` 里可能还留着 flush 失败回滚的块，一并清掉。
        self.flush_pending()?;
        if let Some(bg) = &self.bg {
            // 即使本轮没有 flush 出新文件，也唤醒一次：崩溃恢复后的遗留 L0 需要
            // 有人来压，而 worker 启动时的初始请求可能早已被消费。
            bg.request();
            bg.wait_idle()?;
        } else {
            self.compact_staged()?;
        }
        Ok(())
    }

    /// 把**所有已写数据**落盘（flush + checkpoint）。
    ///
    /// 返回后即使掉电：`sync_writes=true` 时已经 ack 的写不丢；任何已经 flush
    /// 进 SST 的数据也不丢。`flush_sync=true`（默认）时这只是 `flush()` 之后
    /// 多一次空 checkpoint；`flush_sync=false` 时它是让"已 flush 数据真正持久"
    /// 的唯一方式（`flush()` 只把 SST 写进页缓存）。
    pub fn sync(&self) -> Result<(), Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.r().ensure_writable("sync")?;
        // checkpoint 要求 memtable 已全部落成 SST（轮转 WAL 前必须满足）。
        self.flush_pending()?;
        self.w().checkpoint()
    }

    pub fn recount_vlog(&self) -> Result<Vec<VlogRecount>, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().recount_vlog()
    }

    pub fn gc_once(&self) -> Result<Option<GcOutcome>, Error> {
        // LOCK-ORDER: L1 db-write-mu
        let _writer = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        // LOCK-ORDER: L2 db-compact-mu
        let _serial = self.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.w().gc_once()
    }

    /// 关闭：先停后台 worker，再 flush 残留数据并刷盘。
    pub fn close(mut self) -> Result<(), Error> {
        // 先 join 线程：它们持有 `Arc<CoreLock<Core>>`，不停掉就取不回独占的 `Core`。
        self.bg_flush = None;
        self.bg = None;
        let lock = Arc::try_unwrap(self.core)
            .map_err(|_| Error::Corrupt("close 时仍有其他句柄持有 DB".into()))?;
        let core = lock.into_inner();
        let r = core.close();
        // 组提交收尾（DD-132）：唤醒所有等待者，让未完成的 `CommitHandle::wait()`
        // 拿到 `CLOSED`（不因关闭而假装成功）。
        self.commits.shutdown();
        r
    }
}

// ---------------------------------------------------------------------------
// 后台 compaction worker（DD-127）
// ---------------------------------------------------------------------------

/// 后台 compaction：一个线程 + 一个"待办"槽（合并多次请求，不排队）。
///
/// # 为什么需要它
///
/// 单线程引擎里 L0 到水位只能在下次写时同步压（DD-125 的 `relieve`），那一次写
/// 要替整轮 compaction 的落盘时长买单。有了 worker，写者只在 L0 触及 **Stop**
/// 水位时等它（那是正确性要求），soft 水位以上的积压全在后台消化。
///
/// # 线程纪律
///
/// - **不取 `db-write-mu`**：写者可以在持写锁时 `wait_idle` 而不会死锁。
/// - 每一轮（prepare → 锁外 run → commit）持 `db-compact-mu`（L2），与手动维护
///   操作互斥；`Core` 写锁（L3）只在 prepare / commit 的短临界区里取。
/// - 配额（`IoClass::Compaction`）用非阻塞申请：拿不到就放弃本轮，**绝不持锁睡**。
/// - 轮次用 `catch_unwind` 兜住：panic 不能让等待者永久挂起，也不能带走整个进程。
mod bg {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;

    /// 一次唤醒最多做多少轮（防止"请求源源不断"时永不回到等待点）。
    ///
    /// 取值与写路径同步兜底的上限（100）同量级：一轮只压一个计划，backlog 大时
    /// 需要连续多轮才能把 L0 压回 soft 以下，`flush` 等的正是这一批。
    const MAX_ROUNDS_PER_WAKE: usize = 64;

    /// 条件等待用的标志位（L2 `bg-state` 保护）。
    struct Flags {
        /// worker 正在跑轮次。
        running: bool,
        /// worker 已退出（正常停止）。等待方据此不再死等。
        exited: bool,
        /// 上一轮失败的**第一手**错误，等第一个等待者取走（不重复报）。
        error: Option<Error>,
    }

    /// worker 与等待方共享的状态。
    struct Shared {
        flags: Mutex<Flags>,
        cv: Condvar,
        /// 有未处理的请求。用原子而不是放进 `flags`：worker 在持
        /// `db-compact-mu` 跑轮次时也要读它，不能让 L2 与 L2 嵌套。
        pending: AtomicBool,
        stop: AtomicBool,
        core: Arc<CoreLock<Core>>,
        compact_mu: Arc<Mutex<()>>,
        /// 自动 GC 的轮询间隔（S5）：`Some` 时线程在空闲里也会定时醒来，
        /// 好让"写者停了"这件事本身能触发 GC —— 否则没有请求就永远不醒。
        tick: Option<std::time::Duration>,
    }

    /// 后台 worker 句柄（`Drop` 会置停止位并 join）。
    pub(super) struct Worker {
        shared: Arc<Shared>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    /// 只需要"叫醒"、不需要等结果的轻量句柄（S5：flush worker 用它通知压缩方）。
    #[derive(Clone)]
    pub(super) struct Waker {
        shared: Arc<Shared>,
    }

    impl Waker {
        pub(super) fn request(&self) {
            request(&self.shared);
        }
    }

    fn request(shared: &Shared) {
        shared.pending.store(true, AtomicOrdering::SeqCst);
        // 持标志锁再 notify：否则"等待方检查完谓词、还没进入等待"这一刻的
        // 唤醒会丢失，等待方可能睡到下一次请求。
        // LOCK-ORDER: L2 bg-state
        let _g = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
        shared.cv.notify_all();
    }

    impl Worker {
        /// 启动线程；**创建失败返回 `None`**（退回同步 compaction，不影响正确性）。
        pub(super) fn start(core: Arc<CoreLock<Core>>, compact_mu: Arc<Mutex<()>>) -> Option<Self> {
            // 自动 GC 开着才需要定时醒来；轮询周期取 `min(vlog_gc_idle_ms, 1000)`
            // （下限 100ms，免得配置成 0 变成忙轮询）：空闲判据可以配得很大，但
            // 写者活跃期间也要按垃圾率/增长阀门定期检查并回收。
            let tick = {
                let c = core.read();
                c.opts.vlog_gc_auto.then(|| {
                    std::time::Duration::from_millis(c.opts.vlog_gc_idle_ms.clamp(100, 1000))
                })
            };
            let shared = Arc::new(Shared {
                flags: Mutex::new(Flags {
                    running: false,
                    exited: false,
                    error: None,
                }),
                cv: Condvar::new(),
                // 初始就有一次待办：崩溃恢复后可能留下没人压的 L0。
                pending: AtomicBool::new(true),
                stop: AtomicBool::new(false),
                core,
                compact_mu,
                tick,
            });
            let s = Arc::clone(&shared);
            let handle = std::thread::Builder::new()
                .name("ebony-compaction".into())
                .spawn(move || run(&s))
                .ok()?;
            Some(Worker {
                shared,
                handle: Some(handle),
            })
        }

        /// 叫醒 worker（非阻塞）。多次请求会合并成一次。
        pub(super) fn request(&self) {
            request(&self.shared);
        }

        /// 轻量唤醒句柄（S5：交给 flush worker）。
        pub(super) fn waker(&self) -> Waker {
            Waker {
                shared: Arc::clone(&self.shared),
            }
        }

        /// 等到后台把当前请求做完；有错误就交给调用者（只报一次）。
        ///
        /// 调用方**可以**持 `db-write-mu`：worker 从不取那把锁。
        pub(super) fn wait_idle(&self) -> Result<(), Error> {
            // LOCK-ORDER: L2 bg-state
            let mut f = self.shared.flags.lock().unwrap_or_else(|e| e.into_inner());
            while (self.shared.pending.load(AtomicOrdering::SeqCst) || f.running) && !f.exited {
                f = self.shared.cv.wait(f).unwrap_or_else(|e| e.into_inner());
            }
            match f.error.take() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.shared.stop.store(true, AtomicOrdering::SeqCst);
            {
                // LOCK-ORDER: L2 bg-state
                let _g = self.shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                self.shared.cv.notify_all();
            }
            if let Some(h) = self.handle.take() {
                // 线程只在"跑完手上这一轮"后退出，所以这里可能等一次 compaction。
                let _ = h.join();
            }
        }
    }

    /// 线程主体：等请求 → 跑若干轮 → 报完成。
    fn run(shared: &Shared) {
        loop {
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                while !shared.pending.load(AtomicOrdering::SeqCst)
                    && !shared.stop.load(AtomicOrdering::SeqCst)
                {
                    match shared.tick {
                        // 自动 GC 开着：睡一个间隔就醒一次，去看是否到了空闲窗口。
                        // 超时**要跳出等待**去跑一轮；只在 while 里重试等下一次超时
                        // 等于永远不醒（tick 只让 wait 返回，不会置 pending）。
                        Some(d) => {
                            let (g, res) = shared
                                .cv
                                .wait_timeout(f, d)
                                .unwrap_or_else(|e| e.into_inner());
                            f = g;
                            if res.timed_out() {
                                break;
                            }
                        }
                        None => f = shared.cv.wait(f).unwrap_or_else(|e| e.into_inner()),
                    }
                }
            }
            if shared.stop.load(AtomicOrdering::SeqCst) {
                break;
            }
            // 先清待办再跑：跑的过程中新来的请求会重新置位，由 `rounds` 接住。
            shared.pending.store(false, AtomicOrdering::SeqCst);
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                f.running = true;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| rounds(shared)));
            let err = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(p) => Some(Error::Corrupt(format!(
                    "后台 compaction 线程 panic：{}",
                    panic_message(&*p)
                ))),
            };
            let failed = err.is_some();
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                f.running = false;
                if let Some(e) = err {
                    f.error = Some(e);
                }
                shared.cv.notify_all();
            }
            if failed {
                // 口径与 `compactions` 一致；写路径会在 Stop 水位同步兜底，
                // 所以这里只记账，不把库变成只读。
                // LOCK-ORDER: L3 db-core
                let core = shared.core.read();
                Counters::inc(&core.counters.bg_compaction_errors);
            }
        }
        {
            // LOCK-ORDER: L2 bg-state
            let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
            f.running = false;
            f.exited = true;
            shared.cv.notify_all();
        }
    }

    /// 一轮一轮压，直到没计划 / 被限速挡住 / 到达批量上限。
    fn rounds(shared: &Shared) -> Result<(), Error> {
        for _ in 0..MAX_ROUNDS_PER_WAKE {
            if shared.stop.load(AtomicOrdering::SeqCst) {
                break;
            }
            // 在 prepare **之前**清待办：这样本轮之后到达的请求不会被吃掉，
            // 它会留在 `pending` 里让外层循环再跑一批（不丢唤醒）。
            shared.pending.store(false, AtomicOrdering::SeqCst);
            // `_serial` 活到本轮结束：prepare 挑计划、run 读输入文件、commit 改版本
            // 必须整体互斥，否则手动维护可能在中间把输入文件删掉。
            // LOCK-ORDER: L2 db-compact-mu
            let _serial = shared.compact_mu.lock().unwrap_or_else(|e| e.into_inner());
            let task = {
                // LOCK-ORDER: L3 db-core
                let mut core = shared.core.write();
                core.compact_prepare_background()?
            };
            let Some(task) = task else {
                // 没有可压的 = 给常驻后台 vLog GC 一次机会（P1-④）。
                //
                // 单轮 GC（扫段 + 拷活 value + 回写 ref）都在写锁内跑：它要 unlink
                // 段文件，必须与 flush/compaction 的读绝对互斥。现在**不再要求静默
                // 空闲**：写入活跃时也会按垃圾率/增长阀门触发，但每轮只搬一段就让出
                // 写锁（回到等待点，下个 tick 再来），避免连续长临界区卡住写者；
                // 空闲窗口保留"连搬多段直到不达阈值"的快路径。
                let (ran, idle) = {
                    // LOCK-ORDER: L3 db-core
                    let mut core = shared.core.write();
                    // P1-⑦：写路径上的单条快路径不会自己封活跃段，这里顺带检查一次
                    // （失败只记下一轮再试，不让健康状态污染后台 worker）。
                    let _ = core.maybe_seal_garbage_active();
                    if !core.gc_auto_due() {
                        (false, false)
                    } else {
                        let idle = core.gc_idle_now();
                        match core.gc_once() {
                            Ok(o) => {
                                // 不论这轮是否真的搬了段，都把"增长阀门"推到当前位置：
                                // 否则探了一轮没找到合适段，下一个 tick 又会再探一遍。
                                let total = core.vlog_stats.global_total();
                                core.last_auto_gc_bytes = total;
                                let ran = o.is_some();
                                // 回收了段就继续探下一轮，直到 gc_once 说没有可回收；
                                // 覆盖写后计量看不到垃圾时也能把该收的段收完。
                                core.auto_gc_continue = ran;
                                if ran {
                                    Counters::inc(&core.counters.gc_auto_runs);
                                }
                                (ran, idle)
                            }
                            // 自动 GC 失败**不能**污染写路径的错误位：记一次计数就行，
                            // 否则一个等待 wait_idle 的写者会收到 GC 的错。
                            Err(_) => {
                                core.auto_gc_continue = false;
                                Counters::inc(&core.counters.gc_auto_errors);
                                (false, idle)
                            }
                        }
                    }
                };
                if ran && idle {
                    continue; // 空闲快路径：还有脏段就再跑一轮，直到不达阈值
                }
                // 写者活跃时只搬一段就回等待点（给写路径让路）；没有可搬的也退出。
                break;
            };
            // 最长的 IO 在锁外：不持 `db-core`。
            let outcome = Core::compact_run(&task)?;
            {
                // LOCK-ORDER: L3 db-core
                let mut core = shared.core.write();
                core.compact_commit(&task.plan, true, outcome)?;
            }
        }
        Ok(())
    }

    fn panic_message(p: &(dyn std::any::Any + Send)) -> &str {
        if let Some(s) = p.downcast_ref::<&str>() {
            s
        } else if let Some(s) = p.downcast_ref::<String>() {
            s.as_str()
        } else {
            "未知 panic"
        }
    }
}

/// 后台 flush（S5）：把 memtable → SST 的落盘移出写线程。
///
/// # 与 `bg` 的关系
///
/// 复用同一套"请求 / 等待 / 错误只报一次"的结构，但**独立线程**：compaction
/// 一轮可能读几十个文件，flush 不该排在它后面等。两个 worker 都只改
/// `Core` 的 short 临界区（`flush_prepare` / `flush_commit`），长 IO 在锁外。
///
/// # 谁来触发
///
/// 只有写路径的 `relieve`（`flush_needed`）、显式 `DB::flush` / `sync` /
/// `close` 会 `request`。worker 每轮都重新判定 `flush_needed` —— 否则会在
/// memtable 没到水位时也把它冻结（写者刚放在那里，准备继续写）。
///
/// # 失败回滚
///
/// 与同步路径完全一致：`flush_run` 失败 → `flush_rollback` 把 memtable 放回
/// `imm` 队首 → 错误交给第一个 `wait_idle` 的调用者（写者会看到同一错误）。
/// 数据仍在 WAL 里，重试或重开都安全。
///
/// # 队列上限
///
/// 冻结块（含正在写的那块）最多 [`QUEUE_DEPTH`] 个，超过后写者 `wait_idle`
/// 等一次 —— 内存上界从 `1 × write_buffer` 变成 `3 × write_buffer`。
mod bg_flush {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;

    /// 一次唤醒最多做多少轮（backlog 大时连续落多个冻结块就靠它）。
    const MAX_ROUNDS_PER_WAKE: usize = 8;

    /// 允许排队（含正在写 SST 的那块）的冻结 memtable 上限。
    pub(super) const QUEUE_DEPTH: usize = 2;

    struct Flags {
        running: bool,
        exited: bool,
        error: Option<Error>,
    }

    struct Shared {
        flags: Mutex<Flags>,
        cv: Condvar,
        pending: AtomicBool,
        stop: AtomicBool,
        core: Arc<CoreLock<Core>>,
        /// 新 L0 落盘后叫醒压缩方；没有 compaction worker 时为 `None`。
        compactor: Option<bg::Waker>,
    }

    /// 后台 flush 句柄（`Drop` 会置停止位并 join）。
    pub(super) struct Worker {
        shared: Arc<Shared>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Worker {
        /// 启动线程；创建失败返回 `None`（退回写线程同步 flush，不影响正确性）。
        pub(super) fn start(core: Arc<CoreLock<Core>>, compactor: Option<bg::Waker>) -> Option<Self> {
            let shared = Arc::new(Shared {
                flags: Mutex::new(Flags {
                    running: false,
                    exited: false,
                    error: None,
                }),
                cv: Condvar::new(),
                // 初始没有待办：只有写者显式请求才动（打开时 memtable 是空的）。
                pending: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                core,
                compactor,
            });
            let s = Arc::clone(&shared);
            let handle = std::thread::Builder::new()
                .name("ebony-flush".into())
                .spawn(move || run(&s))
                .ok()?;
            Some(Worker {
                shared,
                handle: Some(handle),
            })
        }

        pub(super) fn request(&self) {
            self.shared.pending.store(true, AtomicOrdering::SeqCst);
            // LOCK-ORDER: L2 bg-state
            let _g = self.shared.flags.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.cv.notify_all();
        }

        /// 等到"当前请求 + 手上这轮"都做完。错误只交给第一个等待者。
        pub(super) fn wait_idle(&self) -> Result<(), Error> {
            // LOCK-ORDER: L2 bg-state
            let mut f = self.shared.flags.lock().unwrap_or_else(|e| e.into_inner());
            while (self.shared.pending.load(AtomicOrdering::SeqCst) || f.running) && !f.exited {
                f = self.shared.cv.wait(f).unwrap_or_else(|e| e.into_inner());
            }
            match f.error.take() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.shared.stop.store(true, AtomicOrdering::SeqCst);
            {
                // LOCK-ORDER: L2 bg-state
                let _g = self.shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                self.shared.cv.notify_all();
            }
            if let Some(h) = self.handle.take() {
                // 线程只在跑完手上这一轮后退出，这里可能等一次 SST 落盘。
                let _ = h.join();
            }
        }
    }

    fn run(shared: &Shared) {
        loop {
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                while !shared.pending.load(AtomicOrdering::SeqCst)
                    && !shared.stop.load(AtomicOrdering::SeqCst)
                {
                    f = shared.cv.wait(f).unwrap_or_else(|e| e.into_inner());
                }
            }
            if shared.stop.load(AtomicOrdering::SeqCst) {
                break;
            }
            shared.pending.store(false, AtomicOrdering::SeqCst);
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                f.running = true;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| rounds(shared)));
            let err = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(p) => Some(Error::Corrupt(format!(
                    "后台 flush 线程 panic：{}",
                    panic_message_for(&*p)
                ))),
            };
            {
                // LOCK-ORDER: L2 bg-state
                let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
                f.running = false;
                if let Some(e) = err {
                    f.error = Some(e);
                }
                shared.cv.notify_all();
            }
        }
        {
            // LOCK-ORDER: L2 bg-state
            let mut f = shared.flags.lock().unwrap_or_else(|e| e.into_inner());
            f.running = false;
            f.exited = true;
            shared.cv.notify_all();
        }
    }

    /// 一轮一轮落盘，直到不再需要（`flush_needed` 为假）或到达批量上限。
    fn rounds(shared: &Shared) -> Result<(), Error> {
        for _ in 0..MAX_ROUNDS_PER_WAKE {
            if shared.stop.load(AtomicOrdering::SeqCst) {
                break;
            }
            // 在 prepare 之前清待办，跑的过程中新来的请求不会被吃掉。
            shared.pending.store(false, AtomicOrdering::SeqCst);
            let need = {
                // LOCK-ORDER: L3 db-core
                let core = shared.core.read();
                core.flush_needed()
            };
            if !need {
                break;
            }
            let task = {
                // LOCK-ORDER: L3 db-core
                let mut core = shared.core.write();
                core.flush_prepare()?
            };
            let Some(task) = task else {
                break;
            };
            // 最长的 IO 在锁外：不持 `db-core`，读者与写者都不受影响。
            match Core::flush_run(&task) {
                Ok(info) => {
                    {
                        // LOCK-ORDER: L3 db-core
                        let mut core = shared.core.write();
                        core.flush_commit(task, info)?;
                    }
                    if let Some(c) = &shared.compactor {
                        c.request();
                    }
                }
                Err(e) => {
                    // LOCK-ORDER: L3 db-core
                    let mut core = shared.core.write();
                    core.flush_rollback(task);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn panic_message_for(p: &(dyn std::any::Any + Send)) -> &str {
        if let Some(s) = p.downcast_ref::<&str>() {
            s
        } else if let Some(s) = p.downcast_ref::<String>() {
            s.as_str()
        } else {
            "未知 panic"
        }
    }
}
