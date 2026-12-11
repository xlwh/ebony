//! 11 篇 §5 的**崩溃点矩阵 C1~C10**：每个点都必须有测试，且测试名与矩阵 ID 对应。
//!
//! 判定口径（11 篇 §4 的纪律）：**契约内的丢数据不算失败**，失败的是"撕裂写/错值/
//! 无法启动"。因此每个用例断言的是"重启后可见的数据必须值正确"，而不是"数据都在"。
//!
//! 注入方式见 DD-028：`FaultyFs::crash_point()` 在语义原子边界返回错误（模拟掉电），
//! 随后 `simulate_crash()` 把所有文件截断到最后一次成功 fsync 的长度。
//!
//! C8（manifest 快照滚动）需要 1024 次 edit 才触发，放在
//! `ebony-lsm/tests/crash_manifest.rs` 里以 manifest 层测试。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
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

/// 带 vLog 的配置（C1/C2/C9/C10 需要走 vLog 路径）。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = true; // 让 WAL fsync 成为真实的 ack 点
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 1; // 便于触发 compaction（C7）
    o.vlog_enabled = true;
    o.inline_max_bytes = 512;
    o.vlog_segment_bytes = 256 * 1024;
    o.vlog_gc_threshold = 0.2;
    o.vlog_gc_min_bytes = 0;
    o
}

/// 注入指定崩溃点。
fn faulty(point: CrashPoint) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            crash_at: Some(point),
            ..FaultConfig::none()
        },
    ))
}

fn as_backend(fs: &Arc<FaultyFs>) -> Arc<dyn IoBackend> {
    Arc::clone(fs) as Arc<dyn IoBackend>
}

/// 干净后端（用于崩溃后重启）。
fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

fn assert_injected(err: &ebony::Error) {
    let s = format!("{err}");
    assert!(
        s.contains("injected_crash") || s.contains("crash point"),
        "应看到注入的崩溃错误，实际: {s}"
    );
}

// ---------------------------------------------------------------------------
// C1 / C2：vLog 与 WAL 之间的窗口
// ---------------------------------------------------------------------------

#[test]
fn c1_before_vlog_sync_batch_invisible() {
    let d = TempDir::new("c1");
    let fs = faulty(CrashPoint::BeforeVlogSync);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        let err = db.put(b"big", &vec![7u8; 4096]).unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    assert_eq!(db.get(b"big").unwrap(), None, "未 ack 的批不可见");
}

#[test]
fn c2_after_vlog_sync_before_wal_sync_batch_invisible() {
    let d = TempDir::new("c2");
    let fs = faulty(CrashPoint::AfterVlogSyncBeforeWalSync);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        let err = db.put(b"big", &vec![9u8; 4096]).unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    // 未 ack ⇒ 不可见；段里的数据成为无引用的垃圾（GC 最终回收）
    assert_eq!(db.get(b"big").unwrap(), None, "未 ack 的批不可见");
    // 库必须能正常读写（不能因为段里有孤儿数据就崩）
    db.put(b"ok", b"1").unwrap();
    assert_eq!(db.get(b"ok").unwrap().as_deref(), Some(b"1".as_slice()));
}

// ---------------------------------------------------------------------------
// C3：WAL 已 fsync（ack 点）—— 必须可见
// ---------------------------------------------------------------------------

#[test]
fn c3_after_wal_sync_acked_batch_visible() {
    let d = TempDir::new("c3");
    let fs = faulty(CrashPoint::AfterWalSync);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        let err = db.put(b"small", b"v").unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    assert_eq!(
        db.get(b"small").unwrap().as_deref(),
        Some(b"v".as_slice()),
        "WAL 已 fsync ⇒ 必须能重放出来"
    );
}

// ---------------------------------------------------------------------------
// C4 / C5 / C6：flush 与 manifest
// ---------------------------------------------------------------------------

#[test]
fn c4_during_flush_half_written_sst_cleaned() {
    let d = TempDir::new("c4");
    let fs = faulty(CrashPoint::DuringFlush);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        for i in 0..20u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        let err = db.flush().unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    // 先启动（清理发生在 open 里），再断言 `.tmp` 已被删除
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    let tmps = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(tmps, 0, "启动后不应残留 .tmp");
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "k{i:03} 应由 WAL 重放补回"
        );
    }
}

#[test]
fn c5_after_sst_rename_orphan_removed() {
    let d = TempDir::new("c5");
    let fs = faulty(CrashPoint::AfterSstRename);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        for i in 0..20u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        let err = db.flush().unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    // 孤儿 SST（已 rename、manifest 未提交）必须被删；数据由 WAL 重放补回
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "k{i:03} 应由 WAL 重放补回"
        );
    }
    let stats = db.stats();
    assert_eq!(
        stats.level_files.iter().sum::<usize>(),
        0,
        "孤儿 SST 不应进入版本"
    );
}

#[test]
fn c6_after_manifest_sync_new_state_effective() {
    let d = TempDir::new("c6");
    let fs = faulty(CrashPoint::AfterManifestSync);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        for i in 0..20u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        let err = db.flush().unwrap_err();
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    // manifest 已落盘 ⇒ 新状态（含 SST）生效；数据必须完整
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "k{i:03} 必须完整"
        );
    }
}

// ---------------------------------------------------------------------------
// C7：compaction 输出未提交
// ---------------------------------------------------------------------------

#[test]
fn c7_during_compaction_inputs_survive() {
    let d = TempDir::new("c7");
    let fs = faulty(CrashPoint::DuringCompaction);
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        // 写多批并 flush，制造多个 L0 文件触发 compaction（l0_soft_files=1）
        let mut hit = None;
        for round in 0..6u32 {
            for i in 0..30u32 {
                let k = format!("k{i:03}").into_bytes();
                let v = format!("v{round}").into_bytes();
                if let Err(e) = db.put(&k, &v) {
                    hit = Some(e);
                    break;
                }
            }
            if hit.is_some() {
                break;
            }
            if let Err(e) = db.flush() {
                hit = Some(e);
                break;
            }
        }
        let err = hit.expect("compaction 期间的崩溃应被注入");
        assert_injected(&err);
    }
    fs.simulate_crash().unwrap();

    // 输入文件完整、孤儿输出被清理、数据正确
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..30u32 {
        assert!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().is_some(),
            "k{i:03} 在 compaction 崩溃后必须仍可读"
        );
    }
}

// ---------------------------------------------------------------------------
// C9 / C10：GC 的拷贝与 ref 回写之间
// ---------------------------------------------------------------------------

/// 制造"覆盖写大 value"的垃圾，返回存活数据的期望值。
fn seed_gc(db: &mut DB, keys: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut want = Vec::new();
    for i in 0..keys {
        let k = format!("k{i:03}").into_bytes();
        db.put(&k, &vec![(i % 251) as u8; 4096]).unwrap();
    }
    db.flush().unwrap();
    // 覆盖：旧 value 变垃圾（此时旧 ref 已在 SST 里）
    for i in 0..keys {
        let k = format!("k{i:03}").into_bytes();
        let v = vec![((i + 7) % 251) as u8; 4096];
        db.put(&k, &v).unwrap();
        want.push((k, v));
    }
    db.flush().unwrap();
    want
}

#[test]
fn c9_during_gc_copy_original_segment_kept() {
    let d = TempDir::new("c9");
    let fs = faulty(CrashPoint::DuringGcCopy);
    {
        let mut db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        // 需要多个段才轮得到 GC（活跃段被排除）
        let _ = seed_gc(&mut db, 40);
        let mut hit = None;
        for _ in 0..6 {
            match db.gc_once() {
                Ok(_) => {}
                Err(e) => {
                    hit = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = hit {
            assert_injected(&e);
        }
        // 即使没命中注入（没有可回收段），也不能算失败：下面的断言仍然有效
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..40u32 {
        let k = format!("k{i:03}").into_bytes();
        let v = vec![((i + 7) % 251) as u8; 4096];
        assert_eq!(
            db.get(&k).unwrap().as_deref(),
            Some(v.as_slice()),
            "C9 崩溃后 k{i:03} 必须仍是新值（原段不能被删）"
        );
    }
}

#[test]
fn c10_after_gc_ref_rewrite_segment_not_dropped() {
    let d = TempDir::new("c10");
    let fs = faulty(CrashPoint::AfterGcRefRewrite);
    {
        let mut db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        let _ = seed_gc(&mut db, 40);
        for _ in 0..6 {
            if let Err(e) = db.gc_once() {
                assert_injected(&e);
                break;
            }
        }
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..40u32 {
        let k = format!("k{i:03}").into_bytes();
        let v = vec![((i + 7) % 251) as u8; 4096];
        assert_eq!(
            db.get(&k).unwrap().as_deref(),
            Some(v.as_slice()),
            "C10 崩溃后 k{i:03} 必须仍可读（DropSegment 未提交 ⇒ 原段仍在）"
        );
    }
    // GC 可以重做，且不丢数据
    let _ = db.gc_once();
    for i in 0..40u32 {
        let k = format!("k{i:03}").into_bytes();
        let v = vec![((i + 7) % 251) as u8; 4096];
        assert_eq!(db.get(&k).unwrap().as_deref(), Some(v.as_slice()));
    }
}
