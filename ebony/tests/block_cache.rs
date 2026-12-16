//! BlockCache 的端到端行为（07 篇 §6）。
//!
//! 单测只能证明缓存结构本身对；这里要证明**DB 的读路径真的用了它**：
//! 同一个 key 读两次，第二次必须是缓存命中（不重新 pread）。

use ebony::{Options, DB};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const MB: usize = 1024 * 1024;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-bcache-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &Path, cache_bytes: usize) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o.block_cache_bytes = cache_bytes;
    o
}

/// 写入并 flush 到 SST（这样读一定走 SST，而不是 memtable）。
fn seed(db: &mut DB, n: u32) {
    for i in 0..n {
        db.put(format!("k{i:04}").as_bytes(), &[(i % 251) as u8; 64])
            .unwrap();
    }
    db.flush().unwrap();
}

#[test]
fn repeated_get_hits_block_cache() {
    let d = TempDir::new("hit");
    let mut db = DB::open(opts(d.dir(), 8 * MB)).unwrap();
    seed(&mut db, 200);

    // 第一次读：未命中（要从 SST 读块并插入缓存）
    assert!(db.get(b"k0000").unwrap().is_some());
    let after_first = db.block_cache_stats();
    assert_eq!(after_first.hits, 0, "首次读不应命中");
    assert!(after_first.misses > 0, "首次读应记一次未命中");
    assert!(after_first.bytes_used > 0, "读到的块应进入缓存");

    // 第二次读同一个 key：必须命中
    assert!(db.get(b"k0000").unwrap().is_some());
    let after_second = db.block_cache_stats();
    assert_eq!(after_second.hits, 1, "第二次读同一 key 应命中缓存");
    assert!(
        db.block_cache_hit_ratio() > 0.0,
        "命中率应大于 0：{}",
        db.block_cache_hit_ratio()
    );
    // 内容仍然正确（缓存不能把数据弄错）
    assert_eq!(db.get(b"k0000").unwrap().unwrap(), vec![0u8; 64]);
}

#[test]
fn disabled_cache_never_hits() {
    let d = TempDir::new("off");
    let mut db = DB::open(opts(d.dir(), 0)).unwrap();
    seed(&mut db, 100);

    for _ in 0..3 {
        assert!(db.get(b"k0001").unwrap().is_some());
    }
    let st = db.block_cache_stats();
    assert_eq!(st.hits, 0, "关闭缓存后不应有命中");
    assert_eq!(st.bytes_used, 0, "关闭缓存不应占内存");
    assert_eq!(db.block_cache_hit_ratio(), 0.0);
}

/// 顺序扫描**不走** block cache（DD-121）。
///
/// 扫描每块只碰一次，且走的是 mmap 零拷贝：把块再 memcpy 进缓存既没有复用收益，
/// 还会把点查攒下的热块全部冲刷掉（一次全表扫描 ≈ 一遍全量拷贝）。
#[test]
fn scan_bypasses_block_cache() {
    let d = TempDir::new("scan");
    let mut db = DB::open(opts(d.dir(), 8 * MB)).unwrap();
    seed(&mut db, 300);

    let first: Vec<_> = db.scan_range(b"k0100", b"k0200").unwrap();
    let st1 = db.block_cache_stats();
    let second: Vec<_> = db.scan_range(b"k0100", b"k0200").unwrap();
    let st2 = db.block_cache_stats();

    assert_eq!(first.len(), second.len());
    assert_eq!(first, second, "扫描结果必须与读路径无关");
    assert_eq!(st2.hits, st1.hits, "扫描不应产生缓存命中");
    assert_eq!(st2.bytes_used, 0, "扫描不应把块塞进缓存");
}

#[test]
fn invalid_cache_budget_is_rejected() {
    let d = TempDir::new("bad");
    // 512KB < 1MB 且非 0：属于"看起来开了其实没用"的配置
    let err = DB::open(opts(d.dir(), 512 * 1024)).expect_err("非法缓存预算应被拒绝");
    assert!(
        format!("{err}").contains("block_cache_bytes"),
        "错误应点明字段：{err}"
    );
}
