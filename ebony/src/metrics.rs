//! 指标采集（10 篇 §4）。
//!
//! # 命名与口径
//!
//! 所有指标名以 `ebony_` 开头，且**只在本文档定义一次**（10 篇的纪律：禁止各处临时造名）。
//!
//! | 指标 | 类型 | 含义 |
//! |---|---|---|
//! | `ebony_puts_total` | counter | 成功写入的 key 数 |
//! | `ebony_deletes_total` | counter | 删除数 |
//! | `ebony_gets_total` | counter | 点查次数 |
//! | `ebony_scans_total` | counter | 全量扫描次数 |
//! | `ebony_flush_total` | counter | memtable → L0 次数 |
//! | `ebony_compactions_total` | counter | compaction 轮数 |
//! | `ebony_bg_compactions_total` | counter | 其中由后台 worker 完成的轮数（DD-127） |
//! | `ebony_bg_compaction_errors_total` | counter | 后台 compaction 失败轮数（DD-127，持续增长说明磁盘/配额异常） |
//! | `ebony_gc_total` | counter | vLog GC 轮数 |
//! | `ebony_gc_auto_total` | counter | 空闲窗口里**自动**触发的 GC 轮数（S5） |
//! | `ebony_gc_auto_errors_total` | counter | 自动 GC 失败轮数（S5：失败不报给写者，只看这个） |
//! | `ebony_bytes_written_total` | counter | 用户提交的逻辑字节数 |
//! | `ebony_compaction_input_bytes_total` | counter | compaction 读入字节 |
//! | `ebony_compaction_output_bytes_total` | counter | compaction 写出字节 |
//! | `ebony_stall_slow_total` | counter | 进入慢速水位的次数 |
//! | `ebony_stall_stop_total` | counter | 进入停止水位的次数 |
//! | `ebony_l0_files` | gauge | 当前 L0 文件数 |
//! | `ebony_sst_bytes` | gauge | 当前 SST 总字节 |
//! | `ebony_memtable_bytes` | gauge | 当前 memtable 占用 |
//! | `ebony_vlog_live_bytes` | gauge | vLog 存活字节 |
//! | `ebony_vlog_garbage_bytes` | gauge | vLog 垃圾字节 |
//! | `ebony_vlog_live_error_bytes_total` | counter | 计量与精确重算的累计偏差（05 篇 §6.2，健康时应≈0） |
//! | `ebony_flush_output_bytes_total` | counter | flush 写出的 SST 字节（算端到端写放大必需，09 篇 §4.2） |
//! | `ebony_vlog_write_bytes_total` | counter | vLog 追加的条目字节（含 11B 头与 4B 对齐填充） |
//! | `ebony_get_levels_probed_median` | counter | 点查探测层数中位数（07 篇 §11 验收：≤ 2） |
//! | `ebony_block_cache_hits_total` | counter | block cache 命中次数 |
//! | `ebony_block_cache_misses_total` | counter | block cache 未命中次数 |
//! | `ebony_vlog_gc_moved_bytes_total` | counter | GC 搬移的字节数 |
//! | `ebony_live_versions` | gauge | 存活 `Version` 数（06 篇 §11：压测后必须回到基线） |
//! | `ebony_open_tables` | gauge | table cache 打开的文件数 |
//!
//! # 为什么用 `AtomicU64` 而不是锁
//!
//! 指标在热路径上递增（每次 get/put 都要 +1）。用原子加法的代价是一次
//! `lock xadd`（约几纳秒），远低于加锁；且读侧 `snapshot()` 不加锁、不阻塞写。

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// 热点计数器按线程分片数：每个分片独占一条缓存行，避免多读线程反复争抢
/// 同一条缓存行（多线程专项 P1 实测：`gets` 与点查层数直方图是每 op 必更的共享原子）。
const SHARD_COUNT: usize = 64;

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn shard_slot() -> usize {
    std::thread_local! {
        static SLOT: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARD_COUNT;
    }
    SLOT.with(|s| *s)
}

#[repr(align(64))]
#[derive(Debug)]
struct PaddedAtomic(AtomicU64);

/// 分片计数器：写只落到本线程槽位，读取汇总全部分片。
#[derive(Debug)]
pub struct ShardedCounter {
    shards: [PaddedAtomic; SHARD_COUNT],
}

impl Default for ShardedCounter {
    fn default() -> Self {
        ShardedCounter {
            shards: std::array::from_fn(|_| PaddedAtomic(AtomicU64::new(0))),
        }
    }
}

impl ShardedCounter {
    #[inline]
    fn add(&self, n: u64) {
        self.shards[shard_slot()].0.fetch_add(n, Ordering::Relaxed);
    }

    fn load(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.0.load(Ordering::Relaxed))
            .sum()
    }
}

/// 计数器底层存储的统一写入/读取接口（普通单原子或分片计数器）。
pub trait CounterCell {
    fn bump(&self, n: u64);
    fn value(&self) -> u64;
}

impl CounterCell for AtomicU64 {
    #[inline]
    fn bump(&self, n: u64) {
        self.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    fn value(&self) -> u64 {
        self.load(Ordering::Relaxed)
    }
}

impl CounterCell for ShardedCounter {
    #[inline]
    fn bump(&self, n: u64) {
        self.add(n);
    }

    #[inline]
    fn value(&self) -> u64 {
        self.load()
    }
}

/// 点查探测层数的直方图（07 篇 §9 的 `ebony_get_levels_probed`）。
///
/// 桶 0..6 表示"探测了 N 层"，桶 7 表示"≥7 层"。
/// 07 篇 §11 的验收是**中位数 ≤ 2**（bloom 与层剪枝有效性的定量证据），
/// 所以这里必须记分布而不是只记平均。按线程分片避免多读线程写同一条缓存行。
#[repr(align(64))]
#[derive(Debug)]
struct HistShard {
    buckets: [AtomicU64; 8],
}

#[derive(Debug)]
pub struct LevelsProbedHist {
    shards: [HistShard; SHARD_COUNT],
}

impl Default for LevelsProbedHist {
    fn default() -> Self {
        LevelsProbedHist {
            shards: std::array::from_fn(|_| HistShard {
                buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            }),
        }
    }
}

impl LevelsProbedHist {
    pub fn record(&self, levels: u64) {
        let idx = (levels as usize).min(7);
        self.shards[shard_slot()].buckets[idx].fetch_add(1, Ordering::Relaxed);
    }

    pub fn total(&self) -> u64 {
        self.shards
            .iter()
            .flat_map(|s| s.buckets.iter())
            .map(|b| b.load(Ordering::Relaxed))
            .sum()
    }

    /// 中位数桶（没有样本时返回 0）。
    pub fn median(&self) -> u64 {
        let total = self.total();
        if total == 0 {
            return 0;
        }
        let half = total.div_ceil(2);
        let mut cum = 0u64;
        for (i, b) in (0..8).map(|i| {
            (
                i,
                self.shards
                    .iter()
                    .map(|s| s.buckets[i].load(Ordering::Relaxed))
                    .sum::<u64>(),
            )
        }) {
            cum += b;
            if cum >= half {
                return i as u64;
            }
        }
        7
    }
}

/// 计数器集合（只增）。
#[derive(Debug, Default)]
pub struct Counters {
    /// 成功写入的 key 数（按线程分片：多写线程不再争抢同一条缓存行）。
    pub puts: ShardedCounter,
    /// 删除数（按线程分片）。
    pub deletes: ShardedCounter,
    /// 点查计数按线程分片（每 op 必更的热点）。
    pub gets: ShardedCounter,
    pub scans: AtomicU64,
    pub flushes: AtomicU64,
    pub compactions: AtomicU64,
    /// 其中由后台 worker 完成的 compaction 轮数（DD-127）。
    pub bg_compactions: AtomicU64,
    /// 后台 compaction 失败轮数（DD-127）。持续增长说明磁盘/配额出了问题，
    /// 此时写路径会在 L0 触及 Stop 水位时同步兜底并把错误抛给写者。
    pub bg_compaction_errors: AtomicU64,
    pub gc_runs: AtomicU64,
    /// 空闲窗口里**自动**触发的 vLog GC 轮数（S5）。
    pub gc_auto_runs: AtomicU64,
    /// 自动 GC 失败轮数（S5）：失败不报给写者，只在这里留痕。
    pub gc_auto_errors: AtomicU64,
    /// 用户提交的逻辑字节数（按线程分片：每 op 必更的热点）。
    pub bytes_written: ShardedCounter,
    pub compaction_input_bytes: AtomicU64,
    pub compaction_output_bytes: AtomicU64,
    /// flush 写出的 SST 字节（算端到端写放大必需，09 篇 §4.2）。
    pub flush_output_bytes: AtomicU64,
    /// vLog 追加的条目字节（含 11B 头与 4B 对齐填充；按线程分片）。
    pub vlog_write_bytes: ShardedCounter,
    pub stall_slow: AtomicU64,
    pub stall_stop: AtomicU64,
    /// 点查探测层数直方图（07 篇 §9）。
    pub get_levels: LevelsProbedHist,
    pub vlog_gc_moved_bytes: AtomicU64,
    /// 增量计量与 GC 精确重算的累计偏差（05 篇 §6.2 第 4 步）。
    ///
    /// 口径是 `|记录值 - 精确值|` 的累加，因此**只增不减**；健康库上它应长期
    /// 保持为 0（或极小），持续增长说明计量在漂移，GC 会按错误的垃圾率选段。
    pub vlog_live_error_bytes: AtomicU64,
}

impl Counters {
    /// 计数 +1。
    ///
    /// **`metrics` feature 关闭时是零成本空操作**（10 篇 §11 第 3 项）：热路径上
    /// 连一次原子加都不做，编译器把整个调用消掉。默认开启（`default = ["zstd",
    /// "metrics"]`），需要极致性能时用 `--no-default-features` 构建。
    #[inline]
    pub fn inc(c: &impl CounterCell) {
        #[cfg(feature = "metrics")]
        {
            c.bump(1);
        }
        #[cfg(not(feature = "metrics"))]
        {
            let _ = c;
        }
    }

    #[inline]
    pub fn add(c: &impl CounterCell, n: u64) {
        #[cfg(feature = "metrics")]
        {
            c.bump(n);
        }
        #[cfg(not(feature = "metrics"))]
        {
            let _ = (c, n);
        }
    }

    /// 读计数。关闭 `metrics` 时恒为 0（没有采集就没有数据）。
    #[inline]
    pub fn get(c: &impl CounterCell) -> u64 {
        #[cfg(feature = "metrics")]
        {
            c.value()
        }
        #[cfg(not(feature = "metrics"))]
        {
            let _ = c;
            0
        }
    }
}

/// 某一时刻的完整快照（可序列化、可比较）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    // counters
    pub puts: u64,
    pub deletes: u64,
    pub gets: u64,
    pub scans: u64,
    pub flushes: u64,
    pub compactions: u64,
    /// 其中由后台 worker 完成的轮数（DD-127）。
    pub bg_compactions: u64,
    /// 后台 compaction 失败轮数（DD-127）。
    pub bg_compaction_errors: u64,
    pub gc_runs: u64,
    /// 空闲窗口里自动触发的 vLog GC 轮数（S5）。
    pub gc_auto_runs: u64,
    /// 自动 GC 失败轮数（S5）。
    pub gc_auto_errors: u64,
    pub bytes_written: u64,
    pub compaction_input_bytes: u64,
    pub compaction_output_bytes: u64,
    /// flush 写出的 SST 字节。
    pub flush_output_bytes: u64,
    /// vLog 追加的条目字节。
    pub vlog_write_bytes: u64,
    pub stall_slow: u64,
    pub stall_stop: u64,
    /// 点查探测层数的中位数（07 篇 §11 验收：≤ 2）。
    pub get_levels_probed_median: u64,
    pub vlog_gc_moved_bytes: u64,
    /// 计量与精确重算的累计偏差（健康时应≈0）。
    pub vlog_live_error_bytes: u64,
    // gauges（由调用方在采集时填入）
    pub l0_files: u64,
    pub sst_bytes: u64,
    pub memtable_bytes: u64,
    pub vlog_live_bytes: u64,
    pub vlog_garbage_bytes: u64,
    pub open_tables: u64,
    /// block cache 命中/未命中（07 篇 §6）。
    pub block_cache_hits: u64,
    pub block_cache_misses: u64,
    /// block cache 当前占用字节。
    pub block_cache_bytes: u64,
    /// 存活 `Version` 数。
    ///
    /// 本实现的 `Version` 由 `DB` **独占持有**（不是 `Arc`），每次提交原地替换，
    /// 因此结构上恒为 1（无泄漏可能）；这条 gauge 的存在是为了让"是否泄漏"
    /// 在监控上可判定（06 篇 §11）。
    pub live_versions: u64,
}

impl MetricsSnapshot {
    /// 渲染成 Prometheus 文本格式（`# TYPE` + `name value`）。
    ///
    /// 不内置 exporter（10 篇 §4）：这里只产出文本，由上层决定推给谁。
    pub fn render_prometheus(&self) -> String {
        let mut s = String::with_capacity(1024);
        let counters = [
            ("ebony_puts_total", self.puts),
            ("ebony_deletes_total", self.deletes),
            ("ebony_gets_total", self.gets),
            ("ebony_scans_total", self.scans),
            ("ebony_flush_total", self.flushes),
            ("ebony_compactions_total", self.compactions),
            ("ebony_bg_compactions_total", self.bg_compactions),
            (
                "ebony_bg_compaction_errors_total",
                self.bg_compaction_errors,
            ),
            ("ebony_gc_total", self.gc_runs),
            ("ebony_gc_auto_total", self.gc_auto_runs),
            ("ebony_gc_auto_errors_total", self.gc_auto_errors),
            ("ebony_bytes_written_total", self.bytes_written),
            (
                "ebony_compaction_input_bytes_total",
                self.compaction_input_bytes,
            ),
            (
                "ebony_compaction_output_bytes_total",
                self.compaction_output_bytes,
            ),
            ("ebony_flush_output_bytes_total", self.flush_output_bytes),
            ("ebony_vlog_write_bytes_total", self.vlog_write_bytes),
            (
                "ebony_get_levels_probed_median",
                self.get_levels_probed_median,
            ),
            ("ebony_block_cache_hits_total", self.block_cache_hits),
            ("ebony_block_cache_misses_total", self.block_cache_misses),
            ("ebony_stall_slow_total", self.stall_slow),
            ("ebony_stall_stop_total", self.stall_stop),
            ("ebony_vlog_gc_moved_bytes_total", self.vlog_gc_moved_bytes),
            (
                "ebony_vlog_live_error_bytes_total",
                self.vlog_live_error_bytes,
            ),
        ];
        for (name, v) in counters {
            let _ = writeln!(s, "# TYPE {name} counter");
            let _ = writeln!(s, "{name} {v}");
        }
        let gauges = [
            ("ebony_l0_files", self.l0_files),
            ("ebony_sst_bytes", self.sst_bytes),
            ("ebony_memtable_bytes", self.memtable_bytes),
            ("ebony_vlog_live_bytes", self.vlog_live_bytes),
            ("ebony_vlog_garbage_bytes", self.vlog_garbage_bytes),
            ("ebony_live_versions", self.live_versions),
            ("ebony_open_tables", self.open_tables),
        ];
        for (name, v) in gauges {
            let _ = writeln!(s, "# TYPE {name} gauge");
            let _ = writeln!(s, "{name} {v}");
        }
        s
    }

    /// compaction 的读写比（写放大），无 compaction 时为 0。
    /// 端到端写放大：`(flush + compaction + GC 搬迁) / 用户写入字节`。
    ///
    /// 09 篇 §4.2 的口径；与 `compaction_write_amp`（只看 compaction 一层）不同，
    /// 这个数才是用户真正付出的盘上写量倍数。
    pub fn write_amp(&self) -> f64 {
        if self.bytes_written == 0 {
            return 0.0;
        }
        let total = self.flush_output_bytes
            + self.compaction_output_bytes
            + self.vlog_write_bytes
            + self.vlog_gc_moved_bytes;
        total as f64 / self.bytes_written as f64
    }

    pub fn compaction_write_amp(&self) -> f64 {
        if self.compaction_input_bytes == 0 {
            0.0
        } else {
            self.compaction_output_bytes as f64 / self.compaction_input_bytes as f64
        }
    }
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate() {
        let c = Counters::default();
        Counters::inc(&c.puts);
        Counters::inc(&c.puts);
        Counters::add(&c.bytes_written, 1024);
        assert_eq!(Counters::get(&c.puts), 2);
        assert_eq!(Counters::get(&c.bytes_written), 1024);
    }

    #[test]
    fn snapshot_captures_values() {
        let c = Counters::default();
        Counters::add(&c.gets, 7);
        Counters::add(&c.compaction_input_bytes, 100);
        Counters::add(&c.compaction_output_bytes, 150);
        let snap = MetricsSnapshot {
            gets: Counters::get(&c.gets),
            compaction_input_bytes: Counters::get(&c.compaction_input_bytes),
            compaction_output_bytes: Counters::get(&c.compaction_output_bytes),
            ..MetricsSnapshot::default()
        };
        assert_eq!(snap.gets, 7);
        assert!((snap.compaction_write_amp() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn sharded_counter_and_histogram_sum_across_threads() {
        let c = Counters::default();
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let c = &c;
                s.spawn(move || {
                    for i in 0..100u64 {
                        Counters::inc(&c.gets);
                        c.get_levels.record((t + i) % 8);
                    }
                });
            }
        });
        assert_eq!(Counters::get(&c.gets), 800);
        assert_eq!(c.get_levels.total(), 800);
        assert_eq!(c.get_levels.median(), 3);
    }

    #[test]
    fn zero_input_write_amp_is_zero() {
        assert_eq!(MetricsSnapshot::default().compaction_write_amp(), 0.0);
    }

    #[test]
    fn prometheus_rendering_has_type_lines() {
        let snap = MetricsSnapshot {
            puts: 3,
            l0_files: 2,
            ..MetricsSnapshot::default()
        };
        let text = snap.render_prometheus();
        assert!(text.contains("# TYPE ebony_puts_total counter"));
        assert!(text.contains("ebony_puts_total 3"));
        assert!(text.contains("# TYPE ebony_l0_files gauge"));
        assert!(text.contains("ebony_l0_files 2"));
        // 每个指标都有 TYPE 行
        let types = text.lines().filter(|l| l.starts_with("# TYPE")).count();
        let values = text.lines().filter(|l| l.starts_with("ebony_")).count();
        assert_eq!(types, values);
    }
}
