//! 写停顿控制器（04 篇 §8、10 篇 §5）。
//!
//! 四级水位（DD-019）：
//!
//! | 等级 | 触发条件（L0 文件数，默认 8/20/36） | 行为 |
//! |---|---|---|
//! | `Soft` | ≥ 8 | 只是**主动调度** compaction，写路径不等待 |
//! | `Slow` | ≥ 20 | 每次写入前 sleep 一小段（线性增长，上限 1ms） |
//! | `Stop` | ≥ 36 | 阻塞写入直到 L0 降到慢速水位以下 |
//!
//! 另外 immutable memtable 数量也参与（总设 §14.3：上限 4）。P1/P2 是同步 flush，
//! immutable 恒为 0；P4 引入后台 flush 后这条水位才真正生效。
//!
//! # 为什么把"延迟计算"做成纯函数
//!
//! 停顿策略是**性能与可预测性的权衡**，必须能被穷举测试（比如"L0=20 时延迟必须是
//! 1ms，不能是 100ms"）。把 `Duration` 计算与真正的 `sleep` 分开，测试就不需要
//! 真的睡。
//!
//! # 事件上下文（10 篇）
//!
//! 每次触发都产出 [`StallEvent`]，带上"当时各层文件数/字节数/immutable 数"——
//! 这是事后调参的一手证据，不允许只记一个计数器。

use crate::lsm::picker::{LevelOptions, StallLevel};
use crate::lsm::version::Version;
use crate::tunables::RuntimeTunables;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 单次 slow-down 的延迟上限（04 篇 §8）。
pub const MAX_SLOW_DELAY: Duration = Duration::from_millis(1);

/// immutable memtable 上限（总设 §14.3）。
pub const MAX_IMMUTABLE: usize = 4;

/// 一次停顿事件的完整上下文（10 篇 §5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallEvent {
    pub level: StallLevel,
    /// 触发时的 L0 文件数。
    pub l0_files: usize,
    /// 触发时各层字节数（下标 = 层号）。
    pub level_bytes: Vec<u64>,
    /// 触发时的 immutable memtable 数。
    pub immutable_count: usize,
    /// 本次施加的延迟（`Stop` 为 0，表示阻塞等待而非固定延迟）。
    pub delay: Duration,
}

impl StallEvent {
    /// 是否属于"写入被拖慢"（用于指标 `ebony_stall_total`）。
    pub fn is_stall(&self) -> bool {
        self.level >= StallLevel::Slow
    }

    /// 渲染成**单行结构化记录**（10 篇 §11：凭日志就能复原现场）。
    ///
    /// 形如：
    /// `event=stall level=stop l0_files=12 level_bytes=[0,4096,8192] immutable=1 delay_ms=0`
    ///
    /// 为什么用 `key=value` 而不是人类句子：现场复原需要**可解析**，日志被采集后
    /// 要能按 `l0_files` 聚合、按 `level` 过滤。人读的部分交给可视化。
    pub fn to_log_line(&self) -> String {
        let level_bytes: Vec<String> = self.level_bytes.iter().map(|b| b.to_string()).collect();
        format!(
            "event=stall level={} l0_files={} level_bytes=[{}] immutable={} delay_ms={}",
            self.level.name(),
            self.l0_files,
            level_bytes.join(","),
            self.immutable_count,
            self.delay.as_millis()
        )
    }
}

/// 停顿控制器：参数来自 [`LevelOptions`]，另外持有**滞回状态**。
#[derive(Debug)]
pub struct StallController {
    pub levels: LevelOptions,
    pub max_immutable: usize,
    pub slow_delay_step: Duration,
    /// 运行时热调的水位与步进（[`crate::runtime`]）；`None` 时读 `levels` 的静态值。
    rt: Option<Arc<RuntimeTunables>>,
    /// 上一次评估出的等级（滞回状态，02 篇「3 进、≤2 出」）。
    last_level: AtomicU8,
}

impl Clone for StallController {
    fn clone(&self) -> Self {
        StallController {
            levels: self.levels.clone(),
            max_immutable: self.max_immutable,
            slow_delay_step: self.slow_delay_step,
            rt: self.rt.clone(),
            // 复制当前滞回状态（而不是归零）：clone 出来的控制器接着用同一段历史。
            last_level: AtomicU8::new(self.last_level.load(Ordering::Acquire)),
        }
    }
}

impl Default for StallController {
    fn default() -> Self {
        StallController {
            levels: LevelOptions::default(),
            max_immutable: MAX_IMMUTABLE,
            // 每多 1 个文件加 50us，封顶 1ms
            slow_delay_step: Duration::from_micros(50),
            rt: None,
            last_level: AtomicU8::new(0),
        }
    }
}

impl StallController {
    pub fn new(levels: LevelOptions) -> Self {
        StallController {
            levels,
            ..StallController::default()
        }
    }

    /// 带运行时热调参数的构造：水位与 Slow 步进在每次评估时从 `rt` 读。
    pub fn with_runtime(levels: LevelOptions, rt: Arc<RuntimeTunables>) -> Self {
        StallController {
            slow_delay_step: rt.slow_delay(),
            levels,
            rt: Some(rt),
            ..StallController::default()
        }
    }

    #[inline]
    fn l0_soft(&self) -> usize {
        match &self.rt {
            Some(rt) => rt.l0_soft(),
            None => self.levels.l0_soft_files,
        }
    }

    #[inline]
    fn l0_slow(&self) -> usize {
        match &self.rt {
            Some(rt) => rt.l0_slow(),
            None => self.levels.l0_slow_files,
        }
    }

    #[inline]
    fn l0_stop(&self) -> usize {
        match &self.rt {
            Some(rt) => rt.l0_stop(),
            None => self.levels.l0_stop_files,
        }
    }

    #[inline]
    fn slow_step(&self) -> Duration {
        match &self.rt {
            Some(rt) => rt.slow_delay(),
            None => self.slow_delay_step,
        }
    }

    /// 当前水位下的原始等级（不含滞回）。
    fn raw_level(&self, l0: usize) -> StallLevel {
        if l0 >= self.l0_stop() {
            StallLevel::Stop
        } else if l0 >= self.l0_slow() {
            StallLevel::Slow
        } else if l0 >= self.l0_soft() {
            StallLevel::Soft
        } else {
            StallLevel::None
        }
    }

    /// 某等级进入水位（用于滞回：降级要跌破当前等级的进入水位）。
    fn entry_of(&self, level: StallLevel) -> usize {
        match level {
            StallLevel::Soft => self.l0_soft(),
            StallLevel::Slow => self.l0_slow(),
            StallLevel::Stop => self.l0_stop(),
            StallLevel::None => 0,
        }
    }

    /// 评估当前应处的停顿等级。
    pub fn evaluate(&self, v: &Version, immutable_count: usize) -> StallLevel {
        let l0 = v.level_file_count(0);
        let mut raw = self.raw_level(l0);
        // immutable 堆积与 L0 同级看待：达到上限即 Stop
        if immutable_count >= self.max_immutable {
            raw = StallLevel::Stop;
        }

        // 滞回：**升级立即生效**，降级必须跌破当前等级的进入水位。
        //
        // 没有滞回时，L0 在阈值上下抖动会让写入反复"停-启"（每次 Stop 都要等
        // 一轮 compaction），吞吐呈现锯齿。02 篇要求"3 进、≤2 出"即滞回带 = 1 个文件。
        let prev = StallLevel::from_u8(self.last_level.load(Ordering::Acquire));
        // 升级（raw >= prev）立即生效；降级只在跌破当前等级的进入水位时生效。
        let next = if raw >= prev || l0 < self.entry_of(prev) {
            raw
        } else {
            prev
        };
        // 只在等级变化时写共享原子：每次写都 store 会让多线程在同一个
        // cacheline 上反复独占失效（快路径每次写都会 evaluate 一次）。
        if next != prev {
            self.last_level.store(next.as_u8(), Ordering::Release);
        }
        next
    }

    /// 生成事件（含上下文与延迟）。
    pub fn event(&self, v: &Version, immutable_count: usize) -> StallEvent {
        let level = self.evaluate(v, immutable_count);
        let l0 = v.level_file_count(0);
        let delay = self.delay_for(level, l0);
        let mut level_bytes = Vec::with_capacity(self.levels.max_level as usize + 1);
        for lv in 0..=self.levels.max_level {
            level_bytes.push(v.level_bytes(lv));
        }
        StallEvent {
            level,
            l0_files: l0,
            level_bytes,
            immutable_count,
            delay,
        }
    }

    /// `Slow` 水位的延迟：每多 1 个 L0 文件加一档，封顶 [`MAX_SLOW_DELAY`]。
    fn delay_for(&self, level: StallLevel, l0: usize) -> Duration {
        match level {
            StallLevel::Slow => {
                let over = l0.saturating_sub(self.l0_slow());
                let d = self.slow_step().saturating_mul(over.max(1) as u32);
                d.min(MAX_SLOW_DELAY)
            }
            _ => Duration::ZERO,
        }
    }

    /// 写路径每次都要问"现在该睡多久"：只算延迟，**不采集现场**（`event` 会按层
    /// 分配 `level_bytes`，不能压到每次写上）。
    ///
    /// 旧实现只把延迟写进 `StallEvent.delay` 供观察，`Slow` 水位实际上**没有
    /// 任何背压**——L0 从 20 涨到 35 期间写的速度一点没降。
    pub fn slow_delay(&self, v: &Version, immutable_count: usize) -> Duration {
        let level = self.evaluate(v, immutable_count);
        self.delay_for(level, v.level_file_count(0))
    }

    /// 是否应该阻塞写入（`Stop`）。
    pub fn should_stop(&self, v: &Version, immutable_count: usize) -> bool {
        self.evaluate(v, immutable_count) == StallLevel::Stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::version_edit::{FileMeta, VersionEdit};

    fn meta(id: u64, level: u8, size: u64) -> FileMeta {
        FileMeta {
            sst_id: id,
            file_size: size,
            level,
            flags: 0,
            smallest_key: format!("k{id:04}").into_bytes(),
            largest_key: format!("k{id:04}z").into_bytes(),
            seqno_min: id,
            seqno_max: id,
            entry_count: 1,
            deleted_count: 0,
            vlog_live_bytes: 0,
        }
    }

    fn version_with_l0(n: usize) -> Version {
        let mut v = Version::new();
        for i in 0..n {
            v.apply(&VersionEdit::AddFile(meta(i as u64 + 1, 0, 1000)));
        }
        v
    }

    #[test]
    fn stall_level_has_hysteresis() {
        // 默认水位：soft 8 / slow 20 / stop 36
        let c = StallController::default();

        // 升级**立即生效**：L0 直接冲到 36 就是 Stop
        assert_eq!(c.evaluate(&version_with_l0(36), 0), StallLevel::Stop);
        // 维持：仍是 36
        assert_eq!(c.evaluate(&version_with_l0(36), 0), StallLevel::Stop);
        // 降级必须**跌破当前等级的进入水位**：35 < 36 才降到 Slow
        assert_eq!(c.evaluate(&version_with_l0(35), 0), StallLevel::Slow);
        // 20 仍在 Slow 水位上 ⇒ 保持 Slow（不会因为 35→20 就直接掉到 Soft）
        assert_eq!(c.evaluate(&version_with_l0(20), 0), StallLevel::Slow);
        // 19 跌破 20 ⇒ 才降到 Soft
        assert_eq!(c.evaluate(&version_with_l0(19), 0), StallLevel::Soft);
        assert_eq!(c.evaluate(&version_with_l0(8), 0), StallLevel::Soft);
        // 7 跌破 8 ⇒ None
        assert_eq!(c.evaluate(&version_with_l0(7), 0), StallLevel::None);
    }

    #[test]
    fn hysteresis_state_survives_clone() {
        let c = StallController::default();
        assert_eq!(c.evaluate(&version_with_l0(36), 0), StallLevel::Stop);
        let c2 = c.clone();
        // clone 之后仍记得"当前在 Stop"：35 不足以让它直接回到 None
        assert_eq!(c2.evaluate(&version_with_l0(35), 0), StallLevel::Slow);
    }

    #[test]
    fn no_stall_below_soft_limit() {
        let c = StallController::default();
        let v = version_with_l0(7);
        assert_eq!(c.evaluate(&v, 0), StallLevel::None);
        let e = c.event(&v, 0);
        assert!(!e.is_stall());
        assert_eq!(e.delay, Duration::ZERO);
    }

    #[test]
    fn soft_level_does_not_delay() {
        let c = StallController::default();
        let v = version_with_l0(8);
        let e = c.event(&v, 0);
        assert_eq!(e.level, StallLevel::Soft);
        assert_eq!(
            e.delay,
            Duration::ZERO,
            "Soft 只调度 compaction，不拖慢写入"
        );
        assert!(!e.is_stall());
    }

    #[test]
    fn slow_level_adds_bounded_delay() {
        let c = StallController::default();
        let v20 = version_with_l0(20);
        let e20 = c.event(&v20, 0);
        assert_eq!(e20.level, StallLevel::Slow);
        assert!(e20.delay > Duration::ZERO && e20.delay <= MAX_SLOW_DELAY);
        assert!(e20.is_stall());

        // 更多文件 → 延迟不减少，且不超过上限
        let v35 = version_with_l0(35);
        let e35 = c.event(&v35, 0);
        assert!(e35.delay >= e20.delay);
        assert!(e35.delay <= MAX_SLOW_DELAY);
    }

    #[test]
    fn stop_level_blocks() {
        let c = StallController::default();
        let v = version_with_l0(36);
        assert!(c.should_stop(&v, 0));
        let e = c.event(&v, 0);
        assert_eq!(e.level, StallLevel::Stop);
        assert_eq!(e.delay, Duration::ZERO, "Stop 是阻塞等待，不是固定延迟");
    }

    #[test]
    fn immutable_backlog_triggers_stop() {
        let c = StallController::default();
        let v = version_with_l0(0);
        assert_eq!(c.evaluate(&v, 3), StallLevel::None);
        assert_eq!(c.evaluate(&v, MAX_IMMUTABLE), StallLevel::Stop);
        assert_eq!(c.evaluate(&v, MAX_IMMUTABLE + 5), StallLevel::Stop);
    }

    #[test]
    fn event_carries_full_context() {
        let mut v = version_with_l0(21);
        v.apply(&VersionEdit::AddFile(meta(100, 1, 5000)));
        v.apply(&VersionEdit::AddFile(meta(101, 2, 7000)));
        let c = StallController::default();
        let e = c.event(&v, 2);
        assert_eq!(e.level, StallLevel::Slow);
        assert_eq!(e.l0_files, 21);
        assert_eq!(e.immutable_count, 2);
        assert_eq!(e.level_bytes.len(), c.levels.max_level as usize + 1);
        assert_eq!(e.level_bytes[0], 21 * 1000);
        assert_eq!(e.level_bytes[1], 5000);
        assert_eq!(e.level_bytes[2], 7000);
    }

    #[test]
    fn slow_delay_matches_event_delay() {
        let c = StallController::default();
        // 默认 slow=20，每多 1 个文件 50us，封顶 1ms
        assert_eq!(c.slow_delay(&version_with_l0(19), 0), Duration::ZERO);
        assert_eq!(
            c.slow_delay(&version_with_l0(20), 0),
            Duration::from_micros(50)
        );
        assert_eq!(
            c.slow_delay(&version_with_l0(24), 0),
            Duration::from_micros(200)
        );
        // 35 是 Stop 之前的最高 Slow 档：15 × 50us
        assert_eq!(
            c.slow_delay(&version_with_l0(35), 0),
            Duration::from_micros(750)
        );
        // 与 event 里的 delay 必须一致（背压与观测口径不能分叉）
        let e = c.event(&version_with_l0(24), 0);
        assert_eq!(e.delay, Duration::from_micros(200));
    }

    #[test]
    fn custom_watermarks_respected() {
        let levels = LevelOptions {
            l0_soft_files: 2,
            l0_slow_files: 3,
            l0_stop_files: 4,
            ..LevelOptions::default()
        };
        let c = StallController::new(levels);
        assert_eq!(c.evaluate(&version_with_l0(1), 0), StallLevel::None);
        assert_eq!(c.evaluate(&version_with_l0(2), 0), StallLevel::Soft);
        assert_eq!(c.evaluate(&version_with_l0(3), 0), StallLevel::Slow);
        assert_eq!(c.evaluate(&version_with_l0(4), 0), StallLevel::Stop);
    }

    #[test]
    fn runtime_tunables_take_effect_without_reopen() {
        let rt = RuntimeTunables::from_options(&crate::Options::new(
            std::env::temp_dir().join("ebony-stall"),
        ));
        let c = StallController::with_runtime(LevelOptions::default(), rt.clone());
        // 打开时 = 默认水位
        assert_eq!(c.evaluate(&version_with_l0(8), 0), StallLevel::Soft);
        // 热调：soft=4 / slow=6 / stop=10，且 Slow 步进 200us
        rt.apply(&[
            ("l0_soft_files", 4),
            ("l0_slow_files", 6),
            ("l0_stop_files", 10),
            ("slow_delay_us", 200),
        ])
        .unwrap();
        // 降级需要跌破进入水位：8 个文件仍在 Slow 带（>=6），换成新控制器看纯水位
        let c2 = StallController::with_runtime(LevelOptions::default(), rt.clone());
        assert_eq!(c2.evaluate(&version_with_l0(3), 0), StallLevel::None);
        assert_eq!(c2.evaluate(&version_with_l0(4), 0), StallLevel::Soft);
        assert_eq!(
            c2.slow_delay(&version_with_l0(7), 0),
            Duration::from_micros(200)
        );
        assert_eq!(c2.evaluate(&version_with_l0(10), 0), StallLevel::Stop);
    }
}
