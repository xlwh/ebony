//! 范围/前缀删除（M1a / DD-096）。
//!
//! 关键契约：
//! 1. `drop_range` 真的删数据（不是墓碑）：区间外的键完好，区间内的键在**所有层**
//!    都消失（不会因为下层旧版本复活）；
//! 2. 未 flush 的 memtable 数据也会被删（内部先 flush 再重写）；
//! 3. 单次涉及字节超过上限 → `Error::Stalled`（可重试 / 分批）；
//! 4. 只读库 → `Error::ReadOnly`；
//! 5. 区间写反 → 空操作。

use ebony::{Error, Options, DB};

mod common;
use common::TempDir;

fn sst_bytes(db: &DB) -> u64 {
    db.stats().sst_bytes
}

#[test]
fn drop_range_removes_only_the_range() {
    let d_td = TempDir::new("basic");
    let d = d_td.path().to_path_buf();
    let db = DB::open(Options::new(&d)).unwrap();
    for i in 0..100u32 {
        db.put(format!("k{i:03}").as_bytes(), &[b'v'; 64]).unwrap();
    }
    db.flush().unwrap();
    // 再写一轮（覆盖部分键）并 flush，制造多层版本。
    for i in 0..100u32 {
        db.put(format!("k{i:03}").as_bytes(), b"new").unwrap();
    }
    db.flush().unwrap();

    let before = sst_bytes(&db);
    // 删 [k020, k060)：含全部旧版本。
    let out = db.drop_range(b"k020", b"k060").unwrap();
    assert!(
        out.files_removed + out.files_rewritten > 0,
        "应至少动过一个 SST：{out:?}"
    );

    for i in 0..100u32 {
        let k = format!("k{i:03}");
        let v = db.get(k.as_bytes()).unwrap();
        if (20..60).contains(&i) {
            assert!(v.is_none(), "{k} 在删除区间内，必须查不到");
        } else {
            assert_eq!(
                v.as_deref(),
                Some(&b"new"[..]),
                "{k} 在区间外，必须保留最新值"
            );
        }
    }
    assert!(sst_bytes(&db) < before, "物理删除后 sst_bytes 应下降");

    // 重开：删除必须是持久的。
    drop(db);
    let db = DB::open(Options::new(&d)).unwrap();
    assert!(db.get(b"k030").unwrap().is_none(), "删除必须落盘");
    assert_eq!(db.get(b"k000").unwrap().as_deref(), Some(&b"new"[..]));

    // 区间内的键重新写入应该能查到（墓碑没有残留）。
    db.put(b"k030", b"revived").unwrap();
    assert_eq!(db.get(b"k030").unwrap().as_deref(), Some(&b"revived"[..]));
}

/// 整文件落在删除区间内时必须**只摘 manifest、不重写**（本轮优化⑦）。
///
/// 旧实现把这类文件也读出来逐键过滤再写回，删 10 万个 4KB 键等于白读白写数百 MB。
#[test]
fn drop_range_deletes_whole_files_without_rewrite() {
    let d_td = TempDir::new("whole-file");
    let d = d_td.path().to_path_buf();
    let db = DB::open(Options::new(&d)).unwrap();
    // 三段 key 各占一个 L0 文件，中间那段整个落在删除区间里。
    for i in 0..64u32 {
        db.put(format!("a{i:03}").as_bytes(), b"va").unwrap();
    }
    db.flush().unwrap();
    for i in 0..64u32 {
        db.put(format!("m{i:03}").as_bytes(), b"vm").unwrap();
    }
    db.flush().unwrap();
    for i in 0..64u32 {
        db.put(format!("z{i:03}").as_bytes(), b"vz").unwrap();
    }
    db.flush().unwrap();

    let out = db.drop_range(b"m", b"n").unwrap();
    assert_eq!(out.files_rewritten, 0, "整文件覆盖不应重写：{out:?}");
    assert_eq!(
        out.bytes_rewritten, 0,
        "整文件覆盖不应产生重写字节：{out:?}"
    );
    assert!(out.files_removed >= 1, "应至少摘掉一个整文件：{out:?}");

    for i in 0..64u32 {
        assert!(db.get(format!("m{i:03}").as_bytes()).unwrap().is_none());
        assert_eq!(
            db.get(format!("a{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"va"[..])
        );
        assert_eq!(
            db.get(format!("z{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"vz"[..])
        );
    }
}

#[test]
fn drop_range_covers_unflushed_memtable() {
    let d_td = TempDir::new("mem");
    let d = d_td.path().to_path_buf();
    let db = DB::open(Options::new(&d)).unwrap();
    db.put(b"a1", b"1").unwrap();
    db.put(b"a2", b"2").unwrap();
    db.put(b"b1", b"1").unwrap();

    let out = db.drop_range(b"a", b"b").unwrap();
    assert_eq!(out.memtable_entries_dropped, 2);
    assert!(db.get(b"a1").unwrap().is_none());
    assert!(db.get(b"a2").unwrap().is_none());
    assert_eq!(db.get(b"b1").unwrap().as_deref(), Some(&b"1"[..]));
}

#[test]
fn drop_prefix_handles_0xff_and_empty() {
    let d_td = TempDir::new("prefix");
    let d = d_td.path().to_path_buf();
    let db = DB::open(Options::new(&d)).unwrap();
    db.put(b"a\xff1", b"1").unwrap();
    db.put(b"a\xff2", b"2").unwrap();
    db.put(b"b1", b"1").unwrap();

    let out = db.drop_prefix(b"a\xff").unwrap();
    assert!(out.memtable_entries_dropped >= 2);
    assert!(db.get(b"a\xff1").unwrap().is_none());
    assert!(db.get(b"a\xff2").unwrap().is_none());
    assert_eq!(db.get(b"b1").unwrap().as_deref(), Some(&b"1"[..]));

    // 空前缀 = 清空整库（文件结构保留）。
    db.drop_prefix(b"").unwrap();
    let (rows, _) = db
        .scan_page_with(&db.scan_snapshot(), None, None, None, 1000)
        .unwrap();
    assert_eq!(rows.len(), 0, "空前缀应清空整库");
}

#[test]
fn drop_range_rejects_huge_range_and_empty_range() {
    let d_td = TempDir::new("limits");
    let d = d_td.path().to_path_buf();
    let mut opts = Options::new(&d);
    opts.drop_range_max_bytes = 1024;
    let db = DB::open(opts).unwrap();
    for i in 0..200u32 {
        db.put(format!("k{i:03}").as_bytes(), &[b'x'; 128]).unwrap();
    }
    db.flush().unwrap();

    match db.drop_range(b"", b"zzz") {
        Err(Error::Stalled(m)) => assert!(m.contains("drop_range_max_bytes"), "{m}"),
        other => panic!("应被上限拒绝，实际 {other:?}"),
    }
    // 被拒绝时不得删掉任何数据。
    assert_eq!(db.get(b"k000").unwrap().as_deref(), Some(&[b'x'; 128][..]));

    // 区间写反 = 空操作。
    let out = db.drop_range(b"z", b"a").unwrap();
    assert_eq!(out, Default::default());
    assert!(db.get(b"k000").unwrap().is_some());
}

#[test]
fn drop_range_on_read_only_library_is_rejected() {
    let d_td = TempDir::new("ro");
    let d = d_td.path().to_path_buf();
    {
        let db = DB::open(Options::new(&d)).unwrap();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }
    let mut opts = Options::new(&d);
    opts.read_only = true;
    let db = DB::open(opts).unwrap();
    match db.drop_range(b"a", b"b") {
        Err(Error::ReadOnly(_)) => {}
        other => panic!("只读库应拒绝 drop_range，实际 {other:?}"),
    }
    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(&b"1"[..]));
}
