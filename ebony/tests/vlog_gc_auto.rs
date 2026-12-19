//! S5：**空闲窗口自动 vLog GC**。
//!
//! 语义（`Options::vlog_gc_auto`）：后台 worker 在"三阈值 + 空闲"全满足时自己跑
//! 一轮 GC。三个阈值是全局垃圾率、全局垃圾量、以及距最近一次写入的空闲时长。
//!
//! 这里验三件事：
//! 1. 默认**不**自动回收（开关关着时后台绝不动盘）；
//! 2. 打开后写完停手，GC 会自己跑，且**数据仍是最后一次写的值**；
//! 3. 自动回收确实让 vLog 的垃圾量降下来（不是只记了个计数）。

use ebony::{Options, DB};
use std::path::Path;
use std::time::{Duration, Instant};

mod common;
use common::TempDir;

/// 小段 + 低阈值：让段很快 sealed、垃圾率容易达标。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 32 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o.inline_max_bytes = 64; // 小值内联，大值走 vLog
    o.vlog_enabled = true;
    // 校验规则：vlog_segment_bytes >= 16 × target_file_bytes
    o.vlog_segment_bytes = 512 * 1024;
    o.vlog_gc_threshold = 0.1;
    o.vlog_gc_min_bytes = 1;
    o.sync_writes = false;
    o.io_rate_limit_bytes_per_sec = 0;
    o
}

const KEYS: u32 = 400;
const VLEN: usize = 2048;

/// 写两轮：第一轮铺数据，第二轮把它们全变成垃圾（旧 value 都不可达）。
fn write_two_rounds(db: &DB) {
    for pass in 0..2u8 {
        for i in 0..KEYS {
            let k = format!("k{i:04}");
            db.put(k.as_bytes(), &vec![pass; VLEN]).unwrap();
        }
        db.flush().unwrap();
    }
}

fn assert_latest(db: &DB) {
    let want = vec![1u8; VLEN];
    for i in 0..KEYS {
        let k = format!("k{i:04}");
        let got = db.get(k.as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(want.as_slice()),
            "自动 GC 后 key {k} 的值不对（GC 把活数据当垃圾搬坏了？）"
        );
    }
}

/// 等到自动 GC 至少跑了一轮（或超时）。
fn wait_auto_gc(db: &DB, budget: Duration) -> u64 {
    let t0 = Instant::now();
    loop {
        let runs = db.metrics().gc_auto_runs;
        if runs > 0 || t0.elapsed() >= budget {
            return runs;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn auto_gc_runs_only_when_enabled() {
    let d = TempDir::new("gc-auto-off");
    // 阈值放得很松（垃圾 1 字节就够），唯一挡住自动 GC 的就是开关本身。
    let db = DB::open(opts(d.path())).unwrap();
    write_two_rounds(&db);
    let runs = wait_auto_gc(&db, Duration::from_millis(600));
    assert_eq!(runs, 0, "开关关着时后台不应自动回收");
    assert_eq!(db.metrics().gc_runs, 0, "gc_runs 也不该动");
    assert_latest(&db);
}

/// 目录里 vLog 段文件的**总字节数**（物理口径，`du` 的等价物）。
///
/// 不用"段文件个数"：GC 把活条目搬到活跃段，可能刚好又写满一个新段，
/// 个数不变但字节数一定降（垃圾没了）。
fn vlog_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".vlog"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[test]
fn auto_gc_reclaims_in_idle_window() {
    // 参照组：同一个写负载、**关着**自动 GC，用来拿"不回收时的物理占用"。
    // 不能自己在同一个库里先量 before 再等 GC —— 自动 GC 可能已经先跑完了，
    // 那样 before 就成了"回收后"的值（测试自己跟自己赛跑）。
    let d0 = TempDir::new("gc-auto-ref");
    let db0 = DB::open(opts(d0.path())).unwrap();
    write_two_rounds(&db0);
    let before = vlog_bytes(d0.path());
    db0.close().unwrap();
    // 两轮都是 2KB×400 ≈ 1.6MB，段 512KB → 至少 3 个段，其中大部分是垃圾。
    // 注意 DD-009 的垃圾计量是**保守**的（覆盖写落 memtable 时看不见），所以这里
    // 用段文件的物理字节数来验回收，而不是 `vlog_garbage_bytes`。
    assert!(
        before >= 1024 * 1024,
        "写完应有 ≥1MB 的 vLog，实得 {before}"
    );

    let d = TempDir::new("gc-auto-on");
    let mut o = opts(d.path());
    o.vlog_gc_auto = true;
    o.vlog_gc_idle_ms = 50; // 测试里把"空闲"压到 50ms
    let db = DB::open(o).unwrap();
    write_two_rounds(&db);

    let runs = wait_auto_gc(&db, Duration::from_secs(5));
    assert!(runs > 0, "写完停手 5s 后自动 GC 仍未触发");
    assert_latest(&db);

    let after = vlog_bytes(d.path());
    assert!(
        after * 10 < before * 9,
        "自动 GC 后 vLog 没有明显变小：{before} → {after}（活数据约 800KB）"
    );
}
