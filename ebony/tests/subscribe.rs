//! 变更订阅（M5，DD-110）的集成测试。
//!
//! 覆盖的是**契约**而不是实现：顺序、完整性、丢弃策略、注销语义、
//! 以及"写路径不因订阅而阻塞"。

use ebony::{ChangeKind, Options, DB};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("ebony-sub-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn open(tag: &str) -> (DB, PathBuf) {
    let dir = tmp_dir(tag);
    let mut o = Options::new(&dir);
    // 订阅语义与 fsync 无关，关掉只影响耗时。
    o.sync_writes = false;
    let db = DB::open(o).expect("open");
    (db, dir)
}

/// 顺序写 10 万条：收到的 key 序列必须与写入序列逐条一致（含 delete 与 value）。
#[test]
fn events_are_ordered_and_complete() {
    let (db, dir) = open("ordered");
    let sub = db.subscribe(200_000, true);

    const N: usize = 100_000;
    for i in 0..N {
        let k = format!("k{i:07}");
        if i % 3 == 0 {
            db.put(k.as_bytes(), b"").unwrap();
        } else if i % 3 == 1 {
            db.put(k.as_bytes(), k.as_bytes()).unwrap();
        } else {
            db.delete(k.as_bytes()).unwrap();
        }
    }

    let mut got = Vec::with_capacity(N);
    let deadline = Instant::now() + Duration::from_secs(30);
    while got.len() < N {
        let batch = sub
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_else(|| panic!("只收到 {} / {} 条", got.len(), N));
        got.extend(
            batch
                .changes
                .iter()
                .map(|c| (c.key.clone(), c.kind, c.value.clone())),
        );
        assert!(Instant::now() < deadline, "30s 内没收敛");
    }

    for (i, (key, kind, value)) in got.iter().enumerate() {
        assert_eq!(key, format!("k{i:07}").as_bytes(), "第 {i} 条 key 不匹配");
        match i % 3 {
            0 => {
                assert_eq!(*kind, ChangeKind::Put);
                assert_eq!(value.as_deref(), Some(&b""[..]));
            }
            1 => {
                assert_eq!(*kind, ChangeKind::Put);
                assert_eq!(value.as_deref(), Some(format!("k{i:07}").as_bytes()));
            }
            _ => {
                assert_eq!(*kind, ChangeKind::Delete);
                assert_eq!(*value, None);
            }
        }
    }
    assert_eq!(sub.dropped_events(), 0, "队列足够大时不应丢");
    drop(sub);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// 队列满：丢**最旧**，`dropped_events` 记的是批次数。
#[test]
fn overflow_drops_oldest_and_counts_batches() {
    let (db, dir) = open("overflow");
    let sub = db.subscribe(16, false);

    for i in 0..100 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }

    let mut keys = Vec::new();
    let mut dropped_seen = 0u64;
    while let Some(b) = sub.try_recv() {
        dropped_seen = sub.dropped_events();
        keys.extend(b.changes.iter().map(|c| c.key.clone()));
    }
    assert_eq!(keys.len(), 16, "容量 16 应留下 16 批");
    assert_eq!(keys.first().unwrap(), b"k084", "应丢最旧的 84 批");
    assert_eq!(keys.last().unwrap(), b"k099");
    assert_eq!(dropped_seen, 84);
    // include_values = false：队列里不带值。
    drop(sub);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// 注销之后不再产生事件；重新订阅只收新写。
#[test]
fn drop_unsubscribes() {
    let (db, dir) = open("unsub");
    let first = db.subscribe(8, true);
    db.put(b"a", b"1").unwrap();
    assert!(first.try_recv().is_some());

    drop(first);
    db.put(b"b", b"2").unwrap();

    let second = db.subscribe(8, true);
    db.put(b"c", b"3").unwrap();
    let batch = second.recv_timeout(Duration::from_secs(5)).expect("应收到");
    assert_eq!(batch.changes.len(), 1);
    assert_eq!(batch.changes[0].key, b"c");
    assert!(second.try_recv().is_none(), "注销前的写不应被新订阅看到");

    drop(second);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// `close` 之后 `recv_timeout` 立即返回 None（不会挂住投递线程）。
#[test]
fn close_wakes_waiters() {
    let (db, dir) = open("close");
    let sub = db.subscribe(8, true);
    let waiter = {
        let sub = Arc::new(sub);
        let inner = Arc::clone(&sub);
        let h = std::thread::spawn(move || {
            let t0 = Instant::now();
            let got = inner.recv_timeout(Duration::from_secs(30));
            (got.is_none(), t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(100));
        sub.close();
        h.join().unwrap()
    };
    let (none, elapsed) = waiter;
    assert!(none, "close 后应返回 None");
    assert!(
        elapsed < Duration::from_secs(5),
        "close 应立刻唤醒：{elapsed:?}"
    );
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// 慢消费者不能拖慢写：写 2 万条时消费者故意不取，写耗时不因订阅而爆炸。
#[test]
fn slow_consumer_does_not_block_writer() {
    let (db, dir) = open("slow");
    let sub = db.subscribe(4, false); // 故意极小
    let t0 = Instant::now();
    for i in 0..20_000 {
        db.put(format!("k{i:06}").as_bytes(), b"v").unwrap();
    }
    let elapsed = t0.elapsed();
    assert!(elapsed < Duration::from_secs(20), "写被拖慢了：{elapsed:?}");
    assert!(sub.dropped_events() > 0, "小队列 + 不消费必然丢");
    drop(sub);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
