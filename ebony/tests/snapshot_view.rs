//! 当前视图快照（DD-095）：冻结 Version + memtable 身份，**不是**时间点读。
//!
//! 契约（与 `ScanSnapshot` 文档一致）：快照创建后新写入的键**可能**可见（写进
//! 同一个 memtable 的话），但**绝不会丢**已存在的键；一旦中间发生 flush
//! （数据搬到快照外的新 SST + 换 memtable），快照就对外部写入完全隔离。

use ebony::{Options, DB};
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ebony-snap-test-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn key_hi(k: &[u8]) -> Vec<u8> {
    let mut v = k.to_vec();
    v.push(0);
    v
}

#[test]
fn snapshot_isolates_after_flush() {
    let d = tmp("view");
    let db = DB::open(Options::new(&d)).unwrap();
    for i in 0..16u32 {
        db.put(format!("k{i:02}").as_bytes(), b"old").unwrap();
    }

    // 冻结当前视图，然后 flush：数据进入快照外的新 SST，memtable 换新。
    let snap = db.scan_snapshot();
    db.flush().unwrap();

    // 之后的写与删都不应出现在快照里。
    db.put(b"k00", b"new").unwrap();
    db.delete(b"k01").unwrap();
    db.put(b"zzz", b"late").unwrap();

    // 1) 扫描：快照仍看到 16 条、值仍是 old。
    let (rows, _) = db.scan_page_with(&snap, None, None, None, 100).unwrap();
    assert_eq!(rows.len(), 16, "快照应冻结在 flush 之前");
    assert!(rows.iter().all(|(_, v)| v == b"old"));

    // 2) 点查（区间 [k, k||0x00) 只含该 key）。
    let hi = key_hi(b"k00");
    let (r, _) = db
        .scan_page_with(&snap, Some(b"k00"), None, Some(&hi), 1)
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].1, b"old", "快照点查不得看到覆盖后的新值");

    // 已删除的 key 在快照里仍然可见。
    let hi = key_hi(b"k01");
    let (r, _) = db
        .scan_page_with(&snap, Some(b"k01"), None, Some(&hi), 1)
        .unwrap();
    assert_eq!(r.len(), 1, "删除发生在快照之后，不应影响快照");

    // 新开一张表则能看到最新状态。
    let live = db.scan_snapshot();
    let (rows, _) = db.scan_page_with(&live, None, None, None, 100).unwrap();
    assert_eq!(rows.len(), 16, "k01 删除、zzz 新增，净数量不变");
    assert!(rows.iter().any(|(k, _)| k == b"zzz"));
    assert!(rows.iter().any(|(k, v)| k == b"k00" && v == b"new"));

    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn snapshot_never_loses_existing_keys_without_flush() {
    let d = tmp("no-loss");
    let db = DB::open(Options::new(&d)).unwrap();
    for i in 0..32u32 {
        db.put(format!("k{i:02}").as_bytes(), b"v").unwrap();
    }
    let snap = db.scan_snapshot();
    // 同一个 memtable 上的新写入：允许可见（文档口径），但老键绝不丢。
    for i in 0..8u32 {
        db.put(format!("a{i:02}").as_bytes(), b"w").unwrap();
    }
    let (rows, _) = db.scan_page_with(&snap, None, None, None, 200).unwrap();
    for i in 0..32u32 {
        let k = format!("k{i:02}");
        assert!(
            rows.iter().any(|(rk, _)| rk == k.as_bytes()),
            "快照丢了已存在的键 {k}"
        );
    }
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}
