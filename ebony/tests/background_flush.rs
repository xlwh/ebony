//! `Options::background_flush`（2026-12-19 迭代 S5）。
//!
//! | 用例 | 断言 |
//! |---|---|
//! | 1 | 默认 `false`（历史语义：`put` 返回时 SST 已落地） |
//! | 2 | 开启后写穿水位 ⇒ 数据可读、`flush()` 后 SST 进版本、重开完整 |
//! | 3 | 后台 flush 失败（fsync EIO）⇒ 错误交给写者，memtable 数据不丢 |
//! | 4 | 失败后换干净 IO 重开 ⇒ WAL 重放补回，数据完整 |
//! | 5 | 多写者并发触发后台 flush ⇒ 无死锁、无重复丢数据 |
//!
//! 语义见 `Options::background_flush`：开启后 `put` 返回只保证已进 memtable
//! （`sync_writes=true` 时 WAL 已落盘），不保证 SST 已写出。

use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
use std::path::Path;
use std::sync::Arc;

mod common;
use common::TempDir;

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 小 memtable：几百次写就能把 flush 逼出来。
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 512;
    o.sync_writes = false;
    o.io_rate_limit_bytes_per_sec = 0;
    o.background_flush = true;
    o
}

fn faulty(cfg: FaultConfig) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), cfg))
}

fn as_backend(fs: &Arc<FaultyFs>) -> Arc<dyn IoBackend> {
    Arc::clone(fs) as Arc<dyn IoBackend>
}

/// 写入 `[from, to)`：值 512B，全部内联（避免 vLog 干扰 flush 口径）。
fn fill(db: &DB, from: u32, to: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for i in from..to {
        let k = format!("k{i:05}").into_bytes();
        let v = vec![(i % 251) as u8; 512];
        db.put(&k, &v).unwrap();
        out.push((k, v));
    }
    out
}

fn assert_all_present(db: &DB, rows: &[(Vec<u8>, Vec<u8>)]) {
    for (k, v) in rows {
        let got = db
            .get(k)
            .unwrap()
            .unwrap_or_else(|| panic!("{} 丢失", String::from_utf8_lossy(k)));
        assert_eq!(&got, v, "{} 的值必须一致", String::from_utf8_lossy(k));
    }
}

#[test]
fn background_flush_is_opt_in() {
    assert!(
        !Options::new("/tmp/ebony-bgflush-default").background_flush,
        "默认必须是 false：put 返回时 SST 已落地（历史语义）"
    );
}

#[test]
fn background_flush_writes_sst_and_reopens_clean() {
    let d = TempDir::new("bgflush-basic");
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.path()), as_backend(&fs)).unwrap();
    let rows = fill(&db, 0, 2000);
    assert_all_present(&db, &rows);
    // 写穿水位后后台应该已经落了至少一个 SST；显式 flush 兜住剩余部分。
    db.flush().unwrap();
    let st = db.stats();
    assert!(st.sst_bytes > 0, "flush() 之后必须有 SST 字节，实得 {st:?}");
    assert_all_present(&db, &rows);
    db.close().unwrap();

    // 重开（无 WAL 尾巴）必须完整。
    let db = DB::open(opts(d.path())).unwrap();
    assert_all_present(&db, &rows);
}

#[test]
fn background_flush_error_reaches_writer_without_data_loss() {
    let d = TempDir::new("bgflush-eio");
    // 打开阶段就要 fsync manifest，所以先干净打开，再把 fsync 故障"武装"上。
    // sync_writes 已关：之后唯一会 fsync 的就是 flush 自己。
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.path()), as_backend(&fs)).unwrap();
    let mut cfg = FaultConfig::none();
    cfg.fsync_eio = Some(1.0);
    fs.arm(cfg);

    // 写到触发 flush：错误必须从 put 冒出来，而不是被后台线程吞掉。
    let mut written = 0u32;
    let mut err = None;
    for i in 0..4000u32 {
        let k = format!("k{i:05}").into_bytes();
        if let Err(e) = db.put(&k, &vec![b'x'; 512]) {
            err = Some(e);
            break;
        }
        written += 1;
    }
    let err = err.expect("fsync 恒失败时 flush 必然失败，错误必须交给写者");
    assert!(
        matches!(
            err,
            ebony::Error::Io(_)
                | ebony::Error::Sst(ebony::lsm::SstError::Io(_))
                | ebony::Error::Manifest(ebony::lsm::ManifestError::Io(_))
        ),
        "错误应是 IO 类（回滚路径原样上抛），实得 {err:?}"
    );
    // 已进 memtable 的数据仍可读（回滚只是把冻结块放回 imm，没有丢数据）。
    for i in 0..written {
        let k = format!("k{i:05}").into_bytes();
        assert!(
            db.get(&k).unwrap().is_some(),
            "第 {i} 条在 flush 失败后被丢掉"
        );
    }
    drop(db);
}

#[test]
fn background_flush_failure_recovers_from_wal() {
    let d = TempDir::new("bgflush-recover");
    let fs = faulty(FaultConfig::none());
    let written;
    {
        let db = DB::open_with_io(opts(d.path()), as_backend(&fs)).unwrap();
        let mut cfg = FaultConfig::none();
        cfg.fsync_eio = Some(1.0);
        fs.arm(cfg);
        let mut ok = 0u32;
        let mut failed = false;
        for i in 0..4000u32 {
            let k = format!("k{i:05}").into_bytes();
            if db.put(&k, &vec![b'y'; 512]).is_err() {
                failed = true;
                break;
            }
            ok += 1;
        }
        assert!(
            failed,
            "fsync 恒失败时必须最终报错（说明 flush 真的被触发了）"
        );
        assert!(ok > 0, "失败前至少要写进一些");
        written = ok;
        drop(db); // 不 close：模拟拿到错误后直接放弃
    }
    // 干净的 IO 重开：WAL 重放必须把失败前已 ack 的写全部补回。
    let db = DB::open(opts(d.path())).unwrap();
    for i in 0..written {
        let k = format!("k{i:05}").into_bytes();
        assert!(
            db.get(&k).unwrap().is_some(),
            "第 {i} 条（已 ack，共 {written} 条）在 WAL 重放后丢失"
        );
    }
}

#[test]
fn background_flush_concurrent_writers() {
    let d = TempDir::new("bgflush-mt");
    let fs = faulty(FaultConfig::none());
    let db = Arc::new(DB::open_with_io(opts(d.path()), as_backend(&fs)).unwrap());
    let mut hs = Vec::new();
    for t in 0..4u32 {
        let db = Arc::clone(&db);
        hs.push(std::thread::spawn(move || {
            for i in 0..1500u32 {
                let k = format!("k{t:02}-{i:05}").into_bytes();
                db.put(&k, &vec![(i % 251) as u8; 512]).unwrap();
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    db.flush().unwrap();
    for t in 0..4u32 {
        for i in 0..1500u32 {
            let k = format!("k{t:02}-{i:05}").into_bytes();
            let v = db
                .get(&k)
                .unwrap()
                .unwrap_or_else(|| panic!("{} 丢失", String::from_utf8_lossy(&k)));
            assert_eq!(v.len(), 512);
        }
    }
}
