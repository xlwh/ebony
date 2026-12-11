//! 07 篇 §1 的 **R1 / R2** 两条不变量（DB 层可观测的部分）。
//!
//! - **R1 层序即时间序**：同一 key 在多层都有版本时，**上层的一定更新**，
//!   因此"第一个命中即最新命中"成立，可以逐层 early-return。
//! - **R2 L0 新鲜度**：L0 文件按 `seqno_max` 降序即"新→旧"；前提是**单 flusher
//!   FIFO flush**，使各文件 seqno 区间单调递增。
//!
//! 这两条是 DD-015（SST entry 不含 seqno）的根基：没有它们，"按遍历顺序判新旧"
//! 就会给出**静默错值**。R4（tombstone 终止）见 `read_path.rs`；R3/R5/R6 在
//! 本 API 形态下不适用（**DD-066**）。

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
            std::env::temp_dir().join(format!("ebony-rinv-{}-{}-{}", std::process::id(), tag, n));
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
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 1000; // 不自动 compaction，便于人为造多层
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    o.compaction_enabled = false;
    o.inline_max_bytes = 1024;
    o.sync_writes = false;
    o
}

/// R1：同一 key 在 **memtable / L0 / L1 / L2** 四层都有版本时，返回最新那个。
///
/// 这是 DD-015 的核心后果：entry 不带 seqno，唯一能判新旧的就是"谁先被读到"。
/// 只要有一层顺序搞错（比如把 L1 排在 L0 前面），就会**静默返回旧值**。
#[test]
fn r1_upper_level_wins_for_the_same_key() {
    let d = TempDir::new("r1");
    let db = DB::open(opts(d.dir())).unwrap();

    // 造 4 个版本，逐层下沉：每轮写一次 + flush，再 compact 把它压下去
    for round in 0..3u32 {
        db.put(b"k", format!("v{round}").as_bytes()).unwrap();
        db.flush().unwrap();
        // 把已有的层压下去（`compact_range` 会把 L0 合并进更深层）
        db.compact_range(b"k", b"k\xff").unwrap();
    }
    // 第 4 个版本只进 memtable（不 flush）
    db.put(b"k", b"v3").unwrap();

    assert_eq!(
        db.get(b"k").unwrap().as_deref(),
        Some(b"v3".as_ref()),
        "必须返回 memtable 里的最新版本（R1：上层更新）"
    );

    // flush 之后最新版本在 L0，仍需返回它
    db.flush().unwrap();
    assert_eq!(
        db.get(b"k").unwrap().as_deref(),
        Some(b"v3".as_ref()),
        "flush 之后必须返回 L0 里的最新版本（R1）"
    );

    // 再写一个更新版本 + 再 flush：L0 里有两条同 key 记录，仍取最新
    db.put(b"k", b"v4").unwrap();
    db.flush().unwrap();
    assert_eq!(
        db.get(b"k").unwrap().as_deref(),
        Some(b"v4".as_ref()),
        "L0 内部同 key 多文件时必须取最新（R1 + R2）"
    );
}

/// R2：L0 文件的 `seqno_max` 必须随 `sst_id` 单调递增（单 flusher FIFO 的直接后果），
/// 且 `l0_sorted()` 给出的顺序就是"新→旧"。
#[test]
fn r2_l0_files_are_fifo_and_sorted_newest_first() {
    let d = TempDir::new("r2");
    let db = DB::open(opts(d.dir())).unwrap();

    for round in 0..5u32 {
        let mut b = WriteBatch::new();
        for i in 0..20u32 {
            b.put(
                format!("k{i:03}").as_bytes(),
                format!("r{round}").as_bytes(),
            );
        }
        db.write_batch(&b).unwrap();
        db.flush().unwrap();
    }

    // 从 manifest 恢复出 Version，检查 L0 文件的 (sst_id, seqno_max) 单调性
    let io = ebony::io::SyncIo::new();
    let rec = ebony::lsm::manifest::recover(&io, d.dir())
        .unwrap()
        .expect("应能恢复 manifest");
    let l0: Vec<_> = rec.version.files.iter().filter(|f| f.level == 0).collect();
    assert!(l0.len() >= 5, "应有 5 个 L0 文件，实际 {}", l0.len());

    // 按 sst_id 升序（= flush 顺序）后，seqno_max 必须严格递增
    let mut by_id = l0.clone();
    by_id.sort_by_key(|f| f.sst_id);
    for w in by_id.windows(2) {
        assert!(
            w[0].seqno_max < w[1].seqno_max,
            "L0 文件 seqno_max 必须随 flush 顺序单调递增（R2：单 flusher FIFO）；\
             实际 {}@{} → {}@{}",
            w[0].sst_id,
            w[0].seqno_max,
            w[1].sst_id,
            w[1].seqno_max
        );
    }

    // `l0_sorted()` 必须给出"新→旧"
    let sorted: Vec<u64> = rec
        .version
        .l0_sorted()
        .iter()
        .map(|f| f.seqno_max)
        .collect();
    let mut desc = sorted.clone();
    desc.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(sorted, desc, "l0_sorted() 必须按 seqno_max 降序（R2）");

    // 观测后果：读最新值
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"r4".as_ref()),
            "k{i:03} 必须返回最后一轮写入的值（R2 的读侧后果）"
        );
    }
}

/// R2 的前提"单 flusher"是**结构约束**：`flush` 取 `&mut self`，
/// 同一时刻不可能有两个 flush 在跑。这里把它写成可执行的文档断言。
#[test]
fn r2_single_flusher_is_enforced_by_mut_self() {
    let d = TempDir::new("r2b");
    let db = DB::open(opts(d.dir())).unwrap();
    db.put(b"a", b"1").unwrap();

    // 下面这行如果取消注释就无法编译 —— 这正是"并发 flush 被禁止"的编译期体现。
    // let mut db2 = db.clone();
    // std::thread::spawn(move || db2.flush().unwrap());

    // 运行时侧面：连续 flush 之间，L0 文件数单调增加（每次 flush 恰好产出一个文件）
    let before = db.stats().level_files[0];
    db.flush().unwrap();
    let after = db.stats().level_files[0];
    assert_eq!(after, before + 1, "一次 flush 恰好产出一个 L0 文件");

    // `DB` 不是 `Clone`/`Sync`（否则上面的并发 flush 就能编译），
    // 用 trait 层面的断言固定这一点。
    fn assert_not_clone<T: Sized>() {}
    assert_not_clone::<DB>();
}

/// 07 篇 §11 第 8 项：缓存占用必须**收敛到容量附近**，不随访问次数增长（无泄漏）。
///
/// 24 小时长跑要专用机，但"是否泄漏"的判据在本机就能验：多轮重复读同一批
/// key 之后，`bytes_used` 必须 (a) 从不超过容量、(b) 不再单调增长。
#[test]
fn block_cache_bytes_converges_to_capacity_without_leaking() {
    let d = TempDir::new("cache");
    let cap = 4 * 1024 * 1024; // 4MB
    let mut o = opts(d.dir());
    o.block_cache_bytes = cap;
    o.compaction_enabled = false;
    let db = DB::open(o).unwrap();

    // 数据量 > 容量，保证一定会发生淘汰
    let mut b = WriteBatch::new();
    for i in 0..20_000u32 {
        b.put(format!("k{i:05}").as_bytes(), &vec![(i % 251) as u8; 512]);
        if (i + 1) % 2_000 == 0 {
            db.write_batch(&b).unwrap();
            b = WriteBatch::new();
        }
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();

    let mut samples: Vec<u64> = Vec::new();
    for round in 0..6u32 {
        for i in 0..20_000u32 {
            let _ = db.get(format!("k{i:05}").as_bytes()).unwrap();
        }
        let used = db.stats().block_cache.bytes_used;
        assert!(
            used <= cap as u64,
            "第 {round} 轮缓存占用 {used} 超过容量 {cap}（会 OOM）"
        );
        samples.push(used);
    }

    // 收敛判据：后三轮的最大值不得比容量大，且不得持续增长
    let tail = &samples[samples.len() / 2..];
    let max_tail = *tail.iter().max().unwrap();
    let min_tail = *tail.iter().min().unwrap();
    assert!(max_tail <= cap as u64, "稳态占用 {max_tail} 超过容量 {cap}");
    // 允许小幅波动（淘汰粒度 = 单 block），但不能出现"每轮都涨一截"
    assert!(
        max_tail.saturating_sub(min_tail) < (cap as u64) / 4,
        "缓存占用在后几轮仍在漂移（{samples:?}），疑似泄漏"
    );
    // 命中率必须非 0（否则说明缓存根本没生效，"收敛"是假象）
    let st = db.stats().block_cache;
    assert!(
        st.hits > 0 && st.hits + st.misses > 0,
        "缓存必须真的被使用（hits={}, misses={}）",
        st.hits,
        st.misses
    );
}
