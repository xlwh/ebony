//! 命中读为什么比 Pebble 慢：分解 + 对照实验（DD-087 前置调查）。
//!
//! # 待验证的假设
//!
//! 4KB 命中读我们 0.841µs、Pebble 0.492µs，差距**与 value 大小成正比**
//! （100B 时我们反而更快）。我们做了 2 次拷贝（memtable→Vec、Vec→Go），
//! Pebble 返回指向 memtable 的切片（0 次）。
//!
//! 但一次 4KB memcpy 只要 ~42ns，解释不了 0.35µs 的差距。
//! **真正的假设**：拷贝**强制读取 4KB 的每一个 cache line**（64 行 × 64B），
//! 而工作集（200MB）远超 LLC ⇒ 每次都是冷读。返回切片则不触碰这些字节。
//!
//! # 对照实验（关键）
//!
//! 同一个操作 `slice.to_vec()`：
//! - 对**热**缓冲（刚写过、在 L1/L2 里）
//! - 对**冷**缓冲（200MB 数组里随机位置）
//!
//! 若两者差一个数量级，就证明瓶颈是 cache miss 而非 memcpy 带宽。

use ebony::{Options, DB};
use std::time::Instant;

const REPS: usize = 20_000;

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

/// 不 flush：读全部命中 memtable（多语言基准量的就是这条路径）。
fn measure(vsize: usize, n: u32, vlog: bool) -> (f64, f64) {
    let dir = std::env::temp_dir().join(format!("ebony-hit-{}-{vsize}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.vlog_enabled = vlog;
    let db = DB::open(o).expect("open");

    let val = vec![b'v'; vsize];
    let mut ops: Vec<ebony::WriteOp> = Vec::with_capacity(256);
    for i in 0..n {
        ops.push((format!("k{i:08}").into_bytes(), Some(val.clone())));
        if ops.len() == 256 {
            db.write(&ops).unwrap();
            ops.clear();
        }
    }
    if !ops.is_empty() {
        db.write(&ops).unwrap();
    }
    // **故意不 flush** —— 要测 memtable 命中。

    let mut get = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % n);
        let t = Instant::now();
        let v = db.get(k.as_bytes()).unwrap();
        get.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }

    let mut look = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % n);
        let t = Instant::now();
        let r = db.current_ref(k.as_bytes()).unwrap();
        look.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(r);
    }

    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (pct(get, 0.5), pct(look, 0.5))
}

fn main() {
    println!("命中读分解（不 flush，p50）\n");

    let (g100, l100) = measure(100, 200_000, false);
    let (g4k_inline, l4k_inline) = measure(4096, 50_000, false);
    let (g4k_vlog, l4k_vlog) = measure(4096, 50_000, true);

    println!("  ── 内联（vlog_enabled=false，默认）──");
    println!("  value=100B : get {g100:>6.0} ns | lookup {l100:>5.0} ns");
    println!("  value=4KB  : get {g4k_inline:>6.0} ns | lookup {l4k_inline:>5.0} ns");
    println!(
        "  → **4KB 的 lookup 比 100B 慢了 {:.0} ns**（{:.1}×）",
        l4k_inline - l100,
        l4k_inline / l100
    );

    println!("  ── vLog（vlog_enabled=true）──");
    println!("  value=4KB  : get {g4k_vlog:>6.0} ns | lookup {l4k_vlog:>5.0} ns");
    println!(
        "  → 打开 vLog 后 4KB get 变化：{:+.0} ns（{:.2}×）",
        g4k_vlog - g4k_inline,
        g4k_vlog / g4k_inline
    );
    let (g4k, l4k) = (g4k_inline, l4k_inline);

    // ---- 对照实验：同一个 to_vec()，热 vs 冷 ----
    const BIG: usize = 200 * 1024 * 1024; // 200MB，模拟 4KB × 5 万键的工作集
    let mut big = vec![0xA5u8; BIG];
    // 打散，避免全零页被内核合并
    for i in (0..BIG).step_by(4096) {
        big[i] = (i % 251) as u8;
    }

    // 热：反复拷同一块（在 L1/L2）
    let hot = vec![0x5Au8; 4096];
    let mut t_hot = Vec::with_capacity(REPS);
    for _ in 0..REPS {
        let t = Instant::now();
        let d = hot.to_vec();
        t_hot.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(d);
    }

    // 冷：随机位置拷 4KB（几乎必然 cache miss）
    let mut t_cold = Vec::with_capacity(REPS);
    let slots = BIG / 4096;
    for i in 0..REPS {
        let off = ((i as u64 * 2654435761) % slots as u64) as usize * 4096;
        let src = &big[off..off + 4096];
        let t = Instant::now();
        let d = src.to_vec();
        t_cold.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(d);
    }

    let h = pct(t_hot, 0.5);
    let c = pct(t_cold, 0.5);
    println!("\n对照实验：同一个 `to_vec()` 拷 4KB");
    println!(
        "  热缓冲（在 cache 里）  {h:>7.0} ns  （{:.1} GB/s）",
        4096.0 / h
    );
    println!(
        "  冷缓冲（200MB 随机位） {c:>7.0} ns  （{:.1} GB/s）",
        4096.0 / c
    );
    println!(
        "  冷/热 = {:.1}×  ← 若远大于 1，说明瓶颈是 cache miss 而不是 memcpy 带宽",
        c / h
    );
    println!(
        "\n结论：取值那 {:.0}ns 里，cache miss 贡献约 {:.0}ns（{:.0}%），\
         纯 memcpy 只有 {:.0}ns",
        g4k - l4k,
        (c - h).min(g4k - l4k),
        100.0 * (c - h).min(g4k - l4k) / (g4k - l4k).max(1.0),
        h
    );
}
