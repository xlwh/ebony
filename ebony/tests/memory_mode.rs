//! M6 内存模式（MemIo）的验收用例。
//!
//! 三条验收标准来自计划：
//! 1. **不落盘**：跑完整的读写/flush/compaction 后，真实文件系统上没有产物；
//! 2. **同一套用例换 backend 也能过**：同一段逻辑分别跑磁盘与内存；
//! 3. **可以备份到磁盘**：内存库备份出来的目录能被普通磁盘库打开。

use ebony::{Options, DB};
use std::path::{Path, PathBuf};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ebony-mem-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn open_mem(dir: &Path) -> DB {
    let mut o = Options::new(dir);
    o.in_memory = true;
    o.sync_writes = false;
    DB::open(o).expect("open mem")
}

fn open_disk(dir: &Path) -> DB {
    let mut o = Options::new(dir);
    o.sync_writes = false;
    DB::open(o).expect("open disk")
}

/// 同一套操作，分别跑磁盘与内存：结果必须完全一致。
fn exercise(db: &DB) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.put(b"a", b"1").expect("put a");
    db.put(b"b", b"2").expect("put b");
    db.write(&[
        (b"c".to_vec(), Some(b"3".to_vec())),
        (b"d".to_vec(), Some(b"4".to_vec())),
    ])
    .expect("batch");
    db.delete(b"b").expect("delete b");

    // 序列 + 命名空间 + TTL 都走同一条写路径，内存后端不能有特权分支。
    assert_eq!(db.next_sequence(b"orders", 1).expect("seq"), 1);
    assert_eq!(db.next_sequence(b"orders", 1).expect("seq"), 2);
    let ns = db.namespace(b"tenant").expect("ns");
    ns.put(b"k", b"v").expect("ns put");
    db.put_with_ttl(b"ttl", b"x", std::time::Duration::from_secs(3600))
        .expect("ttl put");

    let mut out: Vec<(Vec<u8>, Vec<u8>)> = db
        .scan_range(b"a", b"e")
        .expect("scan")
        .into_iter()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();
    out.sort();
    out
}

#[test]
fn same_workload_on_both_backends() {
    let disk_dir = tmp("disk");
    std::fs::create_dir_all(&disk_dir).unwrap();
    let disk = open_disk(&disk_dir);
    let on_disk = exercise(&disk);
    drop(disk);

    let mem = open_mem(&tmp("mem"));
    let in_mem = exercise(&mem);

    assert_eq!(on_disk, in_mem, "同一套操作的可见结果必须一致");
    assert_eq!(in_mem.len(), 3, "a / c / d 可见（b 已删，ttl 在区间外）");
}

#[test]
fn nothing_touches_the_real_filesystem() {
    // 目录**不预先创建**：内存模式不该建它（否则就是"碰了真实文件系统"）。
    let dir = tmp("nofs");
    {
        let db = open_mem(&dir);
        for i in 0..2_000 {
            db.put(format!("k{i:05}").as_bytes(), &vec![b'v'; 512])
                .expect("put");
        }
        db.flush().expect("flush");
        db.compact_range(b"k00000", b"k02000").expect("compact");
        db.flush().expect("flush again");
        assert_eq!(
            db.get(b"k00001").unwrap().as_deref(),
            Some(&[b'v'; 512][..])
        );
    }
    assert!(!dir.exists(), "内存模式不得创建目录：{}", dir.display());

    // 显式给一个**已存在**的真实目录做前缀，也不应往里写任何东西。
    let real = tmp("real");
    std::fs::create_dir_all(&real).unwrap();
    {
        let db = open_mem(&real);
        db.put(b"k", b"v").expect("put");
        db.flush().expect("flush");
        assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v"[..]));
    }
    let leftovers: Vec<String> = std::fs::read_dir(&real)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftovers.is_empty(),
        "真实目录里不该有任何文件（包括 LOCK）：{leftovers:?}"
    );
}

#[test]
fn reopen_starts_empty() {
    let dir = tmp("reopen");
    {
        let db = open_mem(&dir);
        db.put(b"k", b"v").expect("put");
        db.flush().expect("flush");
    }
    // 内存模式的 `dir` 只是文件名前缀；底层 MemIo 随句柄销毁，所以重开是空库。
    let db = open_mem(&dir);
    assert_eq!(db.get(b"k").unwrap(), None, "内存库不跨句柄持久化");
}

#[test]
fn backup_to_disk_then_open_normally() {
    let mem = open_mem(&tmp("src"));
    for i in 0..1_500 {
        mem.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
            .expect("put");
    }
    mem.flush().expect("flush");

    let dst = tmp("backup-dst");
    let report = mem.backup_to(&dst).expect("backup");
    assert!(report.files > 0 && report.bytes_copied > 0, "{report:?}");

    // 备份产物是**真实**目录，普通磁盘库能直接打开。
    let backup_dir = dst.join(format!("ebony-{}", report.seqno));
    assert!(
        backup_dir.is_dir(),
        "备份目录不存在：{}",
        backup_dir.display()
    );
    let disk = open_disk(&backup_dir);
    assert_eq!(
        disk.get(b"k00042").unwrap().as_deref(),
        Some(&b"v42"[..]),
        "备份出来的库内容必须一致"
    );
    assert_eq!(disk.get(b"k01499").unwrap().as_deref(), Some(&b"v1499"[..]));
}

#[test]
fn stream_backup_from_memory_then_restore() {
    let mem = open_mem(&tmp("stream-src"));
    for i in 0..300 {
        mem.put(format!("s{i:03}").as_bytes(), b"v").expect("put");
    }
    mem.flush().expect("flush");

    let mut buf: Vec<u8> = Vec::new();
    let report = mem.backup_to_writer(&mut buf).expect("stream backup");
    assert!(report.files > 0);

    let dst = tmp("stream-dst");
    let restored = DB::restore_from_reader(&mut buf.as_slice(), &dst).expect("restore");
    assert!(restored.files > 0);

    let disk = open_disk(&dst);
    assert_eq!(disk.get(b"s299").unwrap().as_deref(), Some(&b"v"[..]));
    assert_eq!(disk.scan_range(b"s", b"t").unwrap().len(), 300);
}

#[test]
fn read_only_memory_open_fails_instead_of_silently_empty() {
    // 内存库没有历史数据，只读打开必须报错（而不是给一个空库）。
    let mut o = Options::new(tmp("ro"));
    o.in_memory = true;
    o.read_only = true;
    assert!(DB::open(o).is_err(), "只读打开空的内存库应报错");
}

#[test]
fn concurrent_writers_share_one_engine() {
    // 内存后端同样要满足多线程并发写（内部 RwLock）。
    let db = std::sync::Arc::new(open_mem(&tmp("conc")));
    let mut hs = Vec::new();
    for t in 0..4 {
        let db = std::sync::Arc::clone(&db);
        hs.push(std::thread::spawn(move || {
            for i in 0..200 {
                db.put(format!("t{t}-{i:03}").as_bytes(), b"v").unwrap();
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    db.flush().expect("flush");
    assert_eq!(db.scan_range(b"t", b"u").unwrap().len(), 800);
}
