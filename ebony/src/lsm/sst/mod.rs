//! SST 文件读写（01 篇 §6、DD-003/DD-005/DD-006/DD-015）。
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`writer`] | 构造 data/index/bloom/meta/footer，`tmp → rename → fsync(dir)` |
//! | [`reader`] | 打开文件、解析 footer/index/meta、点查（bloom → index → block） |
//!
//! **SST 里没有 seqno**（DD-015）：每个 user_key 只有一条记录，新鲜度完全由
//! "层序 + L0 文件按 `seqno_max` 降序 + 单 flusher FIFO"保证。因此
//! [`writer::SstWriter::add`] 要求 key 严格递增，重复 key 会 panic。

pub mod reader;
pub mod writer;

pub use reader::{SstReader, SstValue};
pub use writer::SstWriter;

use crate::io::IoError;
use crate::types::sst_block::BlockEncodeError;
use crate::types::version_edit::FileMeta;
use crate::types::DecodeError;

/// SST 层错误。
#[derive(Debug)]
pub enum SstError {
    Io(IoError),
    /// 格式解析失败（footer/index/block CRC 或结构不符）。
    Decode(DecodeError),
    /// 文件不存在。
    NotFound,
    /// 结构性损坏（无法用 `DecodeError` 表达，如 footer 位置不对）。
    Corrupt(String),
    /// 封块失败（压缩方式未知，或本二进制没编入对应编码器）。
    Encode(BlockEncodeError),
}

impl std::fmt::Display for SstError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SstError::Io(e) => write!(f, "sst io: {e}"),
            SstError::Decode(e) => write!(f, "sst 格式错误: {e}"),
            SstError::NotFound => write!(f, "sst 文件不存在"),
            SstError::Corrupt(m) => write!(f, "sst 损坏: {m}"),
            SstError::Encode(e) => write!(f, "sst 封块失败: {e}"),
        }
    }
}

impl std::error::Error for SstError {}

impl From<IoError> for SstError {
    fn from(e: IoError) -> Self {
        if e.kind == crate::io::IoErrorKind::NotFound {
            SstError::NotFound
        } else {
            SstError::Io(e)
        }
    }
}

impl From<DecodeError> for SstError {
    fn from(e: DecodeError) -> Self {
        SstError::Decode(e)
    }
}

impl From<BlockEncodeError> for SstError {
    fn from(e: BlockEncodeError) -> Self {
        SstError::Encode(e)
    }
}

/// 写出参数。
#[derive(Debug, Clone, Copy)]
pub struct SstWriteOptions {
    /// data block 目标大小（压缩前 entries 区）。
    pub block_bytes: usize,
    /// bloom 位数/键。
    pub bloom_bits_per_key: u8,
    /// 产出层号（写进 footer 与 meta）。
    pub level: u8,
    /// 块压缩方式：0=none，1=zstd（09 篇：flush 层不压，深层压）。
    pub compression: u8,
    /// zstd 压缩级别（仅 `compression == 1` 时生效）。
    pub compression_level: i32,
    /// 写完是否 `fdatasync` 数据文件并同步目录项（`Options::flush_sync` 透传）。
    ///
    /// `false` 只用于 flush 路径：文件写完只保证进了页缓存，**调用方必须保证
    /// 在把该文件写进 manifest 之前补一次 fsync**（见 `Core::checkpoint`）。
    /// 直接 `false` 又立刻提交 manifest 会得到"manifest 指向半写 SST"的库。
    pub sync: bool,
}

impl Default for SstWriteOptions {
    fn default() -> Self {
        SstWriteOptions {
            block_bytes: 16 * 1024,
            bloom_bits_per_key: 10,
            level: 0,
            compression: 0,
            compression_level: 0,
            sync: true,
        }
    }
}

/// 一次写出的产物摘要，可直接转成 manifest 的 [`FileMeta`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstInfo {
    pub sst_id: u64,
    pub file_size: u64,
    pub level: u8,
    pub smallest_key: Vec<u8>,
    pub largest_key: Vec<u8>,
    pub seqno_min: u64,
    pub seqno_max: u64,
    pub entry_count: u64,
    pub deleted_count: u64,
    pub vlog_live_bytes: u64,
}

impl SstInfo {
    /// 转成 manifest 使用的 `FileMeta`（字段一一对应）。
    pub fn to_file_meta(&self) -> FileMeta {
        FileMeta {
            sst_id: self.sst_id,
            file_size: self.file_size,
            level: self.level,
            flags: 0,
            smallest_key: self.smallest_key.clone(),
            largest_key: self.largest_key.clone(),
            seqno_min: self.seqno_min,
            seqno_max: self.seqno_max,
            entry_count: self.entry_count,
            deleted_count: self.deleted_count,
            vlog_live_bytes: self.vlog_live_bytes,
        }
    }
}
