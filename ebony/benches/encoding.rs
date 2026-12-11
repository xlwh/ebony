//! 编码层微基准（11 篇 §6）。
//!
//! 只测**纯 CPU** 的部分：块编解码、bloom、`ValueRef`、CRC。
//! 这些数字用来判断"格式设计本身是否成为瓶颈"——例如 restart 间隔改成 32
//! 是否会让 `seek` 变慢、bloom 的 7 个探测是否值得。
//!
//! 运行：`cargo bench -p ebony --bench encoding`

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use ebony::types::bloom::BloomBuilder;
use ebony::types::sst_block::{Block, BlockBuilder};
use ebony::types::value_ref::ValueRef;

fn make_block(n: usize) -> Vec<u8> {
    let mut b = BlockBuilder::new();
    for i in 0..n {
        let key = format!("key{i:08}").into_bytes();
        b.add(&key, &ValueRef::vlog(1, i as u64 * 4096, 4096), None);
    }
    b.finish()
}

fn bench_block_encode(c: &mut Criterion) {
    let mut g = c.benchmark_group("sst_block");
    g.sample_size(20);
    for n in [100usize, 1000] {
        g.throughput(Throughput::Elements(n as u64));
        g.bench_function(format!("encode_{n}"), |b| {
            b.iter(|| {
                let mut bb = BlockBuilder::new();
                for i in 0..n {
                    let key = format!("key{i:08}").into_bytes();
                    bb.add(&key, &ValueRef::vlog(1, i as u64 * 4096, 4096), None);
                }
                black_box(bb.finish())
            })
        });
    }
    g.finish();
}

fn bench_block_decode(c: &mut Criterion) {
    let raw = make_block(1000);
    let mut g = c.benchmark_group("sst_block");
    g.sample_size(20);

    g.bench_function("parse_1000", |b| {
        b.iter(|| black_box(Block::parse(black_box(&raw)).unwrap()))
    });

    let blk = Block::parse(&raw).unwrap();
    g.bench_function("seek_hit", |b| {
        b.iter(|| {
            let mut it = blk.seek(black_box(b"key00000500")).unwrap();
            black_box(it.next_entry().unwrap().is_some())
        })
    });
    g.bench_function("seek_miss", |b| {
        b.iter(|| {
            let mut it = blk.seek(black_box(b"key99999999")).unwrap();
            black_box(it.next_entry().unwrap().is_none())
        })
    });
    g.finish();
}

fn bench_bloom(c: &mut Criterion) {
    let mut g = c.benchmark_group("bloom");
    g.sample_size(20);
    let n = 10_000usize;

    g.bench_function("build_10k", |b| {
        b.iter(|| {
            let mut bb = BloomBuilder::new(10);
            for i in 0..n {
                bb.add(format!("key{i:08}").as_bytes());
            }
            black_box(bb.finish())
        })
    });

    let mut bb = BloomBuilder::new(10);
    for i in 0..n {
        bb.add(format!("key{i:08}").as_bytes());
    }
    let raw = bb.finish();
    let f = ebony::types::bloom::BloomFilter::parse(&raw).unwrap();
    g.throughput(Throughput::Elements(n as u64));
    g.bench_function("query_hit", |b| {
        b.iter(|| {
            for i in 0..n {
                black_box(f.may_contain(format!("key{i:08}").as_bytes()));
            }
        })
    });
    g.finish();
}

fn bench_value_ref(c: &mut Criterion) {
    let r = ValueRef::vlog(7, 1 << 20, 4096);
    let bytes = r.encode();
    let mut g = c.benchmark_group("value_ref");
    g.sample_size(20);
    g.bench_function("encode", |b| b.iter(|| black_box(black_box(r).encode())));
    g.bench_function("decode", |b| {
        b.iter(|| black_box(ValueRef::decode(black_box(&bytes)).unwrap()))
    });
    g.finish();
}

fn bench_crc(c: &mut Criterion) {
    let mut g = c.benchmark_group("crc32c");
    g.sample_size(20);
    for size in [64usize, 4096, 65536] {
        let data = vec![0xABu8; size];
        g.throughput(Throughput::Bytes(size as u64));
        g.bench_function(format!("crc_{size}"), |b| {
            b.iter(|| black_box(ebony::types::crc32c(black_box(&data))))
        });
    }
    g.finish();
}

criterion_group!(
    benches,
    bench_block_encode,
    bench_block_decode,
    bench_bloom,
    bench_value_ref,
    bench_crc
);
criterion_main!(benches);
