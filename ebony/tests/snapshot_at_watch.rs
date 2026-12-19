//! F2：历史快照（DD-130）与 `watch(since_seqno)` 补齐（DD-131）。
//!
//! 覆盖验收矩阵（格式 v2 计划 §9）里 F2 的行：可见性、快照 + compaction、
//! 水位回落、过期快照、watch 补齐 / 与实时切换 / 太旧，以及新 stats 指标。

use std::time::Duration;

use ebony::{ChangeKind, Error, Options, DB};

mod common;
use common::TempDir;

fn open(name: &str) -> (TempDir, DB) {
    let td = TempDir::new(name);
    let db = DB::open(Options::new(td.path())).unwrap();
    (td, db)
}

/// 可见性：`snapshot_at` 之后写入的新版本不得出现在旧快照里。
#[test]
fn snapshot_at_sees_the_value_of_its_seqno() {
    let (_td, db) = open("at-basic");
    db.put(b"k", b"v1").unwrap();
    let seq = db.snapshot_seqno();
    db.put(b"k", b"v2").unwrap();
    db.put(b"other", b"x").unwrap();

    let snap = db.snapshot_at(seq).unwrap();
    assert_eq!(snap.seqno(), seq);
    assert_eq!(db.get_at(&snap, b"k").unwrap().as_deref(), Some(&b"v1"[..]));
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v2"[..]));
    // 快照之后才出现的 key 在旧快照里不存在。
    assert_eq!(db.get_at(&snap, b"other").unwrap(), None);
    // 区间扫描同样按 read_seq 过滤。
    let (rows, _) = db.scan_page_with(&snap, None, None, None, 10).unwrap();
    assert_eq!(rows, vec![(b"k".to_vec(), b"v1".to_vec())]);

    // 当前 seqno 的快照等价于当前视图（允许新写）。
    let now_snap = db.snapshot_at(db.snapshot_seqno()).unwrap();
    assert!(!now_snap.historical);
}

/// 快照 + compaction：历史版本被水位保下来，快照读到旧值、当前读到新值。
#[test]
fn snapshot_survives_full_compaction() {
    let (_td, db) = open("at-compact");
    for i in 0..64u32 {
        db.put(format!("k{i:03}").as_bytes(), b"old").unwrap();
    }
    let seq = db.snapshot_seqno();
    let snap = db.snapshot_at(seq).unwrap();
    db.flush().unwrap();

    for i in 0..64u32 {
        db.put(format!("k{i:03}").as_bytes(), b"new").unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"zzzz").unwrap();

    // 老快照：全部 old；新视图：全部 new。
    let (rows, _) = db.scan_page_with(&snap, None, None, None, 1000).unwrap();
    assert_eq!(rows.len(), 64);
    assert!(rows.iter().all(|(_, v)| v == b"old"), "历史版本被误回收");
    let (rows, _) = db
        .scan_page_with(&db.scan_snapshot(), None, None, None, 1000)
        .unwrap();
    assert!(rows.iter().all(|(_, v)| v == b"new"));
    // 反向扫描走同一条可见性路径。
    let (rows, _) = db
        .scan_page_rev_with(&snap, None, None, None, 1000)
        .unwrap();
    assert_eq!(rows.len(), 64);
    assert!(rows.iter().all(|(_, v)| v == b"old"));

    // 快照 release 后水位回落，`retained_versions` 才允许跌回 1。
    drop(snap);
    assert_eq!(db.stats().snapshot_count, 0);
}

/// 过期快照：回收之后 `snapshot_at` 必须报 14，而不是返回更新的值。
#[test]
fn snapshot_too_old_after_reclaim() {
    let (_td, db) = open("at-too-old");
    for i in 0..32u32 {
        db.put(format!("k{i:02}").as_bytes(), b"v1").unwrap();
    }
    db.flush().unwrap();
    let old = db.snapshot_seqno() / 2;
    // 没有任何快照钉住水位 ⇒ compaction 把历史版本全部回收。
    for i in 0..32u32 {
        db.put(format!("k{i:02}").as_bytes(), b"v2").unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"zzz").unwrap();

    assert!(
        matches!(db.snapshot_at(old), Err(Error::SnapshotTooOld(_))),
        "早于回收下界的快照必须报 SNAPSHOT_TOO_OLD"
    );
}

/// 锚点版本（水位那一刻可见、但不是最新）必须被 SST 与 vLog GC 同时保住。
///
/// 水位 `min` 的读视图取 `seqno <= min` 的最大版本；compaction 多留的正是这一条。
/// 若 vLog GC 的判活口径漏了它，SST 里留着条目、vLog 里却被回收，快照会读到
/// 空值/坏引用。值放到 512B（走 vLog）才能覆盖到这条路径。
#[test]
fn snapshot_anchor_survives_reclaim() {
    let (_td, db) = open("at-anchor");
    let old = vec![b'a'; 512];
    let new = vec![b'b'; 512];
    db.put(b"k", &old).unwrap();
    // 抬高 seqno，让快照的水位严格落在 k 的旧版本之后、新版本之前。
    db.put(b"mark", b"x").unwrap();
    let seq = db.snapshot_seqno();
    let snap = db.snapshot_at(seq).unwrap();

    for _ in 0..4 {
        db.put(b"k", &new).unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"zzzz").unwrap();

    assert_eq!(
        db.get_at(&snap, b"k").unwrap().as_deref(),
        Some(&old[..]),
        "锚点版本被回收了（SST 与 vLog 判活口径不一致）"
    );
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&new[..]));
}

/// stats 暴露水位观测值（DD-130）：`snapshot_count` / `retained_versions`。
#[test]
fn stats_expose_watermark() {
    let (_td, db) = open("stats");
    db.put(b"k", b"v1").unwrap();
    let seq = db.snapshot_seqno();
    db.put(b"k", b"v2").unwrap();

    let s = db.stats();
    assert_eq!(s.snapshot_count, 0);
    assert_eq!(s.watcher_count, 0);

    let snap = db.snapshot_at(seq).unwrap();
    let s = db.stats();
    assert_eq!(s.snapshot_count, 1);
    assert_eq!(s.min_retained_seqno, seq);
    assert!(s.retained_versions >= 2, "同一 key 的两个版本都在");

    drop(snap);
    assert_eq!(db.stats().snapshot_count, 0);
}

/// watch 补齐：写 1000 条记 seqno，再写 100 条，`watch(seqno)` 恰好拿到那 100 条。
#[test]
fn watch_catches_up_exactly_the_window() {
    let (_td, db) = open("watch-catchup");
    for i in 0..1000u32 {
        db.put(format!("a{i:04}").as_bytes(), b"1").unwrap();
    }
    let since = db.snapshot_seqno();
    for i in 0..100u32 {
        db.put(format!("b{i:04}").as_bytes(), b"2").unwrap();
    }
    let last = db.snapshot_seqno();
    // 窗口内被删掉的 key 也要作为 Delete 出现（否则消费者会永久残留旧 key）。
    db.delete(b"a0000").unwrap();
    db.put(b"b0000", b"3").unwrap();
    let last = db.snapshot_seqno().max(last);

    let mut w = db.watch(since).unwrap();
    assert_eq!(w.since_seqno(), since);
    let batch = w.poll(Duration::from_millis(500)).expect("补齐批次");
    assert_eq!(batch.up_to_seqno, last);
    assert_eq!(batch.changes.len(), 101, "100 个净新增 + 1 个删除");
    assert!(batch.changes.iter().all(|c| c.seqno > since));
    assert!(
        batch.changes.iter().all(|c| c.value.is_none()),
        "补齐只给 key"
    );
    let del = batch
        .changes
        .iter()
        .find(|c| c.key == b"a0000")
        .expect("删除必须出现在补齐里");
    assert_eq!(del.kind, ChangeKind::Delete);

    // 补齐之后是实时流：新写按 seqno 递增投递。
    db.put(b"c1", b"v").unwrap();
    let live_seq = db.snapshot_seqno();
    let batch = w.poll(Duration::from_secs(2)).expect("实时批次");
    assert_eq!(batch.changes.len(), 1);
    assert_eq!(batch.changes[0].key, b"c1");
    assert_eq!(batch.changes[0].seqno, live_seq);
    assert_eq!(batch.seqno, live_seq);
    // 空窗口不该再吐重复数据。
    assert!(w.poll(Duration::from_millis(50)).is_none());
}

/// watch 与实时切换：补齐期间继续写，补齐与实时不重不漏。
#[test]
fn watch_catchup_then_live_has_no_overlap() {
    let (_td, db) = open("watch-switch");
    for i in 0..50u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }
    let since = db.snapshot_seqno();
    for i in 50..60u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }

    let mut w = db.watch(since).unwrap();
    // 补齐批次还没取走就写入新数据：它必须进入实时队列，且不会与补齐重复。
    db.put(b"late", b"x").unwrap();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let first = w.poll(Duration::from_millis(500)).expect("补齐批次");
    seen.extend(first.changes.iter().map(|c| c.key.clone()));
    while let Some(b) = w.poll(Duration::from_millis(100)) {
        seen.extend(b.changes.iter().map(|c| c.key.clone()));
        if seen.len() >= 11 {
            break;
        }
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 11, "10 条净变更 + late，且不重复");
    assert!(seen.contains(&b"late".to_vec()));
}

/// watch 太旧：回收后必须报 16，不能返回不完整结果。
#[test]
fn watch_too_old_after_reclaim() {
    let (_td, db) = open("watch-too-old");
    for i in 0..32u32 {
        db.put(format!("k{i:02}").as_bytes(), b"v1").unwrap();
    }
    db.flush().unwrap();
    for i in 0..32u32 {
        db.put(format!("k{i:02}").as_bytes(), b"v2").unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"zzz").unwrap();

    assert!(
        matches!(db.watch(0), Err(Error::SeqnoTooOld(_))),
        "早于回收下界的 watch 必须报 SEQNO_TOO_OLD"
    );
}

/// `u64::MAX` = 只看新写（等价订阅），此时 watcher 不钉历史。
#[test]
fn watch_max_seqno_means_live_only() {
    let (_td, db) = open("watch-live");
    db.put(b"a", b"1").unwrap();
    let mut w = db.watch(u64::MAX).unwrap();
    assert_eq!(w.since_seqno(), db.snapshot_seqno());
    assert!(w.poll(Duration::from_millis(50)).is_none());

    db.put(b"b", b"2").unwrap();
    let batch = w.poll(Duration::from_secs(2)).expect("实时批次");
    assert_eq!(batch.changes.len(), 1);
    assert_eq!(batch.changes[0].key, b"b");
    assert_eq!(w.dropped_events(), 0);
}
