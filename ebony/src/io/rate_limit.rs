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
//! （`try_acquire` 失败 → 睡 1ms → 重试）。
//!
//! `try_acquire` 自己会按真实流逝时间补桶（后台 compaction 只走这条路径），
//! `tick(elapsed)` 保留给需要"手动推进时间"的测试与阻塞等待。
//!
//! 这样做的两个好处：
//!
//! 1. **可测**：测试用 `tick` 手动推进时间，不需要真的 sleep，也不会 flaky；
//! 2. **可退出**：调用方可以在等待循环里检查 cancel flag（P4 的后台线程软停）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::tunables::RuntimeTunables;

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
    /// 上次补桶时刻：`try_acquire` 也会按真实流逝时间补桶（见该方法的注释）。
    last_refill: Instant,
    /// 距离上次"compaction 份额周期"重置过了多久（周期 1 秒）。
    period_elapsed: Duration,
}

impl Bucket {
    fn refill(&mut self, cfg: RateLimitConfig, elapsed: Duration) {
        let add = cfg.bytes_per_sec as f64 * elapsed.as_secs_f64();
        let burst = cfg.burst_bytes.max(cfg.bytes_per_sec) as f64;
        self.tokens = (self.tokens + add).min(burst);
        // compaction 份额按 1 秒周期重置。旧实现以"桶补满"为周期边界，
        // 持续 compaction 时桶永远补不满，份额会一路累积到永久拒绝。
        self.period_elapsed += elapsed;
        if self.period_elapsed >= Duration::from_secs(1) {
            self.compactor_used = 0.0;
            self.period_elapsed = Duration::ZERO;
        }
    }
}

/// 带宽闸门。
#[derive(Debug)]
pub struct IoRateLimiter {
    cfg: RateLimitConfig,
    /// 运行时热调的带宽（[`crate::runtime`]）；`None` 时只用 `cfg`。
    ///
    /// 为什么不让 `cfg` 自己变：`cfg` 是构造时的快照，多处持有 `Copy` 副本；
    /// 把带宽放到共享原子量里，`DB::set_options` 改一次就对所有后台调用生效。
    rt: Option<Arc<RuntimeTunables>>,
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
            rt: None,
            bucket: Mutex::new(Bucket {
                tokens: burst,
                compactor_used: 0.0,
                last_refill: Instant::now(),
                period_elapsed: Duration::ZERO,
            }),
            throttled: AtomicU64::new(0),
            granted_gc: AtomicU64::new(0),
            granted_compaction: AtomicU64::new(0),
        }
    }

    /// 带运行时热调带宽的构造：`bytes_per_sec` 每次取额度时从 `rt` 读。
    pub fn with_runtime(mut cfg: RateLimitConfig, rt: Arc<RuntimeTunables>) -> Self {
        cfg.bytes_per_sec = rt.rate_bytes_per_sec();
        let mut l = IoRateLimiter::new(cfg);
        l.rt = Some(rt);
        l
    }

    /// 当前生效的参数（带宽可能已被 [`DB::set_options`](crate::DB::set_options) 热调）。
    fn cfg_now(&self) -> RateLimitConfig {
        let mut c = self.cfg;
        if let Some(rt) = &self.rt {
            c.bytes_per_sec = rt.rate_bytes_per_sec();
        }
        c
    }

    pub fn config(&self) -> RateLimitConfig {
        self.cfg_now()
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg_now().bytes_per_sec > 0
    }

    /// 补充额度（测试/调用方按流逝时间手动推进）。
    pub fn tick(&self, elapsed: Duration) {
        let cfg = self.cfg_now();
        if cfg.bytes_per_sec == 0 {
            return;
        }
        // LOCK-ORDER: L7 rate-limit
        let mut b = self.bucket.lock().expect("rate limiter 锁中毒");
        b.refill(cfg, elapsed);
        b.last_refill = Instant::now();
    }

    /// 尝试获取 `bytes` 额度。返回 `true` 表示可以立即执行。
    ///
    /// # 超大批次（单次请求 > 桶容量）
    ///
    /// 一次删除/一次 compaction 的输入字节数可能超过 `burst`，compaction 还可能
    /// 超过 `bytes_per_sec * compactor_share`。这类请求**等多久都拿不到额度**
    /// （tick 会把 `tokens` 补到 `burst` 就停），旧实现因此让 `acquire_blocking`
    /// 等满 `max_wait` 后逃逸，调用方只能报 `Error::Stalled` 并永久重试失败
    /// （`drop_range` 在 100k×4KB 时复现）。
    ///
    /// 现在的判据：单次请求本身就不超过上限时按原规则限速；超过上限时**放行**
    /// 并把代价记成"欠账"——`tokens` 允许变负（后续 tick 慢慢补回）、本 tick
    /// 周期的 compaction 份额直接记满。这样既不卡死，也不会让限速失效。
    pub fn try_acquire(&self, bytes: u64, class: IoClass) -> bool {
        let cfg = self.cfg_now();
        // I5：前台永不被限速
        if class == IoClass::Foreground || cfg.bytes_per_sec == 0 {
            return true;
        }
        // LOCK-ORDER: L7 rate-limit
        let mut b = self.bucket.lock().expect("rate limiter 锁中毒");
        // 按真实流逝时间补桶。旧实现只有 `acquire_blocking` 里 `tick(step)` 会补，
        // 后台 compaction 只调 `try_acquire`，桶被吃空后就再也不会回血。
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(b.last_refill);
        if !elapsed.is_zero() {
            b.refill(cfg, elapsed);
            b.last_refill = now;
        }
        let need = bytes as f64;
        let burst = cfg.burst_bytes.max(cfg.bytes_per_sec) as f64;
        let cap = cfg.bytes_per_sec as f64 * cfg.compactor_share;
        let oversized = need > burst || (class == IoClass::Compaction && need > cap);
        if !oversized && b.tokens < need {
            drop(b);
            self.throttled.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // G1/G2：compaction 受份额约束；GC 只要池子里有额度就能用
        if class == IoClass::Compaction {
            if !oversized && b.compactor_used + need > cap {
                drop(b);
                self.throttled.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            b.compactor_used = if oversized {
                cap.max(b.compactor_used)
            } else {
                b.compactor_used + need
            };
            self.granted_compaction.fetch_add(bytes, Ordering::Relaxed);
        } else {
            self.granted_gc.fetch_add(bytes, Ordering::Relaxed);
        }
        // oversized 时 tokens 会变负，靠后续 tick 补回（这就是"欠账"）。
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
    fn try_acquire_refills_by_elapsed_time() {
        // 后台 compaction 只调 try_acquire，没人替它 tick，桶必须自己能回血。
        let l = limiter(1_000_000);
        assert!(l.try_acquire(1_000_000, IoClass::Gc), "初始满桶");
        // 请求 100KB：1MB/s 下要 100ms 才补得出，不会被调用间隙的亚微秒级
        // 真实流逝（每微秒补 1 字节）误补成"可放行"。
        assert!(!l.try_acquire(100_000, IoClass::Gc), "抽干后立刻再要应被拒");
        std::thread::sleep(Duration::from_millis(50)); // 按 1MB/s 补约 50KB
        assert!(
            l.try_acquire(10_000, IoClass::Gc),
            "try_acquire 应按真实流逝时间补桶"
        );
    }

    #[test]
    fn compaction_share_resets_every_second() {
        let l = limiter(1000); // compaction 份额 0.5 → 每秒 500
        assert!(l.try_acquire(500, IoClass::Compaction));
        assert!(!l.try_acquire(1, IoClass::Compaction), "本周期份额已用完");
        // 持续 compaction 时桶补不满，份额也必须按周期重置（旧实现会永久饿死）。
        l.tick(Duration::from_secs(1));
        assert!(
            l.try_acquire(500, IoClass::Compaction),
            "过了一个周期，compaction 份额应重置"
        );
    }

    #[test]
    fn blocking_acquire_escapes_after_max_wait() {
        let l = limiter(1000);
        assert!(l.try_acquire(1000, IoClass::Gc));
        // 桶空、需求不超过 burst，1ms 只补 1 字节，最多等 5ms → 应逃逸返回 false
        let ok = l.acquire_blocking(
            1000,
            IoClass::Gc,
            Duration::from_millis(1),
            Duration::from_millis(5),
        );
        assert!(!ok, "等不到应逃逸而不是卡死");
    }

    #[test]
    fn request_larger_than_burst_is_granted_and_carries_debt() {
        let l = limiter(1000); // burst = 1000
                               // 单次 4000 字节 > burst：等多久都拿不到，必须直接放行
        assert!(
            l.acquire_blocking(
                4000,
                IoClass::Gc,
                Duration::from_millis(1),
                Duration::from_millis(5)
            ),
            "单次请求超过 burst 时必须放行，否则调用方只能永久报 Stalled"
        );
        // 代价是欠账：额度为负，后续请求被挡
        assert!(!l.try_acquire(1, IoClass::Gc), "欠账期内应继续限速");
        // 3 秒只补 3000，正好还清欠账（tokens = 0）
        l.tick(Duration::from_secs(3));
        assert!(!l.try_acquire(1, IoClass::Gc), "刚还清时没有可用额度");
        // 再补 1 秒才回到满桶
        l.tick(Duration::from_secs(1));
        assert!(l.try_acquire(1000, IoClass::Gc), "欠账还清后恢复可用");
        assert_eq!(l.granted().0, 5000);
    }

    #[test]
    fn oversized_compaction_exceeds_share_cap_once() {
        let l = limiter(1000); // burst = 1000，compaction 份额 0.5 → 每周期 500
                               // 单次 2000 既超 burst 又超份额：任何等待都拿不到，必须放行
        assert!(
            l.try_acquire(2000, IoClass::Compaction),
            "超过份额上限的单次 compaction 必须放行"
        );
        // 补 1.5s：tokens 回到 500，且跨过 1 秒周期 → 份额重置
        l.tick(Duration::from_millis(1500));
        assert!(
            l.try_acquire(400, IoClass::Compaction),
            "新周期份额应恢复可用"
        );
        // 同一周期内份额又记满（400/500）→ 再要 200 被挡
        assert!(
            !l.try_acquire(200, IoClass::Compaction),
            "本周期份额应已记满"
        );
        // GC 不受份额约束，额度够就能用（G2）
        assert!(l.try_acquire(90, IoClass::Gc));
        assert_eq!(l.granted().1, 2400);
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
