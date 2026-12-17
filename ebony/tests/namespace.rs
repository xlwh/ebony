//! M4 一层前缀命名空间的验收用例。

use ebony::db::KeyValue;
use ebony::{Options, DB};

mod common;
use common::TempDir;

fn open(dir: &std::path::Path) -> DB {
    let mut o = Options::new(dir);
    o.sync_writes = false;
    DB::open(o).expect("open")
}

#[test]
fn namespaces_isolate_keys() {
    let dir_td = TempDir::new("iso");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    let a = db.namespace(b"tenant-a").unwrap();
    let b = db.namespace(b"tenant-b").unwrap();

    a.put(b"k", b"a-value").unwrap();
    b.put(b"k", b"b-value").unwrap();
    db.put(b"k", b"root-value").unwrap();

    assert_eq!(a.get(b"k").unwrap().as_deref(), Some(&b"a-value"[..]));
    assert_eq!(b.get(b"k").unwrap().as_deref(), Some(&b"b-value"[..]));
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"root-value"[..]));

    a.delete(b"k").unwrap();
    assert_eq!(a.get(b"k").unwrap(), None);
    assert_eq!(
        b.get(b"k").unwrap().as_deref(),
        Some(&b"b-value"[..]),
        "删 a 不影响 b"
    );

    // 命名空间同名重复打开是幂等的。
    let a2 = db.namespace(b"tenant-a").unwrap();
    assert!(a2.exists().unwrap());
}

#[test]
fn prefix_does_not_collide_across_names() {
    // [0x01][len][name] 方案下，"ab"+"c" 与 "a"+"bc" 不冲突。
    let dir_td = TempDir::new("collide");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    let ab = db.namespace(b"ab").unwrap();
    let a = db.namespace(b"a").unwrap();

    ab.put(b"c", b"from-ab").unwrap();
    a.put(b"bc", b"from-a").unwrap();

    assert_eq!(ab.get(b"c").unwrap().as_deref(), Some(&b"from-ab"[..]));
    assert_eq!(a.get(b"bc").unwrap().as_deref(), Some(&b"from-a"[..]));
    assert_eq!(
        ab.scan().unwrap(),
        vec![(b"c".to_vec(), b"from-ab".to_vec())]
    );
    assert_eq!(
        a.scan().unwrap(),
        vec![(b"bc".to_vec(), b"from-a".to_vec())]
    );
}

#[test]
fn scan_strips_prefix_and_orders_by_user_key() {
    let dir_td = TempDir::new("scan");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    let ns = db.namespace(b"orders").unwrap();
    for k in [b"c".as_slice(), b"a", b"d", b"b"] {
        ns.put(k, b"v").unwrap();
    }
    // 前缀外的数据不应进入命名空间扫描。
    db.put(b"zzz", b"outside").unwrap();
    let other = db.namespace(b"orders2").unwrap();
    other.put(b"zzz", b"outside2").unwrap();

    let all: Vec<Vec<u8>> = ns.scan().unwrap().into_iter().map(|(k, _)| k).collect();
    assert_eq!(
        all,
        vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec(), b"d".to_vec()]
    );

    let range: Vec<KeyValue> = ns.scan_range(b"b", b"d").unwrap();
    assert_eq!(
        range.into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
        vec![b"b".to_vec(), b"c".to_vec()]
    );
}

#[test]
fn exists_and_list() {
    let dir_td = TempDir::new("list");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    assert!(!db.namespace_exists(b"n1").unwrap());
    assert!(db.list_namespaces().unwrap().is_empty());
    // 注意：root 写入的 key 不会出现在 list 里。

    db.namespace(b"n2").unwrap();
    db.namespace(b"n1").unwrap();
    assert!(db.namespace_exists(b"n1").unwrap());
    assert_eq!(
        db.list_namespaces().unwrap(),
        vec![b"n1".to_vec(), b"n2".to_vec()],
        "按字节序返回"
    );
}

#[test]
fn drop_removes_data_and_metadata() {
    let dir_td = TempDir::new("drop");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    let ns = db.namespace(b"tmp").unwrap();
    for i in 0..500 {
        ns.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
    }
    db.flush().expect("flush");
    db.put(b"keep", b"1").unwrap();

    let out = ns.drop().unwrap();
    assert!(
        out.files_removed + out.files_rewritten > 0,
        "应命中已落盘的 SST"
    );
    assert!(!ns.exists().unwrap(), "元数据必须一起删掉");
    assert!(ns.scan().unwrap().is_empty());
    assert_eq!(db.get(b"keep").unwrap().as_deref(), Some(&b"1"[..]));

    // drop 之后重新 open 等于重建空命名空间。
    let ns2 = db.namespace(b"tmp").unwrap();
    assert!(ns2.exists().unwrap());
    assert!(ns2.scan().unwrap().is_empty());
}

#[test]
fn namespace_survives_reopen() {
    let dir_td = TempDir::new("reopen");
    let dir = dir_td.path().to_path_buf();
    {
        let db = open(&dir);
        let ns = db.namespace(b"persist").unwrap();
        ns.put(b"k", b"v").unwrap();
        db.flush().expect("flush");
    }
    let db = open(&dir);
    assert!(db.namespace_exists(b"persist").unwrap());
    let ns = db.namespace(b"persist").unwrap();
    assert_eq!(ns.get(b"k").unwrap().as_deref(), Some(&b"v"[..]));
    assert_eq!(db.list_namespaces().unwrap(), vec![b"persist".to_vec()]);
}

#[test]
fn bad_names_are_rejected() {
    let dir_td = TempDir::new("bad");
    let dir = dir_td.path().to_path_buf();
    let db = open(&dir);
    assert!(db.namespace(b"").is_err(), "空名字");
    assert!(db.namespace(&vec![b'x'; 256]).is_err(), "超过 255 字节");
    assert!(db.namespace(&vec![b'x'; 255]).is_ok(), "255 字节是上限内");
}
