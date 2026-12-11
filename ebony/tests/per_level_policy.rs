//! P4-2：按层策略（压缩 / bloom）真的生效。
//!
//! 断言的是"文件里实际写下的东西"，而不是配置对象：
//! 直接打开 SST 读 block trailer 里的 `compression` 字节，确认
//! **L0 不压、深层压**（09 篇的默认策略）。

use ebony::io::SyncIo;
use ebony::lsm::sst::SstReader;
use ebony::{Options, DB};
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
            std::env::temp_dir().join(format!("ebony-policy-{}-{}-{}", std::process::id(), tag, n));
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

fn sst_files(dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut v: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_suffix(".sst")?.parse::<u64>().ok()?;
            Some((id, e.path()))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn l0_uncompressed_deep_levels_compressed() {
    let d = TempDir::new("compress");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 16 * 1024; // 很小 → 数据很快压到 L2
    o.levels.l0_soft_files = 1;
    o.compaction_enabled = true;
    // L0/L1 不压，L2+ 压
    o.level_compression = vec![0, 0, 3, 3];
    let db = DB::open(o).unwrap();

    // 写足够多数据，让 compaction 一路压到 L2
    for round in 0..12u32 {
        for i in 0..40u32 {
            let v = vec![(round + i) as u8; 200];
            db.put(format!("k{i:03}").as_bytes(), &v).unwrap();
        }
        db.flush().unwrap();
    }

    let io = SyncIo::new();
    let mut seen_levels = std::collections::BTreeMap::new();
    for (id, path) in sst_files(d.dir()) {
        let r = SstReader::open(&io, &path).unwrap();
        let level = r.footer().level;
        let comp = r.block_compression(0).unwrap();
        seen_levels.insert(level, comp);
        // 数据仍然可读（压缩/不压缩都要能解出来）
        let _ = r.entry_count();
        let _ = id;
    }

    // 数据可能已被压到更深层，L0 不一定还有文件；因此按"存在的层"逐层断言。
    assert!(
        !seen_levels.is_empty(),
        "应至少留下一些 SST 文件，实际 {seen_levels:?}"
    );
    for (level, comp) in &seen_levels {
        if *level <= 1 {
            assert_eq!(
                *comp, 0,
                "L{level} 不应压缩（flush/浅层延迟敏感）：{seen_levels:?}"
            );
        } else {
            assert_eq!(*comp, 1, "L{level} 应使用 zstd 压缩：{seen_levels:?}");
        }
    }
    assert!(
        seen_levels.keys().any(|lvl| *lvl >= 2),
        "数据应被压到 L2 及更深，实际 {seen_levels:?}"
    );

    // 数据完好
    for i in 0..40u32 {
        assert!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().is_some(),
            "k{i:03} 应可读"
        );
    }
}

#[test]
fn compression_flag_is_written_per_level() {
    // 直接检查块头里的 compression 字节，比"比大小"更精确：
    // 大小还受 block 补齐、条目分布影响，容易假绿。
    let d = TempDir::new("compflag");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 64 * 1024;
    o.level_compression = vec![3]; // L0 也压
    o.compaction_enabled = false;
    let db = DB::open(o).unwrap();
    for i in 0..120u32 {
        db.put(format!("key{i:05}").as_bytes(), &vec![7u8; 512])
            .unwrap();
    }
    db.flush().unwrap();
    drop(db);

    let io = SyncIo::new();
    let files = sst_files(d.dir());
    assert!(!files.is_empty(), "应写出 SST");
    for (id, path) in files {
        let r = SstReader::open(&io, &path).unwrap();
        assert_eq!(r.footer().level, 0, "本用例 compaction 关闭，应全在 L0");
        for idx in 0..r.block_count() {
            assert_eq!(
                r.block_compression(idx).unwrap(),
                1,
                "sst {id} 的第 {idx} 个块应标记为 zstd 压缩"
            );
        }
    }
}

#[test]
fn per_level_bloom_bits_are_accepted() {
    let d = TempDir::new("bloom");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 64 * 1024;
    o.level_bloom_bits = vec![16, 12, 8];
    let db = DB::open(o).unwrap();
    db.put(b"a", b"1").unwrap();
    db.flush().unwrap();
    assert_eq!(db.get(b"a").unwrap().as_deref(), Some(&b"1"[..]));
}

#[test]
fn invalid_per_level_policy_rejected() {
    let d = TempDir::new("invalid");
    let mut o = Options::new(d.dir());
    o.level_compression = vec![0, 99];
    let err = DB::open(o).expect_err("非法压缩级别应被拒绝");
    assert!(
        format!("{err}").contains("level_compression"),
        "错误应指明字段：{err}"
    );

    let mut o = Options::new(d.dir());
    o.level_bloom_bits = vec![0];
    let err = DB::open(o).expect_err("非法 bloom 位数应被拒绝");
    assert!(format!("{err}").contains("level_bloom_bits"), "{err}");
}
