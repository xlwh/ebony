//! P2 差分测试：随机操作序列 vs `BTreeMap` 模型（11 篇 P5/P6）。
//!
//! 这是整个项目最重要的一类测试：**不预设实现细节，只比较"对外可见状态"**。
//! 每步随机做 put / delete / flush / 重开，然后抽查与最终全量比对模型。
//!
//! 之所以能覆盖到真实 bug：随机序列会自然造出
//! "同一 key 在 memtable 与多层 SST 中同时存在""墓碑被 compaction 搬到更深层"
//! "重开后 WAL 与 manifest 混合恢复"这些手工用例很难穷举的组合。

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
            std::env::temp_dir().join(format!("ebony-diff-{}-{}-{}", std::process::id(), tag, n));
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

/// 确定性伪随机（xorshift64*），保证失败可复现。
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
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o
}

fn key_of(i: u64) -> Vec<u8> {
    format!("k{i:03}").into_bytes()
}

fn value_of(rng: &mut Rng, i: u64) -> Vec<u8> {
    // 大小混合：小值、中值、跨 block 的大值
    let size = match rng.below(10) {
        0..=6 => 1 + rng.below(16) as usize,
        7..=8 => 100 + rng.below(400) as usize,
        _ => 3000 + rng.below(5000) as usize,
    };
    let mut v = vec![(i % 251) as u8; size];
    if size >= 8 {
        // 值内嵌自身编号，便于定位"读到别的 key 的值"这类 bug
        v[..8].copy_from_slice(&i.to_le_bytes());
    }
    v
}

fn run_seed(seed: u64, steps: usize) {
    let d = TempDir::new(&format!("s{seed}"));
    let mut rng = Rng::new(seed);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut db = DB::open(opts(d.dir())).unwrap();
    let key_space = 40u64;

    for step in 0..steps {
        let k = key_of(rng.below(key_space));
        let roll = rng.below(100);
        match roll {
            0..=59 => {
                let id = rng.next();
                let v = value_of(&mut rng, id);
                db.put(&k, &v).unwrap();
                model.insert(k.clone(), v);
            }
            60..=79 => {
                db.delete(&k).unwrap();
                model.remove(&k);
            }
            80..=87 => {
                db.flush().unwrap();
            }
            88..=93 => {
                // 不 close 直接重开：验证 WAL 恢复
                drop(db);
                db = DB::open(opts(d.dir())).unwrap();
            }
            _ => {
                // close（会 flush）后重开
                db.close().unwrap();
                db = DB::open(opts(d.dir())).unwrap();
            }
        }

        // 每 8 步抽查全部 key，尽早暴露问题（比等到最后更容易定位）
        if step % 8 == 0 {
            for i in 0..key_space {
                let key = key_of(i);
                let got = db.get(&key).unwrap();
                let want = model.get(&key).cloned();
                assert_eq!(got, want, "seed={seed} step={step} key={i} 不一致");
            }
        }
    }

    // 最终全量比对
    let rows = db.scan().unwrap();
    let expect: Vec<(Vec<u8>, Vec<u8>)> = model.into_iter().collect();
    assert_eq!(
        rows.len(),
        expect.len(),
        "seed={seed} 最终条目数不一致：db={} model={}",
        rows.len(),
        expect.len()
    );
    assert_eq!(rows, expect, "seed={seed} 最终全量不一致");
}

#[test]
fn differential_seed_1() {
    run_seed(1, 400);
}

#[test]
fn differential_seed_2() {
    run_seed(2, 400);
}

#[test]
fn differential_seed_3() {
    run_seed(0xDEAD_BEEF, 400);
}

#[test]
fn differential_seed_4() {
    run_seed(0x1234_5678, 400);
}

#[test]
fn differential_seed_5() {
    run_seed(0x9E37_79B9, 400);
}

/// 重开之后立刻全量比对：专门验证"恢复后的可见状态"与模型一致。
#[test]
fn reopen_after_mixed_workload() {
    let d = TempDir::new("reopen");
    let mut rng = Rng::new(7);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    {
        let db = DB::open(opts(d.dir())).unwrap();
        for _ in 0..300 {
            let k = key_of(rng.below(30));
            if rng.below(10) < 8 {
                let id = rng.next();
                let v = value_of(&mut rng, id);
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            } else {
                db.delete(&k).unwrap();
                model.remove(&k);
            }
        }
        db.flush().unwrap();
        for _ in 0..100 {
            let k = key_of(rng.below(30));
            let id = rng.next();
            let v = value_of(&mut rng, id);
            db.put(&k, &v).unwrap();
            model.insert(k, v);
        }
        // 不 close：靠 WAL 恢复
    }

    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..30u64 {
        let key = key_of(i);
        assert_eq!(db.get(&key).unwrap(), model.get(&key).cloned(), "key={i}");
    }
    let rows = db.scan().unwrap();
    let expect: Vec<(Vec<u8>, Vec<u8>)> = model.into_iter().collect();
    assert_eq!(rows, expect);
}
