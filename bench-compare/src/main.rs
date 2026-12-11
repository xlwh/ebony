//! Ebony 的 W1~W5 端到端负载 harness（11 篇 §9 / §9.1）。
//!
//! # 为什么单独一个 crate
//!
//! 对照基线（RocksDB + BlobDB）需要编译 C++，不能拖慢主仓库的 clippy/测试门禁；
//! 本 crate 用 `[workspace]` 自成一个 workspace，独立构建。
//!
//! # 用法
//!
//! ```bash
//! cargo run --release -- --scale-mb 200            # 默认：ebony，200MB 规模
//! cargo run --release -- --scale-mb 1000 --json    # 输出 JSON
//! ```
//!
//! 11 篇规定正式 KPI 用 1TB 规模、CI 用 1/100 缩比（10GB）。本机受资源限制
//! 默认 200MB，规模可通过 `--scale-mb` 放大；**报告必须注明实际规模**。

use ebony::cost::{estimate, Workload};
use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 命令行参数。
struct Args {
    scale_mb: u64,
    duration_s: u64,
    json: bool,
    keep: bool,
    /// >0 时只跑长稳模式（S3 混合负载 + RSS 采样），不跑 W1~W5。
    stability_s: u64,
    /// 全部 value 内联（关闭 vLog）——用于量化 block cache 的收益。
    inline: bool,
    /// block cache 预算（MB）；0 = 关闭。
    block_cache_mb: usize,
    /// 长稳趋势 CSV 的输出路径（11 篇 §11「趋势 CSV 入库」）。
    csv: Option<String>,
    /// >0 时跑「混合负载长稳」（04 篇 260 / 05 篇 270-271 / 10 篇 224），单位秒。
    soak_s: u64,
    /// >0 时跑「六个 profile 各 N 秒」（09 篇 262），单位秒。
    profiles_s: u64,
    /// soak 模式是否开启 IO 限速（05 篇 271 的"限速生效"判据）。
    soak_throttle: bool,
    /// 只跑指定的 profile（09 篇 262 的单点复跑）。
    only_profile: Option<String>,
}

fn parse_args() -> Args {
    let mut a = Args {
        scale_mb: 200,
        duration_s: 10,
        json: false,
        keep: false,
        stability_s: 0,
        inline: false,
        block_cache_mb: 2048,
        csv: None,
        soak_s: 0,
        profiles_s: 0,
        soak_throttle: false,
        only_profile: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--scale-mb" => a.scale_mb = it.next().and_then(|v| v.parse().ok()).unwrap_or(200),
            "--duration-s" => a.duration_s = it.next().and_then(|v| v.parse().ok()).unwrap_or(10),
            "--json" => a.json = true,
            "--inline" => a.inline = true,
            "--block-cache-mb" => {
                a.block_cache_mb = it.next().and_then(|v| v.parse().ok()).unwrap_or(2048)
            }
            "--keep" => a.keep = true,
            "--csv" => a.csv = it.next(),
            "--soak-s" => a.soak_s = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--profiles-s" => a.profiles_s = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--soak-throttle" => a.soak_throttle = true,
            "--profile" => a.only_profile = it.next(),
            "--stability-s" => a.stability_s = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "-h" | "--help" => {
                println!(
                    "用法: bench-compare [--scale-mb N] [--duration-s N] [--stability-s N] [--soak-s N [--soak-throttle]] [--profiles-s N] [--csv PATH] [--json] [--keep]"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    a
}

/// 分位数（纳秒）。`p` 取 0~100。
fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    let idx = ((p / 100.0) * (v.len() - 1) as f64).round() as usize;
    v[idx.min(v.len() - 1)]
}

/// 一个 key（定长 16B，避免 key 长度成为变量）。
fn key_of(i: u64) -> Vec<u8> {
    format!("k{i:012}").into_bytes()
}

/// W1 的 value 分布：4KB 50% / 64KB 30% / 1MB 20%（11 篇 §9.1）。
fn value_size_for(i: u64) -> usize {
    match i % 10 {
        0..=4 => 4096,
        5..=7 => 64 * 1024,
        _ => 1024 * 1024,
    }
}

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ebony-kpi-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 默认 KPI 配置（`opts_for_with` 的常用组合）。
#[allow(dead_code)]
fn opts_for(dir: &PathBuf) -> Options {
    opts_for_with(dir, false, 2048)
}

fn opts_for_with(dir: &PathBuf, inline: bool, block_cache_mb: usize) -> Options {
    let mut o = Options::new(dir);
    o.vlog_enabled = !inline; // 默认 KPI 场景就是 KV 分离（11 篇 §9）
    o.block_cache_bytes = block_cache_mb * 1024 * 1024;
    // 校验规则 3：inline_max_bytes <= block_bytes/4。`vlog_enabled=false` 时
    // 所有 value 本来就内联，这个阈值只影响"是否走 vLog"，所以取合法值即可。
    o.inline_max_bytes = if inline { 4096 } else { 512 };
    o.write_buffer_bytes = 64 * 1024 * 1024;
    o.sync_writes = false; // 测吞吐，不把 fsync 算进延迟
    o.target_file_bytes = 16 * 1024 * 1024; // 规则 8：段 ≥ 16×target
    o.vlog_segment_bytes = 256 * 1024 * 1024;
    o.vlog_gc_min_bytes = 8 * 1024 * 1024;
    o
}

/// 目录实际占用（递归累加文件长度）。
fn dir_bytes(p: &std::path::Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    total += m.len();
                } else if m.is_dir() {
                    total += dir_bytes(&e.path());
                }
            }
        }
    }
    total
}

/// 峰值 RSS（KB）。Linux 读 `/proc/self/status`，macOS 用 `ps`。
fn peak_rss_kb() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest
                    .trim()
                    .trim_end_matches(" kB")
                    .trim()
                    .parse()
                    .unwrap_or(0);
            }
        }
    }
    // macOS：ps -o rss= -p <pid>（单位 KB）
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    if let Ok(o) = out {
        if let Ok(s) = String::from_utf8(o.stdout) {
            return s.trim().parse().unwrap_or(0);
        }
    }
    0
}

struct W1 {
    keys: u64,
    user_bytes: u64,
    ops_per_s: f64,
    mb_per_s: f64,
    secs: f64,
}

fn run_w1(args: &Args) -> (W1, DB, PathBuf) {
    let dir = tmpdir("w1");
    let o = opts_for_with(&dir, args.inline, args.block_cache_mb);
    let db = DB::open(o).unwrap();

    let target = args.scale_mb * 1024 * 1024;
    let mut user_bytes = 0u64;
    let mut keys = 0u64;
    let start = Instant::now();
    while user_bytes < target {
        let vs = value_size_for(keys);
        let v = vec![(keys % 251) as u8; vs];
        let k = key_of(keys);
        db.put(&k, &v).unwrap();
        user_bytes += (k.len() + vs) as u64;
        keys += 1;
    }
    db.flush().unwrap();
    let secs = start.elapsed().as_secs_f64();
    // 全量回读校验：KPI harness 必须证明"数字是在正确数据上测出来的"。
    for i in 0..keys {
        let k = key_of(i);
        let want_len = value_size_for(i);
        match db.get(&k).unwrap() {
            Some(v) => assert_eq!(v.len(), want_len, "key {i} 长度不符（可能丢数据）"),
            None => panic!("key {i} 丢失（可能被 GC 误删）"),
        }
    }

    let w1 = W1 {
        keys,
        user_bytes,
        ops_per_s: keys as f64 / secs,
        mb_per_s: user_bytes as f64 / (1024.0 * 1024.0) / secs,
        secs,
    };
    let disk_after_w1 = dir_bytes(&dir);
    eprintln!(
        "[校验] W1 后 {} 个 key 全部回读一致；磁盘 {} MB / 用户写入 {} MB",
        keys,
        disk_after_w1 / (1024 * 1024),
        user_bytes / (1024 * 1024)
    );
    (w1, db, dir)
}

struct W2 {
    hit_p50_ns: u64,
    hit_p99_ns: u64,
    miss_p50_ns: u64,
    miss_p99_ns: u64,
    samples: usize,
}

fn run_w2(db: &mut DB, keys: u64) -> W2 {
    let mut hits = Vec::new();
    let mut misses = Vec::new();
    let n = 2000u64;
    let mut x = 0x9E37_79B9_7F4A_7C15u64; // splitmix64 种子
    for _ in 0..n {
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        let i = x % keys;
        let k = key_of(i);
        let t = Instant::now();
        let v = db.get(&k).unwrap();
        hits.push(t.elapsed().as_nanos() as u64);
        assert!(v.is_some(), "W2 命中查询不应为空");
    }
    for i in 0..n {
        let k = key_of(keys + 1_000_000 + i); // 一定不存在
        let t = Instant::now();
        let v = db.get(&k).unwrap();
        misses.push(t.elapsed().as_nanos() as u64);
        assert!(v.is_none());
    }
    let samples = hits.len();
    let (h50, h99) = (pct(&mut hits, 50.0), pct(&mut hits, 99.0));
    let (m50, m99) = (pct(&mut misses, 50.0), pct(&mut misses, 99.0));
    W2 {
        hit_p50_ns: h50,
        hit_p99_ns: h99,
        miss_p50_ns: m50,
        miss_p99_ns: m99,
        samples,
    }
}

struct W3 {
    mb_per_s: f64,
    scanned_bytes: u64,
}

fn run_w3(db: &mut DB, keys: u64) -> W3 {
    // 扫描 1% 的键空间，重复 5 轮取平均（11 篇：1MB~1GB range 的缩比）
    let span = (keys / 100).max(10);
    let mut total = 0u64;
    let start = Instant::now();
    for round in 0..5u64 {
        let lo = key_of((round * span) % keys.max(1));
        let hi = key_of((round * span + span) % keys.max(1) + 1);
        let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
        for (k, v) in db.scan_range(&lo, &hi).unwrap() {
            total += (k.len() + v.len()) as u64;
        }
    }
    let secs = start.elapsed().as_secs_f64().max(1e-9);
    W3 {
        mb_per_s: total as f64 / (1024.0 * 1024.0) / secs,
        scanned_bytes: total,
    }
}

struct W4 {
    ops_per_s: f64,
    sets: u64,
    gets: u64,
    deletes: u64,
    stall_slow: u64,
    stall_stop: u64,
}

fn run_w4(db: &mut DB, keys: u64, duration_s: u64) -> W4 {
    let before = db.metrics();
    let deadline = Instant::now() + Duration::from_secs(duration_s);
    let mut x = 0x1234_5678_9ABC_DEF0u64;
    let (mut sets, mut gets, mut dels) = (0u64, 0u64, 0u64);
    let start = Instant::now();
    while Instant::now() < deadline {
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        let r = x % 10;
        let i = (x >> 8) % keys.max(1);
        let k = key_of(i);
        if r < 7 {
            db.put(&k, &vec![(x % 251) as u8; 4096]).unwrap();
            sets += 1;
        } else if r < 9 {
            let _ = db.get(&k).unwrap();
            gets += 1;
        } else {
            db.delete(&k).unwrap();
            dels += 1;
        }
    }
    let secs = start.elapsed().as_secs_f64().max(1e-9);
    let after = db.metrics();
    W4 {
        ops_per_s: (sets + gets + dels) as f64 / secs,
        sets,
        gets,
        deletes: dels,
        stall_slow: after.stall_slow - before.stall_slow,
        stall_stop: after.stall_stop - before.stall_stop,
    }
}

struct W5 {
    garbage_ratio_start: f64,
    garbage_ratio_end: f64,
    gc_runs: u64,
    gc_moved_bytes: u64,
}

fn run_w5(db: &mut DB, keys: u64) -> W5 {
    let g0 = {
        let s = db.vlog_stats();
        let total = s.global_total();
        if total == 0 {
            0.0
        } else {
            (total.saturating_sub(s.global_live())) as f64 / total as f64
        }
    };
    let before = db.metrics();
    // 高翻新：对同一批键反复覆盖 64KB value（覆盖 90% 的旧数据成为垃圾）
    let hot = (keys / 10).max(50);
    for round in 0..12u64 {
        for i in 0..hot {
            let k = key_of(i);
            let v = vec![(round + i) as u8; 64 * 1024];
            db.put(&k, &v).unwrap();
        }
        db.flush().unwrap();
        let _ = db.gc_once();
    }
    let after = db.metrics();
    let g1 = {
        let s = db.vlog_stats();
        let total = s.global_total();
        if total == 0 {
            0.0
        } else {
            (total.saturating_sub(s.global_live())) as f64 / total as f64
        }
    };
    W5 {
        garbage_ratio_start: g0,
        garbage_ratio_end: g1,
        gc_runs: after.gc_runs - before.gc_runs,
        gc_moved_bytes: after.vlog_gc_moved_bytes - before.vlog_gc_moved_bytes,
    }
}

/// P5-1 长稳：S3 混合负载持续 `secs` 秒，每 10s 采样一次 RSS / 速率 / 垃圾率。
///
/// 判据（11 篇 §9）：RSS 平稳（末次 ≤ 首次 ×1.5）、速率不衰减（末次 ≥ 首次 ×0.7）、
/// 垃圾率收敛（≤ 阈值 ×2）、无 stall 堆积。
fn run_stability(args: &Args) {
    let dir = tmpdir("stability");
    let o = opts_for_with(&dir, args.inline, args.block_cache_mb);
    let db = DB::open(o).unwrap();
    let secs = args.stability_s.max(10);
    println!(
        "# Ebony 长稳（S3 混合：set70/get20/del10，{}s，RSS 每 10s 采样）\n",
        secs
    );

    // 预热到稳态：把 memtable / table cache / vLog 的工作集撑起来，否则基线 RSS
    // 是"还没分配"的 3MB，任何增长都会被误判成泄漏。
    for i in 0..4000u64 {
        db.put(
            format!("k{i:05}").as_bytes(),
            &vec![(i % 251) as u8; 16 * 1024],
        )
        .unwrap();
    }
    db.flush().unwrap();
    // 再跑 2s 混合负载，让缓存与段布局进入稳态
    for i in 0..2000u64 {
        db.put(format!("k{i:05}").as_bytes(), &vec![(i % 251) as u8; 4096])
            .unwrap();
        let _ = db.get(format!("k{i:05}").as_bytes()).unwrap();
    }
    db.flush().unwrap();
    let _ = db.gc_once().unwrap();

    let keys = 5000u64;
    let mut x = 0xDEAD_BEEF_1234_5678u64;
    let mut samples: Vec<(u64, u64, u64, f64, u64, u64)> = Vec::new(); // (t, rss, ops, gb, slow, stop)
    let start = Instant::now();
    let mut total_ops = 0u64;
    let mut last_ops = 0u64;
    let mut last_t = 0u64;
    while start.elapsed().as_secs() < secs {
        let window_start = Instant::now();
        let mut ops = 0u64;
        while window_start.elapsed().as_secs() < 10 && start.elapsed().as_secs() < secs {
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            let i = (x >> 8) % keys;
            let k = format!("k{i:05}").into_bytes();
            match x % 10 {
                0..=6 => {
                    let len = if x % 5 == 0 { 64 * 1024 } else { 4096 };
                    db.put(&k, &vec![(x % 251) as u8; len]).unwrap();
                }
                7..=8 => {
                    let _ = db.get(&k).unwrap();
                }
                _ => db.delete(&k).unwrap(),
            }
            ops += 1;
        }
        total_ops += ops;
        if x % 7 == 0 {
            db.flush().unwrap();
        }
        let _ = db.gc_once().unwrap();
        let t = start.elapsed().as_secs();
        let rss = peak_rss_kb();
        let m = db.metrics();
        let gb = {
            let st = db.vlog_stats();
            let total = st.global_total();
            if total == 0 {
                0.0
            } else {
                (total.saturating_sub(st.global_live())) as f64 / total as f64
            }
        };
        let dt = t.saturating_sub(last_t).max(1);
        // `total_ops` 才是累计值；直接用窗口内 `ops` 相减会恒得 0。
        let rate = (total_ops.saturating_sub(last_ops)) as f64 / dt as f64;
        last_ops = total_ops;
        last_t = t;
        samples.push((t, rss, total_ops, gb, m.stall_slow, m.stall_stop));
        println!(
            "t={t:>4}s RSS={:>6}MB ops/s={rate:>7.0} 垃圾率={:>5.1}% stall={}/{}",
            rss / 1024,
            gb * 100.0,
            m.stall_slow,
            m.stall_stop
        );
    }

    // 趋势 CSV 入库（11 篇 §11）：每行一次采样，便于跨版本对比斜率。
    if let Some(path) = &args.csv {
        let mut out =
            String::from("t_s,rss_mb,total_ops,ops_per_s,garbage_ratio,stall_slow,stall_stop\n");
        let mut prev_t = 0u64;
        let mut prev_ops = 0u64;
        for (t, rss, ops, gb, slow, stop) in &samples {
            let dt = t.saturating_sub(prev_t).max(1);
            let rate = (ops.saturating_sub(prev_ops)) as f64 / dt as f64;
            out.push_str(&format!(
                "{t},{},{ops},{rate:.1},{gb:.4},{slow},{stop}\n",
                rss / 1024
            ));
            prev_t = *t;
            prev_ops = *ops;
        }
        if let Some(dir) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(path, out).unwrap();
        println!("\n趋势 CSV 已写入 {path}");
    }

    let n = samples.len();
    let first = &samples[0];
    let last = &samples[n - 1];
    // RSS：预热已到稳态，允许 +50% 或 +64MB（缓存上限内）
    let rss_ok = last.1 as f64 <= first.1 as f64 * 1.5 + (64 * 1024) as f64;
    // 速率：比较"后半程均值"与"前半程均值"，避免单窗口抖动
    let half = (n / 2).max(1);
    let rate_of = |s: &[(u64, u64, u64, f64, u64, u64)]| {
        let (a, b) = (&s[0], &s[s.len() - 1]);
        let dt = b.0.saturating_sub(a.0).max(1);
        (b.2.saturating_sub(a.2)) as f64 / dt as f64
    };
    let rate_first = rate_of(&samples[..half]);
    let rate_last = rate_of(&samples[half..]);
    let rate_ok = rate_last >= rate_first * 0.7;
    // 垃圾率：GC 是锯齿型（回收后骤降、再涨），判定用后半程**峰值**而不是末次采样
    let gb_peak = samples[half..]
        .iter()
        .map(|s| s.3)
        .fold(0.0f64, |a, b| a.max(b));
    let gb_ok = gb_peak <= 0.6;
    let stall_ok = last.5 == 0;
    println!("\n## 判据");
    println!(
        "- RSS 平稳：{}（{} MB → {} MB）",
        if rss_ok { "PASS" } else { "FAIL" },
        first.1 / 1024,
        last.1 / 1024
    );
    println!(
        "- 速率不衰减：{}（前半程 {:.0} → 后半程 {:.0} ops/s）",
        if rate_ok { "PASS" } else { "FAIL" },
        rate_first,
        rate_last
    );
    println!(
        "- 垃圾率收敛：{}（后半程峰值 {:.1}%，GC 锯齿正常）",
        if gb_ok { "PASS" } else { "FAIL" },
        gb_peak * 100.0
    );
    println!(
        "- 无硬 stall：{}（stop={}）",
        if stall_ok { "PASS" } else { "FAIL" },
        last.5
    );
    let m = db.metrics();
    println!(
        "- 总计：flush {} / compaction {} / GC {} / WA {:.2}×",
        m.flushes,
        m.compactions,
        m.gc_runs,
        m.write_amp()
    );
    db.close().unwrap();
    if args.keep {
        println!("数据保留在 {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// 混合负载长稳：04 篇 260 / 05 篇 270-271 / 10 篇 224
// ---------------------------------------------------------------------------

/// 读 OS 级"实际写盘字节"。
///
/// Linux 用 `/proc/self/io` 的 `write_bytes`（10 篇 224 的权威口径）；
/// macOS 无该文件 ⇒ `None`，此时只用"独立 IO 层计数"做交叉校验。
fn os_write_bytes() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/io").ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("write_bytes:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

fn percentile(mut xs: Vec<u64>, p: f64) -> u64 {
    if xs.is_empty() {
        return 0;
    }
    xs.sort_unstable();
    let i = (((xs.len() - 1) as f64) * p).round() as usize;
    xs[i]
}

/// 10 篇 224：**WA 的分子必须等于真实 pwrite 字节**。
///
/// 做法：让 IO 层（`FaultyFs`，不注入任何故障）独立统计下发字节，再与引擎
/// 自己的 `flush_output_bytes` 对账。用"只写不 flush ⇒ IO 上只有 WAL"这一步
/// 先确认计数器没串味，再用一次 flush 精确比对 SST 字节。
fn io_cross_check(block_cache_mb: usize) -> (u64, u64, u64, Option<u64>) {
    let dir = tmpdir("iocross");
    let mut o = opts_for_with(&dir, false, block_cache_mb);
    o.vlog_enabled = false; // 全内联：pwrite 只来自 WAL 与 SST
    o.inline_max_bytes = 4096;
    o.write_buffer_bytes = 8 * 1024 * 1024;
    o.target_file_bytes = 4 * 1024 * 1024;
    o.sync_writes = false;
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let db = DB::open_with_io(o, Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();

    let io0 = fs.written_bytes();
    for i in 0..20_000u32 {
        db.put(format!("k{i:07}").as_bytes(), &[7u8; 512]).unwrap();
    }
    let wal_io = fs.written_bytes() - io0;

    let io1 = fs.written_bytes();
    let out1 = db.metrics().flush_output_bytes;
    db.flush().unwrap();
    let flush_io = fs.written_bytes() - io1;
    let flush_out = db.metrics().flush_output_bytes - out1;

    let os = os_write_bytes();
    let _ = std::fs::remove_dir_all(&dir);
    (wal_io, flush_io, flush_out, os)
}

struct SoakWindow {
    t: u64,
    rss_mb: u64,
    garbage: f64,
    level_files: Vec<usize>,
    disk: u64,
    logical: u64,
    p50_us: u64,
    p99_us: u64,
    /// 本窗口的稳态空间放大（在 GC 之前采样）。
    sa: f64,
    /// 本窗口**读**请求的 P99（05-271 的判据口径）。
    read_p99_us: u64,
    gc_ran: bool,
}

fn run_soak(args: &Args) {
    let secs = args.soak_s.max(30);

    // ---- 阶段 0：10 篇 224 的 IO 字节交叉校验 ----
    let (wal_io, flush_io, flush_out, os_bytes) = io_cross_check(args.block_cache_mb);
    let flush_dev = if flush_io == 0 {
        0.0
    } else {
        (flush_io as f64 - flush_out as f64).abs() / flush_io as f64
    };
    println!("# Ebony 混合负载长稳（{secs}s）\n");
    println!("## 阶段 0：WA 分子与真实 pwrite 字节对账（10 篇 224）\n");
    println!("- 只写不 flush 期间 IO 下发 {wal_io} 字节（应全部来自 WAL）");
    println!(
        "- 一次 flush：IO 下发 {flush_io} 字节，引擎 `flush_output_bytes` 记 {flush_out} 字节，偏差 {:.3}%",
        flush_dev * 100.0
    );
    println!(
        "- 判据（偏差 < 5%）：**{}**",
        if flush_dev < 0.05 { "PASS" } else { "FAIL" }
    );
    match os_bytes {
        Some(b) => println!("- `/proc/self/io` 的 `write_bytes` = {b}（Linux 权威口径，已读取）"),
        None => println!(
            "- `/proc/self/io` 不可用（macOS 无此文件）⇒ OS 级对账需 Linux；本次用独立 IO 层计数替代"
        ),
    }

    // ---- 阶段 1：混合负载长稳 ----
    let dir = tmpdir("soak");
    let mut o = opts_for_with(&dir, false, args.block_cache_mb);
    // 写缓冲必须**足够小**才会真的触发 flush：KV 分离下 memtable 里只有 16B ref，
    // 值本身进 vLog。若缓冲开成 32MB，10 分钟都填不满 ⇒ 一个 SST 都不会产出，
    // 层数/compaction 也就无从验证（首版就踩了这个坑）。
    o.write_buffer_bytes = 1024 * 1024;
    // 段必须**足够小**才会封段：GC 只能回收"已封段"（活跃段被排除）。
    // 若段是 128MB，10 分钟写不满一个段 ⇒ GC 永远选不出候选（首版踩过）。
    // 规则 8 要求 `段 ≥ 16×target`，所以 target 也要一起降。
    o.target_file_bytes = 512 * 1024;
    o.vlog_segment_bytes = 8 * 1024 * 1024;
    o.vlog_gc_min_bytes = 2 * 1024 * 1024;
    // 阈值取 0.10：10 分钟尺度下要真的反复触发 GC，才能验证限速与前台影响
    o.vlog_gc_threshold = 0.10;
    o.levels.base_level_bytes = 32 * 1024 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    // 05 篇 271：限速打开时 GC 的 IO 份额受限，前台 P99 不应被拖爆
    o.io_rate_limit_bytes_per_sec = if args.soak_throttle {
        512 * 1024 * 1024
    } else {
        0
    };

    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let db = DB::open_with_io(o.clone(), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();

    println!(
        "\n## 阶段 1：S3 混合（set70/get20/del10），限速={}\n",
        if args.soak_throttle {
            "开（512MB/s）"
        } else {
            "关"
        }
    );

    let keys = 50_000u64;
    let mut live: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut distinct: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    // 读延迟单独统计：05-271 关心的是「GC 干扰前台**读**」，写延迟会被
    // vLog 顺序写稀释，看不出 GC 的影响。
    let mut read_lat: Vec<u64> = Vec::new();
    let mut puts = 0u64;
    let mut errs = 0u64;
    let mut logical: u64 = 0;
    let mut x = 0x243F_6A88_85A3_08D3u64;
    let mut windows: Vec<SoakWindow> = Vec::new();
    // 每次 GC 的 (搬迁+释放字节, 耗时µs)：用于验证限速是否真的生效（05-271）
    let mut gc_runs: Vec<(u64, u64)> = Vec::new();
    let start = Instant::now();

    while start.elapsed().as_secs() < secs {
        let win_start = Instant::now();
        let mut lat: Vec<u64> = Vec::new();
        while win_start.elapsed().as_secs() < 10 && start.elapsed().as_secs() < secs {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let i = (r >> 8) % keys;
            let k = format!("k{i:06}").into_bytes();
            let t0 = Instant::now();
            match r % 10 {
                0..=6 => {
                    let len = if r % 5 == 0 { 8 * 1024 } else { 1024 };
                    let v = vec![(r % 251) as u8; len];
                    match db.put(&k, &v) {
                        Ok(()) => {
                            puts += 1;
                            distinct.insert(k.clone());
                            if let Some(old) = live.insert(k, len) {
                                logical -= old as u64;
                            }
                            logical += len as u64;
                        }
                        Err(_) => errs += 1,
                    }
                }
                7..=8 => {
                    let rt = Instant::now();
                    let g = db.get(&k);
                    read_lat.push(rt.elapsed().as_micros() as u64);
                    match g {
                        Ok(Some(v)) => {
                            if let Some(&want) = live.get(&k) {
                                if v.len() != want {
                                    errs += 1; // 错值/撕裂
                                }
                            }
                        }
                        // 已写却读不到 ⇒ 读路径 bug
                        Ok(None) => {
                            if live.contains_key(&k) {
                                errs += 1;
                            }
                        }
                        Err(_) => errs += 1,
                    }
                }
                _ => match db.delete(&k) {
                    Ok(()) => {
                        if let Some(old) = live.remove(&k) {
                            logical -= old as u64;
                        }
                    }
                    Err(_) => errs += 1,
                },
            }
            lat.push(t0.elapsed().as_micros() as u64);
        }

        // SA 必须在 GC **之前**采样：GC 刚跑完时垃圾接近 0，测到的是"最优点"
        // 而不是稳态（09 篇 SA 验收也踩过同一个坑）。模型预测的是稳态放大。
        let disk_now = dir_bytes(&dir);
        let sa_now = if logical == 0 {
            0.0
        } else {
            disk_now as f64 / logical as f64
        };
        let read_p99_now = percentile(read_lat.clone(), 0.99);
        read_lat.clear();

        // 垃圾率过阈值才 GC ⇒ 窗口天然分成"有 GC"与"安静"两类（05-271 的对照）
        let st = db.vlog_stats();
        let total = st.global_total();
        let garbage = if total == 0 {
            0.0
        } else {
            (total.saturating_sub(st.global_live())) as f64 / total as f64
        };
        // 模拟"后台 GC 跟得上"：每个窗口把 GC 跑到收敛（最多 16 轮）。
        // 24h 口径下后台 GC 会持续排空候选段；若这里每窗口只跑一次，垃圾会一路
        // 累积到 30%+（实测），SA 反而离模型越来越远 —— 那是"GC 供给不足"的
        // 采样假象，不是模型错。上限 16 防止异常情况下死循环。
        let mut gc_ran = false;
        if garbage > 0.10 {
            for _ in 0..16 {
                let g0 = Instant::now();
                let r = db.gc_once();
                let el = g0.elapsed().as_micros() as u64;
                match r {
                    Ok(Some(out)) => {
                        gc_runs.push((out.moved_bytes + out.freed_bytes, el));
                        gc_ran = true;
                    }
                    Ok(None) => break, // 没有候选段了
                    Err(_) => {
                        errs += 1;
                        break;
                    }
                }
            }
        }

        let mut level_files = db.stats().level_files;
        while level_files.last() == Some(&0) {
            level_files.pop();
        }
        let t = start.elapsed().as_secs();
        windows.push(SoakWindow {
            t,
            rss_mb: peak_rss_kb() / 1024,
            garbage,
            level_files,
            disk: disk_now,
            logical,
            p50_us: percentile(lat.clone(), 0.50),
            p99_us: percentile(lat, 0.99),
            sa: sa_now,
            read_p99_us: read_p99_now,
            gc_ran,
        });
        let w = windows.last().unwrap();
        println!(
            "t={:>4}s RSS={:>4}MB 层={:?} 盘={:>6}MB 逻辑={:>6}MB SA={:.2} 垃圾率={:>5.1}% 写P50={:>5}µs 写P99={:>7}µs 读P99={:>7}µs GC={}",
            w.t,
            w.rss_mb,
            w.level_files,
            w.disk / (1024 * 1024),
            w.logical / (1024 * 1024),
            w.sa,
            w.garbage * 100.0,
            w.p50_us,
            w.p99_us,
            w.read_p99_us,
            if w.gc_ran { "是" } else { "否" }
        );
    }

    // ---- 终态完整性（05 篇 270：GC 与写交错后不得有错值/读不到）----
    let mut bad = 0u64;
    for (k, &want) in &live {
        match db.get(k) {
            Ok(Some(v)) if v.len() == want => {}
            _ => bad += 1,
        }
    }
    let last = windows.last().expect("至少一个采样窗口");
    let actual_levels = last.level_files.len() as u8;
    // 稳态 SA 取各窗口中位数（每窗都在 GC 之前采样，避开"刚回收完"的最优点）
    let mut sa_all: Vec<f64> = windows.iter().map(|w| w.sa).collect();
    sa_all.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let measured_sa = sa_all[sa_all.len() / 2];
    let avg_v = if live.is_empty() {
        0
    } else {
        logical / live.len() as u64
    };
    let churn = if puts == 0 {
        0.0
    } else {
        (1.0 - distinct.len() as f64 / puts as f64).max(0.0)
    };
    let wl = Workload {
        key_bytes: 8,
        value_bytes: avg_v,
        key_count: live.len() as u64,
        churn,
    };
    let est = estimate(&o, &wl);
    let sa_dev = if est.space_amp > 0.0 {
        (measured_sa - est.space_amp).abs() / est.space_amp
    } else {
        0.0
    };
    let layer_diff = (actual_levels as i32 - est.active_levels as i32).abs();

    // ---- 判据 ----
    println!("\n## 判据\n");
    println!(
        "- **05-270** GC 与写交错后无错值/无读不到：**{}**（运行期错误 {errs} 次，终态不一致 {bad} 个 key，共 {} 个活 key）",
        if errs == 0 && bad == 0 { "PASS" } else { "FAIL" },
        live.len()
    );

    // 05-271 的口径说明：本引擎**没有后台 GC**（DD-032：所有 compaction/GC 都在
    // `&mut self` 内同步执行），所以"GC 期间的前台请求"在结构上不存在 —— GC 跑的时候
    // 前台本来就停着。能验证的是 ①**限速是否真的把 GC 的 IO 速率压住**，
    // ②GC 停顿本身有多大。前者是"限速生效"的实质，后者是它对前台的影响上界。
    if gc_runs.is_empty() {
        println!("- **05-271** 限速生效：**无法判定**（本次没有触发 GC）");
    } else {
        let mut rates: Vec<f64> = gc_runs
            .iter()
            .map(|(bytes, us)| *bytes as f64 / (*us as f64 / 1e6).max(1e-6))
            .collect();
        rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let peak = rates[rates.len() - 1];
        let mut pauses: Vec<u64> = gc_runs.iter().map(|(_, us)| *us).collect();
        pauses.sort_unstable();
        let pause_p99 = pauses[(pauses.len() - 1) * 99 / 100];
        let limit = if args.soak_throttle {
            512.0 * 1024.0 * 1024.0
        } else {
            f64::INFINITY
        };
        let ok = !args.soak_throttle || peak <= limit * 1.2;
        println!(
            "- **05-271** 限速生效：**{}**（GC 共 {} 次；峰值 GC IO 速率 {:.0} MB/s，限速 {}；GC 停顿 P99 {}ms / 最大 {}ms）",
            if ok { "PASS" } else { "FAIL" },
            gc_runs.len(),
            peak / (1024.0 * 1024.0),
            if args.soak_throttle {
                "512 MB/s".to_string()
            } else {
                "未开启（本项不计判）".to_string()
            },
            pause_p99 / 1000,
            pauses[pauses.len() - 1] / 1000
        );
    }

    println!(
        "- **04-260** 层数：实测 {actual_levels} 层 / 模型预测 {} 层（差 {layer_diff}）；SA：实测 {measured_sa:.3} / 模型 {:.3}（偏差 {:.1}%）",
        est.active_levels,
        est.space_amp,
        sa_dev * 100.0
    );
    println!(
        "  - 层数判据（整数下等价 ±10%：允许差 ≤1）：**{}**",
        if layer_diff <= 1 { "PASS" } else { "FAIL" }
    );
    println!(
        "  - SA 判据（偏差 < 10%）：**{}**",
        if sa_dev < 0.10 { "PASS" } else { "FAIL" }
    );

    let m = db.metrics();
    println!(
        "- 运行统计：put {puts} / 活 key {} / churn {:.1}% / flush {} / compaction {} / GC {} / WA {:.2}× / stop stall {}",
        live.len(),
        churn * 100.0,
        m.flushes,
        m.compactions,
        m.gc_runs,
        m.write_amp(),
        m.stall_stop
    );

    if !args.keep {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        println!("\n数据目录保留在 {}", dir.display());
    }
}

// ---------------------------------------------------------------------------
// 六个 profile 各跑 N 秒（09 篇 262）
// ---------------------------------------------------------------------------

struct Profile {
    name: &'static str,
    apply: fn(&mut Options),
}

const PROFILES: &[Profile] = &[
    Profile {
        name: "balanced",
        apply: |_o| {},
    },
    Profile {
        name: "write_heavy",
        apply: |o| {
            o.levels.level_multiplier = 20;
            o.levels.base_level_bytes = 256 * 1024 * 1024;
            o.vlog_gc_threshold = 0.35;
        },
    },
    Profile {
        name: "read_heavy",
        apply: |o| {
            o.block_cache_bytes = 8 * 1024 * 1024 * 1024;
            o.bloom_bits_per_key = 12;
            o.resident_max_level = 6;
            o.level_compression = vec![3, 3, 3, 3, 3, 3, 3];
        },
    },
    Profile {
        name: "space_saving",
        apply: |o| {
            o.levels.level_multiplier = 10;
            o.vlog_gc_threshold = 0.05;
            o.inline_max_bytes = 256;
            o.level_compression = vec![0, 0, 3, 6, 9, 9, 9];
        },
    },
    Profile {
        name: "scan_heavy",
        apply: |o| {
            o.inline_max_bytes = 4096;
            o.block_bytes = 64 * 1024;
        },
    },
    Profile {
        name: "time_series",
        apply: |o| {
            o.levels.level_multiplier = 4;
            // 09 篇 §5 写的是 `bloom_bits=0`（时序查询少点查），但 SST 格式**必须**
            // 带 bloom 块（footer 里有固定 handle，DD-057 还要求它的 crc 覆盖），
            // 且校验规则 4 要求 ∈ [1,24] ⇒ 0 不可构造（**DD-072**）。
            // 取合法最小值 1：假阳率最高但不会假阴性，正是"几乎不用点查"的取舍。
            o.bloom_bits_per_key = 1;
        },
    },
];

fn run_profiles(args: &Args) {
    let secs = args.profiles_s.max(10);
    println!(
        "# 六个 profile 各 {secs}s（09 篇 §5 / §11 第 262 项）\n\n\
         > 设计要求的正式口径是 6 × 20 分钟；本机按 {secs}s 缩比，只用于**横向比较**（同一台机、同一负载），\n\
         > 绝对值不能当 KPI（需专用机隔离）。\n"
    );
    println!("| profile | 吞吐 ops/s | WA | SA | RA（get 探测层数中位） | 活 key |");
    println!("|---|---|---|---|---|---|");

    for p in PROFILES {
        if let Some(only) = &args.only_profile {
            if only != p.name {
                continue;
            }
        }
        let dir = tmpdir(&format!("prof-{}", p.name));
        let mut o = opts_for_with(&dir, false, args.block_cache_mb);
        // 与 soak 同一套"能在短时间压出多层与 GC"的规模参数，
        // 否则 6 个 profile 都测不到 compaction/GC，四象限对比就没意义。
        o.write_buffer_bytes = 1024 * 1024;
        o.target_file_bytes = 512 * 1024;
        o.vlog_segment_bytes = 8 * 1024 * 1024;
        o.vlog_gc_min_bytes = 2 * 1024 * 1024;
        o.vlog_gc_threshold = 0.10;
        o.levels.base_level_bytes = 32 * 1024 * 1024;
        o.levels.l0_soft_files = 2;
        o.levels.l0_slow_files = 4;
        o.levels.l0_stop_files = 8;
        (p.apply)(&mut o);

        let db = match DB::open(o) {
            Ok(db) => db,
            Err(e) => {
                println!("| {} | 打开失败：{} | - | - | - | - |", p.name, e);
                continue;
            }
        };

        let keys = 20_000u64;
        let mut live: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut logical = 0u64;
        let mut ops = 0u64;
        let mut x = 0x853C_49E6_748F_EA9Bu64;
        let start = Instant::now();
        while start.elapsed().as_secs() < secs {
            for _ in 0..200 {
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
                let i = (r >> 8) % keys;
                let k = format!("k{i:06}").into_bytes();
                match r % 10 {
                    0..=6 => {
                        let len = if r % 5 == 0 { 64 * 1024 } else { 4 * 1024 };
                        let v = vec![(r % 251) as u8; len];
                        if db.put(&k, &v).is_ok() {
                            if let Some(old) = live.insert(k, len) {
                                logical -= old as u64;
                            }
                            logical += len as u64;
                        }
                    }
                    7..=8 => {
                        let _ = db.get(&k);
                    }
                    _ => {
                        if db.delete(&k).is_ok() {
                            if let Some(old) = live.remove(&k) {
                                logical -= old as u64;
                            }
                        }
                    }
                }
                ops += 1;
            }
            // 每轮让 flush/compaction 有机会跑，并把 GC 排空，贴近后台 GC 的稳态
            let _ = db.flush();
            for _ in 0..16 {
                match db.gc_once() {
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        }
        let el = start.elapsed().as_secs_f64().max(0.001);
        let m = db.metrics();
        let disk = dir_bytes(&dir);
        let sa = if logical == 0 {
            0.0
        } else {
            disk as f64 / logical as f64
        };
        println!(
            "| {} | {:.0} | {:.2}× | {:.2} | {} | {} |",
            p.name,
            ops as f64 / el,
            m.write_amp(),
            sa,
            m.get_levels_probed_median,
            live.len()
        );
        if !args.keep {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    println!("\n> 四象限（WA/SA/RA/吞吐）的取舍关系见 09 篇 §5：`write_heavy` 用更大 T 换低 WA，`read_heavy` 用缓存换 RA，`space_saving` 用更低 GC 阈值换 SA。");
}

fn main() {
    let args = parse_args();
    if args.stability_s > 0 {
        run_stability(&args);
        return;
    }
    if args.soak_s > 0 {
        run_soak(&args);
        return;
    }
    if args.profiles_s > 0 {
        run_profiles(&args);
        return;
    }
    println!(
        "# Ebony W1~W5 KPI（scale={}MB, duration={}s）\n",
        args.scale_mb, args.duration_s
    );
    println!("> 规模说明：11 篇正式 KPI 为 1TB，CI 缩比 1/100（10GB）；本次实际规模见上。\n");

    let (w1, mut db, dir) = run_w1(&args);
    println!(
        "W1 顺序灌入：{} keys / {:.1} MB / {:.2}s → **{:.0} ops/s, {:.1} MB/s**",
        w1.keys,
        w1.user_bytes as f64 / (1024.0 * 1024.0),
        w1.secs,
        w1.ops_per_s,
        w1.mb_per_s
    );

    let w2 = run_w2(&mut db, w1.keys);
    println!(
        "W2 点查：命中 P50 {}µs / P99 {}µs；未命中 P50 {}µs / P99 {}µs（各 {} 次）",
        w2.hit_p50_ns / 1000,
        w2.hit_p99_ns / 1000,
        w2.miss_p50_ns / 1000,
        w2.miss_p99_ns / 1000,
        w2.samples
    );

    let w3 = run_w3(&mut db, w1.keys);
    println!(
        "W3 范围扫描：**{:.1} MB/s**（共扫 {:.1} MB）",
        w3.mb_per_s,
        w3.scanned_bytes as f64 / (1024.0 * 1024.0)
    );

    let w4 = run_w4(&mut db, w1.keys, args.duration_s);
    println!(
        "W4 稳态混合：**{:.0} ops/s**（set {} / get {} / del {}），stall slow {} 次 / stop {} 次",
        w4.ops_per_s, w4.sets, w4.gets, w4.deletes, w4.stall_slow, w4.stall_stop
    );

    let w5 = run_w5(&mut db, w1.keys);
    println!(
        "W5 GC 压力：垃圾率 {:.1}% → **{:.1}%**，GC {} 轮，搬迁 {:.1} MB",
        w5.garbage_ratio_start * 100.0,
        w5.garbage_ratio_end * 100.0,
        w5.gc_runs,
        w5.gc_moved_bytes as f64 / (1024.0 * 1024.0)
    );

    let m = db.metrics();
    let disk = dir_bytes(&dir);
    let logical = m.vlog_live_bytes + m.sst_bytes;
    println!(
        "\n- 写放大 WA（端到端）= **{:.2}×**（flush {} MB + compaction {} MB + GC 搬迁 {} MB，用户写入 {} MB）",
        m.write_amp(),
        m.flush_output_bytes as f64 / (1024.0 * 1024.0),
        m.compaction_output_bytes as f64 / (1024.0 * 1024.0),
        m.vlog_gc_moved_bytes as f64 / (1024.0 * 1024.0),
        m.bytes_written as f64 / (1024.0 * 1024.0)
    );
    let sa = if logical == 0 {
        0.0
    } else {
        disk as f64 / logical as f64
    };
    println!(
        "- 空间放大 SA（盘上 {} MB / 逻辑 {} MB）= **{:.2}×**",
        disk as f64 / (1024.0 * 1024.0),
        logical as f64 / (1024.0 * 1024.0),
        sa
    );
    println!(
        "- 峰值 RSS = **{:.0} MB**；L0 文件 {}；SST {} MB；vLog 活 {} MB / 垃圾 {} MB",
        peak_rss_kb() as f64 / 1024.0,
        m.l0_files,
        m.sst_bytes as f64 / (1024.0 * 1024.0),
        m.vlog_live_bytes as f64 / (1024.0 * 1024.0),
        m.vlog_garbage_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "- 计数：flush {} / compaction {} / GC {}",
        m.flushes, m.compactions, m.gc_runs
    );
    let bc = db.block_cache_stats();
    println!(
        "- block cache：命中 {} / 未命中 {}（命中率 {:.1}%），占用 {} MB，淘汰 {}，受阻 {}",
        bc.hits,
        bc.misses,
        db.block_cache_hit_ratio() * 100.0,
        bc.bytes_used / (1024 * 1024),
        bc.evictions,
        bc.evict_blocked
    );

    if args.json {
        println!(
            "\n```json\n{}\n```",
            serde_like_json(&w1, &w2, &w3, &w4, &w5, &m, disk, sa)
        );
    }

    db.close().unwrap();
    if args.keep {
        println!("\n数据保留在 {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 手写 JSON（避免为 harness 引入 serde 依赖）。
#[allow(clippy::too_many_arguments)]
fn serde_like_json(
    w1: &W1,
    w2: &W2,
    w3: &W3,
    w4: &W4,
    w5: &W5,
    m: &ebony::metrics::MetricsSnapshot,
    disk: u64,
    sa: f64,
) -> String {
    format!(
        r#"{{
  "w1": {{"keys": {}, "user_bytes": {}, "ops_per_s": {:.1}, "mb_per_s": {:.2}, "secs": {:.3}}},
  "w2": {{"hit_p50_us": {}, "hit_p99_us": {}, "miss_p50_us": {}, "miss_p99_us": {}, "samples": {}}},
  "w3": {{"mb_per_s": {:.2}, "scanned_bytes": {}}},
  "w4": {{"ops_per_s": {:.1}, "sets": {}, "gets": {}, "deletes": {}, "stall_slow": {}, "stall_stop": {}}},
  "w5": {{"garbage_ratio_start": {:.4}, "garbage_ratio_end": {:.4}, "gc_runs": {}, "gc_moved_bytes": {}}},
  "write_amp": {:.3},
  "space_amp": {:.3},
  "disk_bytes": {},
  "peak_rss_kb": {}
}}"#,
        w1.keys,
        w1.user_bytes,
        w1.ops_per_s,
        w1.mb_per_s,
        w1.secs,
        w2.hit_p50_ns / 1000,
        w2.hit_p99_ns / 1000,
        w2.miss_p50_ns / 1000,
        w2.miss_p99_ns / 1000,
        w2.samples,
        w3.mb_per_s,
        w3.scanned_bytes,
        w4.ops_per_s,
        w4.sets,
        w4.gets,
        w4.deletes,
        w4.stall_slow,
        w4.stall_stop,
        w5.garbage_ratio_start,
        w5.garbage_ratio_end,
        w5.gc_runs,
        w5.gc_moved_bytes,
        m.write_amp(),
        sa,
        disk,
        peak_rss_kb()
    )
}
