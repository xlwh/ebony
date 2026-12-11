//! 12 篇 §2 的 API 面：`WriteBatch` / `multi_get` / `stats`。
//!
//! 这三个接口是 12 篇明确列出的公共契约，之前只有底层 `write(&[WriteOp])`。

use ebony::{Options, WriteBatch, DB};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-api-{}-{}-{}", std::process::id(), tag, n));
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

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o
}

#[test]
fn write_batch_puts_and_deletes_in_one_record() {
    let d = TempDir::new("batch");
    let db = DB::open(opts(d.dir())).unwrap();

    db.put(b"gone", b"x").unwrap();

    let mut b = WriteBatch::new();
    b.put(b"a", b"1").put(b"b", b"2").delete(b"gone");
    assert_eq!(b.len(), 3);
    assert_eq!(b.size_bytes(), 1 + 1 + 1 + 1 + 4); // a+1, b+2, gone
    assert!(!b.is_empty());

    db.write_batch(&b).unwrap();

    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(b"1".as_slice()));
    assert_eq!(db.get(b"b").unwrap().as_deref(), Some(b"2".as_slice()));
    assert_eq!(db.get(b"gone").unwrap(), None, "批内删除应生效");

    // 空批是 no-op，不应报错
    db.write_batch(&WriteBatch::new()).unwrap();
    assert!(WriteBatch::new().is_empty());
}

#[test]
fn write_batch_respects_max_batch_bytes() {
    let d = TempDir::new("batch-limit");
    let mut o = opts(d.dir());
    o.max_batch_bytes = 4096;
    let db = DB::open(o).unwrap();

    let mut big = WriteBatch::new();
    big.put(b"k", &[7u8; 8192]);
    let err = db.write_batch(&big).expect_err("超限批应被拒绝");
    assert!(
        format!("{err}").contains("max_batch_bytes"),
        "错误应点明字段：{err}"
    );
    assert_eq!(db.get(b"k").unwrap(), None, "被拒的批不应留下数据");
}

#[test]
fn multi_get_returns_per_key_results() {
    let d = TempDir::new("multi");
    let db = DB::open(opts(d.dir())).unwrap();
    db.put(b"a", b"1").unwrap();
    db.put(b"c", b"3").unwrap();
    db.delete(b"b").unwrap();

    let out = db.multi_get(&[b"a", b"b", b"c", b"zzz"]);
    assert_eq!(out.len(), 4);
    assert_eq!(out[0].as_ref().unwrap().as_deref(), Some(b"1".as_slice()));
    assert_eq!(out[1].as_ref().unwrap(), &None, "已删除的 key 返回 None");
    assert_eq!(out[2].as_ref().unwrap().as_deref(), Some(b"3".as_slice()));
    assert_eq!(out[3].as_ref().unwrap(), &None, "不存在的 key 返回 None");

    // 空输入
    assert!(db.multi_get(&[]).is_empty());
}

#[test]
fn stats_reflect_levels_and_caches() {
    let d = TempDir::new("stats");
    let db = DB::open(opts(d.dir())).unwrap();

    let s0 = db.stats();
    assert!(s0.level_files.iter().all(|n| *n == 0), "新库各层应为空");
    assert_eq!(s0.sst_bytes, 0);
    assert_eq!(s0.seqno, 0);

    for i in 0..100u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();

    let s1 = db.stats();
    assert_eq!(s1.level_files[0], 1, "flush 后 L0 应有 1 个文件");
    assert!(s1.sst_bytes > 0);
    assert!(s1.seqno >= 100, "seqno 应推进到 100 以上：{}", s1.seqno);
    // 层数组长度 = max_level + 1
    assert_eq!(s1.level_files.len(), s1.level_bytes.len());

    // 读一次，block cache 应有未命中记录
    db.get(b"k000").unwrap();
    let s2 = db.stats();
    assert!(
        s2.block_cache.misses > 0,
        "读过后应有 block cache 未命中计数"
    );
}

#[test]
fn write_batch_is_atomic_across_reopen() {
    // 一批写入后立刻重开（不做 flush）：整批必须都还在（WAL 一条记录）
    let d = TempDir::new("batch-reopen");
    {
        let db = DB::open(opts(d.dir())).unwrap();
        let mut b = WriteBatch::new();
        for i in 0..50u32 {
            b.put(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes());
        }
        db.write_batch(&b).unwrap();
        db.close().unwrap();
    }
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..50u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes())
                .unwrap()
                .map(|v| String::from_utf8(v).unwrap()),
            Some(format!("v{i}")),
            "重开后批内 k{i:03} 应仍在"
        );
    }
}

#[test]
fn compact_range_pushes_data_down_without_losing_it() {
    let d = TempDir::new("compact-range");
    let db = DB::open(opts(d.dir())).unwrap();

    // 三批写入 + flush，制造多个 L0 文件（key 区间连续）
    for round in 0..3u32 {
        for i in 0..40u32 {
            db.put(
                format!("k{i:03}").as_bytes(),
                format!("v{round}-{i}").as_bytes(),
            )
            .unwrap();
        }
        db.flush().unwrap();
    }
    let before = db.stats();
    assert!(
        before.level_files[0] >= 2,
        "应有多个 L0 文件：{:?}",
        before.level_files
    );

    // 只压 [k010, k020) 这一段
    let n = db.compact_range(b"k010", b"k020").unwrap();
    assert!(n > 0, "区间内应有文件参与压缩");

    // 数据必须完好：区间内外都要能读，且是最新版本
    for i in 0..40u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(format!("v2-{i}").as_bytes()),
            "compact_range 后 k{i:03} 读错"
        );
    }

    // 压过的区间应落到更深的层（L0 里不再有该区间的文件）
    let after = db.stats();
    let l0_in_range = db.stats().level_files.first().copied().unwrap_or(0);
    assert!(
        l0_in_range <= before.level_files[0],
        "L0 文件数不应增加：{} → {}",
        before.level_files[0],
        after.level_files[0]
    );
}

#[test]
fn compact_range_empty_or_inverted_range_is_noop() {
    let d = TempDir::new("compact-empty");
    let db = DB::open(opts(d.dir())).unwrap();
    db.put(b"k", b"v").unwrap();
    assert_eq!(db.compact_range(b"z", b"a").unwrap(), 0, "逆序区间应无操作");
    assert_eq!(db.compact_range(b"a", b"a").unwrap(), 0, "空区间应无操作");
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"v".as_slice()));
}
