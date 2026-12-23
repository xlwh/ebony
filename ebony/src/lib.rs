//! Ebony：WiscKey 式 KV 分离的嵌入式存储引擎（门面 crate）。
//!
//! 分层与依赖方向（12 篇 §1）：
//!
//! ```text
//! ebony            ← 门面：DB / Options / WriteBatch / Iterator / 恢复编排
//!  ├── ebony-lsm   ← memtable / SST / Version / compaction / 读路径 / WAL
//!  ├── ebony-vlog  ← 段状态机 / GC / 段复用
//!  │    （lsm 与 vlog 互不依赖，由本 crate 用 ValueStore / RefSink 桥接）
//!  ├── ebony-io    ← UnifiedFile / IoBackend / 缓冲池 / 限速 / 故障注入
//!  └── ebony-types ← 纯编解码
//! ```
//!
//! 对外 API 与错误表见 `docs/design/detailed/12-engineering-api.md`。
//! 当前处于实施计划 P0（格式与 IO 地基），`DB` 尚未落地。

#![deny(unsafe_op_in_unsafe_fn)]

pub mod io;
pub mod lock;
/// 内部结构（memtable / SST / Version / compaction）。
///
/// **不是稳定 API 的一部分**：这里只有格式契约与错误类型需要对外可见
/// （集成测试要构造 `WalError` / `ManifestError` 等来钉死错误码表），
/// 具体读写逻辑随实现变化，外部代码不要直接依赖。
#[doc(hidden)]
pub mod lsm;
pub mod simd;
pub mod tunables;
pub mod types;
pub mod vlog;

pub mod backup;
pub mod capi;
pub mod commit;
mod core_lock;
pub mod cost;
pub mod db;
pub mod loglimit;
pub mod metrics;
pub mod migrate;
pub mod namespace;
pub mod options;
pub mod perf;
pub mod runtime;
pub mod verify;
pub mod watch;
mod watermark;

pub use crate::types::{RefKind, ValueRef, FORMAT_VERSION, VALUE_REF_SIZE};
pub use backup::{BackupReport, RestoreReport};
pub use commit::CommitHandle;
pub use db::{now_unix_ms, Clock, RESERVED_KEY_BYTES};
pub use db::{
    DbStats, DropOutcome, EntryRef, Error, ErrorCode, Options, ScanCursor, ScanSnapshot,
    StreamIter, WriteBatch, WriteOp, DB,
};
pub use namespace::Namespace;
pub use watch::{Change, ChangeBatch, ChangeKind, Subscription, Watcher};

/// 本 crate 的语义版本，写入 `OPTIONS` 与启动日志，便于问题定位。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_not_empty() {
        assert!(!super::VERSION.is_empty());
        // 格式断代必须显式改这个断言：v2 = data block 逐条 seqno（DD-128）。
        assert_eq!(super::FORMAT_VERSION, 2);
    }
}
