//! DD-127：后台 compaction worker 的回归守卫。
//!
//! 这些用例回答四个问题：
//!
//! 1. **没有新写入时 L0 也会被压下去**（旧实现只在写路径上压，停下写就永远攒着）；
//! 2. **关掉开关就退回旧行为**（只在 Stop 水位由写者同步压），开关真的有效；
//! 3. **显式 `flush()` 的确定性没变**（返回时后台已压完，L0 已回到 soft 水位以下）；
//! 4. **后台压缩期间并发读写不出错、不死锁**（worker 不取 `write_mu` 是这条的前提）。
//!
//! 参数取小：写几十 KB 就会 flush 出多个 L0 文件，几百毫秒内能跑完一轮 compaction。

use ebony::{Options, DB};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod common;
use common::TempDir;

/// 小 write buffer + 低 L0 水位：写几次就能观察到后台压缩。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.sync_writes = false;
    // 不能小于 Arena 首块（4KB），否则第一次 put 就超阈值（见 db_levels.rs 的注释）。
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.levels.base_level_bytes = 64 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o
}

/// 轮询等待（后台线程是异步的，不能用固定 sleep 赌时序）。
fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

/// 写 `n` 个 key（每个约 100B），返回最后一次写入的编号。
fn fill(db: &DB, n: u32) {
    for i in 0..n {
        db.put(
            format!("k{i:06}").as_bytes(),
            format!("v{i:0>100}").as_bytes(),
        )
        .unwrap();
    }
}

#[test]
fn worker_drains_l0_without_further_writes() {
    let d = TempDir::new("bg-drain");
    let db = DB::open(opts(d.path())).unwrap();

    // 只写不显式 flush：memtable 到容量自己落 L0，每次落盘都会叫醒 worker。
    fill(&db, 2000);

    assert!(
        wait_until(
            || db.metrics().bg_compactions > 0 && db.l0_file_count() < 2,
            Duration::from_secs(10)
        ),
        "后台 worker 应把 L0 压到 soft 水位以下（{} 个文件，compactions={} bg={} err={}）",
        db.l0_file_count(),
        db.metrics().compactions,
        db.metrics().bg_compactions,
        db.metrics().bg_compaction_errors
    );

    // 压缩之后读路径要跨层命中，数据必须一条不少。
    for i in 0..2000u32 {
        let got = db.get(format!("k{i:06}").as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(format!("v{i:0>100}").as_bytes()),
            "k{i} 在后台压缩之后读错"
        );
    }
    assert_eq!(db.metrics().bg_compaction_errors, 0);
}

#[test]
fn disabled_switch_falls_back_to_write_path_compaction() {
    let d = TempDir::new("bg-off");
    let mut o = opts(d.path());
    o.background_compaction = false;
    let db = DB::open(o).unwrap();

    // 8000 个 key ≈ 800KB ≈ 25 个 L0 文件，一定会越过 Stop 水位（8）。
    fill(&db, 8000);

    // 写路径兜底仍然有效：L0 被压在 Stop 水位以下，数据可读。
    assert!(
        db.l0_file_count() < 8,
        "同步兜底应把 L0 压在 Stop 水位以下，实际 {}",
        db.l0_file_count()
    );
    let m = db.metrics();
    assert!(m.compactions > 0, "写路径应做过 compaction");
    assert_eq!(m.bg_compactions, 0, "关掉开关就不该有后台轮次");
    for i in 0..8000u32 {
        assert!(
            db.get(format!("k{i:06}").as_bytes()).unwrap().is_some(),
            "k{i} 丢失"
        );
    }
}

#[test]
fn flush_returns_after_background_settles() {
    let d = TempDir::new("bg-flush");
    let db = DB::open(opts(d.path())).unwrap();
    fill(&db, 2000);

    // 显式 flush 的语义没变：返回时数据已落 SST，且后台积压已处理完。
    db.flush().unwrap();
    assert!(
        db.l0_file_count() < 2,
        "flush 返回时 L0 应已回到 soft 水位以下，实际 {}",
        db.l0_file_count()
    );
    for i in 0..2000u32 {
        assert!(db.get(format!("k{i:06}").as_bytes()).unwrap().is_some());
    }
}

#[test]
fn concurrent_readers_and_writer_during_compaction() {
    let d = TempDir::new("bg-conc");
    let db = Arc::new(DB::open(opts(d.path())).unwrap());
    let stop = Arc::new(AtomicBool::new(false));

    // 读线程：持续点查 + 扫描，不能报错，也不能卡住（卡住会表现为 join 超时）。
    let mut readers = Vec::new();
    for t in 0..2 {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let i = (n + t) % 1000;
                db.get(format!("k{i:06}").as_bytes()).unwrap();
                n = n.wrapping_add(1);
            }
        }));
    }

    // 单写者（DD-125 的写侧模型），写到远超 L0 水位，期间后台会反复压。
    fill(&db, 3000);
    db.flush().unwrap();
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().expect("读线程 panic（可能是死锁或读路径出错）");
    }

    assert!(db.metrics().bg_compactions > 0);
    for i in 0..3000u32 {
        assert!(db.get(format!("k{i:06}").as_bytes()).unwrap().is_some());
    }
}

#[test]
fn reopen_after_background_compaction_is_consistent() {
    let d = TempDir::new("bg-reopen");
    {
        let db = DB::open(opts(d.path())).unwrap();
        fill(&db, 1500);
        db.flush().unwrap();
        // 再写一批、不 flush，留一份 WAL 给恢复流程。
        fill(&db, 1500);
        db.close().unwrap();
    }
    let db = DB::open(opts(d.path())).unwrap();
    let report = db.verify();
    assert!(
        report.ok(),
        "后台压缩产出应由 manifest 完整登记：{:?}",
        report
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| (c.name, c.detail.as_str()))
            .collect::<Vec<_>>()
    );
    for i in 0..1500u32 {
        assert!(
            db.get(format!("k{i:06}").as_bytes()).unwrap().is_some(),
            "重启后 k{i} 丢失"
        );
    }
}

#[test]
fn readonly_open_does_not_panic_or_start_worker() {
    let d = TempDir::new("bg-ro");
    {
        let db = DB::open(opts(d.path())).unwrap();
        fill(&db, 500);
        db.close().unwrap();
    }
    let mut o = opts(d.path());
    o.read_only = true;
    let db = DB::open(o).unwrap();
    assert!(db.get(b"k000000").unwrap().is_some());
    assert_eq!(db.metrics().bg_compactions, 0, "只读库不该有后台压缩");
    db.close().unwrap();
}
