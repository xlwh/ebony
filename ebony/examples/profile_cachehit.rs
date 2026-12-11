//! 拆解 "vLog entry 缓存命中" 的成本：哈希查找 / Arc / 4KB 拷贝。
//!
//! 端到端测量显示"100% 命中"反而比"走 mmap+CRC"更慢，必须定位到底慢在哪。

use ebony::lsm::cache::{BlockCache, CachedBlock};
use std::sync::Arc;
use std::time::Instant;

const N: usize = 50_000;
const VAL: usize = 4096;
const REPS: usize = 20_000;

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

fn main() {
    // 1) 基线：从一块 195MB 连续内存里随机取 4KB 拷贝（相当于 mmap 读）
    let flat: Vec<u8> = vec![b'v'; N * VAL];
    let mut t = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let idx = (i * 7919) % N;
        let t0 = Instant::now();
        let v = flat[idx * VAL..(idx + 1) * VAL].to_vec();
        t.push(t0.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }
    println!(
        "{:>34} {:>9.0}ns",
        "连续内存随机取 4KB（≈mmap）",
        pct(&mut t, 0.5)
    );

    // 2) 同样大小，但是 50,000 块**独立 4KB 堆分配**（缓存的真实形态）
    let blocks: Vec<Vec<u8>> = (0..N).map(|_| vec![b'v'; VAL]).collect();
    let mut t = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let idx = (i * 7919) % N;
        let t0 = Instant::now();
        let v = blocks[idx].clone();
        t.push(t0.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }
    println!(
        "{:>34} {:>9.0}ns",
        "独立 4KB 堆块随机取（拷贝）",
        pct(&mut t, 0.5)
    );

    // 3) 只有哈希查找 + Arc clone，不拷贝
    let c = BlockCache::new(512 * 1024 * 1024, 16);
    for i in 0..N {
        c.insert(
            1,
            i * 4116,
            Arc::new(CachedBlock::new(Arc::new(vec![b'v'; VAL]))),
        );
    }
    let mut t = Vec::with_capacity(REPS);
    let mut hits = 0usize;
    for i in 0..REPS {
        let off = ((i * 7919) % N) * 4116;
        let t0 = Instant::now();
        let b = c.get(1, off);
        t.push(t0.elapsed().as_nanos() as f64);
        if b.is_some() {
            hits += 1;
        }
        std::hint::black_box(b);
    }
    println!(
        "{:>34} {:>9.0}ns  (命中 {}/{}，含 O(n) LRU 扫描)",
        "BlockCache::get（不拷贝）",
        pct(&mut t, 0.5),
        hits,
        REPS
    );

    // 4) 完整命中路径：哈希查找 + Arc + 4KB 拷贝
    let mut t = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let off = ((i * 7919) % N) * 4116;
        let t0 = Instant::now();
        let v = c.get(1, off).map(|b| (*b.raw).clone());
        t.push(t0.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }
    println!(
        "{:>34} {:>9.0}ns",
        "BlockCache::get + 4KB 拷贝（完整）",
        pct(&mut t, 0.5)
    );
}
