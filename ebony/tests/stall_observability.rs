//! 10 篇 §11 的两条可观测性验收项：
//!
//! 5. **每次 stall 都有结构化日志 + snapshot，能凭日志复原现场**；
//! 6. **日志限流生效**：构造 10 万次同类错误，日志行数 ≤ 限额。
//!
//! 设计取向（见 `ebony::loglimit` 模块文档）：引擎**不持有 logger**，只提供
//! 「结构化渲染 + 可复用限流器」，由调用方决定输出到哪。因此这里的验收是：
//! - `StallEvent::to_log_line()` 必须**可解析**且包含复原现场所需的全部字段；
//! - `LogLimiter` 在 10 万次刷屏下必须把行数压到限额内，并如实统计抑制数。

use ebony::loglimit::LogLimiter;
use ebony::{Options, WriteBatch, DB};
use std::collections::BTreeMap;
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
            std::env::temp_dir().join(format!("ebony-stob-{}-{}-{}", std::process::id(), tag, n));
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

/// 把 `key=value` 形式的单行记录解析成 map（数组值保留原文）。
fn parse_log_line(line: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    // 先整体按空格切；level_bytes=[...] 里没有空格，所以这样切是安全的
    for kv in line.split_whitespace() {
        let Some((k, v)) = kv.split_once('=') else {
            panic!("日志字段必须是 key=value 形式，实际片段：{kv}");
        };
        assert!(
            out.insert(k.to_string(), v.to_string()).is_none(),
            "日志字段 {k} 重复出现"
        );
    }
    out
}

/// 验收项 5：stall 事件的结构化日志必须能复原现场。
#[test]
fn stall_event_log_line_can_reconstruct_the_scene() {
    let d = TempDir::new("stall");
    let mut o = Options::new(d.dir());
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.inline_max_bytes = 1024;
    o.levels.base_level_bytes = 256 * 1024;
    // 低水位 + 关掉 compaction：让 L0 真的堆起来并触发 stop（DD-058 的拒绝路径）
    o.levels.l0_soft_files = 1;
    o.levels.l0_slow_files = 2;
    o.levels.l0_stop_files = 3;
    o.compaction_enabled = false;
    let db = DB::open(o).unwrap();

    let mut b = WriteBatch::new();
    for i in 0..600u32 {
        b.put(format!("k{i:04}").as_bytes(), &vec![9u8; 1024]);
    }
    db.write_batch(&b).unwrap();
    let _ = db.flush();

    let ev = db
        .last_stall_event()
        .expect("触发水位后必须留下 stall 现场");
    let line = ev.to_log_line();
    let f = parse_log_line(&line);

    // 复原现场所需的全部字段
    for key in [
        "event",
        "level",
        "l0_files",
        "level_bytes",
        "immutable",
        "delay_ms",
    ] {
        assert!(f.contains_key(key), "结构化日志缺少字段 {key}：{line}");
    }
    assert_eq!(f["event"], "stall");
    assert!(
        matches!(f["level"].as_str(), "soft" | "slow" | "stop"),
        "level 必须是稳定短名，实际 {}",
        f["level"]
    );
    assert!(
        f["l0_files"].parse::<usize>().unwrap() >= 1,
        "l0_files 必须是数字且 ≥ 1：{line}"
    );
    assert!(
        f["level_bytes"].starts_with('[') && f["level_bytes"].ends_with(']'),
        "level_bytes 必须是数组形式：{line}"
    );
    // 数组元素都必须是数字（可聚合）
    let inner = &f["level_bytes"][1..f["level_bytes"].len() - 1];
    if !inner.is_empty() {
        for part in inner.split(',') {
            part.parse::<u64>()
                .unwrap_or_else(|_| panic!("level_bytes 元素必须是数字：{part}（{line}）"));
        }
    }
    assert!(f["immutable"].parse::<usize>().is_ok(), "{line}");
    assert!(f["delay_ms"].parse::<u64>().is_ok(), "{line}");
}

/// 验收项 6：10 万次同类错误刷屏，日志行数必须被限流器压住。
#[test]
fn log_limiter_caps_100k_repeated_errors() {
    const MAX_PER_WINDOW: u64 = 20;
    const TOTAL: u64 = 100_000;

    let mut lim = LogLimiter::new(MAX_PER_WINDOW);
    let mut printed = 0u64;
    for _ in 0..TOTAL {
        if lim.try_emit() {
            printed += 1;
        }
    }
    assert_eq!(
        printed, MAX_PER_WINDOW,
        "一个窗口内打印行数必须等于限额（实际 {printed}）"
    );
    assert_eq!(
        lim.suppressed(),
        TOTAL - MAX_PER_WINDOW,
        "抑制数必须如实统计"
    );

    // 切窗口后：抑制数被带出，计数归零，可继续打印
    let carried = lim.advance_window();
    assert_eq!(carried, TOTAL - MAX_PER_WINDOW, "切窗口应带回抑制数");
    assert_eq!(lim.emitted(), 0);
    assert_eq!(lim.suppressed(), 0);
    assert!(lim.try_emit(), "新窗口应重新允许打印");

    // 多窗口累计：无论多少条，行数始终 ≤ 窗口数 × 限额
    let mut lim = LogLimiter::new(MAX_PER_WINDOW);
    let mut windows = 0u64;
    let mut lines = 0u64;
    for i in 0..TOTAL {
        if lim.try_emit() {
            lines += 1;
        }
        if i % 1_000 == 999 {
            windows += 1;
            lim.advance_window();
        }
    }
    assert!(
        lines <= windows * MAX_PER_WINDOW + MAX_PER_WINDOW,
        "总行数 {lines} 超过窗口数 {windows} × 限额 {MAX_PER_WINDOW}"
    );
    // 10 万条、100 个窗口、每窗口 20 ⇒ 期望恰好 2000 行（2%）
    assert_eq!(
        lines,
        windows * MAX_PER_WINDOW,
        "每个窗口都应恰好打满限额：{lines} 行 / {windows} 个窗口"
    );
}

/// 限流器构造参数必须被校验（限额 0 会让"全部静默"，是危险的配置）。
#[test]
fn zero_limit_is_rejected() {
    let r = std::panic::catch_unwind(|| LogLimiter::new(0));
    assert!(r.is_err(), "限额 0 必须 panic 而不是静默吞掉所有日志");
}
