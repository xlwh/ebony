//! M0.3 验收：**游标的峰值内存与范围大小无关**（只与批大小成正比）。
//!
//! # 为什么单独一个测试二进制
//!
//! 本文件装了全局追踪分配器。Cargo 让同一文件的测试并行跑，而全局计数器会被
//! 并行用例互相污染 ⇒ 本文件**只放一个 `#[test]`**，保证计数干净。
//!
//! # 为什么不用 RSS
//!
//! RSS 受分配器保留策略影响（`free` 之后不一定还给 OS），在不同平台上表现不一致，
//! 断言容易变成"看心情通过"。这里直接统计**分配器层面的存活字节峰值**，
//! 是确定性的。

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

struct Tracking;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let cur = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(cur, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let np = unsafe { System.realloc(ptr, layout, new_size) };
        if !np.is_null() {
            if new_size >= layout.size() {
                let grow = new_size - layout.size();
                let cur = LIVE.fetch_add(grow, Ordering::Relaxed) + grow;
                PEAK.fetch_max(cur, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        np
    }
}

#[global_allocator]
static ALLOC: Tracking = Tracking;

/// 把峰值重置为"当前存活字节"，返回该基线。
fn reset_peak() -> usize {
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    base
}

fn peak_since(base: usize) -> usize {
    PEAK.load(Ordering::Relaxed).saturating_sub(base)
}

use ebony::{Options, DB};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-curmem-{}-{}-{}", std::process::id(), tag, n));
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

#[test]
fn cursor_peak_memory_is_bounded_by_batch_size() {
    const N: u32 = 100_000;
    const VAL: usize = 200;

    let tmp = TempDir::new("peak");
    let mut o = Options::new(tmp.dir());
    o.sync_writes = false;
    o.write_buffer_bytes = 1024 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 4 * 1024 * 1024;
    o.levels.l0_soft_files = 1000;
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    let db = DB::open(o).unwrap();

    let val = vec![b'v'; VAL];
    for i in 0..N {
        db.put(format!("m{i:08}").as_bytes(), &val).unwrap();
    }
    db.flush().unwrap();
    drop(val);

    // ---- 基线 1：全量物化（scan） ----
    let base = reset_peak();
    let all = db.scan().unwrap();
    let peak_full = peak_since(base);
    assert_eq!(all.len(), N as usize);
    drop(all);

    // ---- 基线 2：游标分批 ----
    const BATCH: usize = 1000;
    let base = reset_peak();
    let mut cursor = db.scan_cursor_all();
    let mut total = 0usize;
    let mut max_batch = 0usize;
    loop {
        let rows = cursor.next_batch(BATCH).unwrap();
        if rows.is_empty() {
            break;
        }
        max_batch = max_batch.max(rows.len());
        total += rows.len();
        drop(rows); // 每批用完立刻释放
    }
    let peak_cursor = peak_since(base);

    assert_eq!(total, N as usize, "游标漏行");
    assert_eq!(max_batch, BATCH, "每批应当取满（除非最后一页）");

    // 期望量级：scan() ≈ N × (key + value + 2×Vec 头) ≈ 100k × ~250B ≈ 25MB；
    // 游标 ≈ BATCH × ~250B ≈ 250KB。要求至少小 4 倍，实测通常小 50~100 倍。
    assert!(
        peak_cursor * 4 < peak_full,
        "游标峰值内存没有随批大小收敛：\
         scan()={} KiB, cursor(batch={})={} KiB（应当至少小 4 倍）",
        peak_full / 1024,
        BATCH,
        peak_cursor / 1024
    );

    // 再钉一条绝对上界：批 1000 × 200B 值 + 键 + 开销，2MB 足够宽裕。
    assert!(
        peak_cursor < 2 * 1024 * 1024,
        "游标峰值内存超过 2MiB（batch={BATCH}）：{} KiB",
        peak_cursor / 1024
    );

    // 记录实际数值，便于报告引用（`--nocapture` 可见）。
    println!(
        "峰值内存：scan()={} KiB，cursor(batch={})={} KiB，缩小 {:.1}×",
        peak_full / 1024,
        BATCH,
        peak_cursor / 1024,
        peak_full as f64 / peak_cursor.max(1) as f64
    );
}
