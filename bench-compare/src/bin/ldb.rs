//! rusty-leveldb（纯 Rust LevelDB）基准 —— 与 dbcmp 完全同构的负载与口径。
//!
//! 目的：与 ebony（同为纯 Rust）对比时**隔离掉语言与 FFI 变量**，直接比引擎。
//! 负载语义、key 格式（`%016d`）、RNG 与种子、BENCH 输出、/proc/self/io 计量
//! 全部照抄 dbcmp，保证三方可比（ebony / RocksDB / rusty-leveldb）。

use rusty_leveldb::{LdbIterator, Options, DB};
use std::io::Read;
use std::path::PathBuf;
use std::time::Instant;

struct Args {
    db: PathBuf,
    benchmarks: String,
    num: u64,
    reads: u64,
    value_size: usize,
    seek_nexts: u64,
    use_existing_db: bool,
    write_buffer: usize,
    block_size: usize,
    max_file_size: usize,
}

fn parse_args() -> Args {
    let mut a = Args {
        db: PathBuf::from("/tmp/ldbcmp"),
        benchmarks: "fillseq".into(),
        num: 200_000,
        reads: 20_000,
        value_size: 4096,
        seek_nexts: 256,
        use_existing_db: false,
        write_buffer: 64 * 1024 * 1024,
        block_size: 16 * 1024,
        max_file_size: 16 * 1024 * 1024,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().unwrap_or_default();
        match k.as_str() {
            "--db" => a.db = PathBuf::from(v()),
            "--benchmarks" => a.benchmarks = v(),
            "--num" => a.num = v().parse().unwrap_or(a.num),
            "--reads" => a.reads = v().parse().unwrap_or(a.reads),
            "--value_size" => a.value_size = v().parse().unwrap_or(a.value_size),
            "--seek_nexts" => a.seek_nexts = v().parse().unwrap_or(a.seek_nexts),
            "--use_existing_db" => a.use_existing_db = v().parse::<u8>().unwrap_or(1) != 0,
            "--write_buffer" => a.write_buffer = v().parse().unwrap_or(a.write_buffer),
            "--block_size" => a.block_size = v().parse().unwrap_or(a.block_size),
            "--max_file_size" => a.max_file_size = v().parse().unwrap_or(a.max_file_size),
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    a
}

/// 与 db_bench / dbcmp 相同的 16 字节 key（`%016d`）。
fn key_of(i: u64) -> Vec<u8> {
    format!("{i:016}").into_bytes()
}

/// 与 dbcmp 相同的确定性伪随机（xorshift64*）。
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

fn proc_io(field: &str) -> u64 {
    let mut s = String::new();
    if std::fs::File::open("/proc/self/io")
        .and_then(|mut f| f.read_to_string(&mut s))
        .is_err()
    {
        return 0;
    }
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            return rest.trim_start_matches(':').trim().parse().unwrap_or(0);
        }
    }
    0
}

fn percentile(mut xs: Vec<u64>, p: f64) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_unstable();
    let i = (((xs.len() - 1) as f64) * p).round() as usize;
    xs[i] as f64
}

/// 参数对齐 run_compare 的配平口径（与 dbcmp/db_bench 相同的值）。
fn ldb_opts(a: &Args) -> Options {
    // 对齐：write_buffer 64MB、block 16KB、目标文件 16MB。
    // bloom 默认就是 BloomPolicy(10 bits/key)，压缩默认 CompressionNone，正好对齐。
    Options {
        create_if_missing: true,
        write_buffer_size: a.write_buffer,
        block_size: a.block_size,
        max_file_size: a.max_file_size,
        ..Default::default()
    }
}

fn main() {
    let a = parse_args();
    let value = vec![0x5Au8; a.value_size];

    let w0 = proc_io("write_bytes");
    let r0 = proc_io("read_bytes");
    let t0 = Instant::now();

    let (ops, lat) = match a.benchmarks.as_str() {
        "fillseq" => {
            if !a.use_existing_db {
                let _ = std::fs::remove_dir_all(&a.db);
            }
            let mut db = DB::open(&a.db, ldb_opts(&a)).expect("打开 DB 失败");
            let mut lat = Vec::with_capacity(a.num as usize);
            for i in 0..a.num {
                let k = key_of(i);
                let s = Instant::now();
                db.put(&k, &value).expect("put 失败");
                lat.push(s.elapsed().as_nanos() as u64);
            }
            // drop 会把未满的 memtable 留在 WAL（LevelDB 语义）。
            (a.num, lat)
        }
        "fillrandom" => {
            if !a.use_existing_db {
                let _ = std::fs::remove_dir_all(&a.db);
            }
            let mut db = DB::open(&a.db, ldb_opts(&a)).expect("打开 DB 失败");
            let mut rng = Rng(0xA5A5_5A5A_C3C3_3C3C);
            let mut lat = Vec::with_capacity(a.num as usize);
            for _ in 0..a.num {
                let k = key_of(rng.below(a.num));
                let s = Instant::now();
                db.put(&k, &value).expect("put 失败");
                lat.push(s.elapsed().as_nanos() as u64);
            }
            (a.num, lat)
        }
        "readrandom" | "readmissing" => {
            assert!(a.use_existing_db, "读测试需要 --use_existing_db 1");
            let mut db = DB::open(&a.db, ldb_opts(&a)).expect("打开 DB 失败");
            let mut rng = Rng(0xDEAD_BEEF_1234_5678);
            let mut lat = Vec::with_capacity(a.reads as usize);
            let mut hit = 0u64;
            for _ in 0..a.reads {
                let idx = if a.benchmarks == "readmissing" {
                    a.num + rng.below(a.num)
                } else {
                    rng.below(a.num)
                };
                let k = key_of(idx);
                let s = Instant::now();
                let got = db.get(&k);
                lat.push(s.elapsed().as_nanos() as u64);
                if got.is_some() {
                    hit += 1;
                }
            }
            eprintln!("# 命中 {hit}/{}", a.reads);
            (a.reads, lat)
        }
        "seekrandom" => {
            assert!(a.use_existing_db, "读测试需要 --use_existing_db 1");
            let mut db = DB::open(&a.db, ldb_opts(&a)).expect("打开 DB 失败");
            let mut rng = Rng(0x1234_5678_9ABC_DEF0);
            let mut lat = Vec::with_capacity(a.reads as usize);
            let mut got = 0u64;
            for _ in 0..a.reads {
                let start = rng.below(a.num);
                let s = Instant::now();
                // 与 dbcmp 的 scan_range(lo, hi) 等价：半开区间 [lo, hi)。
                let lo = key_of(start);
                let hi = key_of((start + a.seek_nexts).min(a.num));
                let mut iter = db.new_iter().expect("new_iter 失败");
                iter.seek(&lo);
                while iter.valid() {
                    let (k, _v) = {
                        let mut k = Vec::new();
                        let mut v = Vec::new();
                        if !iter.current(&mut k, &mut v) {
                            break;
                        }
                        (k, v)
                    };
                    if k >= hi {
                        break;
                    }
                    got += 1;
                    if !iter.advance() {
                        break;
                    }
                }
                lat.push(s.elapsed().as_nanos() as u64);
            }
            eprintln!("# 扫描到 {got} 条（目标 {}）", a.reads * a.seek_nexts);
            (a.reads, lat)
        }
        other => {
            eprintln!("不支持的 benchmark: {other}");
            std::process::exit(2);
        }
    };

    let secs = t0.elapsed().as_secs_f64().max(1e-9);
    let w1 = proc_io("write_bytes");
    let r1 = proc_io("read_bytes");
    println!(
        "BENCH\t{}\tops\t{}\tsecs\t{:.3}\tops_per_s\t{:.0}\tp50_us\t{:.1}\tp99_us\t{:.1}\tread_bytes\t{}\twrite_bytes\t{}",
        a.benchmarks,
        ops,
        secs,
        ops as f64 / secs,
        percentile(lat.clone(), 0.50) / 1000.0,
        percentile(lat, 0.99) / 1000.0,
        r1.saturating_sub(r0),
        w1.saturating_sub(w0),
    );
}
