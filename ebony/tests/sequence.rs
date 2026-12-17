//! M4 自增序列的验收用例。
//!
//! 序列 = 保留前缀 `\x00ebony/seq/<name>` 下的普通 key，因此重点验证：
//! 号段推进正确、跨重启持久、命名空间内互不干扰、保留前缀拒写。

use ebony::{Options, WriteBatch, DB};

mod common;
use common::TempDir;

fn open(dir: &std::path::Path) -> DB {
    let mut o = Options::new(dir);
    o.sync_writes = false;
    DB::open(o).expect("open")
}

#[test]
fn next_starts_at_one_and_honors_step() {
    let dir_td = TempDir::new("step");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);

    assert_eq!(db.get_sequence(b"order").unwrap(), 0, "未使用时应为 0");
    assert_eq!(db.next_sequence(b"order", 1).unwrap(), 1);
    assert_eq!(db.next_sequence(b"order", 1).unwrap(), 2);
    assert_eq!(db.next_sequence(b"order", 10).unwrap(), 12);
    assert_eq!(db.get_sequence(b"order").unwrap(), 12);

    // step=0 只读不写。
    assert_eq!(db.next_sequence(b"order", 0).unwrap(), 12);
    assert_eq!(db.get_sequence(b"order").unwrap(), 12);

    // 不同名字互不影响。
    assert_eq!(db.next_sequence(b"user", 1).unwrap(), 1);

    // set 直接覆盖。
    db.set_sequence(b"order", 1_000).unwrap();
    assert_eq!(db.next_sequence(b"order", 1).unwrap(), 1_001);
}

#[test]
fn sequence_survives_reopen_and_flush() {
    let dir_td = TempDir::new("persist");
    let dir = dir_td.path().to_path_buf();
    {
        let db = open(&dir);
        for _ in 0..3 {
            db.next_sequence(b"invoice", 1).unwrap();
        }
        db.flush().expect("flush");
    }
    let db = open(&dir);
    assert_eq!(db.get_sequence(b"invoice").unwrap(), 3, "flush 后必须持久");
    assert_eq!(db.next_sequence(b"invoice", 1).unwrap(), 4);

    // 写满到 WAL 里（不 flush），重开后也应通过 WAL 恢复。
    db.next_sequence(b"invoice", 5).unwrap();
    drop(db);
    let db = open(&dir);
    assert_eq!(
        db.get_sequence(b"invoice").unwrap(),
        9,
        "WAL 恢复后号码不能回退"
    );
}

#[test]
fn empty_name_is_rejected() {
    let dir_td = TempDir::new("empty");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    assert!(db.next_sequence(b"", 1).is_err());
    assert!(db.get_sequence(b"").is_err());
    assert!(db.set_sequence(b"", 1).is_err());
}

#[test]
fn reserved_first_byte_is_rejected_on_write() {
    let dir_td = TempDir::new("reserved");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);

    for key in [&b"\x00abc"[..], &b"\x01abc"[..]] {
        assert!(db.put(key, b"v").is_err(), "put({key:?}) 应拒绝保留前缀");
        assert!(db.delete(key).is_err(), "delete({key:?}) 应拒绝保留前缀");
        assert!(db
            .put_with_ttl(key, b"v", std::time::Duration::from_secs(1))
            .is_err());

        let mut b = WriteBatch::new();
        b.put(key, b"v");
        assert!(db.write_batch(&b).is_err(), "批量写也必须拒绝");
        assert!(db.write(&[(key.to_vec(), Some(b"v".to_vec()))]).is_err());
    }

    // 首字节不是保留值的 key 正常。
    db.put(b"\x02ok", b"v").unwrap();
    db.put(b"plain", b"v").unwrap();
    // 空 key 不在禁止范围（是否允许由既有校验决定）。
    assert_eq!(db.get(b"\x00abc").unwrap(), None);
}

#[test]
fn namespace_scoped_sequences_are_independent() {
    let dir_td = TempDir::new("nseq");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);

    let a = db.namespace(b"a").unwrap();
    let b = db.namespace(b"b").unwrap();
    assert_eq!(a.next_sequence(b"id", 1).unwrap(), 1);
    assert_eq!(a.next_sequence(b"id", 1).unwrap(), 2);
    assert_eq!(
        b.next_sequence(b"id", 1).unwrap(),
        1,
        "不同命名空间互不干扰"
    );
    assert_eq!(
        db.next_sequence(b"id", 1).unwrap(),
        1,
        "根命名空间也不受影响"
    );

    // 底层落在保留前缀下：原始范围扫描能看到（引擎不做透明过滤），
    // 但用户无法用普通 put 造出这类 key。5 = 3 个序列 + 2 个命名空间元数据。
    let rows = db.scan_range(&[], &[0xFF; 4]).unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|(k, _)| k[0] == 0x00));
    assert_eq!(
        rows.iter()
            .filter(|(k, _)| k.starts_with(b"\x00ebony/seq/"))
            .count(),
        3
    );
}
