//! 运行时热调参数的**存值容器**（只有原子量，不依赖任何上层模块）。
//!
//! # 为什么单独一层
//!
//! 这些水位既被 `io`（限速额度）也被 `lsm`（写停顿）读，而 `runtime` 要给它们
//! 提供 `Options` 初始化与 `set_options` 校验（那需要 `db::Options`/`db::Error`）。
//! 若容器与校验放在一起，`io` / `lsm` 就得反向依赖编排层。所以容器下沉到这里
//! （L1，只依赖 `std` 原子量），`runtime` 只做"从 `Options` 造 / 批量校验后写入"。
//!
//! 语义与校验规则见 [`crate::runtime`]。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// 可在运行时调整的参数集合（打开库时按 `Options` 初始化一次）。
#[derive(Debug)]
pub struct RuntimeTunables {
    pub l0_soft_files: AtomicUsize,
    pub l0_slow_files: AtomicUsize,
    pub l0_stop_files: AtomicUsize,
    pub slow_delay_us: AtomicU64,
    pub io_rate_limit_bytes_per_sec: AtomicU64,
}

impl RuntimeTunables {
    #[inline]
    pub fn l0_soft(&self) -> usize {
        self.l0_soft_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn l0_slow(&self) -> usize {
        self.l0_slow_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn l0_stop(&self) -> usize {
        self.l0_stop_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn slow_delay(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.slow_delay_us.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn rate_bytes_per_sec(&self) -> u64 {
        self.io_rate_limit_bytes_per_sec.load(Ordering::Relaxed)
    }
}
