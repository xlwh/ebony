//! 引擎级基准（11 篇 §6）。
//!
//! 测的是**端到端路径**：写路径（WAL + memtable）、读路径（memtable / SST / vLog）、
//! 以及 scan。与 encoding 基准的区别是这里包含真实的文件 IO 与合并逻辑。
//!
//! 运行：`cargo bench -p ebony --bench engine`
//!
//! 注意：这里**不**测 `sync_writes=true` 的吞吐（每次 fsync 受磁盘影响极大，
//! 在 CI 上不稳定）。持久化语义由 crash 测试覆盖，吞吐基线看 WAL 写入即可。

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use ebony::{Options, DB};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-bench-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &std::path::Path, vlog: bool) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 32 * 1024 * 1024;
    o.block_bytes = 16 * 1024;
    o.target_file_bytes = 1024 * 1024;
    o.sync_writes = false; // 见模块注释
    o.levels.base_level_bytes = 64 * 1024 * 1024;
    o.vlog_enabled = vlog;
    o.inline_max_bytes = 512;
    o.vlog_segment_bytes = 16 * 1024 * 1024;
    o.vlog_gc_min_bytes = u64::MAX; // 基准里不触发 GC，避免干扰
    o
}

fn bench_put(c: &mut Criterion) {
    let mut g = c.benchmark_group("put");
    g.sample_size(10);

    // 小 value（内联）
    let d = TempDir::new("put-inline");
    let db = DB::open(opts(&d.path, false)).unwrap();
    let small = [7u8; 100];
    g.throughput(Throughput::Elements(1));
    g.bench_function("inline_100B", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i += 1;
            db.put(black_box(format!("k{i:08}").as_bytes()), black_box(&small))
                .unwrap();
        })
    });
    drop(db);

    // 大 value（走 vLog）
    let d2 = TempDir::new("put-vlog");
    let db2 = DB::open(opts(&d2.path, true)).unwrap();
    let large = vec![9u8; 4096];
    g.throughput(Throughput::Bytes(4096));
    g.bench_function("vlog_4KB", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i += 1;
            db2.put(black_box(format!("k{i:08}").as_bytes()), black_box(&large))
                .unwrap();
        })
    });
    drop(db2);
    g.finish();
}

fn bench_get(c: &mut Criterion) {
    let mut g = c.benchmark_group("get");
    g.sample_size(10);

    let d = TempDir::new("get");
    let db = DB::open(opts(&d.path, false)).unwrap();
    let value = [3u8; 100];
    let n = 20_000u32;
    for i in 0..n {
        db.put(format!("k{i:08}").as_bytes(), &value).unwrap();
    }

    // 命中（memtable + L0）
    g.throughput(Throughput::Elements(1));
    g.bench_function("hit_memtable_or_l0", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7) % n;
            black_box(db.get(format!("k{i:08}").as_bytes()).unwrap())
        })
    });

    // flush 之后从 SST 读
    db.flush().unwrap();
    g.bench_function("hit_sst", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7) % n;
            black_box(db.get(format!("k{i:08}").as_bytes()).unwrap())
        })
    });

    // 不存在（bloom 应快速判否）
    g.bench_function("miss_bloom", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i += 1;
            black_box(db.get(format!("missing{i:08}").as_bytes()).unwrap())
        })
    });
    drop(db);
    g.finish();
}

fn bench_vlog_get(c: &mut Criterion) {
    let d = TempDir::new("vlog-get");
    let db = DB::open(opts(&d.path, true)).unwrap();
    let value = vec![5u8; 4096];
    let n = 2000u32;
    for i in 0..n {
        db.put(format!("k{i:08}").as_bytes(), &value).unwrap();
    }
    db.flush().unwrap();

    let mut g = c.benchmark_group("get");
    g.sample_size(10);
    g.throughput(Throughput::Bytes(4096));
    g.bench_function("vlog_4KB", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7) % n;
            black_box(db.get(format!("k{i:08}").as_bytes()).unwrap())
        })
    });
    g.finish();
}

fn bench_scan(c: &mut Criterion) {
    let d = TempDir::new("scan");
    let db = DB::open(opts(&d.path, false)).unwrap();
    let value = [1u8; 64];
    for i in 0..10_000u32 {
        db.put(format!("k{i:08}").as_bytes(), &value).unwrap();
    }
    db.flush().unwrap();

    let mut g = c.benchmark_group("scan");
    g.sample_size(10);
    g.throughput(Throughput::Elements(10_000));
    g.bench_function("10k_keys", |b| {
        b.iter(|| black_box(db.scan().unwrap().len()))
    });
    g.finish();
}

criterion_group!(benches, bench_put, bench_get, bench_vlog_get, bench_scan);
criterion_main!(benches);
