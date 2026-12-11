//! M0.3 流式扫描游标：功能与语义验收。
//!
//! 峰值内存的确定性证据在 `scan_cursor_mem.rs`（用追踪分配器，不靠 RSS）。
//!
//! 这里守的是**语义等价**：游标分批拼起来必须与 `scan_range` 逐字节一致，
//! 且不重复、不遗漏、严格升序。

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
            std::env::temp_dir().join(format!("ebony-cur-{}-{}-{}", std::process::id(), tag, n));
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
    o.sync_writes = false;
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 128 * 1024;
    o.levels.l0_soft_files = 1000;
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    o
}

fn collect_cursor(db: &DB, lo: &[u8], hi: &[u8], batch: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut c = db.scan_cursor(lo, hi);
    let mut out = Vec::new();
    loop {
        let rows = c.next_batch(batch).unwrap();
        if rows.is_empty() {
            break;
        }
        out.extend(rows);
    }
    assert!(c.is_done(), "游标应当报告已扫完");
    out
}

#[test]
fn cursor_matches_scan_range_exactly() {
    let tmp = TempDir::new("diff");
    let db = DB::open(opts(tmp.dir())).unwrap();

    for i in 0..5000u32 {
        db.put(format!("k{i:06}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    // 再写一批只留在 memtable 里的（验证 memtable 部分也被游标覆盖）。
    for i in 5000..6000u32 {
        db.put(format!("k{i:06}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }

    // 全库：各种批大小都必须与 scan() 一致。
    let full = db.scan().unwrap();
    for batch in [1usize, 2, 7, 64, 1000, 100_000] {
        let got: Vec<(Vec<u8>, Vec<u8>)> = {
            let mut c = db.scan_cursor_all();
            let mut out = Vec::new();
            loop {
                let rows = c.next_batch(batch).unwrap();
                if rows.is_empty() {
                    break;
                }
                out.extend(rows);
            }
            out
        };
        assert_eq!(got, full, "batch={batch} 时游标结果与 scan() 不一致");
    }

    // 区间：与 scan_range 一致（含边界情况）。
    let cases: &[(&[u8], &[u8])] = &[
        (b"k000100", b"k000200"),
        (b"k000000", b"k999999"),
        (b"k005999", b"k006000"),
        (b"a", b"z"),
        (b"k005999", b"k005999"), // 空区间
    ];
    for (lo, hi) in cases {
        let want = db.scan_range(lo, hi).unwrap();
        for batch in [1usize, 3, 128, 99_999] {
            let got = collect_cursor(&db, lo, hi, batch);
            assert_eq!(
                got,
                want,
                "区间 [{}, {}) batch={batch} 与 scan_range 不一致",
                String::from_utf8_lossy(lo),
                String::from_utf8_lossy(hi)
            );
        }
    }
}

#[test]
fn cursor_is_strictly_ascending_and_complete() {
    let tmp = TempDir::new("order");
    let db = DB::open(opts(tmp.dir())).unwrap();

    for i in 0..3000u32 {
        db.put(format!("p{i:05}").as_bytes(), b"x").unwrap();
    }
    // 删掉一部分，制造墓碑（游标必须跳过它们）。
    for i in (0..3000u32).step_by(7) {
        db.delete(format!("p{i:05}").as_bytes()).unwrap();
    }
    db.flush().unwrap();

    let mut c = db.scan_cursor_all();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    loop {
        let rows = c.next_batch(13).unwrap();
        if rows.is_empty() {
            break;
        }
        for (k, _) in rows {
            if let Some(last) = seen.last() {
                assert!(last < &k, "游标返回了非升序/重复的 key");
            }
            seen.push(k);
        }
    }

    let expected: Vec<Vec<u8>> = (0..3000u32)
        .filter(|i| i % 7 != 0)
        .map(|i| format!("p{i:05}").into_bytes())
        .collect();
    assert_eq!(seen, expected, "游标漏键或多键");
}

/// 游标在**扫描过程中发生 flush** 时仍必须正确。
///
/// 每批重新读版本 ⇒ 新 flush 出来的 SST 会被看到；`after` 排他下界保证不重复。
#[test]
fn cursor_survives_flush_between_batches() {
    let tmp = TempDir::new("flushmid");
    let db = DB::open(opts(tmp.dir())).unwrap();

    for i in 0..2000u32 {
        db.put(format!("f{i:05}").as_bytes(), b"v0").unwrap();
    }
    db.flush().unwrap();

    let mut c = db.scan_cursor_all();
    let mut seen: Vec<Vec<u8>> = Vec::new();

    let mut first = true;
    loop {
        let rows = c.next_batch(100).unwrap();
        if rows.is_empty() {
            break;
        }
        for (k, v) in rows {
            if let Some(last) = seen.last() {
                assert!(last < &k, "flush 交错后出现非升序/重复");
            }
            assert_eq!(v, b"v0", "值被串改");
            seen.push(k);
        }
        if first {
            // 第一批之后插入新数据并 flush：游标后续批次应能看到它们。
            first = false;
            for i in 2000..2200u32 {
                db.put(format!("f{i:05}").as_bytes(), b"v0").unwrap();
            }
            db.flush().unwrap();
        }
    }

    // 原有 2000 条一条都不能少；新插入的 200 条允许出现（活视图口径）。
    for i in 0..2000u32 {
        let key = format!("f{i:05}").into_bytes();
        assert!(seen.contains(&key), "flush 交错后漏掉了旧键");
    }
    assert!(seen.len() <= 2200, "返回了不存在的键");
}

#[test]
fn cursor_handles_zero_batch_size_gracefully() {
    let tmp = TempDir::new("zero");
    let db = DB::open(opts(tmp.dir())).unwrap();
    for i in 0..50u32 {
        db.put(format!("z{i:03}").as_bytes(), b"v").unwrap();
    }
    let mut c = db.scan_cursor_all();
    // n=0 会被夹到 1，不能死循环也不能返回空。
    let mut total = 0;
    loop {
        let rows = c.next_batch(0).unwrap();
        if rows.is_empty() {
            break;
        }
        total += rows.len();
    }
    assert_eq!(total, 50);
}

/// 快照隔离（DD-083）：游标创建后发生 flush，**已存在的键一条都不能丢**。
///
/// 这是 COW 快照必须同时冻结 memtable 身份的原因：只冻结版本的话，flush 会把键
/// 从 memtable 搬到快照外的新 SST，剩余批次两头都看不到 ⇒ 键凭空消失。
#[test]
fn cursor_snapshot_never_loses_keys_across_flush() {
    let tmp = TempDir::new("snap");
    // 小 write buffer：让 flush 在扫描过程中真的发生。
    // 注意下限：写缓冲至少容纳 4 个 block（4×4096 = 16KiB），否则参数校验会拒绝。
    let mut o = opts(tmp.dir());
    o.write_buffer_bytes = 16 * 1024;
    let db = DB::open(o).unwrap();

    // 关键：**不 flush**，让这些键先待在 memtable 里 —— 这正是最容易被丢的场景。
    const N: u32 = 3000;
    for i in 0..N {
        db.put(format!("s{i:05}").as_bytes(), b"v").unwrap();
    }

    let mut c = db.scan_cursor_all();
    let mut seen: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();

    let mut first = true;
    loop {
        let rows = c.next_batch(37).unwrap();
        if rows.is_empty() {
            break;
        }
        for (k, _) in rows {
            if let Some(last) = seen.iter().next_back() {
                assert!(last < &k, "快照扫描出现非升序/重复");
            }
            seen.insert(k);
        }
        if first {
            first = false;
            // 第一批之后强制 flush：memtable 被换掉，旧对象只被快照引用着。
            db.flush().unwrap();
        }
    }

    // 一条都不能少。
    for i in 0..N {
        let key = format!("s{i:05}").into_bytes();
        assert!(
            seen.contains(&key),
            "flush 中途丢了键 {}（快照没有冻结 memtable 身份）",
            String::from_utf8_lossy(&key)
        );
    }
}

/// `scan_snapshot()` 是 O(1)：只做 `Arc` 引用计数，不克隆 Version。
#[test]
fn scan_snapshot_is_cheap_and_stable() {
    let tmp = TempDir::new("snapcheap");
    let db = DB::open(opts(tmp.dir())).unwrap();
    for i in 0..100u32 {
        db.put(format!("q{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();

    let a = db.scan_snapshot();
    // 快照之后写入 + flush，快照的**文件集合**不应改变。
    let files_before = a.version.files.len();
    for i in 100..200u32 {
        db.put(format!("q{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();
    assert_eq!(
        a.version.files.len(),
        files_before,
        "快照的版本被原地改动了（COW 失效）"
    );
    assert!(
        db.scan_snapshot().version.files.len() > files_before,
        "当前版本应当已经前进"
    );
}
