//! 09 篇 §11 的选项与代价模型验收（可本机执行的部分）：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 1 | 每条选项校验规则都有用例，且错误信息含**字段名 + 非法值** |
//! | 5 | 参数极值（`write_buffer=1MB`、`T=32`、`max_levels=10`）能正常读写 |
//! | 6 | 非法组合（`l0_soft=40, l0_stop=20`）在打开时报错，而不是运行期死锁 |
//! | 7 | `suggest` 的每条规则在对应场景下确实被触发 |
//!
//! 代价模型的定量比对（WA/SA 偏差）在 `cost_model.rs`，因为它需要跑真实负载。

use ebony::cost::{estimate, suggest, Workload};
use ebony::options::{validate, OptionsBuilder, OptionsError};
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
            std::env::temp_dir().join(format!("ebony-oc-{}-{}-{}", std::process::id(), tag, n));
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

/// 默认选项（应当能通过校验）。
fn base(dir: &Path) -> Options {
    Options::new(dir)
}

/// 把错误信息拍平成一个字符串，便于断言"含字段名 + 非法值"。
fn err_text(e: &OptionsError) -> String {
    format!("{e}")
}

/// 验收项 1：每条校验规则都必须能被触发，且错误信息**含字段名与非法值**。
///
/// 为什么强调这两点：用户拿到 `参数非法: 冲突` 这种信息是没法自救的。
/// 必须能看出"哪个字段、当前值多少、合法范围是什么"。
#[test]
fn every_option_rule_reports_field_and_illegal_value() {
    // (规则名, 变异, 期望出现的字段名, 期望出现的非法值文本)
    type Case = (&'static str, fn(&mut Options), &'static str, &'static str);
    let cases: Vec<Case> = vec![
        (
            "1 写缓冲至少容纳 4 个 block",
            |o| o.write_buffer_bytes = 4096,
            "write_buffer_bytes",
            "4096",
        ),
        (
            "2 block_bytes 必须是 4KB 倍数且在区间内",
            |o| o.block_bytes = 3000,
            "block_bytes",
            "3000",
        ),
        (
            "3 inline 阈值不超过 block 的 1/4",
            // 默认 block_bytes=16KB ⇒ 上限 4096，这里取 8192 才真的越界
            |o| o.inline_max_bytes = 8192,
            "inline_max_bytes",
            "8192",
        ),
        (
            "4 bloom 位数在 [1,24]",
            |o| o.bloom_bits_per_key = 25,
            "bloom_bits_per_key",
            "25",
        ),
        (
            "5 L1 目标不小于写缓冲",
            |o| {
                o.write_buffer_bytes = 8 * 1024 * 1024;
                o.levels.base_level_bytes = 1024 * 1024;
            },
            "levels.base_level_bytes",
            "1048576",
        ),
        (
            "6 L0 水位必须 soft < slow < stop",
            |o| {
                o.levels.l0_soft_files = 40;
                o.levels.l0_stop_files = 20;
            },
            "levels.l0_soft_files",
            "40",
        ),
        (
            "7 target_file_bytes 在 [block, L1 目标]",
            |o| o.target_file_bytes = 1,
            "target_file_bytes",
            "1",
        ),
        (
            "8 vLog 段至少是输出目标的 16 倍",
            |o| {
                o.target_file_bytes = 4 * 1024 * 1024;
                o.vlog_segment_bytes = 8 * 1024 * 1024;
            },
            "vlog_segment_bytes",
            "8388608",
        ),
        (
            "9 限速要么关闭要么 ≥ 8MB/s",
            |o| o.io_rate_limit_bytes_per_sec = 1024,
            "io_rate_limit_bytes_per_sec",
            "1024",
        ),
        (
            "11 按层压缩级别在 [0,22]",
            |o| o.level_compression = vec![0, 0, 99],
            "level_compression",
            "99",
        ),
        (
            "12 按层 bloom 位数在 [1,24]",
            |o| o.level_bloom_bits = vec![10, 30],
            "level_bloom_bits",
            "30",
        ),
        (
            "13 fifo 只能配在 L0",
            |o| {
                o.levels.level_kinds = vec![
                    ebony::lsm::picker::LevelKind::Leveled,
                    ebony::lsm::picker::LevelKind::Fifo,
                ];
            },
            "level_kinds",
            "",
        ),
        (
            "14 单批上限不小于一个 block",
            |o| o.max_batch_bytes = 1024,
            "max_batch_bytes",
            "1024",
        ),
        (
            "15 block cache 要么关闭要么 ≥ 1MB",
            |o| o.block_cache_bytes = 64 * 1024,
            "block_cache_bytes",
            "65536",
        ),
    ];

    let d = TempDir::new("rules");
    for (name, mutate, field, value) in cases {
        let mut o = base(d.dir());
        mutate(&mut o);
        let err = match validate(&o) {
            Err(e) => e,
            Ok(()) => panic!("规则「{name}」未被触发（该非法组合被放过了）"),
        };
        let text = err_text(&err);
        assert!(
            text.contains(field),
            "规则「{name}」的错误信息缺少字段名 `{field}`：{text}"
        );
        if !value.is_empty() {
            assert!(
                text.contains(value),
                "规则「{name}」的错误信息缺少非法值 `{value}`：{text}"
            );
        }
    }

    // 反向：默认选项必须通过
    validate(&base(d.dir())).expect("默认选项必须合法");
}

/// 验收项 5：参数极值不得 panic，且能正常读写。
#[test]
fn extreme_parameters_work() {
    let d = TempDir::new("extreme");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 1024 * 1024; // 设计点名的极值
    o.block_bytes = 4096;
    o.target_file_bytes = 64 * 1024;
    o.inline_max_bytes = 512;
    o.levels.base_level_bytes = 1024 * 1024;
    o.levels.level_multiplier = 32; // T=32
    o.levels.max_level = 10; // max_levels=10
    o.vlog_segment_bytes = 1024 * 1024;
    o.sync_writes = false;
    o.io_rate_limit_bytes_per_sec = 0;

    let db = DB::open(o.clone()).expect("极值参数必须能打开");
    let mut b = WriteBatch::new();
    for i in 0..2000u32 {
        b.put(format!("k{i:05}").as_bytes(), &[(i % 251) as u8; 200]);
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
    for i in 0..2000u32 {
        assert!(
            db.get(format!("k{i:05}").as_bytes()).unwrap().is_some(),
            "极值参数下 k{i:05} 必须可读"
        );
    }
    // 模型也必须能算（不能因为 T=32/max_level=10 出现除零或死循环）
    let est = estimate(
        &o,
        &Workload {
            key_bytes: 10,
            value_bytes: 200,
            key_count: 2000,
            churn: 0.3,
        },
    );
    assert!(est.write_amp.is_finite() && est.write_amp >= 1.0);
    assert!(est.active_levels >= 1 && est.active_levels <= 10);
}

/// 验收项 6：非法组合在**打开时**报错，而不是运行期死锁。
#[test]
fn invalid_combination_fails_at_open_not_at_runtime() {
    let d = TempDir::new("invalid");
    let mut o = Options::new(d.dir());
    o.levels.l0_soft_files = 40;
    o.levels.l0_stop_files = 20; // soft > stop

    let err = DB::open(o).expect_err("非法水位组合必须在打开时报错");
    let msg = format!("{err}");
    assert!(
        msg.contains("l0_soft_files") || msg.contains("soft"),
        "错误信息应指明是 L0 水位问题：{msg}"
    );
}

/// 验收项 7：`suggest` 的每条规则都要有能触发它的场景。
#[test]
fn every_suggestion_rule_can_be_triggered() {
    let d = TempDir::new("suggest");

    // 规则 1：写放大 > 2.5（key 少、value 大、层数多）
    let mut o1 = Options::new(d.dir());
    o1.levels.level_multiplier = 2; // T 小 ⇒ 层数多 ⇒ WA 高
    o1.levels.max_level = 8;
    o1.vlog_enabled = false;
    o1.inline_max_bytes = 1024;
    let w1 = Workload {
        key_bytes: 16,
        value_bytes: 128,
        key_count: 50_000_000,
        // 必须是会覆盖已有 key 的负载：churn=0（纯顺序追加）时 flush 区间互不重叠，
        // 每次提升都是 trivial move（只改 manifest、不写字节），WA 恒为约 1，
        // 无论层倍数多小都不该报"写放大偏高"（DD-066）。
        churn: 0.5,
    };
    let est1 = estimate(&o1, &w1);
    let s1 = suggest(&o1, &w1, &est1);
    assert!(
        s1.iter().any(|s| s.knob == "levels.level_multiplier"),
        "应建议加大层倍数（WA={:.2}）",
        est1.write_amp
    );

    // 规则 2：空间放大 > 1.4（vLog 开着 + 高翻新率 + 高阈值）
    let mut o2 = Options::new(d.dir());
    o2.vlog_enabled = true;
    o2.inline_max_bytes = 64;
    o2.vlog_gc_threshold = 0.9;
    o2.levels.level_multiplier = 10;
    let w2 = Workload {
        key_bytes: 16,
        value_bytes: 4096,
        key_count: 1_000_000,
        churn: 0.9,
    };
    let est2 = estimate(&o2, &w2);
    let s2 = suggest(&o2, &w2, &est2);
    assert!(
        s2.iter().any(|s| s.knob == "vlog_gc_threshold"),
        "应建议降低 GC 阈值（SA={:.2}）",
        est2.space_amp
    );

    // 规则 3：读放大 > 12（L0 文件多 + 层数多）
    let mut o3 = Options::new(d.dir());
    o3.levels.l0_soft_files = 20;
    o3.levels.level_multiplier = 2;
    o3.levels.max_level = 10;
    o3.vlog_enabled = false;
    o3.inline_max_bytes = 1024;
    let w3 = Workload {
        key_bytes: 16,
        value_bytes: 64,
        key_count: 100_000_000,
        churn: 0.0,
    };
    let est3 = estimate(&o3, &w3);
    let s3 = suggest(&o3, &w3, &est3);
    assert!(
        s3.iter().any(|s| s.knob == "bloom_bits_per_key"),
        "应建议提高 bloom 精度（RA={:.1}）",
        est3.read_amp
    );

    // 规则 4：典型 value 全部内联（阈值比 value 还大）
    let mut o4 = Options::new(d.dir());
    o4.vlog_enabled = true;
    o4.inline_max_bytes = 1024;
    let w4 = Workload {
        key_bytes: 16,
        value_bytes: 200, // 200 <= 1024 ⇒ 全内联
        key_count: 1_000_000,
        churn: 0.2,
    };
    let est4 = estimate(&o4, &w4);
    let s4 = suggest(&o4, &w4, &est4);
    assert!(
        s4.iter().any(|s| s.knob == "inline_max_bytes"),
        "应建议调低 inline 阈值"
    );

    // 规则 5：写缓冲相对 L1 目标过小
    let mut o5 = Options::new(d.dir());
    o5.write_buffer_bytes = 4 * 1024 * 1024;
    o5.levels.base_level_bytes = 512 * 1024 * 1024; // 8 × 4MB = 32MB < 512MB
    let w5 = Workload::default();
    let est5 = estimate(&o5, &w5);
    let s5 = suggest(&o5, &w5, &est5);
    assert!(
        s5.iter().any(|s| s.knob == "write_buffer_bytes"),
        "应建议加大写缓冲"
    );

    // 建议必须自带"现状/建议值/原因"，否则用户无法判断要不要采纳
    for s in s1
        .iter()
        .chain(s2.iter())
        .chain(s3.iter())
        .chain(s4.iter())
        .chain(s5.iter())
    {
        assert!(!s.knob.is_empty());
        assert!(!s.current.is_empty(), "建议 {} 缺少现状", s.knob);
        assert!(!s.recommended.is_empty(), "建议 {} 缺少建议值", s.knob);
        assert!(!s.reason.is_empty(), "建议 {} 缺少原因", s.knob);
    }
}

/// `OptionsBuilder` 的链式 API 也必须走同一套校验（不能绕过）。
#[test]
fn builder_enforces_same_validation() {
    let d = TempDir::new("builder");
    let err = OptionsBuilder::new(d.dir())
        .write_buffer_bytes(4096) // 少于 4 个 block
        .build()
        .expect_err("builder 也必须校验");
    assert!(format!("{err}").contains("write_buffer_bytes"));
}
