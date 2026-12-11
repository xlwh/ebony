//! 后台 IO 带宽闸门（08 篇 §6、05 篇 §6.6）。
//!
//! # 三条硬约束
//!
//! | 编号 | 约束 |
//! |---|---|
//! | I5 | **前台 IO 永不被限速**（用户请求不能因为 GC 在跑而变慢） |
//! | G1 | GC 与 compaction 共享一个池子，`compactor_share`（默认 0.7）归 compaction，其余归 GC |
//! | G2 | GC 在池子里**优先**：compaction 用不完的额度 GC 可以立刻用 |
//!
//! # 为什么用 tick 驱动而不是内部 sleep
//!
//! 限速器只回答"现在能不能拿 `bytes` 额度"，**不阻塞**。等待由调用方决定
//! （`try_acquire` 失败 → 睡 1ms → `tick(1ms)` → 重试）。
//!
//! 这样做的两个好处：
//!
//! 1. **可测**：测试用 `tick` 手动推进时间，不需要真的 sleep，也不会 flaky；
//! 2. **可退出**：调用方可以在等待循环里检查 cancel flag（P4 的后台线程软停）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// IO 类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoClass {
    /// 前台请求（读写路径）：**不限速**。
    Foreground,
    /// vLog GC：优先使用 compaction 未用完的额度。
    Gc,
    /// compaction：只能用到 `compactor_share` 的比例。
    Compaction,
}

/// 限速参数。
#[derive(Debug, Clone, Copy)]
pub struct RateLimitConfig {
    /// 总带宽（字节/秒）。`0` 表示关闭限速。
    pub bytes_per_sec: u64,
    /// compaction 占比（0.0~1.0），其余归 GC。
    pub compactor_share: f64,
    /// 桶容量（突发额度），默认 = 1 秒的带宽。
    pub burst_bytes: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        RateLimitConfig {
            bytes_per_sec: 256 * 1024 * 1024,
            compactor_share: 0.7,
            burst_bytes: 256 * 1024 * 1024,
        }
    }
}

impl RateLimitConfig {
    /// 关闭限速。
    pub fn unlimited() -> Self {
        RateLimitConfig {
            bytes_per_sec: 0,
            compactor_share: 0.7,
            burst_bytes: 0,
        }
    }
}

#[derive(Debug)]
struct Bucket {
    /// 当前可用字节（浮点以免小额度被整数截断吃掉）。
    tokens: f64,
    /// 当前 tick 周期内 compaction 已用额度。
    compactor_used: f64,
}

/// 带宽闸门。
#[derive(Debug)]
pub struct IoRateLimiter {
    cfg: RateLimitConfig,
    bucket: Mutex<Bucket>,
    /// 因限速而"拒绝"的次数（指标 `ebony_io_throttle_timeouts_total` 的近亲）。
    throttled: AtomicU64,
    /// 累计放行的字节数（按类别）。
    granted_gc: AtomicU64,
    granted_compaction: AtomicU64,
}

impl IoRateLimiter {
    pub fn new(cfg: RateLimitConfig) -> Self {
        let burst = if cfg.bytes_per_sec == 0 {
            0.0
        } else {
            cfg.burst_bytes.max(cfg.bytes_per_sec) as f64
        };
        IoRateLimiter {
            cfg,
            bucket: Mutex::new(Bucket {
                tokens: burst,
                compactor_used: 0.0,
            }),
            throttled: AtomicU64::new(0),
            granted_gc: AtomicU64::new(0),
            granted_compaction: AtomicU64::new(0),
        }
    }

    pub fn config(&self) -> RateLimitConfig {
        self.cfg
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.bytes_per_sec > 0
    }

    /// 补充额度（调用方按流逝时间推进）。
    pub fn tick(&self, elapsed: Duration) {
        if !self.is_enabled() {
            return;
        }
        let add = self.cfg.bytes_per_sec as f64 * elapsed.as_secs_f64();
        let burst = self.cfg.burst_bytes.max(self.cfg.bytes_per_sec) as f64;
        // LOCK-ORDER: L6 rate-limit
        let mut b = self.bucket.lock().expect("rate limiter 锁中毒");
        b.tokens = (b.tokens + add).min(burst);
        // 每个 tick 周期重置 compaction 的配额占用（简化：以"桶满"为周期边界）
        if b.tokens >= burst {
            b.compactor_used = 0.0;
        }
    }

    /// 尝试获取 `bytes` 额度。返回 `true` 表示可以立即执行。
    pub fn try_acquire(&self, bytes: u64, class: IoClass) -> bool {
        // I5：前台永不被限速
        if class == IoClass::Foreground || !self.is_enabled() {
            return true;
        }
        // LOCK-ORDER: L6 rate-limit
        let mut b = self.bucket.lock().expect("rate limiter 锁中毒");
        let need = bytes as f64;
        if b.tokens < need {
            drop(b);
            self.throttled.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // G1/G2：compaction 受份额约束；GC 只要池子里有额度就能用
        if class == IoClass::Compaction {
            let cap = self.cfg.bytes_per_sec as f64 * self.cfg.compactor_share;
            if b.compactor_used + need > cap {
                drop(b);
                self.throttled.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            b.compactor_used += need;
            self.granted_compaction.fetch_add(bytes, Ordering::Relaxed);
        } else {
            self.granted_gc.fetch_add(bytes, Ordering::Relaxed);
        }
        b.tokens -= need;
        true
    }

    /// 阻塞式获取：失败就按 `step` 推进时间重试，最多等 `max_wait`。
    ///
    /// 返回 `false` 表示等到上限仍未拿到（调用方应"逃逸"——宁可慢也不能卡死）。
    pub fn acquire_blocking(
        &self,
        bytes: u64,
        class: IoClass,
        step: Duration,
        max_wait: Duration,
    ) -> bool {
        if self.try_acquire(bytes, class) {
            return true;
        }
        let mut waited = Duration::ZERO;
        while waited < max_wait {
            std::thread::sleep(step);
            waited += step;
            self.tick(step);
            if self.try_acquire(bytes, class) {
                return true;
            }
        }
        false
    }

    /// 被拒绝的次数。
    pub fn throttled(&self) -> u64 {
        self.throttled.load(Ordering::Relaxed)
    }

    /// `(GC 放行字节, compaction 放行字节)`。
    pub fn granted(&self) -> (u64, u64) {
        (
            self.granted_gc.load(Ordering::Relaxed),
            self.granted_compaction.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(bytes_per_sec: u64) -> IoRateLimiter {
        IoRateLimiter::new(RateLimitConfig {
            bytes_per_sec,
            compactor_share: 0.5,
            burst_bytes: bytes_per_sec,
        })
    }

    #[test]
    fn foreground_is_never_throttled() {
        let l = limiter(1000);
        // 把桶抽干
        assert!(l.try_acquire(1000, IoClass::Gc));
        assert!(!l.try_acquire(1, IoClass::Gc), "后台应被限速");
        assert!(
            l.try_acquire(1_000_000, IoClass::Foreground),
            "I5：前台永不被限速"
        );
    }

    #[test]
    fn disabled_limiter_allows_everything() {
        let l = IoRateLimiter::new(RateLimitConfig::unlimited());
        assert!(!l.is_enabled());
        for _ in 0..100 {
            assert!(l.try_acquire(1 << 30, IoClass::Compaction));
        }
        assert_eq!(l.throttled(), 0);
    }

    #[test]
    fn tokens_refill_with_tick() {
        let l = limiter(1000);
        assert!(l.try_acquire(1000, IoClass::Gc));
        assert!(!l.try_acquire(500, IoClass::Gc));
        l.tick(Duration::from_millis(500)); // 补 500
        assert!(l.try_acquire(500, IoClass::Gc), "tick 后应补上额度");
        assert!(!l.try_acquire(1, IoClass::Gc));
    }

    #[test]
    fn compactor_share_limits_compaction() {
        let l = limiter(1000); // compaction 份额 0.5 → 每周期 500
        assert!(l.try_acquire(500, IoClass::Compaction));
        // 还有 token，但 compaction 配额用完
        assert!(!l.try_acquire(1, IoClass::Compaction));
        // GC 仍可继续用剩余 token（G2：GC 优先）
        assert!(l.try_acquire(400, IoClass::Gc));
        let (gc, comp) = l.granted();
        assert_eq!(gc, 400);
        assert_eq!(comp, 500);
    }

    #[test]
    fn throttled_counter_increases() {
        let l = limiter(100);
        assert!(l.try_acquire(100, IoClass::Gc));
        assert!(!l.try_acquire(100, IoClass::Gc));
        assert!(!l.try_acquire(100, IoClass::Gc));
        assert_eq!(l.throttled(), 2);
    }

    #[test]
    fn bucket_never_exceeds_burst() {
        let l = limiter(1000);
        // 连续 tick 很久，桶不能超过 burst
        for _ in 0..10 {
            l.tick(Duration::from_secs(1));
        }
        assert!(l.try_acquire(1000, IoClass::Gc));
        assert!(!l.try_acquire(1, IoClass::Gc), "桶应被限制在 burst 以内");
    }

    #[test]
    fn blocking_acquire_escapes_after_max_wait() {
        let l = limiter(1000);
        assert!(l.try_acquire(1000, IoClass::Gc));
        // 需要 2000 字节但桶空，最多等 5ms → 应逃逸返回 false
        let ok = l.acquire_blocking(
            2000,
            IoClass::Gc,
            Duration::from_millis(1),
            Duration::from_millis(5),
        );
        assert!(!ok, "等不到应逃逸而不是卡死");
    }

    #[test]
    fn blocking_acquire_succeeds_after_refill() {
        let l = limiter(1_000_000);
        assert!(l.try_acquire(1_000_000, IoClass::Gc));
        // 桶空；每毫秒补 1000 字节，等 10ms 应能拿到 5000
        let ok = l.acquire_blocking(
            5000,
            IoClass::Gc,
            Duration::from_millis(1),
            Duration::from_millis(100),
        );
        assert!(ok);
    }
}
