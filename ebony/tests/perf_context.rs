//! 逐操作 PerfContext（对齐 RocksDB `get_perf_context()`）。
//!
//! 这三条是它的存在意义，也是排障时最常看的三件事：
//!
//! | 用例 | 钉住的行为 |
//! |---|---|
//! | 默认关闭 | 不开就不许有任何开销/计数，`perf_context()` 全 0 |
//! | 分层命中 | 读一次 L1 数据能看出"没碰 memtable、打开了 L1 文件、cache 未命中" |
//! | 第二次命中 | 同一块再读 ⇒ `block_cache_hits` 增、`block_cache_misses` 不再增 |
//! | 压缩块 | 首次读计 1 次解压，命中后解压次数不再增（A2 的收益可被直接观测） |

use ebony::{Options, DB};
use std::path::Path;

mod common;
use common::TempDir;

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 8; // 不自动压，测试自己控制层次
    o
}

/// 写 600 条 → flush → 压到 L1+，返回库以便后续读。
fn build(dir: &Path, compression: i32, val: &[u8]) -> DB {
    let mut o = opts(dir);
    o.level_compression = vec![compression; 8];
    let db = DB::open(o).unwrap();
    for i in 0..600u32 {
        db.put(format!("k{i:04}").as_bytes(), val).unwrap();
    }
    db.flush().unwrap();
    db.compact_range(b"", b"\xff\xff").unwrap();
    db
}

#[test]
fn perf_context_is_off_by_default() {
    let d = TempDir::new("perf-off");
    let db = build(d.path(), 0, b"v");
    for i in 0..50u32 {
        let _ = db.get(format!("k{i:04}").as_bytes()).unwrap();
    }
    let p = db.perf_context();
    assert_eq!(p.gets, 0, "没打开就不该计数");
    assert_eq!(p.get_total_ns, 0);
    assert_eq!(p.block_cache_hits + p.block_cache_misses, 0);
}

#[test]
fn perf_context_breaks_down_a_level_hit() {
    let d = TempDir::new("perf-level");
    let db = build(d.path(), 0, b"v");

    db.perf_enable();
    assert!(db.get(b"k0100").unwrap().is_some());
    let first = db.perf_context();
    assert_eq!(first.gets, 1);
    assert!(first.get_total_ns > 0, "总时长必须被记到");
    assert_eq!(first.memtable_hits, 0, "数据已在 L1+，不该碰 memtable");
    assert_eq!(first.imm_hits, 0);
    assert!(
        first.level_files_probed >= 1,
        "命中 L1 至少要打开一个文件，实际 {}",
        first.level_files_probed
    );
    assert!(
        first.block_cache_misses >= 1,
        "首读必然 miss，实际 {}",
        first.block_cache_misses
    );
    assert_eq!(first.block_cache_hits, 0);

    // 第二次读同一 key：块已在 cache → 只增 hits，不再增 misses
    assert!(db.get(b"k0100").unwrap().is_some());
    let second = db.perf_context();
    assert_eq!(second.gets, 1);
    assert!(second.block_cache_hits >= 1, "第二次读应命中 block cache");
    assert_eq!(second.block_cache_misses, 0, "不该再走 mmap/pread");
}

#[test]
fn perf_context_counts_decompression_once() {
    let d = TempDir::new("perf-zstd");
    let val = vec![0x5Au8; 300];
    let db = build(d.path(), 3, &val); // 全层 zstd

    db.perf_enable();
    assert_eq!(db.get(b"k0200").unwrap().as_deref(), Some(val.as_slice()));
    let first = db.perf_context();
    assert_eq!(first.blocks_decompressed, 1, "首次读要把压缩块归一化一次");
    assert!(first.decompress_ns > 0);

    assert_eq!(db.get(b"k0200").unwrap().as_deref(), Some(val.as_slice()));
    let second = db.perf_context();
    assert_eq!(
        second.blocks_decompressed, 0,
        "缓存里已是无压缩块，命中路径不该再解压"
    );
    assert!(second.block_cache_hits >= 1);
}

#[test]
fn perf_context_is_thread_local() {
    let d = TempDir::new("perf-tls");
    let db = build(d.path(), 0, b"v");
    db.perf_enable();
    assert!(db.get(b"k0001").unwrap().is_some());
    assert_eq!(db.perf_context().gets, 1);

    // 另一个线程没开 → 读到的是"关闭 + 0"
    let db2 = &db;
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = db2.get(b"k0001").unwrap();
            assert_eq!(db2.perf_context().gets, 0, "PerfContext 是按线程的");
        });
    });
    db.perf_disable();
}
