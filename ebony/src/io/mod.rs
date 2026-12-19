//! Ebony IO 抽象层（08 篇）。
//!
//! 分层：
//! - [`traits`]：`IoBackend` / `UnifiedFile` 两个 trait，上层只依赖它们；
//! - `sync_io`：`pread`/`pwrite` 实现（全平台兜底，也是 macOS 上的唯一实现）；
//! - `uring`：Linux io_uring 实现（P4，feature `io-uring`，失败自动降级）；
//! - `buf_pool`：4KB 对齐缓冲池（O_DIRECT 前置条件）；
//! - `rate_limit`：token bucket 带宽闸门（P3）；
//! - `faulty`：`FaultyFs` 故障注入（feature `fault-inject`，P0）。
//!
//! 本 crate 允许 unsafe（仅在 `faulty`/`uring` 的极少数位置），但每个 unsafe 块
//! 必须有 `// SAFETY:` 说明（12 篇 §6）。

#![deny(unsafe_op_in_unsafe_fn)]

pub mod buf_pool;
/// 故障注入后端。生产构建默认不编译（零成本），测试与 `fault-inject` 特性下启用。
#[cfg(any(test, feature = "fault-inject"))]
pub mod faulty;
pub mod mem_io;
pub mod rate_limit;
pub mod sync_io;
pub mod traits;
pub mod uring;

pub use self::buf_pool::{AlignedBuf, AlignedBufPool, PoolStats, ALIGN};
#[cfg(any(test, feature = "fault-inject"))]
pub use self::faulty::{FaultConfig, FaultyFs};
pub use self::mem_io::MemIo;
pub use self::rate_limit::{IoClass, IoRateLimiter, RateLimitConfig};
pub use self::sync_io::SyncIo;
pub use self::traits::{
    Align, CrashPoint, IoBackend, IoError, IoErrorKind, IoResult, MapAdvice, MappedBytes, OpenOpts,
    SyncKind, UnifiedFile,
};
pub use self::uring::{fallback_count, open_backend, open_sync_backend, BackendKind};
