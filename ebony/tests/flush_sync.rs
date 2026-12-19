//! `Options::flush_sync` 的持久化语义（2026-12-19 迭代 S1）。
//!
//! | 用例 | 断言 |
//! |---|---|
//! | 1 | `flush_sync=false` 时 flush **不产生 fsync**（SST/manifest/vLog 都不落盘） |
//! | 2 | `flush_sync=false` 下 `flush()` 后直接 drop（= 进程崩溃）⇒ WAL 保留、数据完整 |
//! | 3 | `flush_sync=false` 下 `sync()`（checkpoint）⇒ SST 进 manifest、重开走 SST |
//! | 4 | `flush_sync=false` 下 flush 在 `AfterSstRename` 崩溃 ⇒ 重开数据完整、无孤儿进版本 |
//! | 5 | WAL 用满 90% 自动 checkpoint ⇒ WAL 文件大小有界、数据完整 |
//!
//! 语义口径见 `Options::flush_sync` 的文档表格与 11 篇 §4：
//! **契约内可丢，但绝不出现错值或无法启动**。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
use std::path::Path;
use std::sync::Arc;

mod common;
use common::TempDir;

fn opts(dir: &Path, flush_sync: bool) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 64; // 大 value 走 vLog，小 value 内联
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 1024 * 1024;
    o.sync_writes = true;
    o.io_rate_limit_bytes_per_sec = 0;
    o.flush_sync = flush_sync;
    o
}

fn faulty(cfg: FaultConfig) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), cfg))
}

fn as_backend(fs: &Arc<FaultyFs>) -> Arc<dyn IoBackend> {
    Arc::clone(fs) as Arc<dyn IoBackend>
}

fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

/// 写入 `[from, to)` 的 key：偶数 32B 内联、奇数 2KB 走 vLog。
fn fill(db: &DB, from: u32, to: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for i in from..to {
        let k = format!("k{i:04}").into_bytes();
        let v = if i % 2 == 0 {
            vec![(i % 251) as u8; 32]
        } else {
            vec![(i % 251) as u8; 2048]
        };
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

// ---------------------------------------------------------------------------
// 1：开关真的省掉 fsync
// ---------------------------------------------------------------------------

/// `flush_sync=false` 的 flush 不应产生任何 fsync：
/// 关闭 `sync_writes` 后 WAL 不逐写 fsync，若 flush 仍 fsync SST/manifest，
/// 计数就会 > 0（这正是真实盘 fillseq 只有 0.13× 的根因）。
#[test]
fn flush_sync_false_skips_flush_fsyncs() {
    fn fsyncs_of_flush(flush_sync: bool) -> u64 {
        let d = TempDir::new(if flush_sync {
            "flush-sync-on"
        } else {
            "flush-sync-off"
        });
        let mut o = opts(d.path(), flush_sync);
        o.sync_writes = false; // 只观察 flush 自身的 fsync
        let fs = faulty(FaultConfig::none());
        let db = DB::open_with_io(o, as_backend(&fs)).unwrap();
        fill(&db, 0, 200);
        let before = fs.fsync_calls();
        db.flush().unwrap();
        fs.fsync_calls() - before
    }

    assert_eq!(
        fsyncs_of_flush(false),
        0,
        "flush_sync=false 时 flush 不应 fsync（SST/目录/manifest 全部推迟到 checkpoint）"
    );
    assert!(
        fsyncs_of_flush(true) >= 1,
        "flush_sync=true 时 flush 必须 fsync（SST + manifest）"
    );
}

// ---------------------------------------------------------------------------
// 2：flush 后崩溃 ⇒ WAL 保留，数据由重放补回
// ---------------------------------------------------------------------------

/// `flush_sync=false` 下 `flush()` 只写页缓存，**不轮转、不删 WAL**。
/// 此时直接 drop（不 `close`/`sync`）相当于进程崩溃：重开必须能从 WAL 全量重放。
#[test]
fn flush_sync_false_flush_without_checkpoint_recovers_from_wal() {
    let d = TempDir::new("flush-sync-wal");
    let rows;
    {
        let db = DB::open_with_io(opts(d.path(), false), clean()).unwrap();
        rows = fill(&db, 0, 80);
        db.flush().unwrap();
        // 只有 flush，没有 checkpoint：SST 存在但 manifest 不知道
        // 直接 drop
    }

    let db = DB::open_with_io(opts(d.path(), false), clean()).unwrap();
    assert_all_present(&db, &rows);
    assert_eq!(
        db.stats().level_files.iter().sum::<usize>(),
        0,
        "未 checkpoint 的 SST 不能出现在版本里（否则说明 manifest 被提前提交了）"
    );

    // 收尾：让 checkpoint 把 WAL 收拾干净
    db.sync().unwrap();
    drop(db);
}

// ---------------------------------------------------------------------------
// 3：sync() 触发 checkpoint ⇒ SST 进 manifest
// ---------------------------------------------------------------------------

#[test]
fn flush_sync_false_sync_commits_sst_to_manifest() {
    let d = TempDir::new("flush-sync-ckpt");
    let rows;
    {
        let db = DB::open_with_io(opts(d.path(), false), clean()).unwrap();
        rows = fill(&db, 0, 80);
        db.flush().unwrap();
        db.sync().unwrap();
        assert_all_present(&db, &rows);
        // sync 之后可以正常继续写（WAL 已轮转到新文件）
        db.put(b"after-sync", b"1").unwrap();
    }

    let db = DB::open_with_io(opts(d.path(), false), clean()).unwrap();
    assert_all_present(&db, &rows);
    assert_eq!(
        db.get(b"after-sync").unwrap().as_deref(),
        Some(b"1".as_ref())
    );
    assert!(
        db.stats().level_files.iter().sum::<usize>() > 0,
        "checkpoint 应把 flush 产出的 SST 提交进 manifest（重开直接读 SST，不靠重放）"
    );
}

// ---------------------------------------------------------------------------
// 4：AfterSstRename 崩溃 ⇒ WAL 兜底
// ---------------------------------------------------------------------------

#[test]
fn flush_sync_false_crash_after_sst_rename_recovers() {
    let d = TempDir::new("flush-sync-crash");
    let fs = faulty(FaultConfig::none());
    let rows;
    {
        let db = DB::open_with_io(opts(d.path(), false), as_backend(&fs)).unwrap();
        rows = fill(&db, 0, 40);
        fs.arm(FaultConfig {
            crash_at: Some(CrashPoint::AfterSstRename),
            ..FaultConfig::none()
        });
        let err = db.flush().expect_err("崩溃必须被注入");
        let msg = format!("{err}");
        assert!(
            msg.contains("crash") || msg.contains("injected"),
            "应看到注入的崩溃：{msg}"
        );
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.path(), false), clean()).unwrap();
    assert_all_present(&db, &rows);
    assert_eq!(
        db.stats().level_files.iter().sum::<usize>(),
        0,
        "已 rename 但未提交的孤儿 SST 不应进入版本"
    );
}

// ---------------------------------------------------------------------------
// 5：WAL 用满 90% 自动 checkpoint
// ---------------------------------------------------------------------------

/// 不 checkpoint 就没法轮转 WAL；所以 WAL 到 90% 时必须自动 checkpoint。
/// 这里用 8KB 内联 value 把 WAL 推到 128MB 上限附近（WAL 最小就是 128MB）。
#[test]
fn flush_sync_false_wal_hot_triggers_checkpoint() {
    let d = TempDir::new("flush-sync-walhot");
    let mut o = opts(d.path(), false);
    o.write_buffer_bytes = 1024 * 1024;
    o.block_bytes = 64 * 1024;
    o.inline_max_bytes = 8 * 1024; // 8KB 值内联进 WAL
    o.target_file_bytes = 1024 * 1024;
    o.levels.base_level_bytes = 8 * 1024 * 1024;
    o.vlog_enabled = false;
    o.vlog_segment_bytes = 16 * 1024 * 1024; // 校验要求 ≥ 16 × target_file_bytes
    o.sync_writes = false;

    let value = vec![0xA5u8; 8 * 1024];
    let n = 15_000u32; // ≈ 117MB > 115MB（128MB 的 90%）
    {
        let db = DB::open_with_io(o.clone(), clean()).unwrap();
        for i in 0..n {
            db.put(format!("k{i:06}").as_bytes(), &value).unwrap();
        }
        db.close().unwrap();
    }

    // WAL 必须被轮转过：目录里只剩一个新的小 WAL
    let mut wal_sizes: Vec<u64> = std::fs::read_dir(d.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".wal"))
        .map(|e| e.metadata().unwrap().len())
        .collect();
    wal_sizes.sort_unstable();
    assert!(
        !wal_sizes.is_empty(),
        "目录里应至少有一个 WAL（checkpoint 会建新 WAL）"
    );
    assert!(
        wal_sizes.iter().all(|&s| s < 128 << 20),
        "WAL 必须被 checkpoint 轮转，不能无限增长：{wal_sizes:?}"
    );

    let db = DB::open_with_io(o, clean()).unwrap();
    assert!(
        db.stats().level_files.iter().sum::<usize>() > 0,
        "自动 checkpoint 应把 SST 提交进 manifest"
    );
    assert_eq!(
        db.get(format!("k{:06}", n - 1).as_bytes()).unwrap(),
        Some(value.clone()),
        "最后一条写入必须完整"
    );
    assert_eq!(
        db.get(b"k000000").unwrap(),
        Some(value),
        "第一条写入必须完整"
    );
}
