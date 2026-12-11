//! 04 篇 §1 的 **L2 / L4 / L6** 三条不变量（DB 层可观测的部分）。
//!
//! - **L2**：L0 文件之间可重叠；同一 key 多版本以 seqno 最大者为准。
//! - **L4**：compaction 的输出文件在 manifest 提交成功之前，不得被任何读路径引用。
//! - **L6**：任意时刻 L0 文件数 ≤ `l0_stop_files`（04 篇的 `l0_stop_writes_trigger`）。
//!
//! L1 见 `ebony/tests/l1_invariant.rs`；L3 与 L2 的排序细节见
//! `ebony-lsm/tests/version_invariants.rs`；**L5 在本 API 形态下不适用**（DD-058）。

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
            std::env::temp_dir().join(format!("ebony-li-{}-{}-{}", std::process::id(), tag, n));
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

/// 小文件、小写缓冲、**不自动 compaction**：便于人为制造多个重叠 L0 文件。
fn opts_no_compact(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 1000;
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    o.compaction_enabled = false;
    o.inline_max_bytes = 1024; // 校验要求 ≤ block_bytes/4；本用例的 value 都很小，仍全 inline
    o
}

/// 小文件 + 低水位：让 compaction 真的跑起来。
fn opts_compact(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.levels.base_level_bytes = 128 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 3;
    o.levels.l0_stop_files = 4;
    o.inline_max_bytes = 1024; // ≤ block_bytes/4（Options 校验规则）
    o
}

// ---------------------------------------------------------------------------
// L2
// ---------------------------------------------------------------------------

/// L2：同一 key 在多个**互相重叠**的 L0 文件里，必须返回 seqno 最大的版本。
///
/// 关键点：每个 flush 都产出一个包含 `dup` 的 L0 文件，三个文件的 key range
/// 完全相同（L2 明确允许 L0 重叠）。读路径若按文件顺序（而非 seqno）判断新旧，
/// 这里就会返回旧值 —— 而且是静默错值。
#[test]
fn l2_newest_version_wins_across_overlapping_l0_files() {
    let d = TempDir::new("l2");
    let db = DB::open(opts_no_compact(d.dir())).unwrap();

    for round in 0..3u32 {
        db.put(b"dup", format!("v{round}").as_bytes()).unwrap();
        db.flush().unwrap();
    }
    let files = db.stats().level_files[0];
    assert!(
        files >= 3,
        "应至少有 3 个重叠的 L0 文件（实际 {files}）—— 否则本用例没测到重叠"
    );
    assert_eq!(
        db.get(b"dup").unwrap().as_deref(),
        Some(b"v2".as_ref()),
        "必须返回最后一次写入的值（seqno 最大）"
    );

    // tombstone 也必须按"最新版本"生效，而不是被更旧的值盖住
    db.delete(b"dup").unwrap();
    db.flush().unwrap();
    assert_eq!(
        db.get(b"dup").unwrap(),
        None,
        "最新版本是 tombstone → 必须判不存在"
    );
}

/// L2：L0 重叠时**不同 key** 的旧值不能被新文件里的其它 key 影响。
#[test]
fn l2_overlap_does_not_leak_across_keys() {
    let d = TempDir::new("l2b");
    let db = DB::open(opts_no_compact(d.dir())).unwrap();

    db.put(b"a", b"a-old").unwrap();
    db.put(b"b", b"b-old").unwrap();
    db.flush().unwrap();
    // 第二轮只改 a：b 的旧值仍只在老文件里
    db.put(b"a", b"a-new").unwrap();
    db.flush().unwrap();

    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(b"a-new".as_ref()));
    assert_eq!(db.get(b"b").unwrap().as_deref(), Some(b"b-old".as_ref()));
}

// ---------------------------------------------------------------------------
// L4
// ---------------------------------------------------------------------------

/// L4：compaction **失败**（非崩溃）后，输出文件不得被 version 引用。
///
/// 手段：先灌数据造出多个 L0 文件，然后让所有写入返回 ENOSPC，再触发 compaction。
/// 断言：compaction 报错、文件集合与失败前完全一致、所有数据仍可读。
///
/// 这条与 C7（`DuringCompaction`）互补：C7 测"崩溃重启后孤儿被清理"，
/// 这里测"同一进程内失败后旧版本必须完好无损"。
#[test]
fn l4_failed_compaction_does_not_publish_outputs() {
    let d = TempDir::new("l4");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let backend = Arc::clone(&fs) as Arc<dyn IoBackend>;

    let db = DB::open_with_io(opts_compact(d.dir()), backend).unwrap();
    let mut want: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for round in 0..3u32 {
        for i in 0..40u32 {
            let k = format!("k{i:03}").into_bytes();
            let v = format!("r{round}-v{i}").into_bytes();
            db.put(&k, &v).unwrap();
            want.retain(|(kk, _)| kk != &k);
            want.push((k, v));
        }
        db.flush().unwrap();
    }
    let before = db.stats();

    // 从这里开始所有写入都 ENOSPC：compaction 的输出必然写不出来
    fs.arm(FaultConfig {
        enospc_after_bytes: Some(0),
        ..FaultConfig::none()
    });

    let err = db.compact_range(b"", b"zzzz");
    assert!(
        err.is_err(),
        "输出写不出来时 compact_range 必须报错，而不是假装成功"
    );

    let after = db.stats();
    assert_eq!(
        after.level_files, before.level_files,
        "失败的 compaction 不得让任何输出文件进入 version"
    );
    assert_eq!(
        after.sst_bytes, before.sst_bytes,
        "失败的 compaction 不得改变 SST 字节统计"
    );

    // 旧版本必须完好：数据一条都不能少、不能错
    for (k, v) in &want {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "compaction 失败后 {} 必须仍可读到旧值",
            String::from_utf8_lossy(k)
        );
    }
}

/// L4 的持久化侧面：失败的 compaction 之后**重启**，数据仍完整，
/// 且孤儿输出不会被 manifest 引用。
#[test]
fn l4_restart_after_failed_compaction_keeps_old_version() {
    let d = TempDir::new("l4b");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let backend = Arc::clone(&fs) as Arc<dyn IoBackend>;

    let mut want: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    {
        let db = DB::open_with_io(opts_compact(d.dir()), backend).unwrap();
        for round in 0..3u32 {
            for i in 0..30u32 {
                let k = format!("k{i:03}").into_bytes();
                let v = format!("r{round}-v{i}").into_bytes();
                db.put(&k, &v).unwrap();
                want.retain(|(kk, _)| kk != &k);
                want.push((k, v));
            }
            db.flush().unwrap();
        }
        fs.arm(FaultConfig {
            enospc_after_bytes: Some(0),
            ..FaultConfig::none()
        });
        assert!(db.compact_range(b"", b"zzzz").is_err());
    }

    // 重启（干净后端）：manifest 里没有孤儿输出，数据完整
    let db = DB::open(opts_compact(d.dir())).unwrap();
    for (k, v) in &want {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "重启后 {} 必须仍可读",
            String::from_utf8_lossy(k)
        );
    }
}

// ---------------------------------------------------------------------------
// L6
// ---------------------------------------------------------------------------

/// L6：L0 文件数在**每次写返回后**都不得超过 `l0_stop_files`。
///
/// 我们的实现没有后台线程，压力到达 Stop 水位时**同步** flush + compaction 泄压，
/// 而不是把调用方阻塞住。这不变量要求的是"最终不得超过"，所以写返回后必须已泄压。
#[test]
fn l6_l0_file_count_never_exceeds_stop_trigger() {
    let d = TempDir::new("l6");
    let stop = 4usize;
    let mut o = opts_compact(d.dir());
    o.levels.l0_stop_files = stop;
    let db = DB::open(o).unwrap();

    for round in 0..60u32 {
        let k = format!("k{:03}", round % 25).into_bytes();
        let v = vec![(round % 251) as u8; 200];
        db.put(&k, &v).unwrap();
        let n = db.stats().level_files[0];
        assert!(
            n <= stop,
            "第 {round} 次写返回后 L0 文件数 {n} 超过 stop 水位 {stop}"
        );
    }
}

/// L6 在**无法泄压**的配置下同样必须成立：`compaction_enabled=false` 时
/// 引擎不能靠 compaction 降 L0，因此到 Stop 水位后必须**显式拒绝写**，
/// 而不是静默把 L0 堆过水位（DD-058）。
#[test]
fn l6_compaction_disabled_refuses_writes_at_stop() {
    let d = TempDir::new("l6c");
    let stop = 3usize;
    let mut o = opts_no_compact(d.dir());
    o.levels.l0_soft_files = 1;
    o.levels.l0_slow_files = 2;
    o.levels.l0_stop_files = stop;
    let db = DB::open(o).unwrap();

    let mut max_l0 = 0usize;
    let mut stalled = None;
    for round in 0..80u32 {
        match db.put(format!("k{:03}", round % 20).as_bytes(), &vec![9u8; 1024]) {
            Ok(()) => {}
            Err(e) => {
                stalled = Some(format!("{e}"));
                break;
            }
        }
        max_l0 = max_l0.max(db.stats().level_files[0]);
    }
    let msg = stalled.expect("compaction 关闭时到达 Stop 水位后必须拒绝写");
    assert!(
        msg.contains("水位") || msg.contains("Stalled") || msg.contains("拒绝"),
        "拒绝原因应指明是水位问题，实际：{msg}"
    );
    assert!(
        max_l0 <= stop,
        "L0 文件数峰值 {max_l0} 超过 stop 水位 {stop} —— L6 被违反"
    );
    // 被拒绝的写不能留下副作用：已写入的数据必须完整可读
    for i in 0..20u32 {
        let k = format!("k{i:03}");
        assert!(
            db.get(k.as_bytes()).unwrap().is_some(),
            "{k} 应可读（被拒绝的是后来的写，不能影响已有数据）"
        );
    }
}
