//! 11 篇 §4 的**故障注入矩阵 F1~F8**：每个点都有测试，且测试名与矩阵 ID 对应。
//!
//! 判定纪律（11 篇 §4 的脚注）：**契约内的丢数据不算失败**。例如 F3（fsync 被丢弃）
//! 下"已 ack 的数据丢了"是允许的 —— fsync 是唯一承诺点，丢了就是没承诺成功。
//! 真正不允许的是：**半写 / 错值 / 打不开**。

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
            std::env::temp_dir().join(format!("ebony-fault-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    fn count_suffix(&self, suffix: &str) -> usize {
        std::fs::read_dir(&self.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(suffix))
            .count()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = true;
    o.levels.base_level_bytes = 256 * 1024;
    o
}

fn faulty(cfg: FaultConfig) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::with_seed(
        Arc::new(SyncIo::new()),
        cfg,
        0x1234_5678,
    ))
}

fn as_backend(fs: &Arc<FaultyFs>) -> Arc<dyn IoBackend> {
    Arc::clone(fs) as Arc<dyn IoBackend>
}

fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

// ---------------------------------------------------------------------------
// F1：短写
// ---------------------------------------------------------------------------

#[test]
fn f1_short_write_is_reported_not_silently_truncated() {
    let d = TempDir::new("f1");
    // 先正常建库（否则建库期的 manifest 写就会被打断，进不到可写状态）
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
    fs.arm(FaultConfig {
        pwrite_short: Some(1.0),
        ..FaultConfig::none()
    });

    // 短写必须变成错误（`pwrite_all` 不允许"写了一半就当成功"）
    let err = db.put(b"k", &vec![1u8; 4096]).unwrap_err();
    let s = format!("{err}");
    assert!(
        s.contains("short") || s.contains("short_write") || s.contains("io"),
        "短写必须上报：{s}"
    );
    assert!(fs.short_writes() > 0, "故障确实被注入过");
}

// ---------------------------------------------------------------------------
// F2：写 IO 错误
// ---------------------------------------------------------------------------

#[test]
fn f2_pwrite_eio_is_reported() {
    let d = TempDir::new("f2");
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
    fs.arm(FaultConfig {
        pwrite_eio: Some(1.0),
        ..FaultConfig::none()
    });

    let err = db.put(b"k", b"v").unwrap_err();
    let s = format!("{err}");
    assert!(
        s.contains("io") || s.contains("EIO") || s.contains("eio"),
        "应上报 IO 错误：{s}"
    );
}

// ---------------------------------------------------------------------------
// F3：fsync 被丢弃（契约内的丢数据）
// ---------------------------------------------------------------------------

#[test]
fn f3_dropped_fsync_never_yields_partial_or_wrong_values() {
    let d = TempDir::new("f3");
    let fs = faulty(FaultConfig::none());
    let mut written: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    {
        // 先正常建库，再武装"fsync 被丢弃"（前 3 次仍正常，保证有数据能存活）
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        fs.arm(FaultConfig {
            // 只用 `drop_fsync_after_n`：`drop_fsync: Some(1.0)` 是"概率丢弃"，
            // 会连前 N 次一起丢（两者是"或"关系），那就一条都活不下来。
            // open 阶段（CURRENT/manifest）也会消耗 fsync 配额，所以给 10。
            drop_fsync: None,
            drop_fsync_after_n: Some(10),
            ..FaultConfig::none()
        });
        for i in 0..30u32 {
            let k = format!("k{i:03}").into_bytes();
            let v = vec![(i % 251) as u8; 200];
            db.put(&k, &v).unwrap();
            written.push((k, v));
        }
    }
    fs.simulate_crash().unwrap();

    // 允许丢尾部；但不允许出现"半写/错值"
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    let mut visible = 0;
    for (k, v) in &written {
        if let Some(got) = db.get(k).unwrap() {
            assert_eq!(&got, v, "可见数据必须逐字节正确（不允许半写/错值）");
            visible += 1;
        }
    }
    assert!(visible > 0, "至少前几次（fsync 未被丢弃的）数据应当存活");
    // 库仍可用
    db.put(b"after", b"1").unwrap();
    assert_eq!(db.get(b"after").unwrap().as_deref(), Some(b"1".as_slice()));
}

// ---------------------------------------------------------------------------
// F4：rename 被丢弃
// ---------------------------------------------------------------------------

#[test]
fn f4_dropped_rename_leaves_tmp_cleaned_on_restart() {
    let d = TempDir::new("f4");
    let fs = faulty(FaultConfig {
        drop_rename: Some(1.0),
        ..FaultConfig::none()
    });
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        for i in 0..10u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        // flush 内部 rename 被吞掉 ⇒ SST 停在 .tmp；flush 本身应失败或产出不可见
        let _ = db.flush();
    }
    fs.simulate_crash().unwrap();

    // 重启：`.tmp` 必须被清理，旧数据（WAL 里）完整
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    assert_eq!(d.count_suffix(".tmp"), 0, "重启后不应残留 .tmp");
    for i in 0..10u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "k{i:03} 应由 WAL 重放补回"
        );
    }
}

// ---------------------------------------------------------------------------
// F5：目录 fsync 被丢弃
// ---------------------------------------------------------------------------

#[test]
fn f5_dropped_dir_sync_never_references_missing_files() {
    let d = TempDir::new("f5");
    let fs = faulty(FaultConfig {
        drop_dir_sync: Some(1.0),
        ..FaultConfig::none()
    });
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        for i in 0..10u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        db.flush().unwrap();
    }
    fs.simulate_crash().unwrap();

    // POSIX 允许"目录项丢失" ⇒ 文件可能不存在；但 manifest **绝不能**引用不存在的文件
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..10u32 {
        // 读不存在的文件必须报错或返回 None，不能 panic、不能返回错值
        match db.get(format!("k{i:03}").as_bytes()) {
            Ok(Some(v)) => assert_eq!(v, b"v"),
            Ok(None) => {}
            Err(e) => {
                let s = format!("{e}");
                assert!(
                    s.contains("not_found") || s.contains("NotFound") || s.contains("缺失"),
                    "缺失文件应报 NotFound 类错误：{s}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// F6：读到的数据被翻转
// ---------------------------------------------------------------------------

#[test]
fn f6_corrupt_on_read_is_detected() {
    let d = TempDir::new("f6");
    // 先正常写入并落盘
    {
        let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
        for i in 0..20u32 {
            db.put(format!("k{i:03}").as_bytes(), &vec![(i % 251) as u8; 300])
                .unwrap();
        }
        db.flush().unwrap();
        db.close().unwrap();
    }

    // 打开后**再**武装"读会位翻转"（否则连 manifest/CURRENT 都读不出来）
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
    fs.arm(FaultConfig {
        corrupt_on_read: Some((0, 1.0)),
        ..FaultConfig::none()
    });
    let mut corrupted = 0;
    for i in 0..20u32 {
        let want = vec![(i % 251) as u8; 300];
        match db.get(format!("k{i:03}").as_bytes()) {
            // 关键断言：**不允许静默返回错值**
            Ok(Some(v)) => assert_eq!(v, want, "位翻转绝不能被当成正常数据返回"),
            Ok(None) => {}
            Err(_) => corrupted += 1, // 被任一校验（CRC/保留位/长度）检出即可
        }
    }
    assert!(corrupted > 0, "应有读被检出为损坏，而不是静默返回错值");
}

// ---------------------------------------------------------------------------
// F7：空间不足
// ---------------------------------------------------------------------------

#[test]
fn f7_enospc_fails_write_and_restart_is_consistent() {
    let d = TempDir::new("f7");
    let fs = faulty(FaultConfig {
        enospc_after_bytes: Some(8 * 1024),
        ..FaultConfig::none()
    });
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        let mut err = None;
        for i in 0..200u32 {
            if let Err(e) = db.put(format!("k{i:04}").as_bytes(), &vec![7u8; 1024]) {
                err = Some(e);
                break;
            }
        }
        let e = err.expect("写满后必须报错，不能静默丢数据");
        let s = format!("{e}");
        assert!(
            s.contains("no_space") || s.contains("NoSpace") || s.contains("io"),
            "应上报空间不足：{s}"
        );
    }
    fs.simulate_crash().unwrap();

    // 重启后必须能打开，且已写入的数据正确
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    let mut ok = 0;
    for i in 0..200u32 {
        if let Ok(Some(v)) = db.get(format!("k{i:04}").as_bytes()) {
            assert_eq!(v, vec![7u8; 1024], "k{i:04} 值必须正确");
            ok += 1;
        }
    }
    assert!(ok > 0, "至少有一部分数据存活");
}

// ---------------------------------------------------------------------------
// F8：truncate 失败（恢复期）
// ---------------------------------------------------------------------------

#[test]
fn f8_truncate_fail_reports_error_not_panic() {
    let d = TempDir::new("f8");
    // 先造一个尾部撕裂的 WAL
    {
        let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
        for i in 0..10u32 {
            db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        db.close().unwrap();
    }
    // 追加垃圾字节模拟撕裂尾部
    let wal = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().ends_with(".log"))
        .map(|e| e.path());
    if let Some(p) = wal {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&[0xAB; 16]).unwrap();
    }

    // 打开时 truncate 失败：必须报错或正常恢复，**绝不能 panic**
    let fs = faulty(FaultConfig {
        truncate_fail: true,
        ..FaultConfig::none()
    });
    match DB::open_with_io(opts(d.dir()), as_backend(&fs)) {
        Ok(db) => {
            // 若容忍了撕裂尾部，数据仍须正确
            for i in 0..10u32 {
                if let Ok(Some(v)) = db.get(format!("k{i:03}").as_bytes()) {
                    assert_eq!(v, b"v");
                }
            }
        }
        Err(e) => {
            let s = format!("{e}");
            assert!(!s.is_empty(), "错误信息不能为空");
        }
    }
}

// ---------------------------------------------------------------------------
// F7 的补充：ENOSPC 必须**转只读**（fail-stop），而不是让调用方反复重试
// ---------------------------------------------------------------------------

/// 08 篇 §8：`NoSpace`/`Io`/`PermissionDenied` 属于写入侧不可恢复故障，
/// 一旦出现必须转只读 —— 读仍可用，写快速失败且错误类型变成 `ReadOnly`。
///
/// 这条与 f7 互补：f7 验证"报错 + 重启一致"，这里验证"**之后所有写都被快速拒绝**"。
/// 少了 fail-stop，调用方会对着一个必然失败的操作反复重试（每个 put 都要走一遍
/// 已经写不动的 WAL），把一次磁盘满放大成持续的写风暴。
#[test]
fn f7b_enospc_turns_db_read_only() {
    let d = TempDir::new("f7b");
    let fs = faulty(FaultConfig {
        enospc_after_bytes: Some(8 * 1024),
        ..FaultConfig::none()
    });
    let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();

    // 先写一点成功的数据
    let mut written = Vec::new();
    let mut first_err = None;
    for i in 0..200u32 {
        let k = format!("k{i:04}");
        match db.put(k.as_bytes(), &vec![7u8; 1024]) {
            Ok(()) => written.push(k),
            Err(e) => {
                first_err = Some(e);
                break;
            }
        }
    }
    let e = first_err.expect("写满后必须报错");
    assert!(
        format!("{e}").contains("no_space") || format!("{e}").contains("NoSpace"),
        "首个错误应是空间不足：{e}"
    );

    // 之后**必须**快速失败为 ReadOnly（不是又一个 Io 错误）
    let mut read_only_hits = 0;
    for i in 200..210u32 {
        match db.put(format!("k{i:04}").as_bytes(), b"x") {
            Err(e) => {
                let s = format!("{e}");
                assert!(
                    s.contains("只读") || s.contains("read-only") || s.contains("ReadOnly"),
                    "ENOSPC 之后必须转只读，实际错误：{s}"
                );
                read_only_hits += 1;
            }
            Ok(()) => panic!("磁盘已满却写成功了？"),
        }
    }
    assert_eq!(read_only_hits, 10, "每次写都应被快速拒绝");

    // 读仍然可用（这是 fail-stop 的关键：只停写，不停读）
    for k in &written {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().unwrap(),
            vec![7u8; 1024],
            "{k} 在只读状态下必须仍可读"
        );
    }
}

// ---------------------------------------------------------------------------
// table cache 不得泄漏打开的文件（08 篇 §11 第 9 项）
// ---------------------------------------------------------------------------

/// 短跑版"fd 不泄漏"判据：`open_tables` 必须**回落到基线**，不随访问次数增长。
///
/// 24 小时长跑要专用机，但"是否泄漏"在本机就能判定：反复打开/关闭 SST 之后，
/// table cache 的打开文件数必须回到缓存上限以内，而不是一路涨上去。
#[test]
fn open_tables_returns_to_baseline_without_leaking() {
    let d = TempDir::new("fdleak");
    let mut o = opts(d.dir());
    o.compaction_enabled = false;
    o.table_cache_open_files = 8; // 小缓存，强制淘汰
    let db = DB::open(o).unwrap();

    for i in 0..2_000u32 {
        db.put(format!("k{i:05}").as_bytes(), &[(i % 251) as u8; 200])
            .unwrap();
        if (i + 1) % 200 == 0 {
            db.flush().unwrap();
        }
    }
    db.flush().unwrap();

    let mut samples = Vec::new();
    for _round in 0..4u32 {
        for i in 0..2_000u32 {
            let _ = db.get(format!("k{i:05}").as_bytes()).unwrap();
        }
        let open = db.stats().open_tables;
        samples.push(open);
        assert!(
            open <= 8,
            "table cache 打开文件数 {open} 超过上限 8（fd 泄漏）"
        );
    }
    // 后两轮不得继续增长
    assert!(
        samples[3] <= samples[1],
        "打开文件数在漂移（{samples:?}），疑似 fd 泄漏"
    );
}
