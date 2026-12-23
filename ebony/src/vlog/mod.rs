//! Ebony vLog：大 value 的追加存储与 GC（05 篇）。
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`segment`] | 段命名、状态机策略、聚合统计 |
//! | [`writer`] | 追加写、`reserved`/`committed` 双水位、段滚动与 id 复用 |
//! | [`reader`] | 按 `(seg_id, offset, len)` 读、CRC 校验、段文件句柄缓存 |
//! | [`stats`] | live / discardable 计量（DD-009 口径） |
//! | [`gc`] | 五阶段回收（选段 / 收集 / 拷贝 / ref 回写 / 回收） |
//!
//! 本 crate **不依赖 `ebony-lsm`**（12 篇 §1）：GC 需要"把新 ref 写回 LSM"，
//! 通过 [`RefSink`] trait 由 facade 注入，避免两个重模块互相绑定。

#![deny(unsafe_op_in_unsafe_fn)]

pub mod gc;
pub mod reader;
pub mod segment;
pub mod stats;
pub mod verified;
pub mod writer;

pub use self::gc::{gc_once, GcOptions, GcOutcome, RefSink};
pub use self::reader::VlogReader;
pub use self::segment::{segment_file_name, SegmentPolicy, SegmentSummary};
pub use self::stats::VlogStats;
pub(crate) use self::writer::PlainReservation;
pub use self::writer::{VlogCdc, VlogCompression, VlogDedup, VlogDelta, VlogWriter};

/// key → 分片下标（P2）：FNV-1a 64 后取模。
///
/// 多活跃 memtable 与多活跃 vLog 段共用同一映射，保证「同 key 顺序」与
/// 「vLog 落段一致」；`n <= 1` 时退化为 0（单分片 / 单段）。
#[inline]
pub(crate) fn shard_of_key(key: &[u8], n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) % n
}

use crate::io::IoError;
use crate::types::DecodeError;

/// 段内一条 entry 的原始视图。
///
/// GC 扫描与段遍历都用它，避免在多个签名里重复写复杂元组类型。
///
/// **长度口径**：`total_len` 与 `vlen` 都是**物理**字节数（含 zstd 载荷），
/// `value` 则是**解压后的逻辑值**。压缩条目的 `ValueRef.len` 必须用 `vlen`
/// 构造 —— 用 `value.len()` 会让判活把压缩条目当成垃圾（P3 已修）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    /// 段内偏移。
    pub offset: u64,
    /// 整条 entry 的物理字节数（11B 头 + key + 值区 + 填充）。
    pub total_len: usize,
    /// 值区物理字节数，等于落盘头里的 `vlen`。
    pub vlen: u32,
    pub key: Vec<u8>,
    /// 逻辑值（压缩条目已解压）。
    pub value: Vec<u8>,
}

impl RawEntry {
    /// 旧位置对应的 `ValueRef`（GC 判活用，必须用物理 `vlen`）。
    pub fn old_ref(&self, seg_id: u32) -> crate::types::ValueRef {
        crate::types::ValueRef::vlog(seg_id, self.offset, self.vlen)
    }
}

/// vLog 层错误。
#[derive(Debug)]
pub enum VlogError {
    Io(IoError),
    /// entry 格式错误（CRC / 对齐 / 长度不符）。
    Decode(DecodeError),
    /// 单条 entry 超过 `seg_size - 4KB`（01 篇 §5.3）。
    EntryTooLarge {
        size: u64,
        limit: u64,
    },
    /// manifest 引用的段文件不存在。
    SegmentMissing(u32),
    /// 结构性损坏（无法用上面几种表达）。
    Corrupt(String),
}

impl std::fmt::Display for VlogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VlogError::Io(e) => write!(f, "vlog io: {e}"),
            VlogError::Decode(e) => write!(f, "vlog 格式错误: {e}"),
            VlogError::EntryTooLarge { size, limit } => {
                write!(f, "value 过大：entry {size} 字节 > 上限 {limit}")
            }
            VlogError::SegmentMissing(id) => write!(f, "vLog 段 {id} 不存在"),
            VlogError::Corrupt(m) => write!(f, "vlog 损坏: {m}"),
        }
    }
}

impl std::error::Error for VlogError {}

impl From<IoError> for VlogError {
    fn from(e: IoError) -> Self {
        VlogError::Io(e)
    }
}

impl From<DecodeError> for VlogError {
    fn from(e: DecodeError) -> Self {
        VlogError::Decode(e)
    }
}
