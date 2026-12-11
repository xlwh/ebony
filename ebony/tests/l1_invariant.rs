//! 04 篇 §11：**任意 compaction 后，逐层检查"层内 key range 不相交"**。
//!
//! L1+ 的文件区间互不相交是分层 LSM 的**核心不变量**（04 篇 §1 的 L1）：
//! 一旦破坏，读路径的"层内按 smallest_key 升序、命中即返回"就不再成立，
//! 会出现"读到旧版本"这种极难排查的错值。
//!
//! 这里用随机操作序列（put/delete/flush/compact_range）+ 每轮从 manifest 恢复出
//! `Version` 后逐层校验区间，并在末尾与 `BTreeMap` 模型全量比对。
//!
//! 之所以不只看 `db.get`：**不变量被破坏时读可能仍然"碰巧"正确**（取决于文件顺序），
//! 所以必须直接检查文件元数据。

use ebony::io::SyncIo;
use ebony::lsm::manifest::recover;
use ebony::types::version_edit::FileMeta;
use ebony::{Options, DB};
use std::collections::BTreeMap;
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
            std::env::temp_dir().join(format!("ebony-l1-{}-{}-{}", std::process::id(), tag, n));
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

/// 确定性伪随机（xorshift64*），失败可复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 小写缓冲 + 小文件：快速造出多层多文件
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 2;
    o.vlog_segment_bytes = 256 * 1024;
    o
}

/// 从 manifest 恢复出版本，返回每层的文件元数据。
fn files_by_level(dir: &Path) -> Vec<Vec<FileMeta>> {
    let io = SyncIo::new();
    let r = recover(&io, dir).expect("恢复不应出错").expect("库应存在");
    let mut out = Vec::new();
    for level in 0..=7u8 {
        out.push(
            r.version
                .files_at_level(level)
                .into_iter()
                .cloned()
                .collect(),
        );
    }
    out
}

/// 校验 L1+ 每层的文件区间两两不相交（按 smallest_key 升序）。
fn assert_levels_disjoint(dir: &Path, round: usize) {
    let levels = files_by_level(dir);
    for (level, files) in levels.iter().enumerate() {
        if level == 0 {
            continue; // L0 允许重叠（DD-015 R2：按 seqno 排序）
        }
        let mut sorted = files.clone();
        sorted.sort_by(|a, b| a.smallest_key.cmp(&b.smallest_key));
        for f in &sorted {
            assert!(
                f.smallest_key <= f.largest_key,
                "round {round} L{level} 文件 {} 区间倒挂：{:?} > {:?}",
                f.sst_id,
                String::from_utf8_lossy(&f.smallest_key),
                String::from_utf8_lossy(&f.largest_key)
            );
        }
        for w in sorted.windows(2) {
            assert!(
                w[0].largest_key < w[1].smallest_key,
                "round {round} L{level} 文件区间重叠：sst {} 的 largest={:?} >= sst {} 的 smallest={:?}",
                w[0].sst_id,
                String::from_utf8_lossy(&w[0].largest_key),
                w[1].sst_id,
                String::from_utf8_lossy(&w[1].smallest_key)
            );
        }
    }
}

#[test]
fn level_ranges_stay_disjoint_under_random_workload() {
    let d = TempDir::new("random");
    let db = DB::open(opts(d.dir())).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut rng = Rng::new(0xC0FF_EE12_3456_789A);

    for round in 0..30 {
        // 每轮：随机 20~60 次写
        let n = 20 + rng.below(40);
        for _ in 0..n {
            let k = format!("k{:03}", rng.below(120)).into_bytes();
            if rng.below(10) < 2 {
                db.delete(&k).unwrap();
                model.remove(&k);
            } else {
                let v = vec![(rng.below(251)) as u8; 50 + rng.below(150) as usize];
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            }
        }
        // 随机 flush / 区间压缩
        if rng.below(10) < 6 {
            db.flush().unwrap();
        }
        if rng.below(10) < 4 {
            let lo = format!("k{:03}", rng.below(120));
            let hi = format!("k{:03}", rng.below(120));
            let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
            db.compact_range(lo.as_bytes(), hi.as_bytes()).unwrap();
        }

        // 每轮都校验不变量：文件元数据必须始终满足 L1+
        assert_levels_disjoint(d.dir(), round);

        // 抽样核对数据
        for _ in 0..5 {
            let k = format!("k{:03}", rng.below(120)).into_bytes();
            assert_eq!(
                db.get(&k).unwrap().as_deref(),
                model.get(&k).map(|v| v.as_slice()),
                "round {round} key {:?} 与模型不一致",
                String::from_utf8_lossy(&k)
            );
        }
    }

    // 收尾：全量比对
    for (k, v) in &model {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "最终比对失败：{:?}",
            String::from_utf8_lossy(k)
        );
    }
    assert_levels_disjoint(d.dir(), 999);

    // 重开后不变量仍成立（manifest 里的元数据是权威）
    db.close().unwrap();
    assert_levels_disjoint(d.dir(), 1000);
    let db = DB::open(opts(d.dir())).unwrap();
    for (k, v) in &model {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "重开后比对失败：{:?}",
            String::from_utf8_lossy(k)
        );
    }
}

#[test]
fn heavy_compaction_keeps_levels_disjoint() {
    // 更极端：小 base_level 逼出多层，频繁 compact_range
    let d = TempDir::new("heavy");
    let mut o = opts(d.dir());
    // 规则 5：base_level >= 2 × write_buffer(16KB)
    o.levels.base_level_bytes = 32 * 1024; // 很小 ⇒ 很快就有 L1/L2
    o.target_file_bytes = 4096;
    let db = DB::open(o).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    // 8 轮 × 20 次写：足够逼出 L1~L3 与多次 compact_range，又不至于跑成分钟级
    for round in 0..8u32 {
        for i in 0..20u32 {
            let k = format!("k{:03}", (i * 7 + round) % 100).into_bytes();
            let v = vec![round as u8; 80];
            db.put(&k, &v).unwrap();
            model.insert(k, v);
        }
        db.flush().unwrap();
        db.compact_range(b"k000", b"k999").unwrap();
        assert_levels_disjoint(d.dir(), round as usize);
    }

    for (k, v) in &model {
        assert_eq!(db.get(k).unwrap().as_deref(), Some(v.as_slice()));
    }
    // 应该已经产生了非空的深层（否则这个测试没测到多层）
    let levels = files_by_level(d.dir());
    let deep_files: usize = levels.iter().skip(1).map(|f| f.len()).sum();
    assert!(deep_files > 0, "应至少有文件落到 L1+：{levels:?}");
}
