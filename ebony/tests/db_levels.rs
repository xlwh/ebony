//! P2 端到端：分层 compaction 之后，读写仍然正确。
//!
//! 这些用例回答一个具体问题：**接入 compaction 之后，P1 建立的读写语义是否还成立**。
//! 覆盖：
//!
//! - 数据被压到 L1+ 之后仍可读（多层读路径）；
//! - 覆盖写/删除在 compaction 前后都取最新值；
//! - compaction 之后重启（manifest + SST）数据完整；
//! - L0 文件数不会无限增长（compaction 真的在推进）。

use ebony::{Options, DB};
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
            std::env::temp_dir().join(format!("ebony-lvl-{}-{}-{}", std::process::id(), tag, n));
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

/// 小参数：写几次就 flush、两个 L0 文件就压，便于在测试里快速进入多层状态。
fn small_opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 注意：不能设成 <= Arena 首块（4KB）的大小，否则 `approximate_size()`
    // 从第一次写入起就超阈值，每次 put 都会触发 flush（性能灾难）。
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 64 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o
}

#[test]
fn compaction_moves_data_down_and_reads_still_work() {
    let d = TempDir::new("down");
    let db = DB::open(small_opts(d.dir())).unwrap();

    let n = 2000u32;
    for i in 0..n {
        db.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();

    // 数据被压到更深层：L0 不应该攒下 2000 条对应的一堆文件
    assert!(
        db.l0_file_count() <= 2,
        "L0 文件数应被 compaction 控制住，实际 {}",
        db.l0_file_count()
    );

    for i in 0..n {
        assert_eq!(
            db.get(format!("k{i:05}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes()),
            "第 {i} 条在 compaction 之后读错"
        );
    }
}

#[test]
fn overwrite_and_delete_across_levels() {
    let d = TempDir::new("overwrite");
    let db = DB::open(small_opts(d.dir())).unwrap();

    // 第一批写入并压实
    for i in 0..500u32 {
        db.put(format!("k{i:05}").as_bytes(), b"old").unwrap();
    }
    db.flush().unwrap();

    // 覆盖一半、删除四分之一
    for i in 0..500u32 {
        if i % 2 == 0 {
            db.put(format!("k{i:05}").as_bytes(), b"new").unwrap();
        } else if i % 4 == 1 {
            db.delete(format!("k{i:05}").as_bytes()).unwrap();
        }
    }
    db.flush().unwrap();

    for i in 0..500u32 {
        let got = db.get(format!("k{i:05}").as_bytes()).unwrap();
        if i % 2 == 0 {
            assert_eq!(got.as_deref(), Some(&b"new"[..]), "k{i} 应被覆盖");
        } else if i % 4 == 1 {
            assert!(got.is_none(), "k{i} 应被删除");
        } else {
            assert_eq!(got.as_deref(), Some(&b"old"[..]), "k{i} 应保持旧值");
        }
    }
}

#[test]
fn reopen_after_compaction_keeps_everything() {
    let d = TempDir::new("reopen");
    let n = 800u32;
    {
        let db = DB::open(small_opts(d.dir())).unwrap();
        for i in 0..n {
            db.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
                .unwrap();
        }
        db.flush().unwrap();
        // 再写一批不 flush 的，走 WAL 恢复
        for i in n..(n + 100) {
            db.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
                .unwrap();
        }
    }

    let db = DB::open(small_opts(d.dir())).unwrap();
    for i in 0..(n + 100) {
        assert_eq!(
            db.get(format!("k{i:05}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes()),
            "重启后第 {i} 条丢失或错误"
        );
    }
}

#[test]
fn scan_is_correct_across_levels() {
    let d = TempDir::new("scan");
    let db = DB::open(small_opts(d.dir())).unwrap();
    for i in 0..300u32 {
        db.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    // 覆盖一部分，确保 scan 取到最新
    for i in (0..300u32).step_by(3) {
        db.put(format!("k{i:05}").as_bytes(), b"updated").unwrap();
    }
    db.flush().unwrap();

    let rows = db.scan().unwrap();
    assert_eq!(rows.len(), 300, "scan 应返回全部存活 key");
    for (k, v) in &rows {
        let key = String::from_utf8_lossy(k).to_string();
        let idx: u32 = key[1..].parse().unwrap();
        if idx % 3 == 0 {
            assert_eq!(v, b"updated", "{key} 应为更新后的值");
        } else {
            assert_eq!(v, format!("v{idx}").as_bytes(), "{key} 值错误");
        }
    }
    // 顺序必须是升序
    let mut sorted = rows.clone();
    sorted.sort();
    assert_eq!(rows, sorted, "scan 结果必须按 key 升序");
}

#[test]
fn compaction_disabled_still_correct() {
    // 关掉 compaction 时行为应退化为纯 L0（数据仍然正确）
    let d = TempDir::new("nocompact");
    let mut o = small_opts(d.dir());
    o.compaction_enabled = false;
    o.write_buffer_bytes = 16 * 1024; // 最小合法值（>= 4 个 block）
    let db = DB::open(o).unwrap();
    for i in 0..300u32 {
        db.put(format!("k{i:05}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    assert!(db.l0_file_count() >= 1);
    for i in 0..300u32 {
        assert_eq!(
            db.get(format!("k{i:05}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i}").as_bytes())
        );
    }
}
