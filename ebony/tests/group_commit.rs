//! F3 组提交（DD-132）验收：fsync 合并、`write_async` 语义、`CLOSED`、超时。
//!
//! 口径来自计划 §9：**8 线程 × 1000 批同步写，fsync 次数必须 < 8000**（不合并时
//! 至少 8000）。另外验证"等过就一定可恢复"（`wait` 后 kill 不丢数据）。

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::TempDir;
use ebony::io::{
    FaultConfig, FaultyFs, IoBackend, IoResult, OpenOpts, SyncIo, SyncKind, UnifiedFile,
};
use ebony::{ErrorCode, Options, WriteBatch, DB};

/// 测试口径的 Options：开同步写、关 vLog（避免 vLog fsync 干扰计数）。
fn opts(dir: &std::path::Path, group_commit: bool) -> Options {
    let mut o = Options::new(dir);
    o.sync_writes = true;
    o.group_commit = group_commit;
    o.vlog_enabled = false;
    o.inline_max_bytes = 4096;
    o.write_buffer_bytes = 4 * 1024 * 1024;
    o
}

fn faulty() -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

/// 8 线程各写 1000 批：组提交应把 fsync 合并到远低于 8000 次。
#[test]
fn group_commit_merges_fsync_across_writers() {
    const THREADS: u32 = 8;
    const BATCHES: u32 = 1000;

    let d = TempDir::new("gc-merge");
    let fs = faulty();
    let db = Arc::new(
        DB::open_with_io(opts(d.path(), true), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap(),
    );

    let mut hs = Vec::new();
    for t in 0..THREADS {
        let db = Arc::clone(&db);
        hs.push(std::thread::spawn(move || {
            for i in 0..BATCHES {
                let mut b = WriteBatch::new();
                b.put(format!("t{t}-{i:04}").as_bytes(), b"v");
                db.write_batch(&b)?;
            }
            Ok::<(), ebony::Error>(())
        }));
    }
    for h in hs {
        h.join().unwrap().unwrap();
    }

    let calls = fs.fsync_calls();
    println!("fsync {calls} 次 / {} 批同步写", THREADS * BATCHES);
    assert!(
        calls < u64::from(THREADS * BATCHES),
        "组提交没有合并 fsync：{calls} 次 ≥ {} 批",
        THREADS * BATCHES
    );
    // 每个线程看得到自己的最后一批（写后可见），且水位已覆盖全部。
    for t in 0..THREADS {
        let k = format!("t{t}-0999");
        assert!(db.get(k.as_bytes()).unwrap().is_some(), "丢失 {k}");
    }
    assert!(db.durable_seqno() > 0);
    drop(db);
    drop(fs);
}

/// 同上的"每条都 fsync"对照口径：关掉组提交后 fsync 次数应 ≥ 批数。
#[test]
fn group_commit_disabled_fsyncs_every_write() {
    const N: u64 = 200;
    let d = TempDir::new("gc-off");
    let fs = faulty();
    let db =
        DB::open_with_io(opts(d.path(), false), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();
    for i in 0..N {
        let mut b = WriteBatch::new();
        b.put(format!("k{i}").as_bytes(), b"v");
        db.write_batch(&b).unwrap();
    }
    assert!(
        fs.fsync_calls() >= N,
        "关闭组提交后应每条都 fsync：{} < {N}",
        fs.fsync_calls()
    );
    db.close().unwrap();
}

/// `write_async` + `wait` → 模拟掉电后一定能恢复；没等的批次允许丢。
#[test]
fn wait_then_crash_keeps_acked_batches() {
    let d = TempDir::new("gc-crash");
    let fs = faulty();
    {
        let db =
            DB::open_with_io(opts(d.path(), true), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();

        let mut b = WriteBatch::new();
        b.put(b"acked", b"v1");
        let h = db.write_async(&b).unwrap();
        assert!(h.seqno() > 0);
        h.wait().unwrap();

        // 未等待的一批：掉电后允许丢，但库必须能打开。
        let mut b2 = WriteBatch::new();
        b2.put(b"maybe", b"v2");
        let _h2 = db.write_async(&b2).unwrap();
        drop(db);
    }
    fs.simulate_crash().unwrap();
    let db = DB::open_with_io(opts(d.path(), true), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();
    assert_eq!(
        db.get(b"acked").unwrap().as_deref(),
        Some(&b"v1"[..]),
        "wait 过的批必须恢复"
    );
    assert!(db.verify().ok());
    db.close().unwrap();
}

/// 关闭后等未完成的句柄：`CLOSED(15)`，不挂死。
#[test]
fn wait_after_close_returns_closed() {
    let d = TempDir::new("gc-closed");
    let db = DB::open(opts(d.path(), true)).unwrap();
    let mut b = WriteBatch::new();
    b.put(b"k", b"v");
    let h = db.write_async(&b).unwrap();
    db.close().unwrap();
    let e = h.wait().unwrap_err();
    assert_eq!(e.code(), ErrorCode::Closed, "关闭后应返回 CLOSED：{e}");
}

/// leader 正卡在 fsync 时，follower 的超时要真的按超时返回（不挂到 leader 结束）。
#[test]
fn wait_durable_times_out_while_leader_busy() {
    let d = TempDir::new("gc-timeout");
    let fs = Arc::new(SlowFs::new(Arc::clone(&faulty()) as Arc<dyn IoBackend>));
    let db = Arc::new(
        DB::open_with_io(opts(d.path(), true), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap(),
    );

    fs.set_delay_ms(400);
    let leader_db = Arc::clone(&db);
    let leader = std::thread::spawn(move || {
        let mut b = WriteBatch::new();
        b.put(b"leader", b"1");
        leader_db.write_batch(&b).unwrap();
    });
    // 让 leader 先进入 fsync（持 gate 但**不持** db-write-mu）。
    std::thread::sleep(Duration::from_millis(80));

    let mut b = WriteBatch::new();
    b.put(b"follower", b"1");
    let h = db.write_async(&b).unwrap();
    let t0 = Instant::now();
    let done = db
        .wait_durable(h.seqno(), Some(Duration::from_millis(20)))
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(!done, "leader 忙时 follower 应超时返回 false");
    assert!(
        elapsed < Duration::from_millis(300),
        "超时没有生效，等了 {elapsed:?}"
    );

    leader.join().unwrap();
    fs.set_delay_ms(0);
    assert!(
        db.wait_durable(h.seqno(), Some(Duration::from_secs(5)))
            .unwrap(),
        "leader 结束后 follower 应能刷到自己的 seqno"
    );
    drop(db);
}

/// 分配范围之外的 seqno 是调用方错误。
#[test]
fn wait_for_future_seqno_is_invalid() {
    let d = TempDir::new("gc-future");
    let db = DB::open(opts(d.path(), true)).unwrap();
    let e = db.wait_durable(u64::MAX, Some(Duration::ZERO)).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidOptions);
    db.close().unwrap();
}

/// 内存模式：`wait` 立即为真（没有 WAL 可刷）。
#[test]
fn in_memory_write_async_is_immediately_durable() {
    let d = TempDir::new("gc-mem");
    let mut o = opts(d.path(), true);
    o.in_memory = true;
    let db = DB::open(o).unwrap();
    let mut b = WriteBatch::new();
    b.put(b"k", b"v");
    let h = db.write_async(&b).unwrap();
    let seqno = h.seqno();
    assert!(h.wait_timeout(Duration::ZERO).unwrap());
    assert_eq!(db.durable_seqno(), seqno);
    db.close().unwrap();
}

/// 只给 fsync 加延迟的后端包装（用来把"leader 正在刷"这一瞬间拉长）。
struct SlowFs {
    inner: Arc<dyn IoBackend>,
    delay_ms: Arc<AtomicU64>,
}

impl SlowFs {
    fn new(inner: Arc<dyn IoBackend>) -> Self {
        SlowFs {
            inner,
            delay_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn set_delay_ms(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::Release);
    }
}

impl IoBackend for SlowFs {
    fn open(&self, path: &std::path::Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>> {
        let f = self.inner.open(path, opts)?;
        Ok(Box::new(SlowFile {
            inner: f,
            delay_ms: Arc::clone(&self.delay_ms),
        }))
    }

    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> IoResult<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, path: &std::path::Path) -> IoResult<()> {
        self.inner.remove(path)
    }

    fn fsync_dir(&self, path: &std::path::Path) -> IoResult<()> {
        self.inner.fsync_dir(path)
    }

    fn list_dir(&self, path: &std::path::Path) -> IoResult<Vec<String>> {
        self.inner.list_dir(path)
    }
}

struct SlowFile {
    inner: Box<dyn UnifiedFile>,
    delay_ms: Arc<AtomicU64>,
}

impl UnifiedFile for SlowFile {
    fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
        self.inner.pread(off, len)
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
        self.inner.pwrite(off, buf)
    }

    fn append(&self, buf: &[u8]) -> IoResult<u64> {
        self.inner.append(buf)
    }

    fn fsync(&self, kind: SyncKind) -> IoResult<()> {
        let ms = self.delay_ms.load(Ordering::Acquire);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
        self.inner.fsync(kind)
    }

    fn truncate(&self, len: u64) -> IoResult<()> {
        self.inner.truncate(len)
    }

    fn size(&self) -> IoResult<u64> {
        self.inner.size()
    }

    fn is_direct(&self) -> bool {
        self.inner.is_direct()
    }

    fn path(&self) -> &std::path::Path {
        self.inner.path()
    }
}
