//! P0-16：WAL 崩溃点测试（11 篇 C1~C10 中的 C3 = `AfterWalSync`）。
//!
//! 契约（DD-008 + 02 篇 §4.3）：
//!
//! - **已 ack 的写入必须存活**：ack 晚于 `fdatasync`，因此"返回 Ok 给调用方"的批
//!   在掉电后必须可重放出来；
//! - **未 ack 的写入可以丢**：没 fsync 的尾部在掉电后允许消失，但不允许出现
//!   **半写/错值/无法启动**；
//! - 恢复后的 `valid_end` 必须指向最后一个完整逻辑记录的末尾，供上层 `truncate`。
//!
//! 崩溃用 [`FaultyFs::simulate_crash`] 模拟（DD-028）：把所有文件截断到最后一次
//! 成功 fsync 的长度 —— 这正是掉电后磁盘上的真实内容边界。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::lsm::wal::{replay, wal_file_name, WalWriter};
use ebony::types::wal_record::{WalValue, WriteBatch};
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
            std::env::temp_dir().join(format!("ebony-crash-{}-{}-{}", std::process::id(), tag, n));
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

fn batch(seq: u64, key: &str, val: &str) -> WriteBatch {
    let mut b = WriteBatch::new(seq);
    b.put(
        key.as_bytes().to_vec(),
        WalValue::Inline(val.as_bytes().to_vec()),
    );
    b
}

/// C3：已 ack（已 fsync）的批必须存活，未 ack 的尾部必须消失。
#[test]
fn c3_after_wal_sync_acked_data_survives() {
    let d = TempDir::new("c3");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));

    // 0..10 已 ack（sync 过），10..20 只写未 sync。
    {
        let mut w = WalWriter::create(fs.as_ref(), d.dir(), 1).unwrap();
        for i in 0..10u64 {
            w.add_batch(&batch(i, &format!("k{i}"), "acked")).unwrap();
        }
        w.sync().unwrap();
        for i in 10..20u64 {
            w.add_batch(&batch(i, &format!("k{i}"), "unacked")).unwrap();
        }
        // 故意不 sync
    }

    // 掉电。
    let truncated = fs.simulate_crash().unwrap();
    assert_eq!(truncated, 1, "应有 1 个文件被截断");

    // 重启：重放只能看到已 ack 的 10 条。
    let r = replay(fs.as_ref(), d.dir(), 1, None).unwrap();
    assert_eq!(r.batches.len(), 10, "只有 ack 过的批可见");
    assert_eq!(r.max_seqno, Some(9));
    assert!(!r.had_tail_error, "截断后应是干净的完整文件");
    assert_eq!(r.file_size, r.valid_end, "有效边界应等于文件长度");
    for (i, b) in r.batches.iter().enumerate() {
        assert_eq!(b.seq, i as u64);
        match &b.ops[0] {
            ebony::types::wal_record::WalOp::Put { value, .. } => {
                assert_eq!(
                    value,
                    &WalValue::Inline(b"acked".to_vec()),
                    "第 {i} 条内容必须完好，不允许半写"
                );
            }
            other => panic!("第 {i} 条应为 Put，实际 {other:?}"),
        }
    }
}

/// 崩溃点 `AfterWalSync` 的错误传播 + 已同步数据仍然可恢复。
#[test]
fn crash_point_after_wal_sync_keeps_synced_batch() {
    let d = TempDir::new("aftersync");
    let fs = Arc::new(FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            crash_at: Some(CrashPoint::AfterWalSync),
            ..FaultConfig::none()
        },
    ));

    {
        let mut w = WalWriter::create(fs.as_ref(), d.dir(), 1).unwrap();
        w.add_batch(&batch(0, "k0", "v0")).unwrap();
        w.sync().unwrap(); // 数据已落盘
                           // 模拟"sync 之后、返回 ack 之前"掉电：注入点报错。
        let e = fs.crash(CrashPoint::AfterWalSync).unwrap_err();
        assert!(e.detail.contains("AfterWalSync"));
    }

    fs.simulate_crash().unwrap();
    let r = replay(fs.as_ref(), d.dir(), 1, None).unwrap();
    assert_eq!(r.batches.len(), 1, "已 fsync 的批必须存活");
    assert_eq!(r.batches[0].seq, 0);
}

/// `drop_fsync_after_n`：只有第一个同步点可信，其后的写入掉电即丢。
#[test]
fn dropped_fsync_loses_only_the_tail() {
    let d = TempDir::new("dropfsync");
    let fs = Arc::new(FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            drop_fsync_after_n: Some(1),
            ..FaultConfig::none()
        },
    ));

    {
        let mut w = WalWriter::create(fs.as_ref(), d.dir(), 1).unwrap();
        w.add_batch(&batch(0, "k0", "v0")).unwrap();
        w.sync().unwrap(); // 第 1 次：真实 fsync
        w.add_batch(&batch(1, "k1", "v1")).unwrap();
        w.sync().unwrap(); // 第 2 次：被丢弃（数据只在页缓存）
        w.add_batch(&batch(2, "k2", "v2")).unwrap();
        w.sync().unwrap(); // 第 3 次：被丢弃
    }

    fs.simulate_crash().unwrap();
    let r = replay(fs.as_ref(), d.dir(), 1, None).unwrap();
    assert_eq!(r.batches.len(), 1, "只有第一个同步点的数据存活");
    assert_eq!(r.batches[0].seq, 0);
}

/// 尾部撕裂（半条记录）必须被识别为"未提交尾部"，且不污染前面的批。
#[test]
fn torn_tail_after_crash_keeps_prefix() {
    let d = TempDir::new("torn");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));

    let synced_len = {
        let mut w = WalWriter::create(fs.as_ref(), d.dir(), 1).unwrap();
        for i in 0..3u64 {
            w.add_batch(&batch(i, &format!("k{i}"), "v")).unwrap();
        }
        w.sync().unwrap();
        let len = w.offset();
        // 再写一条但不同步，然后手工把文件截到"半条记录"的位置。
        w.add_batch(&batch(3, "k3", "v")).unwrap();
        len
    };

    // 手工制造撕裂：截到"已同步长度 + 半个头"。
    let path = d.dir().join(wal_file_name(1));
    let f = fs.open(&path, ebony::io::OpenOpts::read_write()).unwrap();
    let size = f.size().unwrap();
    assert!(size > synced_len);
    f.truncate(synced_len + 3).unwrap(); // 只剩 3 字节的半个头
    drop(f);

    let r = replay(fs.as_ref(), d.dir(), 1, None).unwrap();
    assert_eq!(r.batches.len(), 3, "已同步的 3 条必须完整");
    assert!(r.had_tail_error, "半条记录必须被识别为撕裂尾部");
    assert_eq!(r.valid_end, synced_len, "截断点应是最后一条完整记录末尾");
    assert!(r.needs_truncate());
}

/// 重启后继续追加：截断到 `valid_end` 再写，重放结果连续且无重复。
#[test]
fn recover_truncate_then_append_is_consistent() {
    let d = TempDir::new("resume");
    let io = SyncIo::new();

    {
        let mut w = WalWriter::create(&io, d.dir(), 1).unwrap();
        for i in 0..5u64 {
            w.add_batch(&batch(i, &format!("k{i}"), "v")).unwrap();
        }
        w.sync().unwrap();
    }
    // 破坏尾部：追加垃圾字节
    let path = d.dir().join(wal_file_name(1));
    {
        let f = io.open(&path, ebony::io::OpenOpts::read_write()).unwrap();
        let size = f.size().unwrap();
        f.pwrite_all(size, &[0xEE; 32]).unwrap();
    }

    let r1 = replay(&io, d.dir(), 1, None).unwrap();
    assert_eq!(r1.batches.len(), 5);
    assert!(r1.had_tail_error);

    // 恢复流程：截断到 valid_end，然后继续写。
    {
        let mut w = WalWriter::create(&io, d.dir(), 1).unwrap();
        w.truncate(r1.valid_end).unwrap();
        w.add_batch(&batch(5, "k5", "v")).unwrap();
        w.sync().unwrap();
    }

    let r2 = replay(&io, d.dir(), 1, None).unwrap();
    assert_eq!(r2.batches.len(), 6, "截断后续写应得到 5+1 条");
    assert!(!r2.had_tail_error, "截断后不应再有坏尾部");
    assert_eq!(r2.max_seqno, Some(5));
    let seqs: Vec<u64> = r2.batches.iter().map(|b| b.seq).collect();
    assert_eq!(seqs, vec![0, 1, 2, 3, 4, 5]);
}

/// 中间损坏 ≠ 尾部撕裂：损坏点之后还有已 ack 的数据时，`DB::open` 必须报错，
/// 而不是按 `valid_end` 截断把后面几批静默丢掉。
///
/// 区分办法与 manifest 一致（`has_valid_record_after`）：失败点之后还能扫描到
/// 有效记录 ⇒ 中间空洞；只有"其后全零/不足一条记录"才允许当撕裂截断。
#[test]
fn mid_file_corruption_refuses_to_open() {
    use ebony::{Options, DB};

    let d = TempDir::new("midcorrupt");
    {
        let mut o = Options::new(d.dir());
        o.sync_writes = true;
        let db = DB::open(o).unwrap();
        for i in 0..5u32 {
            db.put(format!("k{i}").as_bytes(), b"v").unwrap();
        }
        // 不 close：close 会 flush 并轮转/删除 WAL，这里要模拟"写到一半掉电"，
        // 直接 drop 即可（sync_writes=true 时每批都已 fsync）。
    }

    let path = d.dir().join(wal_file_name(1));
    let mut raw = std::fs::read(&path).unwrap();
    assert!(raw.len() > 0);
    // 翻坏文件中部（第 3 批附近），其后还有 2 批已 ack 的记录。
    let at = raw.len() / 2;
    raw[at] ^= 0xFF;
    std::fs::write(&path, &raw).unwrap();

    let mut o = Options::new(d.dir());
    o.sync_writes = true;
    match DB::open(o) {
        Err(ebony::Error::Wal(ebony::lsm::wal::WalError::Corrupt(msg))) => {
            assert!(msg.contains("offset="), "错误信息应带偏移: {msg}");
        }
        other => panic!("中间损坏必须拒绝打开，实际 {other:?}"),
    }
}
