//! Ebony 格式层：全部持久化结构的编解码。
//!
//! 本 crate 是**纯函数库**：无 IO、无状态、无全局变量、无 unsafe。
//! 上层（`ebony-io` / `ebony-lsm` / `ebony-vlog` / `ebony`）的所有落盘字节
//! 都必须经过这里的编解码器，保证"格式只有一处定义"。
//!
//! 权威文档：`docs/design/detailed/01-on-disk-format.md`。

#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod bloom;
pub mod coding;
pub(crate) mod fast_hash;
pub mod internal_key;
pub mod sst_block;
pub mod sst_index;
pub mod sst_meta;
pub mod value_ref;
pub mod version_edit;
pub mod vlog_entry;
pub mod wal_record;

pub use self::coding::{crc32c, crc32c_extend, varint64_len, DecodeError, MAX_VARINT64_LEN};
pub use self::internal_key::{
    compare as compare_internal_key, parse as parse_internal_key, ParsedInternalKey, ValueKind,
    INTERNAL_TAG_SIZE,
};
pub use self::value_ref::{RefKind, ValueRef, MAX_OFFSET, VALUE_REF_SIZE};

/// 落盘格式版本，写入每个文件头，用于 forward-compat 校验。
///
/// 版本递增规则见 01 篇 §1.3：只增不改语义；读取端遇到更高版本必须拒绝启动
/// （`Error::FormatVersionTooNew`），不得猜测。
pub const FORMAT_VERSION: u16 = 2;

/// v1 格式版本：SST entry 无逐条 seqno（DD-015），读侧按文件 `seqno_range.max`
/// 赋一个**文件级虚拟 seqno**。v2 引擎仍可读（DD-128）。
pub const FORMAT_VERSION_V1: u16 = 1;
