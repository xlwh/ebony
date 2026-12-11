//! 05 篇 §11 的两条 **M2 定量验收项**：
//!
//! 1. `live_bytes` 精确重算偏差 ≤ **0.1%**，并能在崩溃后用 `needs_recount` 修正；
//! 2. **10 万次**同 key 覆盖 + 删除压力后，`discardable_bytes` **归零**。
//!
//! 这两条是 vLog 计量（DD-009）唯一的硬指标：计量偏高会让 GC 选不到段（空间只增
//! 不减），偏低会把活数据当垃圾清掉（丢数据）。增量计量本身是保守的，所以必须
//! 有一条**独立**的精确重算路径来对照 —— 这就是 `DB::recount_vlog()`。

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
            std::env::temp_dir().join(format!("ebony-vacc-{}-{}-{}", std::process::id(), tag, n));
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

/// 小段 + 低阈值：让段很快 sealed、GC 容易触发。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 32 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o.inline_max_bytes = 64; // 小值内联，大值走 vLog
    o.vlog_enabled = true;
    // 校验规则：vlog_segment_bytes >= 16 × target_file_bytes
    o.vlog_segment_bytes = 512 * 1024;
    o.vlog_gc_threshold = 0.2;
    o.vlog_gc_min_bytes = 0;
    // 关掉逐写 fsync：默认 `sync_writes=true`（持久化优先），每次 put 要等一次
    // fsync（本机约 3.5ms），10 万次写就是 6 分钟。本用例测的是 vLog 计量，
    // 与持久性无关，关掉后同一工作负载从分钟级降到秒级。
    o.sync_writes = false;
    // 关掉后台带宽限速：否则每次 compaction/GC 都要在令牌桶上最多等 5s，
    // 一个用例能跑成十几分钟（实测 13min 里 CPU 只占 23s）。
    o.io_rate_limit_bytes_per_sec = 0;
    o
}

/// 一直跑 GC 直到没有候选（收敛）。
fn gc_to_convergence(db: &mut DB) -> u64 {
    let mut rounds = 0u64;
    loop {
        match db.gc_once() {
            Ok(Some(_)) => {
                rounds += 1;
                assert!(rounds < 10_000, "GC 不收敛，疑似反复选中同一段");
            }
            Ok(None) => return rounds,
            Err(e) => panic!("GC 失败: {e}"),
        }
    }
}

/// 验收项 1：`live_bytes` 与精确重算的偏差 ≤ 0.1%。
///
/// 工作负载刻意覆盖"两种失效路径"：
/// - memtable 内覆盖（写路径能看见旧 ref → 立即扣减）；
/// - 旧版本已随 flush 进 SST 后再次覆盖（写路径看不见 → 只能在 compaction 丢弃时扣减）。
///
/// 第二条路径若漏了（正是本轮修掉的 DD-059），记录值会明显高于精确值。
#[test]
fn live_bytes_deviation_within_0_1_percent() {
    let d = TempDir::new("live");
    let db = DB::open(opts(d.dir())).unwrap();

    // 第一轮：写入 1200 个 key 的 512B 值（全走 vLog，约 600KB > 段大小 ⇒ 必有 sealed 段）
    let mut b = WriteBatch::new();
    for i in 0..1200u32 {
        b.put(format!("k{i:04}").as_bytes(), &vec![(i % 251) as u8; 512]);
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    // 第二轮：覆盖其中一半 —— 旧版本已在 SST 里，只能靠 compaction 丢弃时扣减
    let mut b = WriteBatch::new();
    for i in 0..600u32 {
        b.put(
            format!("k{i:04}").as_bytes(),
            &vec![((i + 13) % 251) as u8; 512],
        );
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    // 第三轮：再覆盖一次，制造多层旧版本
    let mut b = WriteBatch::new();
    for i in 0..600u32 {
        b.put(
            format!("k{i:04}").as_bytes(),
            &vec![((i + 29) % 251) as u8; 512],
        );
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    // 让 compaction 把旧版本全部处理掉（计量点在这之后才完整）
    db.compact_range(b"", b"zzzzz").unwrap();

    let reports = db.recount_vlog().unwrap();
    assert!(
        !reports.is_empty(),
        "应至少有一个 sealed 段可重算（否则本用例没测到东西）"
    );
    for r in &reports {
        assert!(
            r.deviation() <= 0.001,
            "段 {} 的 live_bytes 偏差 {:.4}% 超过 0.1%（记录 {} / 精确 {}）",
            r.seg_id,
            r.deviation() * 100.0,
            r.recorded_live,
            r.exact_live
        );
    }

    // 偏差指标也必须与之相符（健康库应≈0）
    let err = db.metrics().vlog_live_error_bytes;
    let total_live: u64 = reports.iter().map(|r| r.exact_live).sum();
    assert!(
        err <= total_live / 100,
        "累计偏差 {err} 超过存活总量的 1%（存活 {total_live}）"
    );
}

/// 验收项 1 的崩溃侧面：非干净关闭后 `needs_recount` 置位，
/// 首次重算以精确值覆盖记录值，偏差归零。
#[test]
fn needs_recount_corrects_after_unclean_close() {
    let d = TempDir::new("recount");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        let mut b = WriteBatch::new();
        for i in 0..1200u32 {
            b.put(format!("k{i:04}").as_bytes(), &vec![(i % 251) as u8; 512]);
        }
        db.write_batch(&b).unwrap();
        db.flush().unwrap();
        // 覆盖一半后**不 flush 就关**：这些写只在 WAL 里，重启后要重放
        let mut b = WriteBatch::new();
        for i in 0..600u32 {
            b.put(
                format!("k{i:04}").as_bytes(),
                &vec![((i + 7) % 251) as u8; 512],
            );
        }
        db.write_batch(&b).unwrap();
        // 直接 drop：模拟非干净关闭
    }

    let db = DB::open(opts(d.dir())).unwrap();
    // 重放让计量不可信；第一次重算应把记录值校正到精确值
    let first = db.recount_vlog().unwrap();
    for r in &first {
        assert_eq!(
            r.recorded_live, r.exact_live,
            "needs_recount 后段 {} 的记录值应被精确值覆盖（记录 {} / 精确 {}）",
            r.seg_id, r.recorded_live, r.exact_live
        );
    }
    // 再算一次必须稳定（不该反复抖动）
    let second = db.recount_vlog().unwrap();
    for r in &second {
        assert_eq!(
            r.recorded_live, r.exact_live,
            "重复重算必须稳定（段 {}）",
            r.seg_id
        );
    }
}

/// 验收项 2：10 万次同 key 覆盖 + 删除压力后，`discardable_bytes` 归零。
///
/// 为什么能归零：每个 key 被覆盖上万次，任何 **sealed** 段里的条目都必然被更新
/// 版本取代 → 该段 100% 是垃圾 → GC 整段回收、从计量里移除。
///
/// 两个必须注意的点：
/// - **活跃段永远不可回收**（I1）：它的数据还在追加，GC 只处理 sealed 段。
///   所以最后要再写一批新 key 把活跃段顶走，让"含垃圾的旧活跃段"变成 sealed；
/// - 值要小（32B）：100k 次写的总 IO 只有 ~4MB，debug 模式下也能在几十秒内跑完。
#[test]
fn discardable_reaches_zero_after_100k_overwrites() {
    let d = TempDir::new("100k");
    let mut o = opts(d.dir());
    o.inline_max_bytes = 8; // 32B 的值必须走 vLog，才能产生 vLog 垃圾
                            // 阈值取极小值（校验要求 (0,1) 开区间）：只要段里有垃圾就回收。
                            // 默认 0.2 会放过"大部分存活"的段，那部分垃圾永远收不掉，无法验证"归零"。
    o.vlog_gc_threshold = 1e-9;
    let mut db = DB::open(o).unwrap();

    let keys = 20u32;
    let rounds = 5_000u32; // 5000 × 20 = 100_000 次覆盖
    let val = |round: u32, i: u32| vec![((round + i) % 251) as u8; 32];

    for round in 0..rounds {
        // 每轮合成**一个 batch**：fsync 次数从 10 万降到 5000（DD-008 要求
        // 带 vLog 引用的批在 ack 前 fsync，逐条 put 就是逐条 fsync ≈ 3ms/次）
        let mut b = WriteBatch::new();
        for i in 0..keys {
            b.put(format!("k{i:03}").as_bytes(), &val(round, i));
        }
        db.write_batch(&b).unwrap();
        // 周期性回收，模拟后台 GC（否则段会堆积）
        if round % 1_000 == 0 {
            let _ = gc_to_convergence(&mut db);
        }
    }

    // 删除一半 key，制造最后一波垃圾
    let mut del = WriteBatch::new();
    for i in 0..keys / 2 {
        del.delete(format!("k{i:03}").as_bytes());
    }
    db.write_batch(&del).unwrap();
    // 顶走活跃段：写入一批**不会再生垃圾**的新 key（足够填满一个段）
    for chunk in 0..20u32 {
        let mut b = WriteBatch::new();
        for j in 0..1_000u32 {
            let i = chunk * 1_000 + j;
            b.put(format!("fresh{i:05}").as_bytes(), &[3u8; 32]);
        }
        db.write_batch(&b).unwrap();
    }
    db.flush().unwrap();

    let gc_rounds = gc_to_convergence(&mut db);
    let s = db.stats();
    assert_eq!(
        s.vlog_garbage_bytes, 0,
        "GC 收敛（{gc_rounds} 轮）后 discardable 必须归零，实际 {} 字节（live={}，段数={}）",
        s.vlog_garbage_bytes, s.vlog_live_bytes, s.vlog_segments
    );

    // 存活数据必须一条不错：最后一轮写入是 round = rounds-1
    let last = rounds - 1;
    for i in 0..keys {
        let got = db.get(format!("k{i:03}").as_bytes()).unwrap();
        if i < keys / 2 {
            assert!(got.is_none(), "k{i:03} 已删除，不该读到");
        } else {
            assert_eq!(
                got.as_deref(),
                Some(val(last, i).as_slice()),
                "k{i:03} 的值必须是最后一轮写入的"
            );
        }
    }
    // 新写的 key 也必须在
    assert!(db.get(b"fresh00000").unwrap().is_some());
    assert!(db.get(b"fresh19999").unwrap().is_some());
}
