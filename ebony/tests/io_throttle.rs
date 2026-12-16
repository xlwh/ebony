//! 08 篇 §6/§11：**带宽闸门在 DB 层真的生效**。
//!
//! 限速器本身的行为（前台豁免、令牌补充、超时逃逸）在
//! `ebony-io/src/rate_limit.rs` 的单元测试里已覆盖；这里验证的是**接线**：
//! GC 的 IO 是否真的向限速器申请了配额、同步 compaction 是否**不**占用后台份额
//! （DD-032），以及关闭限速时是否完全不走闸门（不能有"看起来关了其实还在算"的隐藏成本）。
//!
//! 断言只用计数器，不测墙钟时间 —— 时间型断言在 CI 上必然抖。

use ebony::{Options, DB};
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
            std::env::temp_dir().join(format!("ebony-thr-{}-{}-{}", std::process::id(), tag, n));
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

fn opts(dir: &Path, limit_bps: u64) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 1; // 一有 L0 文件就压
    o.io_rate_limit_bytes_per_sec = limit_bps;
    o.vlog_enabled = true;
    o.inline_max_bytes = 256;
    o.vlog_segment_bytes = 256 * 1024;
    o.vlog_gc_threshold = 0.1;
    o.vlog_gc_min_bytes = 0;
    o
}

/// 写够触发 compaction 的数据量。
fn churn(db: &mut DB) {
    for round in 0..6u32 {
        for i in 0..30u32 {
            let k = format!("k{i:03}").into_bytes();
            let v = vec![(round + i) as u8; 1024]; // > inline_max ⇒ 走 vLog
            db.put(&k, &v).unwrap();
        }
        db.flush().unwrap();
    }
}

/// P2 的 compaction 在**写路径上同步执行**（DD-032），因此走 `IoClass::Foreground`，
/// 不占用 `compactor_share` 份额。
///
/// 这不是"少接一个闸门"，而是修一个秒级尖刺：一次 655MB 的 L0→L1 之后，防饿死回退
/// 又把 L1 的 13 个文件逐个 trivial move 到 L2，每次都要向 compaction 份额申请 32MB；
/// 份额被上一次超大输入记成深负后，`acquire_blocking` 每次最多睡到 3.7s —— 而这段睡眠
/// 就在用户 `put` 的调用栈上（4KB 单键写只有 1.7k ops/s 的主因）。
/// P4 有后台线程后，限速应回到 `IoClass::Compaction`。
#[test]
fn compaction_does_not_consume_background_budget() {
    let d = TempDir::new("comp");
    // 08 篇的最小合法限速是 8MB/s
    let mut db = DB::open(opts(d.dir(), 8 * 1024 * 1024)).unwrap();
    churn(&mut db);

    let (throttled, gc_granted, comp_granted) = db.io_throttle_stats();
    assert_eq!(
        comp_granted, 0,
        "P2 的同步 compaction 不应占用后台份额（DD-032，实际放行 {comp_granted} 字节）"
    );
    assert_eq!(
        throttled, 0,
        "同步 compaction 在用户调用栈上，绝不能被限速器加 sleep（实际被拒 {throttled} 次）"
    );
    let _ = gc_granted;

    // 数据仍然正确（限速不能影响正确性）
    for i in 0..30u32 {
        assert!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().is_some(),
            "限速下 k{i:03} 必须仍可读"
        );
    }
}

#[test]
fn gc_bytes_go_through_limiter() {
    let d = TempDir::new("gc");
    let db = DB::open(opts(d.dir(), 8 * 1024 * 1024)).unwrap();

    // 先写满一段以上（1KB × 400 ≈ 400KB > 段大小 256KB ⇒ 至少滚出 1 个 sealed 段）
    for i in 0..400u32 {
        db.put(format!("k{i:04}").as_bytes(), &[1u8; 1024]).unwrap();
    }
    db.flush().unwrap();

    // 只覆盖前 100 个 key：第一个 sealed 段里既有**垃圾**（这 100 条旧值）
    // 又有**存活**（其余旧值仍是最新）—— 这样 GC 必须真正搬移，才会申请配额。
    for i in 0..100u32 {
        db.put(format!("k{i:04}").as_bytes(), &[9u8; 1024]).unwrap();
    }
    db.flush().unwrap();

    let mut gcs = 0usize;
    let mut moved = 0u64;
    for _ in 0..10 {
        if let Some(o) = db.gc_once().unwrap() {
            gcs += 1;
            moved += o.moved_entries;
        }
    }

    let (_, gc_granted, _) = db.io_throttle_stats();
    if moved > 0 {
        assert!(
            gc_granted > 0,
            "GC 搬移了 {moved} 条存活条目，必须向限速器申请配额（实际放行 {gc_granted} 字节）"
        );
    } else {
        // 没搬移说明选中的段全是垃圾（合法），此时不申请配额也正确；
        // 但至少要真的跑过 GC，否则这条用例什么都没验证。
        assert!(gcs > 0, "应至少回收一个段");
    }

    // 无论是否触发 GC，数据都必须完好
    for i in 0..100u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some([9u8; 1024].as_slice()),
            "GC 后 k{i:04} 必须是新值"
        );
    }
    for i in 100..400u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some([1u8; 1024].as_slice()),
            "GC 后 k{i:04} 必须仍是原值"
        );
    }
}

#[test]
fn unlimited_never_consults_limiter() {
    let d = TempDir::new("off");
    // 0 = 关闭限速
    let mut db = DB::open(opts(d.dir(), 0)).unwrap();
    churn(&mut db);

    let (throttled, gc_granted, comp_granted) = db.io_throttle_stats();
    assert_eq!(
        (throttled, gc_granted, comp_granted),
        (0, 0, 0),
        "关闭限速时不应有任何闸门记账（避免隐藏成本）"
    );
    // 数据正确
    for i in 0..30u32 {
        assert!(db.get(format!("k{i:03}").as_bytes()).unwrap().is_some());
    }
}

#[test]
fn foreground_writes_are_not_throttled() {
    // 08 篇 I5：前台写入**永不受限速影响**。
    // 用小限速（8MB/s）写 2MB 前台数据：若前台被限速，至少要 250ms 以上；
    // 这里只断言"写入全部成功且计数不增加"，不测墙钟（避免 CI 抖动）。
    let d = TempDir::new("fg");
    let db = DB::open(opts(d.dir(), 8 * 1024 * 1024)).unwrap();
    for i in 0..500u32 {
        db.put(format!("k{i:04}").as_bytes(), &[3u8; 4096]).unwrap();
    }
    // 前台写入不应产生"被限速"的记账（throttled 只统计后台被挡的次数）
    let (throttled, _, _) = db.io_throttle_stats();
    assert_eq!(throttled, 0, "前台写入不应被限速（throttled 应为 0）");
    for i in 0..500u32 {
        assert!(db.get(format!("k{i:04}").as_bytes()).unwrap().is_some());
    }
}
