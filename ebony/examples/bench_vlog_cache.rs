//! "已验证 entry 集合"（DD-088）端到端收益测量。
//!
//! 与 `profile_vlogget.rs` 的区别：那个测的是**组件成本**（合成的段文件），
//! 这个走**完整 `DB::get`**（skiplist 查找 → ValueRef → vLog 读），
//! 因为缓存的收益只有放回真实读路径才有意义。
//!
//! 关键前提：**必须 flush**。不 flush 时值在 memtable 里，根本不走 vLog。

use ebony::{Options, DB};
use std::time::Instant;

const REPS: usize = 20_000;

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

/// 返回 (get_p50, lookup_p50, 命中率)。
fn run(n: u32, vsize: usize, cache_bytes: usize) -> (f64, f64, f64) {
    let dir = std::env::temp_dir().join(format!(
        "ebony-vc-{}-{}-{}",
        std::process::id(),
        vsize,
        cache_bytes
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.vlog_enabled = true;
    o.vlog_verify_entries = cache_bytes;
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
    // **必须 flush**：把值推到 vLog、键推到 SST，否则读不到 vLog 路径。
    db.flush().unwrap();

    // 预热一遍（缓存要靠这次读填充）
    for i in 0..n {
        let k = format!("k{i:08}");
        std::hint::black_box(db.get(k.as_bytes()).unwrap());
    }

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

    let ratio = db.vlog_crc_skipped() as f64;

    let g = pct(&mut get, 0.5);
    let l = pct(&mut look, 0.5);
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (g, l, ratio)
}

fn main() {
    let n: u32 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(50_000);
    let vsize: usize = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(4096);

    println!(
        "vLog 4KB 命中读 —— entry 缓存收益（n={n}, vsize={vsize}, 工作集 {:.0} MB）\n",
        (n as f64 * vsize as f64) / 1048576.0
    );
    println!(
        "{:>14} {:>12} {:>12} {:>12} {:>8}",
        "跳过CRC", "跳过次数", "get p50", "lookup p50", "加速"
    );

    let base = run(n, vsize, 0);
    println!(
        "{:>14} {:>10} {:>10.0}ns {:>10.0}ns {:>8}",
        "关闭", "—", base.0, base.1, "1.00×"
    );

    // 默认容量 64K 条：足以覆盖 5 万个 key
    let full = run(n, vsize, 65_536);
    println!(
        "{:>14} {:>12.0} {:>10.0}ns {:>10.0}ns {:>7.2}×",
        "开启(64K)",
        full.2,
        full.0,
        full.1,
        base.0 / full.0
    );

    // 容量 4K 条：装不下 5 万个 key，验证容量不足时收益如何退化
    let part = run(n, vsize, 4_096);
    println!(
        "{:>14} {:>12.0} {:>10.0}ns {:>10.0}ns {:>7.2}×",
        "开启(4K)",
        part.2,
        part.0,
        part.1,
        base.0 / part.0
    );
}
