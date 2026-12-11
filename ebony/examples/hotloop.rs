//! 供 `sample` 采样用的热循环：值全部命中 memtable，持续 get。
//! 用法：`cargo run --release --example hotloop -- <vsize> <秒数>`
use ebony::{Options, DB};
use std::time::{Duration, Instant};

fn main() {
    let mut a = std::env::args().skip(1);
    let vsize: usize = a.next().and_then(|s| s.parse().ok()).unwrap_or(4096);
    let secs: u64 = a.next().and_then(|s| s.parse().ok()).unwrap_or(10);

    let dir = std::env::temp_dir().join(format!("ebony-hot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut o = Options::new(&dir);
    o.sync_writes = false;
    let db = DB::open(o).unwrap();

    let n: u32 = if vsize >= 4096 { 50_000 } else { 200_000 };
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
    eprintln!(
        "vsize={vsize} 键数={n} 就绪，热循环 {secs}s（pid={}）",
        std::process::id()
    );

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut i: u32 = 0;
    let mut sink = 0usize;
    while Instant::now() < deadline {
        let k = format!("k{:08}", (i.wrapping_mul(7919)) % n);
        if let Ok(Some(v)) = db.get(k.as_bytes()) {
            sink = sink.wrapping_add(v.len());
        }
        i = i.wrapping_add(1);
    }
    eprintln!("完成 {i} 次读，sink={sink}");
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
