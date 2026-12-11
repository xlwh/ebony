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
pub use self::writer::VlogWriter;

use crate::io::IoError;
use crate::types::DecodeError;

/// 段内一条 entry 的原始视图：`(段内偏移, key, value)`。
///
/// GC 扫描与段遍历都用它，避免在多个签名里重复写复杂元组类型。
pub type RawEntry = (u64, Vec<u8>, Vec<u8>);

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
