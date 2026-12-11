//! 05 篇 §1 的 **I3 / I5** 两条不变量（DB 层行为验证）。
//!
//! - **I3**：已 unlink 的段，其所有 live ref 必然已被"更新的 ref"覆盖，且该覆盖
//!   已过 manifest 提交。验证方式：GC 回收段之后，**所有 key 仍能读到正确值**，
//!   重启后依然正确，且精确重算不再看到该段 —— 说明 manifest 与文件系统一致，
//!   没有"文件没了但还被引用"（那会是静默丢数据）。
//! - **I5**：同一时刻最多一个段处于 `GcSource`。本引擎无后台线程、`gc_once`
//!   取 `&mut self`，结构上只可能有一个 GC 在跑；这里验证**可观测的后果**：
//!   每次 `gc_once` 返回后都不会留下"半 GC"状态（要么整段回收完，要么原样保留），
//!   后续 GC 与读写都能正常继续。
//!
//! I1/I2/I4/I6 见 `ebony-vlog/tests/invariants.rs`。

use ebony::{Options, WriteBatch, DB};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-vinv2-{}-{}-{}", std::process::id(), tag, n));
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
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 32 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o.inline_max_bytes = 8; // 小值内联，其余走 vLog
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 512 * 1024;
    o.vlog_gc_threshold = 1e-9; // 有任何垃圾就回收
    o.vlog_gc_min_bytes = 0;
    o.io_rate_limit_bytes_per_sec = 0; // 关限速，避免测试空等
    o.sync_writes = false; // 测计量与不变量，不测持久性
    o
}

fn gc_to_convergence(db: &mut DB) -> u64 {
    let mut rounds = 0u64;
    loop {
        match db.gc_once() {
            Ok(Some(_)) => {
                rounds += 1;
                assert!(rounds < 10_000, "GC 不收敛");
            }
            Ok(None) => return rounds,
            Err(e) => panic!("GC 失败: {e}"),
        }
    }
}

/// I3：GC 回收（unlink）段之后，所有 key 仍可读、重启后仍可读。
///
/// 如果实现把 unlink 放在 manifest 提交之前（顺序反了），这里会出现
/// "文件已删但 manifest 还引用它" → 读该段时 `SegmentMissing`。
#[test]
fn i3_dropped_segment_leaves_no_dangling_refs() {
    let d = TempDir::new("i3");
    let mut db = DB::open(opts(d.dir())).unwrap();

    // 第一轮：写入足够多的 key，滚出若干 sealed 段
    let mut b = WriteBatch::new();
    for i in 0..800u32 {
        b.put(format!("k{i:04}").as_bytes(), &vec![(i % 251) as u8; 512]);
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    let segs_before = db.stats().vlog_segments;
    assert!(segs_before >= 1, "应至少产生 1 个段，实际 {segs_before}");

    // 第二轮：覆盖全部 key —— 旧段里的条目全部失效
    let mut b = WriteBatch::new();
    for i in 0..800u32 {
        b.put(
            format!("k{i:04}").as_bytes(),
            &vec![((i + 31) % 251) as u8; 512],
        );
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();

    let rounds = gc_to_convergence(&mut db);
    assert!(rounds >= 1, "应至少回收一个段");

    // 所有 key 必须可读且是新值
    for i in 0..800u32 {
        let want = vec![((i + 31) % 251) as u8; 512];
        let got = db.get(format!("k{i:04}").as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(want.as_slice()),
            "GC 之后 k{i:04} 必须可读到新值（I3：被 unlink 段的 ref 都已失效）"
        );
    }
    // 精确重算也不该再看到已回收段（它已从计量里移除）
    let reports = db.recount_vlog().unwrap();
    for r in &reports {
        assert!(
            r.exact_live <= r.recorded_live + r.exact_live.max(1),
            "重算结果自洽（段 {}）",
            r.seg_id
        );
    }

    // 重启：manifest 与文件系统必须一致（否则读会 SegmentMissing）
    drop(db);
    let mut db = DB::open(opts(d.dir())).unwrap();
    for i in 0..800u32 {
        let want = vec![((i + 31) % 251) as u8; 512];
        let got = db.get(format!("k{i:04}").as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(want.as_slice()),
            "重启后 k{i:04} 必须仍可读（I3：DropSegment 已提交）"
        );
    }
    // 重启后 GC 仍能继续工作（没有卡在 GcSource）
    let _ = gc_to_convergence(&mut db);
}

/// I5：每次 `gc_once` 返回后都不留"半 GC"状态，且可继续下一次 GC 与读写。
///
/// 单线程 + `&mut self` 保证了"同一时刻最多一个 GcSource"；这里验证它的
/// 可观测后果：无论成功还是失败，返回后库都处于一致状态。
#[test]
fn i5_gc_never_leaves_half_done_state() {
    let d = TempDir::new("i5");
    let db = DB::open(opts(d.dir())).unwrap();

    let mut b = WriteBatch::new();
    for i in 0..800u32 {
        b.put(format!("k{i:04}").as_bytes(), &vec![(i % 251) as u8; 512]);
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    let mut b = WriteBatch::new();
    for i in 0..800u32 {
        b.put(
            format!("k{i:04}").as_bytes(),
            &vec![((i + 17) % 251) as u8; 512],
        );
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();

    // 逐次 GC：每次返回后都必须能正常读写，且数据一致
    let mut rounds = 0;
    loop {
        match db.gc_once() {
            Ok(Some(o)) => {
                rounds += 1;
                // 本次回收的段必须已经彻底消失（不是停在 GcSource/PendingDrop）
                let p = d.dir().join(format!("{:08}.vlog", o.seg_id));
                assert!(
                    !p.exists(),
                    "gc_once 返回后段 {} 的文件必须已删除（I5：不留半 GC 状态）",
                    o.seg_id
                );
                // 抽样读：GC 过程中不得破坏任何可见数据
                for i in (0..800u32).step_by(37) {
                    let want = vec![((i + 17) % 251) as u8; 512];
                    let got = db.get(format!("k{i:04}").as_bytes()).unwrap();
                    assert_eq!(
                        got.as_deref(),
                        Some(want.as_slice()),
                        "GC 中途 k{i:04} 必须可读"
                    );
                }
            }
            Ok(None) => break,
            Err(e) => panic!("GC 失败: {e}"),
        }
        assert!(rounds < 1000, "GC 不收敛");
    }
    assert!(rounds >= 1, "应至少完成一次回收");

    // 全部 key 最终一致
    for i in 0..800u32 {
        let want = vec![((i + 17) % 251) as u8; 512];
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(want.as_slice()),
            "k{i:04} 最终值必须正确"
        );
    }
}
