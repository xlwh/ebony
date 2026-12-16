//! 只读打开（DD-093）：能读到已 ack 数据、写操作被拒、**目录字节不变**。

use ebony::{Error, Options, DB};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ebony-ro-test-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn open_ro(dir: &Path) -> DB {
    let mut o = Options::new(dir);
    o.read_only = true;
    DB::open(o).expect("只读打开应成功")
}

/// 目录指纹：文件名 → (长度, 修改时间)。
fn fingerprint(dir: &Path) -> BTreeMap<String, (u64, std::time::SystemTime)> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        out.insert(
            e.file_name().to_string_lossy().into_owned(),
            (m.len(), m.modified().unwrap()),
        );
    }
    out
}

#[test]
fn reads_acked_data_and_leaves_dir_untouched() {
    let d = tmp("untouched");

    // 写 200 条，**不 close**（不 flush）：数据只在 WAL 里，最能抓住
    // "只读库偷偷重放写盘 / 截断 WAL" 这类问题。
    {
        let db = DB::open(Options::new(&d)).unwrap();
        for i in 0..200u32 {
            db.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
        }
    }

    let before = fingerprint(&d);
    {
        let ro = open_ro(&d);
        for i in 0..200u32 {
            let v = ro
                .get(format!("k{i:04}").as_bytes())
                .unwrap()
                .unwrap_or_else(|| panic!("只读库应能读到已 ack 的 k{i:04}"));
            assert_eq!(v, b"v");
        }
        ro.close().unwrap();
    }
    let after = fingerprint(&d);
    assert_eq!(
        before, after,
        "只读打开不得改动目录内任何文件的长度或 mtime"
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn writes_and_maintenance_are_rejected_but_reads_still_work() {
    let d = tmp("readonly-ops");
    {
        let db = DB::open(Options::new(&d)).unwrap();
        db.put(b"a", b"1").unwrap();
        db.close().unwrap();
    }

    let ro = open_ro(&d);
    for (what, r) in [
        ("put", ro.put(b"b", b"2")),
        ("delete", ro.delete(b"a")),
        ("flush", ro.flush()),
        ("compact_range", ro.compact_range(b"a", b"z").map(|_| ())),
        ("gc_once", ro.gc_once().map(|_| ())),
    ] {
        match r {
            Err(Error::ReadOnly(_)) => {}
            other => panic!("{what} 在只读库上应返回 ReadOnly，实际 {other:?}"),
        }
    }
    // 拒绝写入之后库仍然可读（不是"一次性坏掉"）。
    assert_eq!(ro.get(b"a").unwrap().unwrap(), b"1");
    ro.close().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn readonly_open_of_missing_db_fails_with_io() {
    let d = tmp("readonly-missing");
    let mut o = Options::new(&d);
    o.read_only = true;
    let err = DB::open(o).expect_err("只读打开不存在的库应失败");
    assert_eq!(err.code().as_i32(), 1, "应归类为 IO：{err}");
    let _ = std::fs::remove_dir_all(&d);
}
