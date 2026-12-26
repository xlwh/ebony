//! P5-4：默认值锁定 + `create_if_missing` / `error_if_exists` / `max_batch_bytes` 行为。
//!
//! 这里的断言是**默认值表**的可执行副本（09 篇 §2）。默认值一旦被无意改动，
//! 本文件立刻红——默认值即生产值，不能靠"看起来差不多"。

use ebony::options::validate;
use ebony::{Options, DB};

const MB: u64 = 1024 * 1024;

mod common;
use common::TempDir;

#[test]
fn defaults_match_design_table() {
    let d = TempDir::new("table");
    let o = Options::new(d.path());

    // 2.1 基础
    assert!(o.create_if_missing, "create_if_missing 默认 true（DD-038）");
    assert!(!o.error_if_exists, "error_if_exists 默认 false");
    assert_eq!(o.max_batch_bytes, 64 * MB);
    assert_eq!(
        o.write_buffer_bytes,
        64 * MB as usize,
        "write_buffer_bytes 默认 64MB（对齐 RocksDB 并降低常驻内存）"
    );
    assert!(o.sync_writes, "sync_writes 默认 true（DD-008）");
    assert!(o.flush_sync, "flush_sync 默认 true");
    assert!(
        o.compaction_sync,
        "compaction_sync 默认 true：manifest 立即提交，输出 SST 必须先落盘"
    );

    // 2.2 层级
    let l = &o.levels;
    assert_eq!(l.max_level, 7);
    assert_eq!(l.level_multiplier, 10);
    assert_eq!(l.base_level_bytes, 256 * MB);
    assert_eq!(l.l0_soft_files, 8);
    assert_eq!(l.l0_slow_files, 20);
    assert_eq!(l.l0_stop_files, 36);
    assert_eq!(l.max_compaction_bytes, 4 * 1024 * MB);
    assert!(l.level_kinds.is_empty(), "默认全 leveled");
    assert_eq!(l.tiered_runs, 4);
    assert_eq!(l.fifo_max_bytes, 0, "默认不限容量");
    assert!(l.trivial_move, "trivial move 默认开");

    // 其它
    assert_eq!(o.block_bytes, 16 * 1024);
    assert_eq!(o.bloom_bits_per_key, 10);
    assert_eq!(o.inline_max_bytes, 512);
    assert!(
        o.vlog_enabled,
        "vlog_enabled 默认开：> inline_max_bytes 的值自动走 vLog"
    );
    assert_eq!(o.target_file_bytes, 32 * MB);
    assert!(o.compaction_enabled);
    assert!(
        o.background_compaction,
        "background_compaction 默认开（DD-127）：soft 水位以上交给后台 worker"
    );
    assert_eq!(o.table_cache_open_files, 1024);
    assert_eq!(o.resident_max_level, 2);
    assert_eq!(o.vlog_segment_bytes, 512 * MB);
    assert_eq!(o.vlog_gc_threshold, 0.20);
    assert_eq!(o.vlog_gc_min_bytes, 512 * MB);
    assert_eq!(o.io_rate_limit_bytes_per_sec, 256 * MB);
    assert_eq!(o.level_compression, vec![0, 0, 3, 3, 3, 3, 3, 3]);
    assert!(o.level_bloom_bits.is_empty());

    // P0~P2 资源优化轮的默认值（锁定语义，防止无意改回）
    assert_eq!(
        o.vlog_open_segments_max, 256,
        "段句柄/mmap 缓存默认上限 256"
    );
    assert!(
        o.vlog_mmap_advice.is_none(),
        "vLog 映射建议默认跟随 mmap_advice"
    );
    assert_eq!(
        o.vlog_cold_compression,
        u8::from(cfg!(feature = "zstd")),
        "冷段压缩在带 zstd 构建默认开启，无 zstd 构建默认关"
    );
    assert_eq!(o.write_memtables, 1, "单写者默认单 memtable（0 才是自动）");
    assert_eq!(
        o.vlog_dedup, 0,
        "整值去重默认关（由负载决定，默认开启会拖慢写）"
    );
    assert_eq!(o.vlog_cdc, 0, "CDC 分块默认关");
    assert_eq!(o.vlog_delta, 0, "delta 前缀编码默认关");
}

#[test]
fn default_options_pass_validation() {
    let d = TempDir::new("valid");
    validate(&Options::new(d.path())).expect("默认配置必须合法");
}

#[test]
fn write_memtables_auto_opens_and_serves_writes() {
    let d = TempDir::new("wm-auto");
    let mut o = Options::new(d.path());
    o.write_memtables = 0; // 自动：按可用核数取 ≤8 的最大 2 的幂
    o.write_buffer_bytes = 256 * 1024;
    o.sync_writes = false;
    validate(&o).expect("write_memtables=0（自动）必须合法");
    let db = DB::open(o).unwrap();
    for i in 0..64u32 {
        db.put(format!("k{i:03}").as_bytes(), format!("v{i:03}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    for i in 0..64u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(format!("v{i:03}").as_bytes())
        );
    }
    db.close().unwrap();
}

#[test]
fn create_if_missing_false_rejects_missing_db() {
    let d = TempDir::new("nodb");
    let mut o = Options::new(d.path());
    o.create_if_missing = false;
    let err = DB::open(o).expect_err("库不存在且 create_if_missing=false 应失败");
    assert!(
        format!("{err}").contains("create_if_missing"),
        "错误应点明开关：{err}"
    );
}

#[test]
fn error_if_exists_true_rejects_existing_db() {
    let d = TempDir::new("exists");
    {
        let db = DB::open(Options::new(d.path())).unwrap();
        db.put(b"k", b"v").unwrap();
        db.close().unwrap();
    }
    let mut o = Options::new(d.path());
    o.error_if_exists = true;
    let err = DB::open(o).expect_err("库已存在且 error_if_exists=true 应失败");
    assert!(
        format!("{err}").contains("error_if_exists"),
        "错误应点明开关：{err}"
    );
}

#[test]
fn max_batch_bytes_rejects_oversized_write() {
    let d = TempDir::new("batch");
    let mut o = Options::new(d.path());
    o.block_bytes = 4096;
    o.write_buffer_bytes = 64 * 1024;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.max_batch_bytes = 4096;
    let db = DB::open(o).unwrap();

    // 4KB 以内可以写
    db.put(b"k", &vec![7u8; 1024]).unwrap();
    // 超过上限必须被拒（而不是悄悄撑爆 memtable）
    let err = db.put(b"k2", &vec![7u8; 8192]).expect_err("超限批应被拒绝");
    assert!(
        format!("{err}").contains("max_batch_bytes"),
        "错误应点明字段：{err}"
    );
    // 被拒的写不应污染数据
    assert_eq!(db.get(b"k2").unwrap(), None);
    assert_eq!(db.get(b"k").unwrap().unwrap().len(), 1024);
}

// ---------------------------------------------------------------------------
// DD-072：`time_series` profile 的 `bloom_bits` 只能取合法最小值 1
// ---------------------------------------------------------------------------

/// 09 篇 §5 的 `time_series` profile 写 `bloom_bits=0`（时序查询少点查、省空间），
/// 但 SST **必须**带 bloom 块（footer 有固定 handle，DD-057 还要求其 crc 覆盖），
/// 校验规则 4 要求 `bloom_bits_per_key ∈ [1,24]` ⇒ **0 不可构造**（DD-072）。
///
/// 本用例锁两件事：① profile 用合法最小值 1 时能真的打开；② 0 必须被明确拒绝，
/// 且错误信息点名字段 —— 否则用户按文档写 0 只会得到一个莫名其妙的失败。
#[test]
fn time_series_profile_uses_legal_minimum_bloom_bits() {
    let d = TempDir::new("ts-profile");
    let mut o = Options::new(d.path());
    o.write_buffer_bytes = 1024 * 1024;
    o.levels.base_level_bytes = 32 * MB;
    o.target_file_bytes = 512 * 1024;
    o.vlog_segment_bytes = 8 * MB;
    // time_series 的关键差异（09 篇 §5）：T=4、bloom 取最小
    o.levels.level_multiplier = 4;
    o.bloom_bits_per_key = 1;
    validate(&o).expect("bloom_bits=1 必须合法（DD-072 的取值）");
    assert!(
        DB::open(o).is_ok(),
        "time_series profile（bloom_bits=1）必须可构造"
    );

    // 0 必须被拒绝
    let mut bad = Options::new(d.path().join("bad"));
    bad.write_buffer_bytes = 1024 * 1024;
    bad.levels.base_level_bytes = 32 * MB;
    bad.target_file_bytes = 512 * 1024;
    bad.vlog_segment_bytes = 8 * MB;
    bad.levels.level_multiplier = 4;
    bad.bloom_bits_per_key = 0;
    let err = validate(&bad).expect_err("bloom_bits=0 必须被拒绝（SST 必须带 bloom 块）");
    let msg = format!("{err}");
    assert!(
        msg.contains("bloom_bits_per_key"),
        "错误信息应点名字段，实际: {msg}"
    );
}
