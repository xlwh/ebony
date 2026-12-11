//! `DB`：门面（12 篇 §3 的公共 API、07 篇的读路径、06 篇的恢复编排）。
//!
//! # P1 的能力边界（诚实声明）
//!
//! | 能力 | P1 状态 |
//! |---|---|
//! | put / delete / get / scan / flush | ✅ 可用 |
//! | WAL + 崩溃恢复 | ✅ 可用（C3 语义已验证） |
//! | L0 → L1+ compaction | ❌ P2（当前只有 L0，读时逐文件扫描） |
//! | vLog（大 value 分离） | ❌ P3；`Options::vlog_enabled=false` 时全部内联 |
//! | 后台线程 | ❌ P2；P1 在写路径上**同步 flush** |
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
//! 分配 seqno → 追加 WAL → fdatasync → 写 memtable → 超过 write_buffer 则同步 flush
//! ```
//!
//! **ack 晚于 fsync**（DD-008）：`sync_writes=true` 时，`put` 返回 `Ok` 之前 WAL 已落盘。

use crate::io::{
    CrashPoint, IoBackend, IoClass, IoError, IoRateLimiter, OpenOpts, RateLimitConfig, SyncIo,
    SyncKind,
};
use crate::lsm::cache::{BlockCache, BlockCacheStats, TableCache, TableCacheStats};
use crate::lsm::compaction::{apply_outcome, run_compaction};
use crate::lsm::flush::flush_memtable;
use crate::lsm::iter::MergingIter;
use crate::lsm::manifest::{self, Manifest, ManifestError};
use crate::lsm::memtable::{MemPayload, MemTable};
use crate::lsm::picker::{pick, Compaction, LevelOptions, PickReason, StallLevel};
use crate::lsm::sst::{SstError, SstReader, SstWriteOptions};
use crate::lsm::stall::{StallController, StallEvent};
use crate::lsm::version::Version;
use crate::lsm::wal::{self, WalError, WalWriter};
use crate::metrics::{Counters, MetricsSnapshot};
use crate::types::value_ref::{RefKind, ValueRef};
use crate::types::version_edit::{FileMeta, SegmentState, VersionEdit};
use crate::types::wal_record::{WalOp, WalValue, WriteBatch as WalBatch};
use crate::vlog::gc::{GcOptions, GcOutcome};
use crate::vlog::stats::VlogStats;
use crate::vlog::{VlogError, VlogReader, VlogWriter};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// 扫描结果的一行：`(key, value)`。
pub type KeyValue = (Vec<u8>, Vec<u8>);

/// 一次写入操作：`(key, Some(value))` = put，`(key, None)` = delete。
pub type WriteOp = (Vec<u8>, Option<Vec<u8>>);

/// 批量写入（12 篇 §2）。
///
/// 一个 `WriteBatch` 共享**同一个 seqno 区间**：崩溃恢复时整批要么全在、要么全不在
/// （WAL 的一条逻辑记录）。注意 12 篇 §2.1 的披露：单批**非原子可见** —— 批内多 key
/// 可能被并发读者部分看到。
#[derive(Debug, Default, Clone)]
pub struct WriteBatch {
    ops: Vec<WriteOp>,
    bytes: usize,
}

impl WriteBatch {
    pub fn new() -> Self {
        WriteBatch::default()
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> &mut Self {
        self.bytes += key.len() + value.len();
        self.ops.push((key.to_vec(), Some(value.to_vec())));
        self
    }

    pub fn delete(&mut self, key: &[u8]) -> &mut Self {
        self.bytes += key.len();
        self.ops.push((key.to_vec(), None));
        self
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
    pub open_tables: usize,
    pub block_cache: BlockCacheStats,
    /// 已提交的最大 seqno。
    pub seqno: u64,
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
    pub write_buffer_bytes: usize,
    /// WAL 单文件上限。**0 = 按 `write_buffer_bytes` 自动推导**（推荐）。
    ///
    /// 显式设置时不会低于 [`crate::lsm::wal::WAL_FILE_BYTES_MIN`]。
    /// 见 [`Options::wal_limit`] 与 DD-085。
    pub wal_file_bytes: usize,
    pub block_bytes: usize,
    pub bloom_bits_per_key: u8,
    /// 超过该长度的 value 走 vLog（P3 生效；P1 因 `vlog_enabled=false` 全部内联）。
    pub inline_max_bytes: usize,
    /// P3 之前必须为 false（P1 无 vLog 实现）。
    pub vlog_enabled: bool,
    /// `true` 时每次写都 `fdatasync`（DD-008 的默认行为）。
    pub sync_writes: bool,
    /// 分层与 compaction 参数（09 篇 `LevelPolicy` 子集）。
    pub levels: LevelOptions,
    /// 输出文件目标大小（超过就在 key 边界切分）。
    pub target_file_bytes: u64,
    /// 是否在写路径上触发 compaction（DD-032）。
    pub compaction_enabled: bool,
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
    /// 该层及更浅层的 reader 常驻不淘汰。
    pub resident_max_level: u8,
    /// vLog 单段大小（05 篇：默认 512MB）。
    pub vlog_segment_bytes: u64,
    /// GC 触发的单段垃圾率阈值。
    pub vlog_gc_threshold: f64,
    /// GC 触发的全局垃圾量底线。
    pub vlog_gc_min_bytes: u64,
    /// 后台 IO 带宽上限（字节/秒）；0 = 关闭限速（08 篇 §6）。
    pub io_rate_limit_bytes_per_sec: u64,
    /// 每层的 zstd 级别（下标 = 层号，0 = 不压缩）。缺省 L0/L1 不压、L2+ 用 3。
    pub level_compression: Vec<i32>,
    /// 每层的 bloom 位数（空 = 全部沿用 `bloom_bits_per_key`）。
    pub level_bloom_bits: Vec<u8>,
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

    pub fn bloom_bits_for(&self, level: u8) -> u8 {
        self.level_bloom_bits
            .get(level as usize)
            .copied()
            .unwrap_or(self.bloom_bits_per_key)
    }

    /// 第 `level` 层使用的压缩方式与级别：`(0=none|1=zstd, level)`。
    pub fn compression_for(&self, level: u8) -> (u8, i32) {
        match self
            .level_compression
            .get(level as usize)
            .copied()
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
            write_buffer_bytes: 256 * 1024 * 1024,
            // 0 = 自动推导（保证 WAL ≥ 2 × write_buffer，DD-085）
            wal_file_bytes: 0,
            block_bytes: 16 * 1024,
            bloom_bits_per_key: 10,
            inline_max_bytes: 512,
            vlog_enabled: false,
            sync_writes: true,
            levels: LevelOptions::default(),
            target_file_bytes: 32 * 1024 * 1024,
            compaction_enabled: true,
            arena_limit_bytes: None,
            table_cache_open_files: 1024,
            block_cache_bytes: 2 * 1024 * 1024 * 1024,
            // 默认关闭：默认路径保持"每次读都验 CRC"的完整性语义。
            vlog_verify_entries: 0,
            resident_max_level: 2,
            vlog_segment_bytes: 512 * 1024 * 1024,
            vlog_gc_threshold: 0.20,
            vlog_gc_min_bytes: 512 * 1024 * 1024,
            io_rate_limit_bytes_per_sec: 256 * 1024 * 1024,
            // 09 篇：flush 层不压（延迟敏感），深层压（空间敏感）
            level_compression: vec![0, 0, 3, 3, 3, 3, 3, 3],
            level_bloom_bits: Vec::new(),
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

/// GC 探测模式下每轮最多扫描多少个段（成本上限：每段一次全段扫描）。
const PROBE_LIMIT: usize = 4;

/// GC 分批拷贝的单批字节上限（决定 GC 峰值内存，与段大小无关）。
const GC_COPY_BATCH: usize = 8 * 1024 * 1024;

/// GC 第一遍扫描留下的单条元数据：`(段内偏移, 条目总长, key, value 长度)`。
///
/// 只留元数据、不留 value —— 这是 GC 峰值内存与段大小解耦的关键。
type GcEntryMeta = (u64, usize, Vec<u8>, usize);

/// GC 选中的段：`(seg_id, committed_len, 扫描条数, 元数据列表)`。
type GcChosen = (u32, u64, u64, Vec<GcEntryMeta>);

/// GC 拷贝出一批存活条目后得到的新引用列表。
type GcNewRefs = Vec<(Vec<u8>, ValueRef)>;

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
        }
    }
}

impl std::error::Error for Error {}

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
        Error::Manifest(e)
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
    manifest: Manifest,
    /// 当前 memtable。用 `Arc` 持有以便**扫描快照**能保住旧 memtable 的身份：
    /// flush 会换成新的 `Arc`，而正在进行的游标仍持有旧的 —— 因此
    /// **flush 中途不会让已经写过的键从扫描结果里消失**（DD-083）。
    mem: Arc<MemTable>,
    wal: WalWriter,
    tables: TableCache,
    block_cache: Arc<BlockCache>,
    /// 已转只读（分配失败等不可恢复的写侧故障）。
    read_only: bool,
    /// vLog 写入器（大 value 分离存储，P3）。
    vlog_writer: VlogWriter,
    vlog_reader: VlogReader,
    vlog_stats: VlogStats,
    /// 后台 IO 带宽闸门（前台豁免，GC 优先于 compaction）。
    limiter: IoRateLimiter,
    /// 指标计数器（10 篇 §4）。
    counters: Counters,
    stall: StallController,
    last_stall: Option<StallEvent>,
    seqno: u64,
    /// 崩溃恢复后 vLog 计量不可信，需要在首次重算时以精确值为准（05 篇 §6.2）。
    ///
    /// 为什么恢复后不可信：重放的批只带回新的 ref，**旧的 ref 早已随 flush 进了
    /// SST**，写路径看不见它，因此无法为旧段扣减 —— 增量计量会偏向"垃圾少算"。
    needs_recount: bool,
    /// 最近一次**已写入 manifest** 的活跃段 id。
    ///
    /// 为什么要在创建时就登记：段在首次 `flush` 之前不在 manifest 里，而它的
    /// 数据可能已经被 WAL 引用（并且已 ack）。若 `cleanup_dir` 按"不在 manifest
    /// 就是孤儿"来清理，就会**删掉活跃段 ⇒ 已 ack 数据丢失**（DD-069）。
    last_vlog_seg: Option<u32>,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DB")
            .field("dir", &self.opts.dir)
            .field("seqno", &self.seqno)
            .field("l0_files", &self.version.l0_count())
            .field("memtable_bytes", &self.mem.approximate_size())
            .field("open_tables", &self.tables.open_count())
            .field("vlog_live_bytes", &self.vlog_stats.global_live())
            .finish()
    }
}

impl Core {
    /// 用默认 IO 后端打开（`SyncIo`）。
    pub fn open(opts: Options) -> Result<Self, Error> {
        Self::open_with_io(opts, Arc::new(SyncIo::new()))
    }

    /// 指定 IO 后端打开（测试注入 `FaultyFs` 用）。
    pub fn open_with_io(opts: Options, io: Arc<dyn IoBackend>) -> Result<Self, Error> {
        // 早失败：非法参数在打开时就说清楚，不要等到运行几小时后以"性能异常"暴露。
        crate::options::validate(&opts).map_err(|e| Error::InvalidOptions(e.to_string()))?;
        // 归类必须是 **Io** 而不是 `Corrupt`：路径不可写是环境/权限问题，
        // 报成"数据不一致"会让运维去查数据损坏，方向完全错。
        // 错误码是跨语言契约（Go/Python/Java 都按整数分支），归类错会传导出去。
        std::fs::create_dir_all(&opts.dir).map_err(|e| {
            Error::Io(
                IoError::from_std("create_dir_all", &e)
                    .with_path(&opts.dir)
                    .with_detail(format!("创建目录 {} 失败: {e}", opts.dir.display())),
            )
        })?;

        // 1) 恢复版本元数据（先判 create_if_missing / error_if_exists，DD-038）
        let recovered = manifest::recover(&*io, &opts.dir)?;
        let exists = recovered.is_some();
        if exists && opts.error_if_exists {
            return Err(Error::InvalidOptions(format!(
                "数据库已存在：{}（error_if_exists=true）",
                opts.dir.display()
            )));
        }
        if !exists && !opts.create_if_missing {
            return Err(Error::InvalidOptions(format!(
                "数据库不存在：{}（create_if_missing=false）",
                opts.dir.display()
            )));
        }
        let (version, manifest) = match recovered {
            Some(r) => {
                let mut m = Manifest::open_existing(Arc::clone(&io), &opts.dir, r.number)?;
                if r.had_tail_error {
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

        // 2) 清理 `.tmp` 与 manifest 未引用的孤儿 `.sst`（01 篇 §6.8）
        cleanup_dir(&*io, &opts.dir, &version)?;

        // 3) 重放 WAL：只应用 seqno > 已持久化上界的批
        let log_number = version.log_number.max(1);
        let min = if version.seqno == 0 {
            None
        } else {
            Some(version.seqno)
        };
        let rp = wal::replay(&*io, &opts.dir, log_number, min)?;

        let mem = MemTable::with_alloc_limit(log_number, opts.arena_limit_bytes);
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
                            WalValue::Ref(r) => MemPayload::Ref(*r),
                        };
                        // 重放时分配失败 ⇒ 打开失败：宁可报错，也不要"重放出半个状态"。
                        mem.put(s, key, payload)
                            .map_err(|e| Error::ReadOnly(e.to_string()))?;
                    }
                    WalOp::Delete { key } => mem
                        .delete(s, key)
                        .map_err(|e| Error::ReadOnly(e.to_string()))?,
                }
                seqno = seqno.max(s);
            }
        }

        // 4) 打开 WAL（续写）并截断撕裂尾部
        // 上限由 Options 推导（DD-085）：保证 WAL ≥ 2 × write_buffer_bytes，
        // 否则 memtable 永远填不满、WAL 先撞上限。
        let mut wal = WalWriter::create_with_limit(&*io, &opts.dir, log_number, opts.wal_limit())?;
        if rp.needs_truncate() {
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
        .with_block_cache(Arc::clone(&block_cache));
        let limiter = IoRateLimiter::new(RateLimitConfig {
            bytes_per_sec: opts.io_rate_limit_bytes_per_sec,
            ..RateLimitConfig::default()
        });
        let stall = StallController::new(opts.levels.clone());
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
        let vlog_writer = VlogWriter::create(
            Arc::clone(&io),
            &opts.dir,
            opts.vlog_segment_bytes,
            next_seg_id,
        );
        let mut vlog_reader = VlogReader::new(Arc::clone(&io), &opts.dir);
        vlog_reader.set_verified_capacity(opts.vlog_verify_entries);
        let mut db = Core {
            io,
            opts,
            version: Arc::new(version),
            manifest,
            mem: Arc::new(mem),
            wal,
            tables,
            block_cache,
            read_only: false,
            vlog_writer,
            vlog_reader,
            vlog_stats,
            limiter,
            counters: Counters::default(),
            stall,
            last_stall: None,
            seqno,
            needs_recount: recovered_from_wal,
            last_vlog_seg: None,
        };
        // 恢复后**同步一次已有 vLog 段**（DD-074）。
        //
        // 为什么必须在 open 做：`sync_writes=false` 时写路径不 fsync vLog，而 WAL
        // 重放会把**旧段的 `ValueRef`** 重新放回 memtable；这些 ref 之后会被 flush
        // 写进 SST（持久结构）。但 `VlogWriter::sync()` 只同步**活跃段**，旧段的尾部
        // 可能永远没落盘 —— 崩溃后 SST 就引用了不存在的偏移（实测：seg1 被截断到
        // 5844 而 SST 引用 seg1@7980，重开直接 `entry 头不足（0 字节）`）。
        // 每段一次 fsync，open 时才发生，代价可忽略。
        db.sync_all_vlog_segments()?;
        Ok(db)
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
        let r = self.write_inner(ops);
        // 08 篇 §8 的 fail-stop：不可恢复的写入侧 IO 错误（ENOSPC / EIO /
        // 权限）必须**转只读**，而不是让调用方反复重试同一个必然失败的操作。
        //
        // 为什么必须在**这一层**做：错误可能来自 vLog 追加、WAL 追加、WAL fsync
        // 或任何崩溃点，逐个调用点处理容易漏（`fatal_for_write` 定义了很久却
        // 从未被调用过，就是这么漏的）。在这里统一兜住，读路径不受影响。
        if let Err(e) = &r {
            if is_fatal_write_error(e) {
                self.read_only = true;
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
        let Some(meta) = self.vlog_writer.active_meta() else {
            return Ok(());
        };
        if self.last_vlog_seg == Some(meta.seg_id) {
            return Ok(());
        }
        let edit = VersionEdit::AddSegment(meta);
        self.manifest.append(&edit)?;
        Arc::make_mut(&mut self.version).apply(&edit);
        // 统计分母用**已写入长度**（见 `refresh_vlog_stats` 的说明，DD-074）。
        // 注意 manifest 里的 `AddSegment` 仍然携带 `committed_len`（已落盘长度）——
        // 那是恢复时唯一可信的量，两者用途不同，不能混。
        self.vlog_stats.set_total(meta.seg_id, meta.total_bytes);
        self.last_vlog_seg = Some(meta.seg_id);
        Ok(())
    }

    fn write_inner(&mut self, ops: &[WriteOp]) -> Result<(), Error> {
        if ops.is_empty() {
            return Ok(());
        }
        // 已转只读：写快速失败（读仍然可用），不要反复尝试分配
        if self.read_only {
            return Err(Error::ReadOnly(
                "库已因写入侧故障转为只读，请重启后由 WAL 恢复".into(),
            ));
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
        // 写入门禁（04 篇 §8 / L6）：L0 到 Stop 水位时先尝试泄压（flush + compaction）。
        //
        // 必须**在写入生效之前**判断：泄压失败时本次写要被完整拒绝（WAL 与 memtable
        // 都不碰），否则调用方拿到 Err 却已经有部分数据落盘。正常路径下 flush 尾部
        // 就会同步 compaction（DD-032），L0 到不了 Stop；这条门禁真正拦住的是
        // `compaction_enabled=false` 这类**无法泄压**的配置 —— 否则 L0 会静默堆过
        // 水位，L6 被违反（DD-058）。
        if self.stall.event(&self.version, 0).level >= StallLevel::Stop {
            if !self.mem.is_empty() {
                self.flush()?;
            }
            self.maybe_compact()?;
            let after = self.stall.event(&self.version, 0);
            if after.level >= StallLevel::Stop {
                Counters::inc(&self.counters.stall_stop);
                self.last_stall = Some(after);
                return Err(Error::Stalled(format!(
                    "L0 文件数 {} 已达停止水位 {}，且无法通过 compaction 泄压                     （compaction_enabled={}）",
                    self.version.level_file_count(0),
                    self.opts.levels.l0_stop_files,
                    self.opts.compaction_enabled
                )));
            }
        }
        let base = self.seqno + 1;
        let mut batch = WalBatch::new(base);
        // 每条 op 的值形态：`None` = delete，`Some(None)` = 内联，`Some(Some(ref))` = vLog
        let mut shapes: Vec<Option<Option<ValueRef>>> = Vec::with_capacity(ops.len());
        for (k, v) in ops {
            match v {
                None => {
                    batch.delete(k.clone());
                    shapes.push(None);
                }
                Some(val) => {
                    // 旧 ref 失效 → 计入其所在段的垃圾（DD-009 的保守口径）。
                    //
                    // 只查 memtable：零 IO、O(log n)。已 flush 到 SST 的旧 ref 这里
                    // 数不到（**少估**，方向安全），GC 逐条探测后会精确校正。
                    if self.opts.vlog_enabled {
                        if let Some(e) = self.mem.get(k) {
                            let r = e.value_ref;
                            if !r.is_tombstone() && r.kind() != RefKind::Inline {
                                self.vlog_stats.add_discardable(
                                    r.seg_id(),
                                    u64::from(r.len()) + k.len() as u64,
                                );
                            }
                        }
                    }
                    let use_vlog = self.opts.vlog_enabled && val.len() > self.opts.inline_max_bytes;
                    if use_vlog {
                        let r = self.vlog_writer.append(k, val)?;
                        // 端到端写放大必须计入 vLog 落盘量（09 篇 §4.2）。
                        Counters::add(
                            &self.counters.vlog_write_bytes,
                            crate::types::vlog_entry::encoded_len(k.len(), val.len()) as u64,
                        );
                        batch.put(k.clone(), WalValue::Ref(r));
                        shapes.push(Some(Some(r)));
                    } else {
                        batch.put(k.clone(), WalValue::Inline(val.clone()));
                        shapes.push(Some(None));
                    }
                }
            }
        }

        // 0) **WAL 逼近上限时先 flush 把 WAL 轮转掉**（DD-085）。
        //
        // 为什么必须放在这里（追加之前），而不能只靠步骤 4 的容量水位：
        // 步骤 4 在 WAL 追加**之后**，而 `write_buffer_bytes` 与 WAL 上限是两个
        // 独立参数。旧实现把 WAL 上限硬编码成 128MB、写缓冲默认 256MB ⇒
        // memtable 永远填不满、WAL 先撞上限，默认配置下写入超过 128MB 必然失败。
        //
        // 现在 `Options::wal_limit()` 已保证 WAL ≥ 2×write_buffer（消除默认冲突），
        // 这道判断是**第二道防线**：用户把 `wal_file_bytes` 显式设小、或把
        // `write_buffer_bytes` 设得极大时仍然安全。
        //
        // 留 10% 余量是给"一个批次"腾空间；单批本身就超过上限的极端情况
        // 由 `WalError::BatchTooLarge` 明确拒绝（那种情况 flush 也救不了）。
        if self.wal.offset() * 10 >= self.wal.limit() * 9 {
            self.flush()?;
        }

        // 1) vLog 先落盘：WAL 里的 ref 绝不能指向未落盘的 vLog 位置（DD-008）
        if shapes.iter().any(|s| matches!(s, Some(Some(_)))) {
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
            if self.opts.sync_writes {
                self.vlog_writer.sync()?;
            }
            self.refresh_vlog_stats();
            // 段可能刚滚出来：**立刻**写进 manifest，否则崩溃后它就是"孤儿"
            // （manifest 不认识它，但 WAL 里的 ref 指着它）。
            self.record_active_segment()?;
            // C2：vLog 已落盘、WAL 还没落盘
            self.io
                .crash_point(CrashPoint::AfterVlogSyncBeforeWalSync)?;
        }
        // 2) WAL 落盘（ack 承诺点）
        self.wal.add_batch(&batch)?;
        if self.opts.sync_writes {
            self.wal.sync()?;
        }
        // C3：WAL 已落盘（按配置的承诺点）—— 此后崩溃必须能重放出这批
        self.io.crash_point(CrashPoint::AfterWalSync)?;
        // 3) 再进 memtable（可见性）
        //
        // 分配失败 ⇒ **转只读**：WAL 里已有的这条记录在重启后仍会重放，
        // 所以"不写 memtable"不会丢数据；继续写只会反复失败（03 篇 §11）。
        for (i, (k, v)) in ops.iter().enumerate() {
            let s = base + i as u64;
            let r = match (&shapes[i], v) {
                (None, _) => self.mem.delete(s, k),
                (Some(Some(r)), _) => self.mem.put(s, k, MemPayload::Ref(*r)),
                (Some(None), Some(val)) => self.mem.put(s, k, MemPayload::Inline(val)),
                (Some(None), None) => unreachable!("delete 已在上面处理"),
            };
            if let Err(e) = r {
                self.read_only = true;
                return Err(Error::ReadOnly(e.to_string()));
            }
        }
        self.seqno = base + ops.len() as u64 - 1;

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

        // 4) 容量水位 → 同步 flush（P2 无后台线程）
        if self.mem.approximate_size() >= self.opts.write_buffer_bytes {
            self.flush()?;
        }

        // 5) 停顿控制（04 篇 §8）
        let event = self.stall.event(&self.version, 0);
        if event.level >= StallLevel::Stop {
            if !self.mem.is_empty() {
                self.flush()?;
            }
            self.maybe_compact()?;
        }
        match event.level {
            StallLevel::Slow => Counters::inc(&self.counters.stall_slow),
            StallLevel::Stop => Counters::inc(&self.counters.stall_stop),
            _ => {}
        }
        self.last_stall = Some(event);
        Ok(())
    }

    /// 只写 ref（GC 回写用）：走标准 WAL + memtable 路径，但不重新决定 inline/vLog。
    fn write_refs_direct(&mut self, refs: &[(Vec<u8>, ValueRef)]) -> Result<(), Error> {
        if refs.is_empty() {
            return Ok(());
        }
        let base = self.seqno + 1;
        let mut batch = WalBatch::new(base);
        for (k, r) in refs {
            batch.put(k.clone(), WalValue::Ref(*r));
        }
        self.wal.add_batch(&batch)?;
        if self.opts.sync_writes {
            self.wal.sync()?;
        }
        for (i, (k, r)) in refs.iter().enumerate() {
            if let Err(e) = self.mem.put(base + i as u64, k, MemPayload::Ref(*r)) {
                self.read_only = true;
                return Err(Error::ReadOnly(e.to_string()));
            }
        }
        self.seqno = base + refs.len() as u64 - 1;
        Ok(())
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.write(&[(key.to_vec(), Some(value.to_vec()))])
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
        self.write(&[(key.to_vec(), None)])
    }

    /// 提交一个 [`WriteBatch`]（12 篇 §2）。整批一个 WAL 记录、一个 seqno 区间。
    pub fn write_batch(&mut self, batch: &WriteBatch) -> Result<(), Error> {
        self.write(batch.ops())
    }

    /// 批量读（12 篇 `multi_get`）：逐 key 返回，单个 key 出错不影响其余。
    pub fn multi_get(&self, keys: &[&[u8]]) -> Vec<Result<Option<Vec<u8>>, Error>> {
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            out.push(self.get(k));
        }
        out
    }

    /// 强制压缩 `[lo, hi)` 区间（12 篇 `compact_range`）。
    ///
    /// 语义：把该区间涉及的文件逐层往下压一级，返回参与压缩的输入文件数。
    /// 用途是运维/测试（例如压掉大量墓碑、让区间数据落到深层），**不改变可见性**。
    ///
    /// 与自动 compaction 的区别：不参与评分、不受 stall 水位影响，但**仍受限速**。
    pub fn compact_range(&mut self, lo: &[u8], hi: &[u8]) -> Result<usize, Error> {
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

    /// 库级统计快照（12 篇 `stats()`）。
    pub fn stats(&self) -> DbStats {
        let max_level = self.opts.levels.max_level;
        let mut level_files = Vec::with_capacity(max_level as usize + 1);
        let mut level_bytes = Vec::with_capacity(max_level as usize + 1);
        for level in 0..=max_level {
            level_files.push(self.version.level_file_count(level));
            level_bytes.push(self.version.level_bytes(level));
        }
        DbStats {
            level_files,
            level_bytes,
            sst_bytes: self.total_sst_bytes(),
            memtable_bytes: self.mem.approximate_size() as u64,
            vlog_live_bytes: self.vlog_stats.global_live(),
            vlog_garbage_bytes: self
                .vlog_stats
                .global_total()
                .saturating_sub(self.vlog_stats.global_live()),
            vlog_segments: self.version.segments.len(),
            open_tables: self.tables.open_count(),
            block_cache: self.block_cache.stats(),
            seqno: self.seqno,
        }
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
        match self.lookup(key)? {
            None => Ok(None),
            Some(found) => self.resolve_found(found),
        }
    }

    /// 该 key 当前最新版本的引用（GC 判活用，不解析 value 实体）。
    pub fn current_ref(&self, key: &[u8]) -> Result<Option<ValueRef>, Error> {
        Ok(self.lookup(key)?.map(|f| f.value_ref))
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
        // ① memtable
        if let Some(e) = self.mem.get(key) {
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
            let r = self.table(f.sst_id)?;
            if let Some(v) = r.get(key)? {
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
        // ③ L1..Ln：层内文件按 smallest_key 升序，命中即返回（层序即新鲜度）
        for level in 1..=self.opts.levels.max_level {
            let mut touched = false;
            for &i in self.version.level_idx(level) {
                let f = self.version.file_at(i);
                if key < f.smallest_key.as_slice() || key > f.largest_key.as_slice() {
                    continue;
                }
                if !touched {
                    touched = true;
                    probed += 1;
                }
                let r = self.table(f.sst_id)?;
                if let Some(v) = r.get(key)? {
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
    pub fn scan(&self) -> Result<Vec<KeyValue>, Error> {
        self.scan_inner(None, None)
    }

    /// 半开区间 `[lo, hi)` 的有序扫描（键升序）。
    ///
    /// 归并顺序本身就是键升序，因此 `hi` 一旦命中即可**提前结束**，
    /// 不会把整个键空间都读一遍（W3 范围扫描的吞吐就靠这一点）。
    pub fn scan_range(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        self.scan_inner(Some(lo), Some(hi))
    }

    /// 取"此刻"的扫描快照（版本 + memtable 身份）。
    fn snapshot_now(&self) -> ScanSnapshot {
        ScanSnapshot {
            version: Arc::clone(&self.version),
            mem: Arc::clone(&self.mem),
        }
    }

    fn scan_inner(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Result<Vec<KeyValue>, Error> {
        Ok(self.scan_page(&self.snapshot_now(), lo, None, hi, None)?.0)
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
    ) -> Result<(Vec<KeyValue>, bool), Error> {
        Counters::inc(&self.counters.scans);
        // 续扫起点：`after`（不含）优先于 `lo`（含）—— 游标续扫时 after 恒 ≥ lo。
        let start = after.or(lo);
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
            ssts.push(self.table(f.sst_id)?);
        }

        // 2) 归并（这一步只借用 &self.mem）
        // memtable 用 `iter_from(start)` 直接定位（`SkipIter` 构造后无法原位 seek），
        // SST 侧用 `MergingIter::seek(start)`。
        let mem_it = match start {
            Some(s) => Some(snap.mem.iter_from(s)),
            None => Some(snap.mem.iter()),
        };
        let mut it = MergingIter::new(mem_it, ssts);
        if let Some(s) = start {
            it.seek(s)?;
        }
        let mut out = Vec::new();
        let mut has_more = false;
        while let Some(e) = it.next_entry()? {
            if let Some(h) = hi {
                if e.key.as_slice() >= h {
                    break; // 键升序 ⇒ 后续都不在区间内
                }
            }
            if let Some(l) = lo {
                if e.key.as_slice() < l {
                    continue;
                }
            }
            if let Some(a) = after {
                if e.key.as_slice() <= a {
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
            match e.inline {
                Some(v) => out.push((e.key, v)),
                None => {
                    // P2 全内联；vLog 引用在 P3 接入后才会出现。
                    if let Some(v) = self.resolve_ref(e.value_ref)? {
                        out.push((e.key, v));
                    }
                }
            }
        }
        Ok((out, has_more))
    }

    // ------------------------------------------------------------------
    // 维护
    // ------------------------------------------------------------------

    /// 把当前 memtable 落成 L0 SST 并提交 manifest。
    pub fn flush(&mut self) -> Result<(), Error> {
        if self.mem.is_empty() {
            return Ok(());
        }
        // **SST 里的 ref 必须指向已落盘的 vLog 数据**（DD-074）。
        //
        // 每批写只在 `sync_writes=true` 时 fsync vLog，所以这里必须补一次：
        // 否则 SST（已 fsync + 已提交 manifest）会引用只存在于页缓存的 vLog 位置，
        // 崩溃后段文件比 ref 指向的偏移更短 ⇒ 不是"丢尾部"而是**读出错值/无法打开**，
        // 违反 11 篇 §4「契约内可丢，但绝不出现错值或无法启动」。
        // 无新数据时 `sync` 是空操作，代价可忽略。
        self.vlog_writer.sync()?;
        let sst_id = self.version.next_sst_id;
        let (comp, comp_level) = self.opts.compression_for(0);
        let wopts = SstWriteOptions {
            block_bytes: self.opts.block_bytes,
            bloom_bits_per_key: self.opts.bloom_bits_for(0),
            level: 0,
            compression: comp,
            compression_level: comp_level,
        };
        let info = flush_memtable(&*self.io, &self.opts.dir, &self.mem, sst_id, wopts)?
            .ok_or_else(|| Error::Corrupt("空 memtable 不应 flush".into()))?;
        Counters::inc(&self.counters.flushes);
        Counters::add(&self.counters.flush_output_bytes, info.file_size);
        let fm = info.to_file_meta();

        // 1) 先提交 manifest（文件已 rename 落盘，01 篇 §6.8 第 6 步）
        self.manifest.append(&VersionEdit::AddFile(fm.clone()))?;
        self.manifest.append(&VersionEdit::SetSeqno(self.seqno))?;

        // 1.5) vLog 段元数据：新段 AddSegment，已有段 UpdateSegment（05 篇 §4）
        for m in self.vlog_writer.segments() {
            let known = self.version.segments.iter().any(|s| s.seg_id == m.seg_id);
            let edit = if known {
                VersionEdit::UpdateSegment {
                    seg_id: m.seg_id,
                    committed_len: m.committed_len,
                    discardable_bytes: self.vlog_stats.discardable_bytes(m.seg_id),
                }
            } else {
                VersionEdit::AddSegment(m)
            };
            self.manifest.append(&edit)?;
            Arc::make_mut(&mut self.version).apply(&edit);
            // 统计分母用已写入长度（DD-074）；manifest 里的 edit 仍是 committed_len。
            self.vlog_stats.set_total(m.seg_id, m.total_bytes);
        }

        let new_log = self.wal.log_number() + 1;
        self.manifest.append(&VersionEdit::SetLogNumber(new_log))?;

        // 2) 发布内存版本
        Arc::make_mut(&mut self.version).apply(&VersionEdit::AddFile(fm));
        Arc::make_mut(&mut self.version).apply(&VersionEdit::SetSeqno(self.seqno));
        Arc::make_mut(&mut self.version).apply(&VersionEdit::SetLogNumber(new_log));

        // 3) 轮转 WAL + 新 memtable，旧 WAL 已无引用可删
        //
        // **回滚点**：此刻 manifest 已提交 `SetLogNumber(new_log)` 并应用到内存版本，
        // 但内存里的 WAL 还是旧的。如果新 WAL 创建失败后继续把写追加到**旧** WAL，
        // 重启时会按 `new_log` 开始重放 —— 旧 WAL 不再被引用，那些写就**丢了**。
        // 因此这里必须 fail-stop：转只读，让调用方重启（重启会新建 new_log 并
        // 从空 memtable 开始，已 flush 的数据在 SST 里，安全）。
        let old_log = self.wal.log_number();
        self.wal = match WalWriter::create_with_limit(
            &*self.io,
            &self.opts.dir,
            new_log,
            self.opts.wal_limit(),
        ) {
            Ok(w) => w,
            Err(e) => {
                self.read_only = true;
                return Err(Error::ReadOnly(format!(
                    "flush 后轮转 WAL（log {new_log}）失败，已转只读以免后续写入落到旧 WAL：{e}"
                )));
            }
        };
        self.mem = Arc::new(MemTable::with_alloc_limit(
            new_log,
            self.opts.arena_limit_bytes,
        ));
        let _ = self
            .io
            .remove(&self.opts.dir.join(crate::lsm::wal::wal_file_name(old_log)));

        // 4) 每 1024 条 edit 滚动一次快照
        if self.manifest.should_roll() {
            self.manifest.roll(&self.version)?;
        }

        // 5) 写路径上同步 compaction（DD-032：P2 无后台线程）
        self.maybe_compact()?;
        Ok(())
    }

    /// 反复 compaction 直到 picker 不再返回计划。
    ///
    /// 语义与 04 篇一致（输入选择、输出切分、manifest 原子提交），差别只在
    /// **执行时机**：P2 在写路径上同步做，P4 移到后台线程并接限速。
    fn maybe_compact(&mut self) -> Result<(), Error> {
        if !self.opts.compaction_enabled {
            return Ok(());
        }
        let mut rounds = 0usize;
        while let Some(plan) = pick(&self.version, &self.opts.levels) {
            rounds += 1;
            if rounds > 100 {
                // 防御：配置异常导致分数恒 >=1 时不至于卡死写路径。
                break;
            }
            // 后台 compaction 受 compactor_share 约束（08 篇 G1）
            let want = plan.input_bytes();
            if !self.limiter.acquire_blocking(
                want,
                IoClass::Compaction,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_secs(5),
            ) {
                break; // 逃逸：本轮不再压，留给下次
            }
            self.run_and_commit(&plan)?;
        }
        Ok(())
    }

    /// 执行一次 compaction 并原子提交（`maybe_compact` 与 `compact_range` 共用）。
    fn run_and_commit(&mut self, plan: &Compaction) -> Result<(), Error> {
        let mut next_id = self.version.next_sst_id;
        let outcome = run_compaction(
            &*self.io,
            &self.opts.dir,
            plan,
            &mut next_id,
            {
                let (comp, comp_level) = self.opts.compression_for(plan.output_level);
                SstWriteOptions {
                    block_bytes: self.opts.block_bytes,
                    bloom_bits_per_key: self.opts.bloom_bits_for(plan.output_level),
                    level: plan.output_level,
                    compression: comp,
                    compression_level: comp_level,
                }
            },
            self.opts.target_file_bytes,
        )?;

        Counters::inc(&self.counters.compactions);
        Counters::add(&self.counters.compaction_input_bytes, outcome.input_bytes);
        Counters::add(&self.counters.compaction_output_bytes, outcome.output_bytes);

        // 先提交 manifest（原子），再删除旧文件
        for e in &outcome.edits {
            self.manifest.append(e)?;
        }
        apply_outcome(Arc::make_mut(&mut self.version), &outcome);

        // 计量（05 篇 §5）：manifest 已提交，被丢弃的旧版本正式作废 →
        // 把它们的 vLog 字节还给对应旧段。必须放在提交**之后**：提交失败时
        // 那些旧版本仍然有效，统计不能提前变。
        for (seg_id, bytes) in &outcome.dropped_vlog {
            self.vlog_stats.add_discardable(*seg_id, *bytes);
        }

        // 旧 SST 已无任何版本引用（单线程，无并发读者），可立即删除。
        //
        // 但 **trivial move 例外**：它只是把同一个物理文件改层号（sst_id 不变），
        // 新版本仍然引用这个文件，删了就会 `Sst(NotFound)`。
        if !plan.is_trivial_move {
            for f in plan.inputs.iter().chain(plan.overlaps.iter()) {
                self.tables.remove(f.sst_id);
                let _ = self
                    .io
                    .remove(&self.opts.dir.join(format!("{:08}.sst", f.sst_id)));
            }
        }
        if self.manifest.should_roll() {
            self.manifest.roll(&self.version)?;
        }
        Ok(())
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
    fn copy_batch(&mut self, batch: &[(u64, Vec<u8>, Vec<u8>)]) -> Result<(GcNewRefs, u64), Error> {
        if batch.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let bytes: u64 = batch
            .iter()
            .map(|(_, k, v)| (k.len() + v.len()) as u64)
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
        let entries: Vec<(u64, Vec<u8>, Vec<u8>)> = batch.to_vec();
        let new_refs = crate::vlog::gc::copy_live(&mut self.vlog_writer, &entries)?;
        // 新位置必须先落盘，才能回写指向它的 ref。
        self.vlog_writer.sync()?;
        let moved_bytes: u64 = entries.iter().map(|(_, _, v)| v.len() as u64).sum();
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
        let active = self.vlog_writer.active_seg_id();
        let mut out = Vec::new();
        for seg_id in self.vlog_stats.segment_ids() {
            if Some(seg_id) == active {
                continue; // 活跃段还在追加，不是 GC 候选（I1）
            }
            let committed = self.vlog_stats.total_bytes(seg_id);
            if committed == 0 {
                continue;
            }
            let mut metas: Vec<GcEntryMeta> = Vec::new();
            // 流式扫描：峰值内存与段大小解耦（DD-043）
            match self
                .vlog_reader
                .scan_segment_streaming(seg_id, committed, |off, key, value| {
                    let total = crate::types::vlog_entry::encoded_len(key.len(), value.len());
                    metas.push((off, total, key.to_vec(), value.len()));
                    Ok(())
                }) {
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
            if self.current_ref(key)? == Some(old) {
                live += *total as u64;
            }
        }
        Ok(live)
    }

    pub fn gc_once(&mut self) -> Result<Option<GcOutcome>, Error> {
        let gc_opts = GcOptions {
            threshold_ratio: self.opts.vlog_gc_threshold,
            min_garbage_bytes: self.opts.vlog_gc_min_bytes,
            probe_when_stale: true,
        };
        let exclude: Vec<u32> = self.vlog_writer.active_seg_id().into_iter().collect();

        // ① 选段
        //
        // 统计口径（DD-009）是保守的：它只在写路径能看见旧 ref 时增长。旧 value
        // 一旦随 flush 进了 SST，后续覆盖写就数不到那段垃圾。因此统计选不出候选时
        // 必须**探测兜底**——否则"覆盖写大 value"这类最典型的 KV 分离负载永远
        // 选不到候选，空间只增不减。
        let selected = crate::vlog::gc::select_segment(&self.vlog_stats, &gc_opts, &exclude);
        let from_probe = selected.is_none();
        let candidates: Vec<u32> = match selected {
            Some(s) => vec![s],
            None => self
                .vlog_stats
                .segment_ids()
                .into_iter()
                .filter(|id| !exclude.contains(id))
                .take(PROBE_LIMIT)
                .collect(),
        };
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
            self.vlog_reader
                .scan_segment_streaming(seg_id, committed, |off, key, value| {
                    let total = crate::types::vlog_entry::encoded_len(key.len(), value.len());
                    metas.push((off, total, key.to_vec(), value.len()));
                    Ok(())
                })?;
            let scanned = metas.len() as u64;
            // 口径必须与 `committed_len` 一致：都是 `phys_len`（05 篇 §5）。
            // 用 `key.len() + vlen` 会漏掉 11B 头与 4B 对齐填充，使实测垃圾率
            // 系统性偏低 → 探测模式会误拒本该回收的段。
            let mut garbage_bytes = 0u64;
            for (off, total, key, vlen) in &metas {
                let old = ValueRef::vlog(seg_id, *off, *vlen as u32);
                if self.current_ref(key)? != Some(old) {
                    garbage_bytes += *total as u64;
                }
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
            chosen = Some((seg_id, committed, scanned, metas));
            break;
        }
        let Some((seg_id, committed, scanned, metas)) = chosen else {
            return Ok(None);
        };

        // ③ 第二遍：分批把存活条目搬到活跃段（每批 ≤ GC_COPY_BATCH，峰值内存有界）
        let mut moved_bytes = 0u64;
        let mut new_refs: GcNewRefs = Vec::new();
        let mut batch: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::new();
        let mut batch_bytes = 0usize;
        for (off, total, key, vlen) in metas {
            let old = ValueRef::vlog(seg_id, off, vlen as u32);
            if self.current_ref(&key)? != Some(old) {
                continue; // 垃圾，跳过
            }
            let (k, v) = self.vlog_reader.read_entry_raw(seg_id, off, total)?;
            batch_bytes += k.len() + v.len();
            batch.push((off, k, v));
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
        MetricsSnapshot {
            puts: Counters::get(&self.counters.puts),
            deletes: Counters::get(&self.counters.deletes),
            gets: Counters::get(&self.counters.gets),
            scans: Counters::get(&self.counters.scans),
            flushes: Counters::get(&self.counters.flushes),
            compactions: Counters::get(&self.counters.compactions),
            gc_runs: Counters::get(&self.counters.gc_runs),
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
            memtable_bytes: self.mem.approximate_size() as u64,
            vlog_live_bytes: self.vlog_stats.global_live(),
            vlog_garbage_bytes: self.vlog_stats.global_discardable(),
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
        self.vlog_stats.clone()
    }

    /// 关闭：flush 残留数据并刷盘。
    /// 关闭数据库。
    ///
    /// **行为**：flush 活跃 memtable → 同步 WAL → 释放资源。
    ///
    /// 注意这与 12 篇 §2.1 的表述有偏差：设计写的是"**不** flush 活跃 memtable
    /// （不改变持久性契约），未 flush 数据靠 WAL 恢复"。本实现选择 **flush**，
    /// 理由是：① 不改变持久性契约（数据本来就已通过 WAL 落盘，flush 只是把
    /// 重放成本前移）；② 让"关闭后目录里没有待重放的尾巴"，便于运维与备份。
    /// 代价是 `close()` 可能比"直接 drop"慢一次 flush。已登记为 **DD-064**。
    ///
    /// 直接 `drop` 不做 flush：未 flush 的数据靠 WAL 重放恢复（与设计一致）。
    pub fn close(mut self) -> Result<(), Error> {
        self.flush()?;
        self.wal.sync()?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // 观测
    // ------------------------------------------------------------------

    pub fn seqno(&self) -> u64 {
        self.seqno
    }

    pub fn l0_file_count(&self) -> usize {
        self.version.l0_count()
    }

    pub fn memtable_bytes(&self) -> usize {
        self.mem.approximate_size()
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

    /// 取 SST 句柄（走 table cache，DD-016）。
    ///
    /// 返回 `Arc<SstReader>` 而不是 `&SstReader`：避免"读路径借用 self 的同时
    /// 又要 &mut self 打开文件"的借用冲突，也让 P4 的并发读可以直接共享句柄。
    fn table(&self, sst_id: u64) -> Result<Arc<SstReader>, Error> {
        let level = self
            .version
            .file(sst_id)
            .map(|f| f.level)
            .ok_or_else(|| Error::Corrupt(format!("manifest 未引用 sst {sst_id}")))?;
        Ok(self.tables.get(sst_id, level)?)
    }

    fn resolve_found(&self, found: Found) -> Result<Option<Vec<u8>>, Error> {
        if let Some(v) = found.inline {
            return Ok(Some(v));
        }
        self.resolve_ref(found.value_ref)
    }

    /// 把引用解析成 value 实体：内联就地返回，vLog 则去读段文件。
    fn resolve_ref(&self, r: ValueRef) -> Result<Option<Vec<u8>>, Error> {
        match r.kind() {
            RefKind::Inline => Ok(Some(Vec::new())), // 内联字节在 entry 里，不会走到这
            RefKind::Delete => Ok(None),
            RefKind::Value | RefKind::VLog => {
                match self.vlog_reader.get(r.seg_id(), r.offset(), r.len()) {
                    Ok(v) => Ok(Some(v)),
                    Err(VlogError::SegmentMissing(id)) => Err(Error::Corrupt(format!(
                        "vLog 段 {id} 缺失（ref seg={} off={} len={}）",
                        r.seg_id(),
                        r.offset(),
                        r.len()
                    ))),
                    Err(e) => Err(Error::Vlog(e)),
                }
            }
        }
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
/// 因此快照持有 `Arc<MemTable>`：flush 换的是 `Core.mem` 这个指针，旧 memtable
/// 对象因为被快照引用而继续存活，里面**仍保有已 flush 的全部键** ⇒ 不丢键。
///
/// 口径（与 12 篇 §2.1 一致）：快照创建后新写入的键**可能**可见（写进同一个
/// memtable 的话），但**绝不会丢**已存在的键。
#[derive(Clone)]
pub struct ScanSnapshot {
    /// 文件集合快照。
    pub version: Arc<Version>,
    /// memtable 身份快照（flush 后旧对象仍存活）。
    pub mem: Arc<MemTable>,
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
        let (rows, has_more) = self.db.scan_page_with(
            &self.snapshot,
            self.lo.as_deref(),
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
/// # 并发模型（M0 多语言改造）
///
/// 内部是 `RwLock<Core>`：
///
/// - **读**（`get`/`multi_get`/`scan`/`scan_range`/各类统计）：取读锁 ⇒ **多读并发**；
/// - **写**（`put`/`delete`/`write`/`flush`/`compact_range`/`gc_once`）：取写锁 ⇒
///   单写者串行，与原 `&mut self` 语义完全一致。
///
/// 为什么不是"在 FFI 层套一把 `Mutex<DB>`"：那会把读也串起来，`scan` 持锁期间其它
/// 读全部阻塞。用 `RwLock` 后多读互不阻塞；代价是写期间读等待，而写是 12.8µs 级的
/// 短临界区（见 `docs/bench/2026-12-09-rocksdb-comparison.md`）。
///
/// # 锁中毒
///
/// 某线程 panic 导致锁中毒时，本层用 `into_inner()` **继续工作**而不是永久报错：
/// 数据在磁盘上、重启可恢复；把整个库变成"永久不可用"比继续服务更糟。
pub struct DB {
    core: RwLock<Core>,
    /// 目录副本：`dir()` 要返回 `&Path`，而引用无法穿过锁守卫。
    dir: PathBuf,
}

impl std::fmt::Debug for DB {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // LOCK-ORDER: L2 db-core
        let g = self.core.read().unwrap_or_else(|e| e.into_inner());
        std::fmt::Debug::fmt(&*g, f)
    }
}

impl DB {
    /// 用默认 IO 后端打开（`SyncIo`）。
    pub fn open(opts: Options) -> Result<Self, Error> {
        let dir = opts.dir.clone();
        Ok(DB {
            core: RwLock::new(Core::open(opts)?),
            dir,
        })
    }

    /// 用指定 IO 后端打开（故障注入、io_uring 等）。
    pub fn open_with_io(opts: Options, io: Arc<dyn IoBackend>) -> Result<Self, Error> {
        let dir = opts.dir.clone();
        Ok(DB {
            core: RwLock::new(Core::open_with_io(opts, io)?),
            dir,
        })
    }

    /// 取读锁（中毒时继续）。
    fn r(&self) -> std::sync::RwLockReadGuard<'_, Core> {
        // LOCK-ORDER: L2 db-core
        self.core.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 取写锁（中毒时继续）。
    fn w(&self) -> std::sync::RwLockWriteGuard<'_, Core> {
        // LOCK-ORDER: L2 db-core
        self.core.write().unwrap_or_else(|e| e.into_inner())
    }

    // ---- 读（并发） ----

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.r().get(key)
    }

    pub fn current_ref(&self, key: &[u8]) -> Result<Option<ValueRef>, Error> {
        self.r().current_ref(key)
    }

    pub fn multi_get(&self, keys: &[&[u8]]) -> Vec<Result<Option<Vec<u8>>, Error>> {
        self.r().multi_get(keys)
    }

    pub fn scan(&self) -> Result<Vec<KeyValue>, Error> {
        self.r().scan()
    }

    pub fn scan_range(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error> {
        self.r().scan_range(lo, hi)
    }

    /// 半开区间 `[lo, hi)` 的流式游标（推荐用于大范围扫描与 FFI）。
    pub fn scan_cursor(&self, lo: &[u8], hi: &[u8]) -> ScanCursor<'_> {
        ScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: Some(lo.to_vec()),
            hi: Some(hi.to_vec()),
            after: None,
            done: false,
        }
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
            .scan_page(snapshot, lo, after, hi, Some(limit.max(1)))
    }

    /// 扫描快照（O(1)：两次 `Arc` 引用计数 +1）。
    ///
    /// 用途：游标用它保证**跨批视图稳定** —— 文件集合不漂移，且 flush 中途
    /// 不会让已存在的键消失（见 [`ScanSnapshot`]）。
    pub fn scan_snapshot(&self) -> ScanSnapshot {
        self.r().snapshot_now()
    }

    /// 全库流式游标（等价于 `scan()` 的流式版本）。
    pub fn scan_cursor_all(&self) -> ScanCursor<'_> {
        ScanCursor {
            db: self,
            snapshot: self.scan_snapshot(),
            lo: None,
            hi: None,
            after: None,
            done: false,
        }
    }

    pub fn stats(&self) -> DbStats {
        self.r().stats()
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

    // ---- 写（串行） ----

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.w().put(key, value)
    }

    pub fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.w().delete(key)
    }

    pub fn write(&self, ops: &[WriteOp]) -> Result<(), Error> {
        self.w().write(ops)
    }

    pub fn write_batch(&self, batch: &WriteBatch) -> Result<(), Error> {
        self.w().write_batch(batch)
    }

    pub fn compact_range(&self, lo: &[u8], hi: &[u8]) -> Result<usize, Error> {
        self.w().compact_range(lo, hi)
    }

    pub fn flush(&self) -> Result<(), Error> {
        self.w().flush()
    }

    pub fn recount_vlog(&self) -> Result<Vec<VlogRecount>, Error> {
        self.w().recount_vlog()
    }

    pub fn gc_once(&self) -> Result<Option<GcOutcome>, Error> {
        self.w().gc_once()
    }

    /// 关闭：flush 残留数据并刷盘。
    pub fn close(self) -> Result<(), Error> {
        let core = self.core.into_inner().unwrap_or_else(|e| e.into_inner());
        core.close()
    }
}
