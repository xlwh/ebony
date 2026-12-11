//! Ebony LSM 主体（03/04/07 篇 + 02 篇 WAL）。
//!
//! 模块规划（按实施计划 P0~P2 逐步落地）：
//! - `wal`：WAL 写入/重放（P0）
//! - `memtable`：Arena + SkipList + flush 交接（P1）
//! - `sst`：block 编码、writer、reader、bloom、index（P1）
//! - `version`：Version/Level/FileMeta/Run + VersionSet（P2）
//! - `picker` / `compaction`：评分与执行（P2）
//! - `read` / `iter`：读路径与合并迭代器（P1~P2）
//! - `stall`：写停顿控制器（P2）
//!
//! 本 crate **不依赖 `ebony-vlog`**（12 篇 §1 的依赖方向）：vLog 的读写通过
//! `ValueStore` trait 由 facade 注入，避免两个重模块互相绑定。

#![deny(unsafe_op_in_unsafe_fn)]

pub mod cache;
pub mod compaction;
pub mod flush;
pub mod iter;
pub mod locks;
pub mod manifest;
pub mod memtable;
pub mod picker;
pub mod sst;
pub mod stall;
pub mod version;
pub mod wal;

pub use self::cache::{TableCache, TableCacheStats};
pub use self::compaction::{apply_outcome, run_compaction, CompactionError, CompactionOutcome};
pub use self::flush::flush_memtable;
pub use self::iter::{MergedEntry, MergingIter};
pub use self::locks::{lock_scope, LockClass, LockScope};
pub use self::manifest::{Manifest, ManifestError, Recovered};
pub use self::memtable::{MemPayload, MemTable, SkipList};
pub use self::picker::{pick, Compaction, LevelOptions, PickReason, StallLevel};
pub use self::sst::{SstError, SstInfo, SstReader, SstValue, SstWriteOptions, SstWriter};
pub use self::stall::{StallController, StallEvent};
pub use self::version::Version;
pub use self::wal::{replay, ReplayResult, WalError, WalReader, WalWriter};

/// vLog 访问抽象：LSM 侧解析 `ValueRef` 后用它取实体。
///
/// 由 `ebony`（facade）用 `ebony-vlog` 的实现注入；LSM 内部测试可用内存实现。
pub trait ValueStore: Send + Sync {
    /// 按 `(seg_id, offset, len)` 读 value 实体。
    fn get(&self, seg_id: u32, offset: u64, len: u32) -> Result<Vec<u8>, String>;
}
