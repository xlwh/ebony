//! 4KB 读路径分段剖析（为 DD-086 零拷贝接口定目标用）。
//!
//! # 两种配置都要测
//!
//! - **内联（默认）**：`vlog_enabled=false` ⇒ 4KB 值直接进 memtable/SST 块。
//!   多语言基准跑的就是这条路径。
//! - **vLog（WiscKey 设计）**：`vlog_enabled=true` ⇒ 值进 vLog 段，
//!   memtable/SST 只存 `ValueRef`。读时多一次 pread + CRC。
//!
//! 读路径可拆成：
//! ```text
//! get() = lookup（skiplist / SST index+bloom） + 取 value（pread/块读 + CRC + 拷出） + 分配
//! ```
//!
//! 关键问题：`get - lookup`（取 value 的成本）里，**拷贝**占多少？
//! 拿它跟单次 4KB memcpy 的基线比就知道。

use ebony::{Options, DB};
use std::time::Instant;

const N: u32 = 50_000;
const VAL: usize = 4096;
const REPS: usize = 20_000;

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i]
}

struct Report {
    get50: f64,
    get99: f64,
    look50: f64,
    fetch: f64,
    pread50: Option<f64>,
    crc4k: f64,
    crc16k: f64,
    memcpy4k: f64,
}

fn run(vlog: bool) -> Report {
    let dir = std::env::temp_dir().join(format!("ebony-prof-{}-{vlog}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.vlog_enabled = vlog;
    let db = DB::open(o).expect("open");

    let val = vec![b'v'; VAL];
    let mut ops: Vec<ebony::WriteOp> = Vec::with_capacity(256);
    for i in 0..N {
        ops.push((format!("k{i:08}").into_bytes(), Some(val.clone())));
        if ops.len() == 256 {
            db.write(&ops).unwrap();
            ops.clear();
        }
    }
    if !ops.is_empty() {
        db.write(&ops).unwrap();
    }
    db.flush().unwrap();

    // 1) 完整 get
    let mut get = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % N);
        let t = Instant::now();
        let v = db.get(k.as_bytes()).unwrap();
        get.push(t.elapsed().as_nanos() as f64);
        assert_eq!(v.map(|v| v.len()), Some(VAL));
    }

    // 2) 只 lookup（不取 value 实体）
    let mut look = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let k = format!("k{:08}", (i as u32 * 7919) % N);
        let t = Instant::now();
        let r = db.current_ref(k.as_bytes()).unwrap();
        look.push(t.elapsed().as_nanos() as f64);
        assert!(r.is_some());
    }

    // 3) 裸 pread 4KB（仅 vLog 配置有段文件）
    let mut pread = None;
    if vlog {
        let mut seg = None;
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().map(|x| x == "vlog").unwrap_or(false) {
                seg = Some(p);
                break;
            }
        }
        if let Some(path) = seg {
            use std::os::unix::fs::FileExt;
            let f = std::fs::File::open(&path).unwrap();
            let mut buf = vec![0u8; VAL];
            let mut v = Vec::with_capacity(REPS);
            for _ in 0..REPS {
                let t = Instant::now();
                let n = f.read_at(&mut buf, 0).unwrap();
                v.push(t.elapsed().as_nanos() as f64);
                assert_eq!(n, VAL);
            }
            pread = Some(pct(v, 0.5));
        }
    }

    // 4) CRC（4KB 与 16KB：内联时块是 16KB）
    let buf4 = vec![b'v'; 4096];
    let buf16 = vec![b'v'; 16384];
    let mut c4 = Vec::with_capacity(REPS);
    let mut c16 = Vec::with_capacity(REPS);
    for _ in 0..REPS {
        let t = Instant::now();
        std::hint::black_box(ebony::types::coding::crc32c(&buf4));
        c4.push(t.elapsed().as_nanos() as f64);
        let t = Instant::now();
        std::hint::black_box(ebony::types::coding::crc32c(&buf16));
        c16.push(t.elapsed().as_nanos() as f64);
    }

    // 5) memcpy 4KB 基线
    let src = vec![b'x'; VAL];
    let mut cpy = Vec::with_capacity(REPS);
    for _ in 0..REPS {
        let t = Instant::now();
        let d = src.clone();
        cpy.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(d);
    }

    let g50 = pct(get.clone(), 0.5);
    let l50 = pct(look, 0.5);
    let r = Report {
        get50: g50,
        get99: pct(get, 0.99),
        look50: l50,
        fetch: (g50 - l50).max(0.0),
        pread50: pread,
        crc4k: pct(c4, 0.5),
        crc16k: pct(c16, 0.5),
        memcpy4k: pct(cpy, 0.5),
    };
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    r
}

fn show(name: &str, r: &Report) {
    println!("\n=== {name} ===");
    println!(
        "  完整 get()               {:>7.0} ns  (p99 {:.0})",
        r.get50, r.get99
    );
    println!(
        "  ├ lookup（不取 value）   {:>7.0} ns  ({:.0}%)",
        r.look50,
        100.0 * r.look50 / r.get50
    );
    println!(
        "  └ 取 value（推算）       {:>7.0} ns  ({:.0}%)",
        r.fetch,
        100.0 * r.fetch / r.get50
    );
    if let Some(p) = r.pread50 {
        println!("      其中 裸 pread 4KB    {:>7.0} ns", p);
        println!("      其中 CRC32C 4KB      {:>7.0} ns", r.crc4k);
        println!(
            "      其余（分配+拷出）    {:>7.0} ns  ← 零拷贝能省的上限",
            (r.fetch - p - r.crc4k).max(0.0)
        );
    } else {
        println!(
            "      其中 块 CRC32C 16KB  {:>7.0} ns  （内联时块是 16KB）",
            r.crc16k
        );
        println!(
            "      其余（块读+定位+拷出）{:>6.0} ns  ← 零拷贝能省的上限",
            (r.fetch - r.crc16k).max(0.0)
        );
    }
    println!("  单次 4KB memcpy 基线     {:>7.0} ns", r.memcpy4k);
}

fn main() {
    println!("4KB value × {N} 条，flush 后随机读 {REPS} 次，p50");
    let inline = run(false);
    show(
        "内联（vlog_enabled=false，默认 —— 多语言基准跑的就是这条）",
        &inline,
    );
    let vlog = run(true);
    show("vLog（vlog_enabled=true，WiscKey 设计）", &vlog);

    println!("\n=== 结论 ===");
    println!(
        "  内联：取 value 占 {:.0}%，其中 CRC(16KB) 占 {:.0}ns；零拷贝最多省 {:.0}ns",
        100.0 * inline.fetch / inline.get50,
        inline.crc16k,
        (inline.fetch - inline.crc16k).max(0.0)
    );
    println!(
        "  vLog：取 value 占 {:.0}%，其中 pread {:.0}ns + CRC {:.0}ns；零拷贝最多省 {:.0}ns",
        100.0 * vlog.fetch / vlog.get50,
        vlog.pread50.unwrap_or(0.0),
        vlog.crc4k,
        (vlog.fetch - vlog.pread50.unwrap_or(0.0) - vlog.crc4k).max(0.0)
    );
}
