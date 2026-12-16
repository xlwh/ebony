//! P1 端到端验收：读写闭环 + WAL 恢复 + flush 到 L0。
//!
//! 这些用例直接对应实施计划 P1-7/P1-8/P1-9 的验收标准：
//!
//! - put/get/delete 语义正确，覆盖写取最新值，墓碑生效；
//! - 重启后数据从 WAL 恢复（未 flush）或从 SST 读取（已 flush）；
//! - 崩溃（掉电）后：**已 ack 的数据必须存活**，未 ack 的允许丢失，但库必须能打开；
//! - `scan` 返回按 key 升序的存活数据。

use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-db-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 测试用小 write_buffer，方便触发 flush
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o
}

#[test]
fn put_get_delete_roundtrip() {
    let d = TempDir::new("basic");
    let db = DB::open(opts(d.dir())).unwrap();

    db.put(b"a", b"1").unwrap();
    db.put(b"b", b"2").unwrap();
    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(&b"1"[..]));
    assert_eq!(db.get(b"b").unwrap().as_deref(), Some(&b"2"[..]));
    assert!(db.get(b"missing").unwrap().is_none());

    db.put(b"a", b"1-updated").unwrap();
    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(&b"1-updated"[..]));

    db.delete(b"b").unwrap();
    assert!(db.get(b"b").unwrap().is_none());

    db.close().unwrap();
}

#[test]
fn reopen_recovers_unflushed_writes_from_wal() {
    let d = TempDir::new("walrecover");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        for i in 0..100u32 {
            db.put(format!("k{i:04}").as_bytes(), format!("v{i}").as_bytes())
                .unwrap();
        }
        // 不 flush，直接 drop（模拟进程退出，WAL 已 fsync）
    }
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..100u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes()),
            "第 {i} 条应从 WAL 恢复"
        );
    }
    assert_eq!(db.l0_file_count(), 0, "未 flush 时不应有 L0 文件");
}

#[test]
fn flush_then_reopen_reads_from_sst() {
    let d = TempDir::new("flush");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        for i in 0..200u32 {
            db.put(format!("k{i:04}").as_bytes(), format!("v{i}").as_bytes())
                .unwrap();
        }
        db.flush().unwrap();
        assert_eq!(db.l0_file_count(), 1, "flush 后应有 1 个 L0 文件");
        // flush 之后新写入落在新 memtable
        db.put(b"after", b"flush").unwrap();
        assert_eq!(db.get(b"after").unwrap().as_deref(), Some(&b"flush"[..]));
    }

    let db = DB::open(opts(d.dir())).unwrap();
    assert_eq!(db.l0_file_count(), 1, "重启后应看到同一个 L0 文件");
    for i in 0..200u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes())
        );
    }
    // 新 WAL 里的那条也在
    assert_eq!(db.get(b"after").unwrap().as_deref(), Some(&b"flush"[..]));
}

#[test]
fn newest_wins_across_memtable_and_l0() {
    let d = TempDir::new("newest");
    let db = DB::open(opts(d.dir())).unwrap();
    db.put(b"k", b"v1").unwrap();
    db.flush().unwrap();
    db.put(b"k", b"v2").unwrap(); // 在 memtable 里
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v2"[..]));

    // 再 flush 一次 → 两个 L0 文件，新的那个必须优先
    db.put(b"k2", b"x").unwrap();
    db.flush().unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v2"[..]));
    assert_eq!(db.l0_file_count(), 2);

    // 重启后仍然是最新值
    drop(db);
    let db = DB::open(opts(d.dir())).unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v2"[..]));
}

#[test]
fn tombstone_survives_flush_and_reopen() {
    let d = TempDir::new("tomb");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        db.put(b"gone", b"v").unwrap();
        db.flush().unwrap();
        db.delete(b"gone").unwrap();
        db.flush().unwrap();
        assert!(db.get(b"gone").unwrap().is_none());
    }
    let db = DB::open(opts(d.dir())).unwrap();
    assert!(
        db.get(b"gone").unwrap().is_none(),
        "墓碑必须跨重启生效（上层 L0 覆盖下层）"
    );
}

#[test]
fn scan_returns_sorted_live_keys() {
    let d = TempDir::new("scan");
    let db = DB::open(opts(d.dir())).unwrap();
    for k in ["b", "a", "d", "c"] {
        db.put(k.as_bytes(), b"v").unwrap();
    }
    db.delete(b"c").unwrap();
    db.flush().unwrap();
    db.put(b"e", b"v2").unwrap();

    let rows = db.scan().unwrap();
    let keys: Vec<String> = rows
        .iter()
        .map(|(k, _)| String::from_utf8_lossy(k).to_string())
        .collect();
    assert_eq!(keys, vec!["a", "b", "d", "e"], "按 key 升序且排除墓碑");
}

#[test]
fn auto_flush_triggers_on_write_buffer() {
    let d = TempDir::new("autoflush");
    let mut o = opts(d.dir());
    o.write_buffer_bytes = 16 * 1024; // 最小合法值（>= 4 个 block），保证能触发
    o.sync_writes = false; // 加速
    let db = DB::open(o).unwrap();
    let value = vec![7u8; 512];
    for i in 0..200u32 {
        db.put(format!("k{i:04}").as_bytes(), &value).unwrap();
    }
    assert!(
        db.l0_file_count() >= 1,
        "写满 write_buffer 应自动 flush，实际 L0={}",
        db.l0_file_count()
    );
    // 数据仍然全部可读
    for i in 0..200u32 {
        assert!(db.get(format!("k{i:04}").as_bytes()).unwrap().is_some());
    }
}

#[test]
fn crash_after_ack_keeps_all_data() {
    let d = TempDir::new("crashack");
    let io = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    {
        // sync_writes = true → 每次 put 返回前 WAL 已 fsync
        let db = DB::open_with_io(opts(d.dir()), Arc::clone(&io) as Arc<dyn IoBackend>).unwrap();
        for i in 0..50u32 {
            db.put(format!("k{i:04}").as_bytes(), format!("v{i}").as_bytes())
                .unwrap();
        }
    }
    // 掉电：截断到最后一次成功 fsync 的长度
    io.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), Arc::clone(&io) as Arc<dyn IoBackend>).unwrap();
    for i in 0..50u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes()),
            "已 ack 的第 {i} 条必须存活"
        );
    }
}

#[test]
fn unacked_writes_may_be_lost_but_db_still_opens() {
    let d = TempDir::new("crashnoack");
    let io = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    {
        let mut o = opts(d.dir());
        o.sync_writes = false; // 不 fsync：允许丢
        let db = DB::open_with_io(o, Arc::clone(&io) as Arc<dyn IoBackend>).unwrap();
        for i in 0..20u32 {
            db.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
        }
        // 不 close（close 会 flush），模拟直接断电。
        //
        // 不能用 `mem::forget`：那样 LOCK 的 fd 会一直开着（DD-093），下面的重开
        // 必然 `Locked`。`drop` 只释放句柄（不 flush、不截断 WAL），语义上就是
        // 进程被 kill —— 锁随 fd 关闭由内核释放。
        drop(db);
    }
    io.simulate_crash().unwrap();

    // 关键断言：能打开、不 panic、不返回错值（数据可以全丢）
    let mut o = opts(d.dir());
    o.sync_writes = false;
    let db = DB::open_with_io(o, Arc::clone(&io) as Arc<dyn IoBackend>).unwrap();
    for i in 0..20u32 {
        let got = db.get(format!("k{i:04}").as_bytes()).unwrap();
        assert!(
            got.is_none() || got.as_deref() == Some(&b"v"[..]),
            "不得出现错值"
        );
    }
}

#[test]
fn many_keys_roundtrip() {
    let d = TempDir::new("many");
    let mut o = opts(d.dir());
    o.sync_writes = false;
    o.write_buffer_bytes = 1 << 20;
    let db = DB::open(o).unwrap();
    let n = 20_000u32;
    for i in 0..n {
        db.put(
            format!("key{i:08}").as_bytes(),
            format!("val{i}").as_bytes(),
        )
        .unwrap();
    }
    db.flush().unwrap();
    for i in 0..n {
        assert_eq!(
            db.get(format!("key{i:08}").as_bytes()).unwrap().as_deref(),
            Some(format!("val{i}").as_bytes()),
            "第 {i} 条读回不一致"
        );
    }
}

/// 计划里的"1e6 条写入全可读"。默认 `#[ignore]`（debug 模式下太慢），
/// 需要时用 `cargo test -p ebony --release -- --ignored` 跑。
#[test]
#[ignore]
fn one_million_keys_roundtrip() {
    let d = TempDir::new("million");
    let mut o = opts(d.dir());
    o.sync_writes = false;
    o.write_buffer_bytes = 64 << 20;
    let db = DB::open(o).unwrap();
    let n = 1_000_000u32;
    for i in 0..n {
        db.put(
            format!("key{i:08}").as_bytes(),
            format!("val{i}").as_bytes(),
        )
        .unwrap();
    }
    db.flush().unwrap();
    for i in (0..n).step_by(997) {
        assert_eq!(
            db.get(format!("key{i:08}").as_bytes()).unwrap().as_deref(),
            Some(format!("val{i}").as_bytes())
        );
    }
}
