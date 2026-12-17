//! M3 反向遍历 / seek 的验收用例。
//!
//! 四条主线：
//!
//! 1. 反向结果 == 正向结果的逆序（随机区间，覆盖 memtable + SST 混合）；
//! 2. 反向游标分批 == 一次性结果（批间 flush/compaction 不丢不重）；
//! 3. `seek` 的前向/反向语义；
//! 4. TTL 过期与墓碑在反向路径上同样不出现。

use ebony::{Options, DB};

mod common;
use common::TempDir;

fn key_of(i: usize) -> Vec<u8> {
    format!("key-{:06}", i).into_bytes()
}

fn val_of(i: usize) -> Vec<u8> {
    vec![b'v'; 20 + (i % 13)]
}

fn open(dir: &std::path::Path, buffer: usize) -> DB {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = buffer;
    o.compaction_enabled = false;
    // 正确性用例不关心掉电语义：关掉每写一次 fdatasync（否则测试时间被 fsync 支配）。
    o.sync_writes = false;
    DB::open(o).expect("open")
}

/// 写入 `n` 个键，并在中途 flush 两次 ⇒ 数据同时分布在 SST 与 memtable 里。
fn fill(db: &DB, n: usize) {
    for i in 0..n {
        db.put(&key_of(i), &val_of(i)).expect("put");
        if i == n / 3 || i == (2 * n) / 3 {
            db.flush().expect("flush");
        }
    }
}

#[test]
fn reverse_mirrors_forward_on_random_ranges() {
    let dir_td = TempDir::new("mirror");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 1 << 20);
    fill(&db, 3_000);

    let mut seed = 0x5EED_u64;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..80 {
        let a = (rand() % 3_000) as usize;
        let b = (rand() % 3_000) as usize;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let lo_k = key_of(lo);
        let hi_k = key_of(hi);

        let fwd = db.scan_range(&lo_k, &hi_k).expect("fwd");
        let mut rev = db.scan_range_rev(&lo_k, &hi_k).expect("rev");
        rev.reverse();
        assert_eq!(fwd, rev, "区间 [{lo},{hi}) 正反向不一致");
    }
}

#[test]
fn reverse_cursor_paging_matches_full_result() {
    let dir_td = TempDir::new("paging");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 64 << 10);
    fill(&db, 3_000);
    // 再删掉一批，验证墓碑在反向路径上生效。
    for i in (0..3_000).step_by(7) {
        db.delete(&key_of(i)).expect("delete");
    }
    db.flush().expect("flush");

    let full = db.scan_range_rev(&key_of(0), &key_of(3_000)).expect("full");
    let expected: Vec<Vec<u8>> = full.iter().map(|(k, _)| k.clone()).collect();

    for batch in [1usize, 7, 100, 1_000] {
        let mut c = db.scan_cursor_rev(&key_of(0), &key_of(3_000));
        let mut got = Vec::new();
        loop {
            let rows = c.next_batch(batch).expect("batch");
            if rows.is_empty() {
                break;
            }
            assert!(rows.len() <= batch);
            for (k, _) in rows {
                got.push(k);
            }
        }
        assert_eq!(got, expected, "batch={batch} 反向分批结果不一致");
        assert!(c.is_done());
    }
}

#[test]
fn reverse_cursor_survives_flush_between_batches() {
    let dir_td = TempDir::new("flush");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 64 << 10);
    fill(&db, 1_200);
    db.flush().expect("flush");
    for i in 0..300 {
        db.put(&key_of(10_000 + i), &val_of(i)).expect("put");
    }

    let all: Vec<Vec<u8>> = db
        .scan_range_rev(&[], &[0xFF; 8])
        .expect("rev")
        .into_iter()
        .map(|(k, _)| k)
        .collect();

    let mut c = db.scan_cursor_rev_all();
    let mut got = Vec::new();
    let mut n = 0;
    loop {
        let rows = c.next_batch(37).expect("batch");
        if rows.is_empty() {
            break;
        }
        got.extend(rows.into_iter().map(|(k, _)| k));
        n += 1;
        if n == 5 {
            // 批间写 + flush + compaction：游标视图不能因此丢行或重复。
            for i in 0..200 {
                db.put(&key_of(20_000 + i), &val_of(i)).expect("put2");
            }
            db.flush().expect("flush");
            db.compact_range(&[], &[0xFF; 8]).expect("compact");
        }
    }
    assert_eq!(got, all, "批间 flush 后反向游标结果漂移");
}

#[test]
fn seek_repositions_both_directions() {
    let dir_td = TempDir::new("seek");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 1 << 20);
    fill(&db, 1_000);
    db.flush().expect("flush");

    // 正向：第一个 >= seek 的键。
    let mut c = db.scan_cursor(&key_of(0), &key_of(1_000));
    let rows = c.next_batch(10).expect("batch");
    assert_eq!(rows[0].0, key_of(0));
    c.seek(&key_of(500));
    let rows = c.next_batch(3).expect("batch");
    assert_eq!(rows[0].0, key_of(500), "正向 seek 不精确");
    assert_eq!(rows[1].0, key_of(501));

    // 正向 seek 超出上界 ⇒ 立即扫完。
    c.seek(&key_of(2_000));
    assert!(c.next_batch(10).expect("batch").is_empty());

    // seek 不能把游标带出创建时的区间。
    c.seek(&[]);
    let rows = c.next_batch(1).expect("batch");
    assert_eq!(rows[0].0, key_of(0));

    // 反向：最后一个 < seek 的键。
    let mut r = db.scan_cursor_rev(&key_of(0), &key_of(1_000));
    let rows = r.next_batch(5).expect("batch");
    assert_eq!(rows[0].0, key_of(999));
    assert_eq!(rows[4].0, key_of(995));
    r.seek(&key_of(500));
    let rows = r.next_batch(2).expect("batch");
    assert_eq!(rows[0].0, key_of(499), "反向 seek 不精确");
    assert_eq!(rows[1].0, key_of(498));

    // 反向 seek 到区间下界之下 ⇒ 立即扫完。
    r.seek(&key_of(0));
    assert!(r.next_batch(10).expect("batch").is_empty());
}

#[test]
fn expired_entries_are_hidden_in_reverse_too() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    let dir_td = TempDir::new("ttl");
    let dir = dir_td.path().to_path_buf();
    let clock = Arc::new(AtomicU64::new(1_000));
    let c = clock.clone();
    let mut o = Options::new(&dir);
    o.clock = Some(ebony::Clock(Arc::new(move || c.load(Ordering::SeqCst))));
    o.sync_writes = false;
    let db = DB::open(o).expect("open");

    db.put(&key_of(1), &val_of(1)).expect("put");
    db.put_with_ttl(
        &key_of(2),
        &val_of(2),
        std::time::Duration::from_millis(100),
    )
    .expect("ttl");
    db.put(&key_of(3), &val_of(3)).expect("put");
    db.flush().expect("flush");

    clock.store(1_200, Ordering::SeqCst);

    let keys: Vec<Vec<u8>> = db
        .scan_range_rev(&key_of(0), &key_of(9))
        .expect("rev")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys, vec![key_of(3), key_of(1)], "过期键不应出现在反向结果");
}

#[test]
fn empty_ranges_and_missing_bounds() {
    let dir_td = TempDir::new("ttl");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 1 << 20);
    assert!(db.scan_range_rev(&[], &[0xFF; 4]).expect("rev").is_empty());

    db.put(b"a", b"1").expect("put");
    db.put(b"c", b"3").expect("put");
    // [b, b) 空区间
    assert!(db.scan_range_rev(b"b", b"b").expect("rev").is_empty());
    // [a, c) 只含 a
    let rows = db.scan_range_rev(b"a", b"c").expect("rev");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, b"a");
    // 全库反向含 2 条且降序
    let rows = db.scan_range_rev(&[], &[0xFF; 4]).expect("rev");
    assert_eq!(
        rows.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
        vec![b"c".to_vec(), b"a".to_vec()]
    );
}

#[test]
fn delete_then_reinsert_is_visible_in_reverse() {
    let dir_td = TempDir::new("empty");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir, 1 << 20);
    db.put(b"k", b"old").expect("put");
    db.flush().expect("flush");
    db.delete(b"k").expect("del");
    db.put(b"k", b"new").expect("put");

    let rows = db.scan_range_rev(b"k", b"l").expect("rev");
    assert_eq!(rows, vec![(b"k".to_vec(), b"new".to_vec())]);
}
