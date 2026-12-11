//! 05 篇 §9 的 **R1~R8 八个 GC 崩溃点**。
//!
//! 判定口径（与 11 篇 §4 一致）：**契约内的丢数据不算失败**，失败的是
//! "撕裂写 / 错值 / 无法启动 / 段文件泄漏"。
//!
//! | 点 | 位置 | 本文件覆盖方式 |
//! |---|---|---|
//! | R1 | 分配 offset 后、vLog fsync 前 | `crash_matrix::c1_*`（C1） |
//! | R2 | vLog fsync 后、WAL fsync 前 | `crash_matrix::c2_*`（C2） |
//! | R3 | GC 拷贝中（新段半成品） | `crash_matrix::c9_*`（C9）+ 本文件 `r3_*` |
//! | R4 | ref 回写到 memtable 后、flush 前 | `crash_matrix::c10_*`（C10） |
//! | R5 | 回写 L0 已 flush、manifest 提交前 | **不出现**：`gc_once` 在"回写 ref"与
//! |    |  | "提交 DropSegment"之间**不触发 flush**（ref 只进 memtable），见下 |
//! | R6 | manifest 提交后、unlink 前 | 本文件 `r6_*`（孤儿段必须被清理） |
//! | R7 | unlink 后 | 本文件 `r7_*` + `vlog_invariants::i5_*` |
//! | R8 | 段文件头损坏 | 本文件 `r8_*`（错误隔离，不传染） |
//!
//! R5 为什么不出现：`gc_once` 的序列是「拷贝 → 回写 ref（进 memtable）→ C10 →
//! 提交 DropSegment → unlink」。中间没有任何 `flush()`，所以"回写已经 flush 成
//! L0 但 manifest 还没提交"这个中间态不存在；若将来把回写改成"先 flush 再提交"，
//! R5 才会成为独立崩溃点（届时必须补测）。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, WriteBatch, DB};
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
            std::env::temp_dir().join(format!("ebony-gcr-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    fn segments(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".vlog"))
            .collect();
        v.sort();
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 8;
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 256 * 1024;
    o.vlog_gc_threshold = 1e-9;
    o.vlog_gc_min_bytes = 0;
    o.io_rate_limit_bytes_per_sec = 0;
    o.sync_writes = false;
    o
}

fn faulty(point: Option<CrashPoint>) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            crash_at: point,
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

/// 铺数据：每轮覆盖一部分，制造 vLog 垃圾与多个 sealed 段。
fn seed(db: &mut DB, rounds: u32) {
    for round in 0..rounds {
        let mut b = WriteBatch::new();
        for i in 0..200u32 {
            b.put(
                format!("k{i:04}").as_bytes(),
                &vec![((i + round * 7) % 251) as u8; 512],
            );
        }
        db.write_batch(&b).unwrap();
        db.flush().unwrap();
    }
}

// ---------------------------------------------------------------------------
// R3：GC 拷贝中崩溃（新段半成品）
// ---------------------------------------------------------------------------

/// R3：崩溃在"新段已写一半"时 —— 恢复后新段按 `committed_len` 截断，
/// **旧段完好**，所有 key 可读。
#[test]
fn r3_crash_during_gc_copy_keeps_old_segment() {
    let d = TempDir::new("r3");
    let fs = faulty(None);
    {
        let mut db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        seed(&mut db, 6);
        // 从这里开始注入
        fs.arm(FaultConfig {
            crash_at: Some(CrashPoint::DuringGcCopy),
            ..FaultConfig::none()
        });
        let mut hit = false;
        for _ in 0..10 {
            match db.gc_once() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    hit = true;
                    break;
                }
            }
        }
        assert!(hit, "GC 拷贝期间的崩溃必须被注入");
    }
    fs.simulate_crash().unwrap();

    // 恢复：所有 key 必须可读（旧段完好，走旧 ref）
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for i in 0..200u32 {
        let v = db
            .get(format!("k{i:04}").as_bytes())
            .unwrap()
            .unwrap_or_else(|| panic!("k{i:04} 在 R3 崩溃后必须可读"));
        assert_eq!(v.len(), 512);
    }
}

// ---------------------------------------------------------------------------
// R6：manifest 已提交、unlink 前崩溃 → 孤儿段必须被清理
// ---------------------------------------------------------------------------

/// R6：`DropSegment` 已提交但段文件还没删就崩溃 —— 重启后该段是**孤儿**，
/// 必须被清理，否则**永久泄漏一整个段**（默认 512MB）。
///
/// 构造方式：正常跑完 GC（段被删），然后手工把该段文件"复活"（模拟崩溃发生在
/// unlink 之前），重启后 `cleanup_dir` 必须把它删掉。
#[test]
fn r6_orphan_segment_after_manifest_commit_is_cleaned() {
    let d = TempDir::new("r6");
    let (seg_id, freed) = {
        let mut db = DB::open(opts(d.dir())).unwrap();
        seed(&mut db, 6);
        // 回收掉至少一段（一次 `gc_once` 就够，垃圾率已远超阈值）
        let o = db
            .gc_once()
            .unwrap()
            .expect("应至少回收一个段（垃圾率已远超阈值）");
        (o.seg_id, o.freed_bytes)
    };
    let name = format!("{seg_id:08}.vlog");
    assert!(!d.dir().join(&name).exists(), "GC 完成后段文件应已删除");

    // 模拟"manifest 已提交、unlink 前崩溃"：把文件重新造出来（内容无所谓，
    // 因为 manifest 已经不引用它 —— 这正是孤儿）
    std::fs::write(d.dir().join(&name), vec![0u8; freed as usize]).unwrap();
    assert!(d.dir().join(&name).exists());

    // 重启：孤儿必须被清理
    let db = DB::open(opts(d.dir())).unwrap();
    assert!(
        !d.dir().join(&name).exists(),
        "R6：manifest 未引用的段文件必须在打开时被清理（否则永久泄漏 {freed} 字节）"
    );
    // 数据仍然完好
    let db = db;
    for i in 0..200u32 {
        assert!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().is_some(),
            "k{i:04} 必须可读"
        );
    }
}

/// R6 的反面：**被引用的**段绝不能被清理（否则丢数据）。
#[test]
fn r6_live_segments_are_never_cleaned() {
    let d = TempDir::new("r6b");
    {
        let mut db = DB::open(opts(d.dir())).unwrap();
        seed(&mut db, 3);
    }
    let before = d.segments();
    assert!(!before.is_empty(), "应有 vLog 段");
    let db = DB::open(opts(d.dir())).unwrap();
    let after = d.segments();
    for name in &before {
        assert!(
            after.contains(name),
            "被 manifest 引用的段 {name} 不得被清理（会丢数据）"
        );
    }
    for i in 0..200u32 {
        assert!(db.get(format!("k{i:04}").as_bytes()).unwrap().is_some());
    }
}

// ---------------------------------------------------------------------------
// R7：unlink 之后
// ---------------------------------------------------------------------------

/// R7：GC 完成（段已 unlink）后，manifest 已含新 ref、旧段不再被引用 ——
/// 所有 key 可读，且重启后依然可读。
#[test]
fn r7_after_unlink_everything_readable() {
    let d = TempDir::new("r7");
    let mut db = DB::open(opts(d.dir())).unwrap();
    seed(&mut db, 6);

    let mut rounds = 0;
    while let Some(_o) = db.gc_once().unwrap() {
        rounds += 1;
        assert!(rounds < 500, "GC 不收敛");
    }
    assert!(rounds >= 1, "应至少回收一个段");

    for i in 0..200u32 {
        assert!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().is_some(),
            "k{i:04} 在 R7 之后必须可读"
        );
    }
    drop(db);
    // 重启后仍可读（manifest 与文件系统一致）
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..200u32 {
        assert!(db.get(format!("k{i:04}").as_bytes()).unwrap().is_some());
    }
}

// ---------------------------------------------------------------------------
// R8：段文件头损坏 → 错误隔离，不传染
// ---------------------------------------------------------------------------

/// R8：某段的**首 entry** 损坏 ⇒ 依赖该段的 key 报错，其它段上的 key 照常可读，
/// 且不 panic、不返回错值。
///
/// "不传染"是这条的关键：一个坏段不能把整个库变成不可用。
#[test]
fn r8_corrupt_segment_isolates_errors() {
    let d = TempDir::new("r8");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        // 写到跨多个段
        for i in 0..800u32 {
            db.put(format!("k{i:04}").as_bytes(), &vec![(i % 251) as u8; 512])
                .unwrap();
        }
        db.flush().unwrap();
    }
    let segs = d.segments();
    assert!(
        segs.len() >= 2,
        "需要多个段才能验证隔离，实际 {}",
        segs.len()
    );

    // 破坏**最早**的段：翻掉第一条 entry 的 CRC 字段（entry 头 4B 是 crc）
    let victim = d.dir().join(&segs[0]);
    let mut raw = std::fs::read(&victim).unwrap();
    assert!(raw.len() > 16);
    raw[0] ^= 0xFF;
    std::fs::write(&victim, &raw).unwrap();

    let db = DB::open(opts(d.dir())).expect("单个段损坏不应导致无法打开");
    let mut errs = 0;
    let mut oks = 0;
    for i in 0..800u32 {
        match db.get(format!("k{i:04}").as_bytes()) {
            Ok(Some(v)) => {
                assert_eq!(v.len(), 512, "读到的值长度必须正确（不得返回错值）");
                oks += 1;
            }
            Ok(None) => panic!("k{i:04} 不该被判为不存在"),
            Err(e) => {
                let msg = format!("{e}");
                assert!(
                    msg.contains("vlog")
                        || msg.contains("段")
                        || msg.contains("crc")
                        || msg.contains("损坏"),
                    "错误信息应指明段损坏：{msg}"
                );
                errs += 1;
            }
        }
    }
    assert!(errs > 0, "坏段上的 key 必须报错");
    assert!(oks > 0, "其它段上的 key 必须仍可读（错误不传染）");
}

// ---------------------------------------------------------------------------
// 05 篇 §11 第 5 项：unlink 一定晚于 manifest 提交
// ---------------------------------------------------------------------------

/// 用 C10（ref 已回写、`DropSegment` **未**提交）注入崩溃，重启后段文件必须
/// **仍然存在** —— 这就是"unlink 晚于 manifest 提交"的直接证据。
///
/// 若实现把 unlink 放在提交之前，这里就会看到"文件没了但 manifest 还引用它"，
/// 重启后读该段直接 `SegmentMissing`（静默丢数据）。
#[test]
fn unlink_happens_only_after_manifest_commit() {
    let d = TempDir::new("order");
    let fs = faulty(None);
    let segs_before;
    {
        let mut db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        seed(&mut db, 6);
        segs_before = d.segments();
        assert!(!segs_before.is_empty());

        fs.arm(FaultConfig {
            crash_at: Some(CrashPoint::AfterGcRefRewrite),
            ..FaultConfig::none()
        });
        let mut hit = false;
        for _ in 0..10 {
            match db.gc_once() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    hit = true;
                    break;
                }
            }
        }
        assert!(hit, "C10 崩溃必须被注入");
    }
    fs.simulate_crash().unwrap();

    // 崩溃发生在 DropSegment 提交之前 ⇒ 所有段文件都还在
    let after = d.segments();
    for name in &segs_before {
        assert!(
            after.contains(name),
            "manifest 未提交 DropSegment 之前，段 {name} 绝不能被 unlink"
        );
    }
    // 数据全部可读（走旧 ref）
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..200u32 {
        assert!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().is_some(),
            "k{i:04} 必须可读（GC 未提交，数据应走旧 ref）"
        );
    }
}
