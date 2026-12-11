//! 工作集大小扫描：判定 lookup 慢是"比较逻辑"还是"cache miss"（DD-087 调查）。
//!
//! 若 lookup 时间随工作集超出 L2/L3 而陡增 ⇒ 是 cache miss 主导；
//! 若基本持平 ⇒ 是每次比较的固定成本（指令数）。
use ebony::{Options, DB};
use std::time::Instant;

const REPS: usize = 20_000;

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

/// 返回 (lookup_p50, get_p50)
fn measure(vsize: usize, n: u32, vlog: bool) -> (f64, f64) {
    let dir = std::env::temp_dir().join(format!("ebony-ws-{}-{vsize}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.vlog_enabled = vlog;
    let db = DB::open(o).unwrap();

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

    let mut look = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % n);
        let t = Instant::now();
        let r = db.current_ref(k.as_bytes()).unwrap();
        look.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(r);
    }
    let mut get = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % n);
        let t = Instant::now();
        let v = db.get(k.as_bytes()).unwrap();
        get.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (pct(look, 0.5), pct(get, 0.5))
}

fn main() {
    println!("工作集扫描（p50，ns）—— 判定 cache miss 是否主导\n");
    for (vsize, sizes) in [
        (100usize, vec![2_000u32, 20_000, 200_000]),
        (4096, vec![500, 5_000, 50_000]),
    ] {
        println!("── value={vsize}B ──");
        println!(
            "  {:>8}  {:>10}  {:>8}  {:>8}",
            "键数", "工作集", "lookup", "get"
        );
        for n in sizes {
            let ws_mb = (n as f64 * (vsize as f64 + 40.0)) / (1024.0 * 1024.0);
            let (l, g) = measure(vsize, n, false);
            println!("  {n:>8}  {ws_mb:>8.1}MB  {l:>8.0}  {g:>8.0}");
        }
        println!();
    }
    println!("解读：若 lookup 随工作集越过 L2(≈4MB)/L3 明显上升 ⇒ cache miss 主导，");
    println!("      而不是\"每次比较的指令数\"问题。");
}
