//! S5 / P1-④：**常驻后台自动 vLog GC**。
//!
//! 语义（`Options::vlog_gc_auto`）：后台 worker 按空间信号（全局垃圾率、全局垃圾量、
//! 增长量）自己跑 GC，**不再要求静默空闲**；距最近一次写入 ≥ `vlog_gc_idle_ms`
//! 时空闲快路径连搬多段，写入活跃时每轮只搬一段让出写锁。
//!
//! 这里验三件事：
//! 1. 默认**不**自动回收（开关关着时后台绝不动盘）；
//! 2. 打开后写完停手，GC 会自己跑，且**数据仍是最后一次写的值**；
//! 3. 自动回收确实让 vLog 的垃圾量降下来（不是只记了个计数）。

use ebony::{Options, WriteBatch, DB};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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
    // P1-⑦ 放宽后只要求 vlog_segment_bytes >= 2 × block_bytes
    o.vlog_segment_bytes = 512 * 1024;
    o.vlog_gc_threshold = 0.1;
    o.vlog_gc_min_bytes = 1;
    o.sync_writes = false;
    o.io_rate_limit_bytes_per_sec = 0;
    o
}

fn vlog_segment_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".vlog"))
        .count()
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

/// P1-④：写入活跃（始终不满足空闲窗口）时后台 GC 也必须触发并回收，且与并发写互不损坏。
#[test]
fn auto_gc_runs_while_writes_are_active() {
    let d = TempDir::new("gc-auto-busy");
    let mut o = opts(d.path());
    o.vlog_gc_auto = true;
    // 空闲判据设得极大：触发绝不能依赖"写完停手"。
    o.vlog_gc_idle_ms = 600_000;
    let db = Arc::new(DB::open(o).unwrap());
    write_two_rounds(&db);

    let stop = Arc::new(AtomicBool::new(false));
    let db2 = Arc::clone(&db);
    let stop2 = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut pass = 2u8;
        while !stop2.load(Ordering::Relaxed) {
            for i in 0..KEYS {
                let k = format!("k{i:04}");
                if let Err(e) = db2.put(k.as_bytes(), &vec![pass; VLEN]) {
                    return Err(e.to_string());
                }
            }
            pass = pass.wrapping_add(1);
        }
        Ok(())
    });

    let runs = wait_auto_gc(&db, Duration::from_secs(5));
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap().expect("并发写不应因后台 GC 失败");
    assert!(runs > 0, "写者活跃（非空闲）时也应触发后台 GC");
    for i in 0..KEYS {
        let k = format!("k{i:04}");
        let got = db.get(k.as_bytes()).unwrap();
        assert_eq!(
            got.map(|v| v.len()),
            Some(VLEN),
            "并发 GC/写后 key {k} 值缺失"
        );
    }
    let db = Arc::try_unwrap(db).expect("写线程已退出");
    db.close().unwrap();
}

/// P1-⑦：活跃段垃圾率过高时提前封段，不等写满整个段就能被 GC 选中。
#[test]
fn active_segment_seals_early_when_garbage_ratio_high() {
    let d = TempDir::new("gc-seal-early");
    // 用 WriteBatch 走慢路径（单条 put 快路径不允许动 manifest）。
    let db = DB::open(opts(d.path())).unwrap();
    for i in 0..40u32 {
        let mut b = WriteBatch::new();
        b.put(b"hot", &vec![i as u8; VLEN]);
        db.write_batch(&b).unwrap();
    }
    let segs = vlog_segment_count(d.path());
    // 总写入 ≈ 80KB 远小于 512KB 段：没有早封时只会有 1 个 .vlog 文件。
    assert!(
        segs >= 2,
        "活跃段垃圾率高时应提前封段（不等写满 512KB），当前段数 {segs}"
    );
    assert_eq!(
        db.get(b"hot").unwrap().as_deref(),
        Some(&vec![39u8; VLEN][..])
    );
    db.close().unwrap();

    // 重新打开：提前封段写进 manifest 的 committed_len 必须可恢复。
    let db = DB::open(opts(d.path())).unwrap();
    assert_eq!(
        db.get(b"hot").unwrap().as_deref(),
        Some(&vec![39u8; VLEN][..]),
        "早封后重开必须读到最新值"
    );
}

/// P1-⑤：冷压缩默认开启（带 zstd 构建）时，GC 搬到新段的活值应被压缩；
/// 显式 `vlog_cold_compression = 0` 保持原样（KPI 无压缩口径）。
#[test]
fn cold_compression_default_compresses_gc_moved_values() {
    fn gc_after_overwrite(cold: u8) -> u64 {
        let d = TempDir::new(&format!("cold-comp-{cold}"));
        let mut o = opts(d.path());
        o.vlog_cold_compression = cold;
        o.sync_writes = false;
        let db = DB::open(o).unwrap();
        // 写 200 个 key，再覆盖写 1 个 key 把旧段变成垃圾，但保留 ~200KB 可压活值。
        let compressible = vec![7u8; VLEN];
        for i in 0..200u32 {
            let k = format!("a{i:04}");
            db.put(k.as_bytes(), &compressible).unwrap();
        }
        // 触发 GC 搬到新段：把最早的一段写脏，制造可回收垃圾。
        for i in 0..60u32 {
            let k = format!("a{i:04}");
            db.put(k.as_bytes(), &vec![9u8; VLEN]).unwrap();
            db.put(k.as_bytes(), &compressible).unwrap();
        }
        db.flush().unwrap();
        while db.gc_once().unwrap().is_some() {}
        // 活值都在；关心的是搬到 GC 目标段后的物理字节数。
        for i in 0..200u32 {
            let k = format!("a{i:04}");
            assert_eq!(
                db.get(k.as_bytes()).unwrap().as_deref(),
                Some(&compressible[..])
            );
        }
        let n = vlog_bytes(d.path());
        db.close().unwrap();
        n
    }
    let cold_on = gc_after_overwrite(1);
    let cold_off = gc_after_overwrite(0);
    if cfg!(feature = "zstd") {
        assert!(
            cold_on < cold_off,
            "冷压缩开启后 vLog 物理占用应更小：on={cold_on} off={cold_off}"
        );
    } else {
        assert_eq!(cold_on, cold_off);
    }
}
