//! 09 篇 §11 的**定量**验收：代价模型必须与实测吻合。
//!
//! | 项 | 要求 |
//! |---|---|
//! | 2 | 100 万条实际写入，实测 WA 与模型偏差 **< 15%** |
//! | 4 | 模型预测的 SA 与实测偏差 **< 20%**（GC 稳态后） |
//!
//! 设计明确写了"超差则修模型或修实现，**不允许调模型凑数**"。因此这两条不是
//! "把阈值放宽到能过"，而是用来发现模型/实现的口径错误 —— 本轮就靠它抓到两处
//! 真问题（DD-065）：
//!
//! 1. `write_amp()` 的分母只算 value 字节，而模型按 key+value 记账 ⇒ 两边不可比；
//! 2. 模型的 `wa_lsm = 1 + (active_levels - 1)` 把"用到几层"当成"重写几遍"，
//!    在 `log_T` 有小数时系统性高估 44%。

use ebony::cost::{estimate, Workload};
use ebony::{Options, WriteBatch, DB};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-cm-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 相对偏差（以实测为基准）。
fn deviation(model: f64, measured: f64) -> f64 {
    (model - measured).abs() / measured.max(f64::MIN_POSITIVE)
}

/// 验收项 2：**100 万条**写入后，实测 WA 与模型偏差 < 15%。
#[test]
fn write_amp_matches_model_within_15_percent() {
    let d = TempDir::new("wa");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 4 * 1024 * 1024;
    o.block_bytes = 16 * 1024;
    o.target_file_bytes = 4 * 1024 * 1024;
    o.levels.base_level_bytes = 4 * 1024 * 1024;
    o.levels.level_multiplier = 10;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 1024; // 64B 值内联，排除 vLog 干扰
    o.vlog_enabled = false;
    o.sync_writes = false; // 测字节口径，不测持久性（否则 1M 次 fsync 要几分钟）
    o.io_rate_limit_bytes_per_sec = 0;

    let db = DB::open(o.clone()).unwrap();
    const KEYS: u32 = 1_000_000;
    const VLEN: usize = 64;
    const KLEN: usize = 10; // "k000000000"

    let mut batch = WriteBatch::new();
    for i in 0..KEYS {
        batch.put(format!("k{i:09}").as_bytes(), &[(i % 251) as u8; VLEN]);
        if (i + 1) % 5_000 == 0 {
            db.write_batch(&batch).unwrap();
            batch = WriteBatch::new();
        }
    }
    if !batch.is_empty() {
        db.write_batch(&batch).unwrap();
    }
    db.flush().unwrap();

    let measured = db.metrics().write_amp();
    let w = Workload {
        key_bytes: KLEN as u64,
        value_bytes: VLEN as u64,
        key_count: KEYS as u64,
        churn: 0.0,
    };
    let model = estimate(&o, &w).write_amp;

    assert!(
        measured > 0.0,
        "实测 WA 必须有值（指标是否被 metrics feature 关掉了？）"
    );
    assert!(
        deviation(model, measured) < 0.15,
        "WA 模型 {model:.3} 与实测 {measured:.3} 偏差 {:.1}% 超过 15%（不许调模型凑数，先查口径）",
        deviation(model, measured) * 100.0
    );
}

/// 验收项 4：GC 稳态后，模型预测的 SA 与实测偏差 < 20%。
///
/// 负载刻意让 vLog 产生垃圾（覆盖写大 value），再 GC 到收敛，这样
/// `space_amp` 里的 `churn/r` 项才真正被检验到。
#[test]
fn space_amp_matches_model_within_20_percent() {
    let d = TempDir::new("sa");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 4 * 1024 * 1024;
    o.block_bytes = 16 * 1024;
    // 段大小相对"每轮 churn 量"要足够小：否则一段垃圾能累积到接近 100% 才被回收，
    // 峰值远超模型给的 `1/(1-r)`（实测 64MB 段时峰值 1.5~2.0 振荡）。
    o.target_file_bytes = 1024 * 1024;
    o.levels.base_level_bytes = 8 * 1024 * 1024;
    o.levels.level_multiplier = 10;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 64;
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 16 * 1024 * 1024; // = 16 × target_file_bytes（校验下界）
    o.vlog_gc_threshold = 0.2;
    o.vlog_gc_min_bytes = 0;
    o.sync_writes = false;
    o.io_rate_limit_bytes_per_sec = 0;

    let db = DB::open(o.clone()).unwrap();
    const KEYS: u32 = 10_000;
    const VLEN: usize = 4096;
    const KLEN: usize = 11; // "k0000000000"
    let churn = 0.5;

    // 第一轮：铺满
    let mut batch = WriteBatch::new();
    for i in 0..KEYS {
        batch.put(format!("k{i:010}").as_bytes(), &vec![(i % 251) as u8; VLEN]);
        if (i + 1) % 2_000 == 0 {
            db.write_batch(&batch).unwrap();
            batch = WriteBatch::new();
        }
    }
    if !batch.is_empty() {
        db.write_batch(&batch).unwrap();
    }
    db.flush().unwrap();
    // 后续多轮：每轮覆盖 churn 比例的 key，**在 GC 之前**采样空间放大。
    //
    // 为什么采"GC 前"而不是"GC 后"：每轮把 GC 跑到收敛会让垃圾归零，测到的是
    // 最优点（SA≈1.00），不是稳态。模型给的 `1/(1-r)` 是**阈值上界**——即段
    // 垃圾率刚达到 r、还没被回收的那一刻。所以采样点必须落在"写完之后、GC 之前"。
    let logical = KEYS as u64 * (KLEN + VLEN) as u64;
    let mut peaks: Vec<f64> = Vec::new();
    for round in 0..10u32 {
        let mut batch = WriteBatch::new();
        for i in 0..((KEYS as f64 * churn) as u32) {
            batch.put(
                format!("k{i:010}").as_bytes(),
                &vec![((i + 31 + round * 7) % 251) as u8; VLEN],
            );
            if (i + 1) % 2_000 == 0 {
                db.write_batch(&batch).unwrap();
                batch = WriteBatch::new();
            }
        }
        if !batch.is_empty() {
            db.write_batch(&batch).unwrap();
        }
        db.flush().unwrap();

        // 峰值采样（GC 之前）
        let st = db.stats();
        let phys = st.sst_bytes + st.vlog_live_bytes + st.vlog_garbage_bytes;
        peaks.push(phys as f64 / logical as f64);

        // 然后回收，进入下一轮（这才是"持续 churn + 持续 GC"的稳态）
        let mut g = 0;
        while let Ok(Some(_)) = db.gc_once() {
            g += 1;
            assert!(g < 500, "GC 不收敛");
        }
    }
    db.compact_range(b"", b"zzzzzzzzzzz").unwrap();
    // 取后半段的峰值平均（前半段还在爬坡）
    let tail = &peaks[peaks.len() / 2..];
    let peak_avg = tail.iter().sum::<f64>() / tail.len() as f64;

    // 实测 SA = 稳态峰值（GC 之前的物理占用 / 逻辑数据）
    let measured = peak_avg;

    let w = Workload {
        key_bytes: KLEN as u64,
        value_bytes: VLEN as u64,
        key_count: KEYS as u64,
        churn,
    };
    let model = estimate(&o, &w).space_amp;

    assert!(
        deviation(model, measured) < 0.20,
        "SA 模型 {model:.3} 与实测峰值 {measured:.3} 偏差 {:.1}% 超过 20%（每轮峰值：{peaks:.2?}）",
        deviation(model, measured) * 100.0
    );
}

/// 模型的**方向性**必须正确（数值可以有误差，方向错了调参就会反向优化）。
#[test]
fn model_directions_are_correct() {
    let d = TempDir::new("dir");
    let w = Workload {
        key_bytes: 16,
        value_bytes: 4096,
        key_count: 5_000_000,
        churn: 0.5,
    };

    // 加大层倍数 ⇒ 层数更少 ⇒ WA 不增
    let mut a = Options::new(d.dir());
    a.levels.level_multiplier = 4;
    let mut b = Options::new(d.dir());
    b.levels.level_multiplier = 16;
    let ea = estimate(&a, &w);
    let eb = estimate(&b, &w);
    assert!(
        eb.write_amp_lsm <= ea.write_amp_lsm,
        "层倍数变大后 LSM 写放大不应上升（{} → {}）",
        ea.write_amp_lsm,
        eb.write_amp_lsm
    );

    // 降低 GC 阈值 ⇒ vLog 垃圾更早回收 ⇒ SA 不增
    let mut c = Options::new(d.dir());
    c.vlog_gc_threshold = 0.4;
    let mut e = Options::new(d.dir());
    e.vlog_gc_threshold = 0.1;
    let ec = estimate(&c, &w);
    let ee = estimate(&e, &w);
    assert!(
        ee.space_amp <= ec.space_amp,
        "降低 GC 阈值后空间放大不应上升（{} → {}）",
        ec.space_amp,
        ee.space_amp
    );

    // 数据量变大 ⇒ 用到更多层
    let mut small = w;
    small.key_count = 10_000;
    let big = w;
    assert!(
        estimate(&a, &big).active_levels >= estimate(&a, &small).active_levels,
        "数据量变大后不应使用更少的层"
    );
}
