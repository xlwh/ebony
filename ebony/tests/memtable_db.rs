//! 03 篇 §11 的 DB 层验收：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 6 | FIFO flush：连续 switch 4 次，L0 文件的 seqno 区间**单调递增** |
//! | 8 | `approximate_size` 与实际内存占用偏差 < 10%（否则 stall 水位失真） |
//! | 9 | `immutable_queue_depth` ≤ 4 —— 结构上恒为 0（见下） |
//!
//! 第 9 项不适用：本实现**没有 immutable memtable**（`flush` 在写路径上同步执行，
//! `stall.rs` 的模块文档也写明"P1/P2 是同步 flush，immutable 恒为 0"）。因此队列
//! 深度结构上恒为 0 ≤ 4；`live_versions` 无增长由 `recovery.rs::live_versions_*` 覆盖。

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
            std::env::temp_dir().join(format!("ebony-mdb-{}-{}-{}", std::process::id(), tag, n));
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
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.levels.base_level_bytes = 1024 * 1024;
    o.levels.l0_soft_files = 100; // 不自动 compaction，保留 L0 文件
    o.levels.l0_slow_files = 200;
    o.levels.l0_stop_files = 300;
    o.compaction_enabled = false;
    o.inline_max_bytes = 1024;
    o.sync_writes = false;
    o
}

// ---------------------------------------------------------------------------
// 项 6：FIFO flush —— 连续 switch 4 次，L0 seqno 区间单调递增
// ---------------------------------------------------------------------------

/// 连续 4 次 `flush`（= 4 次 memtable switch）后，L0 文件的
/// **seqno 区间必须严格单调递增且互不重叠**。
///
/// 这是 07 篇 R2（"L0 按 seqno 降序即新→旧"）的结构前提：只要 flush 是单线程
/// FIFO 的，后 flush 的文件就一定持有更大的 seqno 区间。若这条破了，读路径
/// 按"先查谁"判新旧就会给出**静默错值**。
#[test]
fn fifo_flush_keeps_l0_seqno_ranges_monotonic() {
    let d = TempDir::new("fifo");
    let db = DB::open(opts(d.dir())).unwrap();

    for round in 0..4u32 {
        let mut b = WriteBatch::new();
        for i in 0..20u32 {
            b.put(
                format!("k{round}{i:03}").as_bytes(),
                format!("v{round}").as_bytes(),
            );
        }
        db.write_batch(&b).unwrap();
        db.flush().unwrap();
    }

    // 从 manifest 恢复 Version，检查 L0 的 seqno 区间
    let io = ebony::io::SyncIo::new();
    let rec = ebony::lsm::manifest::recover(&io, d.dir())
        .unwrap()
        .expect("应能恢复 manifest");
    let mut l0: Vec<_> = rec.version.files.iter().filter(|f| f.level == 0).collect();
    l0.sort_by_key(|f| f.sst_id);
    assert_eq!(l0.len(), 4, "4 次 flush 应产生 4 个 L0 文件");

    for w in l0.windows(2) {
        assert!(
            w[0].seqno_max < w[1].seqno_min,
            "L0 文件的 seqno 区间必须严格递增且不重叠：\
             sst {} 的 [{}, {}] 与 sst {} 的 [{}, {}] 重叠",
            w[0].sst_id,
            w[0].seqno_min,
            w[0].seqno_max,
            w[1].sst_id,
            w[1].seqno_min,
            w[1].seqno_max
        );
    }

    // 数据全部可读（FIFO 之外的基本正确性）
    for round in 0..4u32 {
        for i in 0..20u32 {
            let k = format!("k{round}{i:03}");
            assert_eq!(
                db.get(k.as_bytes()).unwrap().as_deref(),
                Some(format!("v{round}").as_bytes()),
                "{k} 必须可读"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 项 8：approximate_size 与实际内存占用偏差 < 10%
// ---------------------------------------------------------------------------

/// 读当前进程 RSS（macOS/Linux 通用：`ps -o rss= -p <pid>`，单位 KB）。
fn rss_bytes() -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let kb: u64 = s.trim().parse().ok()?;
    Some(kb * 1024)
}

/// `approximate_size`（stall 水位的输入）必须贴近真实内存占用。
///
/// 为什么重要：`write_buffer_bytes` 是 flush 触发阈值。若 `approximate_size`
/// 明显**低估**，memtable 会涨到远超预算才 flush（RSS 尖峰、恢复变慢）；明显
/// **高估**则 flush 过于频繁（写放大上升）。10% 是 03 篇给的口径。
#[test]
fn approximate_size_tracks_real_memory() {
    // 写缓冲开到 256MB，保证填充期间不会触发 flush
    let d = TempDir::new("approx");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 256 * 1024 * 1024;
    o.block_bytes = 16 * 1024;
    o.target_file_bytes = 16 * 1024 * 1024;
    o.levels.base_level_bytes = 512 * 1024 * 1024;
    o.inline_max_bytes = 1024;
    o.vlog_enabled = false; // 全内联，让 memtable 真正持有 value 字节
    o.sync_writes = false;
    o.compaction_enabled = false;
    o.io_rate_limit_bytes_per_sec = 0;
    let db = DB::open(o).unwrap();

    // 填充前先做一次"预热"，让分配器的 arena 已就绪（避免把首次扩张算进 delta）
    let mut warm = WriteBatch::new();
    for i in 0..200u32 {
        warm.put(format!("w{i:04}").as_bytes(), &[1u8; 512]);
    }
    db.write_batch(&warm).unwrap();
    let size_before = db.stats().memtable_bytes;
    let rss_before = rss_bytes().expect("应能读到 RSS");

    // 填 ~48MB 内联数据（key 9B + value 512B ≈ 521B/条 ⇒ 约 9.6 万条）。
    //
    // 刻意**逐条 put**而不是用大 `WriteBatch`：批次会在堆上保留一份 key+value 副本
    // （加上 WAL 编码的临时缓冲），malloc 往往不把这块还给 OS，于是 RSS 比
    // arena 多出一截 —— 那是**测量噪声**，不是 `approximate_size` 失真。
    let n = 96_000u32;
    let value = [7u8; 512];
    for i in 0..n {
        db.put(format!("k{i:08}").as_bytes(), &value).unwrap();
    }

    let size_after = db.stats().memtable_bytes;
    let rss_after = rss_bytes().expect("应能读到 RSS");

    let approx_delta = size_after.saturating_sub(size_before);
    let rss_delta = rss_after.saturating_sub(rss_before);
    assert!(
        approx_delta > 32 * 1024 * 1024,
        "本用例应填充 > 32MB，实际 {approx_delta} 字节（否则测不到东西）"
    );
    assert!(rss_delta > 0, "RSS 应有增长，实际 0（测量失效？）");

    let dev = (approx_delta as f64 - rss_delta as f64).abs() / rss_delta as f64;
    assert!(
        dev < 0.10,
        "approximate_size 增长 {:.1}MB 与实际 RSS 增长 {:.1}MB 偏差 {:.1}% 超过 10%",
        approx_delta as f64 / (1024.0 * 1024.0),
        rss_delta as f64 / (1024.0 * 1024.0),
        dev * 100.0
    );

    // memtable 未被 flush（本用例的前提）
    assert_eq!(
        db.stats().level_files[0],
        0,
        "填充期间不应触发 flush（否则 delta 会包含已释放的内存）"
    );
}

// ---------------------------------------------------------------------------
// 项 9：immutable 队列深度
// ---------------------------------------------------------------------------

/// 本实现没有 immutable memtable：`flush` 在写路径上**同步**执行，
/// 任何时刻都不存在"已满但未 flush"的 memtable 在排队。
///
/// 这条用"写满 → 立即 flush 完成"的可观测行为来锁定：每次触发容量水位后，
/// L0 文件数立刻 +1，中间没有"待 flush"的中间态。
#[test]
fn no_immutable_backlog_exists() {
    let d = TempDir::new("imm");
    let mut o = opts(d.dir());
    o.write_buffer_bytes = 64 * 1024;
    let db = DB::open(o).unwrap();

    let mut prev = db.stats().level_files[0];
    for round in 0..8u32 {
        let mut b = WriteBatch::new();
        // 写满写缓冲（64KB / ~1KB ≈ 64 条，这里给足余量）
        for i in 0..120u32 {
            b.put(format!("k{round}{i:03}").as_bytes(), &[3u8; 1024]);
        }
        db.write_batch(&b).unwrap();
        let now = db.stats().level_files[0];
        assert!(
            now >= prev,
            "L0 文件数不得减少（第 {round} 轮：{prev} → {now}）"
        );
        assert!(
            now <= prev + 4,
            "一次写入最多触发有限次 flush（immutable 队列上限 4），\
             第 {round} 轮 L0 从 {prev} 涨到 {now}"
        );
        prev = now;
        // 写完 memtable 必须是"空"的（没有遗留待 flush 的 immutable）
        assert!(
            db.stats().memtable_bytes < 64 * 1024,
            "flush 之后活跃 memtable 必须重新变小（第 {round} 轮 {}B）",
            db.stats().memtable_bytes
        );
    }
}
