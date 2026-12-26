//! F4 流式迭代器验收：与 `scan_range` 逐条一致、快照隔离、不按批重定位。
//!
//! 口径来自计划 §9：`StreamIter` 与 `Snapshot::scan`（本实现为 `scan_range` /
//! `scan_cursor`）结果**逐条相同**；小批迭代吞吐 ≥ `ScanCursor` 的 1.5×
//! （量测见 `ebony/examples/measure_stream_iter.rs`，本文件只做正确性）。

mod common;

use common::TempDir;
use ebony::{Options, WriteBatch, DB};

fn opts(dir: &std::path::Path) -> Options {
    let mut o = Options::new(dir);
    o.sync_writes = false;
    // 关 vLog：内联值即可覆盖"值从 memtable / SST 出来"两条路径。
    o.vlog_enabled = false;
    o.inline_max_bytes = 4096;
    o.write_buffer_bytes = 64 * 1024;
    o.target_file_bytes = 64 * 1024;
    o
}

fn collect(db: &DB, lo: Option<&[u8]>, hi: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut it = db.stream_iter(lo, hi).unwrap();
    let mut out = Vec::new();
    while let Some(e) = it.next().unwrap() {
        out.push((e.key.to_vec(), e.value.to_vec()));
    }
    out
}

fn scan(db: &DB, lo: &[u8], hi: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.scan_range(lo, hi).unwrap()
}

/// 覆盖 memtable / 冻结 memtable / 多层 SST / 墓碑 / TTL 过期，逐条对比。
#[test]
fn stream_iter_matches_scan_range() {
    let d = TempDir::new("stream-match");
    let db = DB::open(opts(d.path())).unwrap();

    // 1200 行（小 write_buffer ⇒ 产生冻结 memtable 与多层 SST）。
    for chunk in 0..12 {
        let mut b = WriteBatch::new();
        for i in 0..100 {
            let k = chunk * 100 + i;
            b.put(format!("k{k:05}").as_bytes(), format!("v{k:05}").as_bytes());
        }
        db.write_batch(&b).unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"z").unwrap();

    // 墓碑 + TTL：过期行必须被丢弃，删除的键不得出现。
    let mut b = WriteBatch::new();
    for k in (0..1200).step_by(7) {
        b.delete(format!("k{k:05}").as_bytes());
    }
    b.put_with_ttl(b"expired", b"gone", std::time::Duration::from_millis(1));
    b.put(b"fresh", b"here");
    db.write_batch(&b).unwrap();

    // 等 TTL 真正到期（1ms 在多数平台已过，极端情况下再等一轮）。
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_millis(20) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let all = collect(&db, None, None);
    assert_eq!(all, scan(&db, b"", b"z"), "全库迭代必须与 scan_range 一致");
    assert!(
        !all.iter().any(|(k, _)| k == b"expired"),
        "TTL 过期行必须丢弃"
    );
    assert!(all.iter().any(|(k, _)| k == b"fresh"));

    // 子区间：左闭右开，边界键的取舍与 scan_range 相同。
    for (lo, hi) in [
        (b"k00000".to_vec(), b"k00100".to_vec()),
        (b"k00350".to_vec(), b"k00351".to_vec()),
        (b"k01000".to_vec(), b"k99999".to_vec()),
        (b"".to_vec(), b"k00010".to_vec()),
        // 空区间。
        (b"zzz".to_vec(), b"zzz2".to_vec()),
    ] {
        assert_eq!(
            collect(&db, Some(&lo), Some(&hi)),
            scan(&db, &lo, &hi),
            "区间 {lo:?}..{hi:?} 不一致"
        );
    }
}

/// 建迭代器之后发生的写/删**不可见**（快照隔离）；读完继续 `next()` 仍为 `None`。
#[test]
fn stream_iter_uses_stable_snapshot() {
    let d = TempDir::new("stream-snapshot");
    let db = DB::open(opts(d.path())).unwrap();

    let mut b = WriteBatch::new();
    for i in 0..100 {
        b.put(format!("a{i:03}").as_bytes(), b"old");
    }
    db.write_batch(&b).unwrap();

    let mut it = db.stream_iter(None, None).unwrap();
    let seqno = it.read_seq();
    assert_eq!(seqno, db.snapshot_seqno());

    // 迭代器建立后：覆盖一部分、删除一部分、新增一批。
    let mut b = WriteBatch::new();
    b.put(b"a050", b"new");
    b.delete(b"a051");
    b.put(b"a999", b"late");
    db.write_batch(&b).unwrap();

    let mut got: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    while let Some(e) = it.next().unwrap() {
        got.push((e.key.to_vec(), e.value.to_vec()));
    }
    assert_eq!(got.len(), 100, "只应看到快照内的 100 行");
    assert_eq!(
        got.iter().find(|(k, _)| k == b"a050").unwrap().1,
        b"old".to_vec(),
        "快照内的旧值"
    );
    assert!(got.iter().any(|(k, _)| k == b"a051"), "快照内的键仍存在");
    assert!(
        !got.iter().any(|(k, _)| k == b"a999"),
        "快照之后的新键不可见"
    );
    // 读完后再调一次必须仍是 None（不 panic、不复活）。
    assert!(it.next().unwrap().is_none());
}

/// 内存库（无 IO）同样可用；空库直接返回 `None`。
#[test]
fn stream_iter_empty_and_in_memory() {
    let d = TempDir::new("stream-empty");
    let mut o = opts(d.path());
    o.in_memory = true;
    let db = DB::open(o).unwrap();
    let mut it = db.stream_iter(None, None).unwrap();
    assert!(it.next().unwrap().is_none());
    drop(it);

    // 单行 + 键只在 memtable 里（不 flush）也要能迭代出来。
    let mut b = WriteBatch::new();
    b.put(b"only", b"row");
    db.write_batch(&b).unwrap();
    let all = collect(&db, None, None);
    assert_eq!(all, vec![(b"only".to_vec(), b"row".to_vec())]);
}

/// P2-⑨：`scan_range_each` 回调式扫描与 `scan_range` 逐条一致，支持提前停止，
/// 并跨多批（> 4096 行）续扫不重不漏。
#[test]
fn scan_range_each_matches_scan_range() {
    let d = TempDir::new("scan-each");
    let db = DB::open(opts(d.path())).unwrap();
    // 5000 行，跨过内部 4096 行分批边界；混入覆盖写和删除。
    let mut b = WriteBatch::new();
    for i in 0..5000u32 {
        b.put(format!("k{i:05}").as_bytes(), format!("v{i:05}").as_bytes());
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    let mut b = WriteBatch::new();
    for i in (0..5000u32).step_by(13) {
        b.delete(format!("k{i:05}").as_bytes());
    }
    for i in (0..5000u32).step_by(17) {
        b.put(format!("k{i:05}").as_bytes(), b"overwritten");
    }
    db.write_batch(&b).unwrap();

    for (lo, hi) in [
        (b"".to_vec(), b"k99999".to_vec()),
        (b"k01000".to_vec(), b"k02000".to_vec()),
        (b"k04990".to_vec(), b"k99999".to_vec()),
        (b"zzz".to_vec(), b"zzz2".to_vec()),
    ] {
        let want = db.scan_range(&lo, &hi).unwrap();
        let mut got = Vec::new();
        db.scan_range_each(&lo, &hi, |k, v| {
            got.push((k.to_vec(), v.to_vec()));
            true
        })
        .unwrap();
        assert_eq!(got, want, "区间 {lo:?}..{hi:?} 不一致");
    }

    // 返回 false 提前停止：只收到前 3 行，且不报错。
    let want = db.scan_range(b"", b"k99999").unwrap();
    let mut got = Vec::new();
    db.scan_range_each(b"", b"k99999", |k, v| {
        got.push((k.to_vec(), v.to_vec()));
        got.len() < 3
    })
    .unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(got, want[..3]);

    // 空范围：回调一次也不触发。
    let mut calls = 0usize;
    db.scan_range_each(b"zzz", b"zzz2", |_, _| {
        calls += 1;
        true
    })
    .unwrap();
    assert_eq!(calls, 0);
}
