//! F4 量测：`ScanCursor` 每批重定位的开销，以及 `StreamIter` 的收益与内存占用。
//!
//! 运行：`cargo run -p ebony --release --example measure_stream_iter`
//!
//! 三个数字对应计划 §9 的 F4 验收：
//! 1. `ScanCursor` 每批重定位的绝对开销（批越小越吃亏）；
//! 2. `StreamIter` 相对小批游标的吞吐倍数（门槛 1.5×）；
//! 3. 遍历长区间的 RSS 增量（门槛 <2MB，且与行数无关）。

use ebony::{Options, DB};
use std::time::Instant;

fn rss_kb() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .expect("ps 不可用");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

fn main() {
    let dir = std::env::temp_dir().join(format!("ebony-f4-measure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.write_buffer_bytes = 8 * 1024 * 1024;
    o.target_file_bytes = 1024 * 1024;
    o.sync_writes = false;
    o.vlog_enabled = false;
    o.inline_max_bytes = 512;
    o.levels.base_level_bytes = 8 * 1024 * 1024;
    let db = DB::open(o).unwrap();

    let val = vec![7u8; 100];
    let n: u32 = 200_000;
    let mut ops: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::with_capacity(1024);
    for i in 0..n {
        ops.push((format!("k{i:08}").into_bytes(), Some(val.clone())));
        if ops.len() == 1024 {
            db.write(&ops).unwrap();
            ops.clear();
        }
    }
    if !ops.is_empty() {
        db.write(&ops).unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"z").unwrap();
    println!("行数 = {n}，100B 内联值");
    println!("stats = {:?}\n", db.stats());

    let lo = b"".as_slice();
    let hi = b"z".as_slice();

    // 基线：一次性物化整个区间（无批间重定位）。
    let best_full = (0..3)
        .map(|_| {
            let t = Instant::now();
            let rows = db.scan_range(lo, hi).unwrap();
            let el = t.elapsed();
            assert_eq!(rows.len() as u32, n);
            el
        })
        .min()
        .unwrap();
    let base_ns = best_full.as_nanos() as f64 / n as f64;
    println!(
        "scan_range   全量: {:>9.2?}  {:>7.1} ns/行",
        best_full, base_ns
    );

    let batches = [1usize, 16, 64, 256, 1024];
    let mut per_batch = Vec::new();
    for &batch in &batches {
        let mut best = u128::MAX;
        let mut nb = 0u64;
        for _ in 0..3 {
            let t = Instant::now();
            let mut rows = 0usize;
            nb = 0;
            let mut cur = db.scan_cursor(lo, hi);
            loop {
                let got = cur.next_batch(batch).unwrap();
                if got.is_empty() {
                    break;
                }
                rows += got.len();
                nb += 1;
            }
            best = best.min(t.elapsed().as_nanos());
            assert_eq!(rows as u32, n, "batch={batch} 行数不符");
        }
        let per_row = best as f64 / n as f64;
        let overhead = (best as f64 - base_ns * n as f64) / nb as f64;
        per_batch.push((batch, per_row, overhead));
        println!(
            "ScanCursor batch={batch:<5} 批数={nb:<7} 每行 {:>7.1} ns  每批重定位 ≈ {:>8.2} µs",
            per_row,
            overhead / 1000.0
        );
    }

    // `StreamIter`：一次建归并器，逐行前进。
    let rss0 = rss_kb();
    let mut best = u128::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        let mut it = db.stream_iter(Some(lo), Some(hi)).unwrap();
        let mut rows = 0usize;
        while it.next().unwrap().is_some() {
            rows += 1;
        }
        best = best.min(t.elapsed().as_nanos());
        assert_eq!(rows as u32, n);
    }
    let rss1 = rss_kb();
    let stream_ns = best as f64 / n as f64;
    println!(
        "\nStreamIter   全量: {:>9.2?}  {:>7.1} ns/行   RSS +{} KB",
        std::time::Duration::from_nanos(best as u64),
        stream_ns,
        rss1.saturating_sub(rss0)
    );

    for (batch, per_row, _) in &per_batch {
        let speedup = per_row / stream_ns;
        let verdict = if speedup >= 1.5 {
            "达标"
        } else {
            "未达标"
        };
        println!("  vs batch={batch:<5}: {speedup:>5.2}×  {verdict}");
    }

    // 内存与区间无关：只迭代 1/10 区间，RSS 增量应同样可以忽略。
    let rss2 = rss_kb();
    let t = Instant::now();
    let mut it = db
        .stream_iter(Some(b"k00100000"), Some(b"k00120000"))
        .unwrap();
    let mut rows = 0usize;
    while it.next().unwrap().is_some() {
        rows += 1;
    }
    println!(
        "子区间 {rows} 行: {:?}   RSS +{} KB",
        t.elapsed(),
        rss_kb().saturating_sub(rss2)
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
