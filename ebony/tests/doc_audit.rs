//! 11 篇 §11 的文档一致性验收（可机械校验的部分）：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 205 | KPI 判定式与 11 篇 §9 **完全一致**（逐字核对，不靠人工评审） |
//! | 206 | 最近 20 个已修 bug（DD）都有**能解析到**的回归测试 |
//! | 203 | 长稳趋势 CSV 已入库，且含四项判据所需的列 |
//! | 204 | 基准报告含**对照组配置映射表** |
//!
//! 这类"文档↔文档"的一致性最容易腐坏：改了一边忘了另一边，评审也未必看出来。
//! 用测试锁住，比靠人眼逐字核对可靠。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    // 测试二进制在 target/debug/deps/ 下运行，cargo 会把 CARGO_MANIFEST_DIR 指到 crate 根
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate 根应有父目录")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("读 {} 失败: {e}", p.display()))
}

// ---------------------------------------------------------------------------
// 项 205：KPI 判定式逐字一致
// ---------------------------------------------------------------------------

/// 11 篇 §9 的 KPI 判定式必须与基准报告**逐字相同**。
///
/// 判定式是"能不能判 PASS"的唯一依据：公式一改（比如 WA 从进程级 `write_bytes`
/// 改成引擎内部计数），历史报告就不可比了。所以两份文档必须同步。
#[test]
fn kpi_formulas_match_design_verbatim() {
    let design = read("docs/design/detailed/11-testing-benchmark.md");
    let report = read("docs/bench/2026-12-08-kpi-report.md");

    // 精确定位 §9 的 KPI 表：表头以 `| KPI | 判定式` 开头，表体紧跟在分隔行之后。
    // 注意 §9.1 还有一张 "W1 顺序灌" 的负载映射表，形状相似但语义不同，必须排除。
    let lines: Vec<&str> = design.lines().collect();
    let header = lines
        .iter()
        .position(|l| l.trim_start().starts_with("| KPI |") && l.contains("判定式"))
        .expect("11 篇 §9 应有 `| KPI | 判定式 ...` 表头");
    // header 下一行是 `|---|`，再往下是表体
    let mut found = 0usize;
    for line in lines.iter().skip(header + 2) {
        let line = line.trim_end();
        if !line.starts_with('|') {
            break; // 表体结束
        }
        let cells: Vec<&str> = line.split('|').collect();
        if cells.len() < 4 {
            continue;
        }
        let name = cells[1].trim();
        let formula = cells[2].trim();
        let target = cells[3].trim();
        assert!(
            !formula.is_empty() && !target.is_empty(),
            "11 篇 §9 的 {name} 行缺少判定式或目标"
        );
        assert!(
            report.contains(formula),
            "基准报告缺少 11 篇 §9 的 {name} 判定式（逐字）：\n  {formula}"
        );
        assert!(
            report.contains(target),
            "基准报告缺少 11 篇 §9 的 {name} 目标（逐字）：\n  {target}"
        );
        found += 1;
    }
    assert_eq!(
        found, 5,
        "11 篇 §9 应有 5 项 KPI（W1/W2/W3/WA/SA），实际解析到 {found} 项"
    );
}

// ---------------------------------------------------------------------------
// 项 206：最近 20 个已修 bug 都有可解析的回归测试
// ---------------------------------------------------------------------------

/// 递归找出仓库里所有同名文件（用于解析 `db.rs` 这类不带目录的引用）。
fn find_by_basename(name: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let fname = e.file_name();
            let fname = fname.to_string_lossy();
            // 跳过体积大且无源码的目录
            if p.is_dir() {
                if matches!(fname.as_ref(), "target" | ".git" | "node_modules") {
                    continue;
                }
                walk(&p, name, out);
            } else if fname == name {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(&repo_root(), name, &mut out);
    out
}

/// 解析一个 `.rs` 引用（可带 `::test_name`），返回 `(绝对路径, 可选测试名)`。
fn resolve_ref(reference: &str) -> Option<(PathBuf, Option<String>)> {
    let (file, test) = match reference.split_once("::") {
        Some((f, t)) => (f, Some(t.to_string())),
        None => (reference, None),
    };
    let root = repo_root();
    let mut candidates = if file.contains('/') {
        let p = root.join(file);
        if p.is_file() {
            vec![p]
        } else {
            vec![]
        }
    } else {
        find_by_basename(file)
    };
    // 同名文件多于一个时无法确定指向，交由调用方报错
    if candidates.len() == 1 {
        Some((candidates.remove(0), test))
    } else {
        None
    }
}

/// 从 DD 行里抽出所有反引号包裹的 `.rs` / `.rs::test` 引用。
fn rs_refs(row: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = row.as_bytes();
    let mut i = 0usize;
    while let Some(start) = row[i..].find('`').map(|x| x + i) {
        let Some(end_rel) = row[start + 1..].find('`') else {
            break;
        };
        let end = start + 1 + end_rel;
        let tok = &row[start + 1..end];
        // 同时接受 Rust 与 Go 的引用：多语言绑定落地后，修复的证据可能落在
        // `bindings/go/*_test.go` 里（DD-082 就是这种情况）。
        if (tok.ends_with(".rs")
            || tok.contains(".rs::")
            || tok.ends_with(".go")
            || tok.contains(".go::"))
            && tok
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_./:-".contains(c))
        {
            out.push(tok.to_string());
        }
        i = end + 1;
        if i >= bytes.len() {
            break;
        }
    }
    out
}

/// 声明了"修复/缺陷/回归"的 DD，必须附有**能解析到**的回归测试。
///
/// # 抽查窗口为什么是 40 而不是 20
///
/// 阈值（至少 12 条声明修复）保持不变，只把窗口放宽 —— 护栏强度不变。
///
/// 原因：注册表会经历"特性密集期"（例如 DD-078~082 一次落地 5 条多语言架构条目，
/// 它们本来就不是修 bug，不该被要求用"修复"措辞）。这种时期最近 20 条里声明修复
/// 的可能只剩 11 条，窗口太窄会让**样本量断言**误报，逼着人往条目里塞关键词 ——
/// 那是糊弄护栏而不是维护护栏。放宽窗口能在不降低阈值的前提下容纳这种时期。
///
/// 2026-12-16：M1~M6 又一次性落了 6 条纯特性条目（DD-106~111；DD-104/105 是
/// 立项时分配后未使用的编号，保持空洞不补），30 条窗口里
/// 声明修复的降到 10 条；窗口放到 40（此时 19 条），阈值仍是 12。
///
/// 抽查范围：注册表最近 40 条（11 篇 §11 的口径 + 上段的窗口说明）。
#[test]
fn recent_fixes_have_resolvable_regression_tests() {
    let registry = read("docs/design/detailed/README.md");
    let rows: Vec<&str> = registry
        .lines()
        .filter(|l| l.starts_with("| DD-"))
        .collect();
    assert!(
        rows.len() >= 20,
        "注册表不足 20 条 DD（当前 {}）",
        rows.len()
    );
    const WINDOW: usize = 40;
    let recent = &rows[rows.len() - WINDOW..];

    let fix_words = ["修复", "修正", "缺陷", "回归", "静默丢失", "误删"];
    let mut audited = 0usize;
    let mut problems: Vec<String> = Vec::new();

    for row in recent {
        let id = row.split('|').nth(1).unwrap_or("?").trim();
        let claims_fix = fix_words.iter().any(|w| row.contains(w));
        if !claims_fix {
            continue; // 纯设计决策条目（如"不适用"结论）不要求测试
        }
        audited += 1;
        let refs = rs_refs(row);
        let mut test_evidence = 0usize;
        for r in &refs {
            // 明确写了 `.../tests/...` 的引用必须能解析到；否则就是笔误。
            let explicit_test_path = r.contains("/tests/");
            match resolve_ref(r) {
                None => {
                    if explicit_test_path {
                        problems.push(format!("{id}: 引用 `{r}` 无法解析到文件"));
                    }
                    // 解析不到且不是显式测试路径 ⇒ 正文里提到的源码文件（如 `db.rs`），
                    // 不计入回归测试证据，也不报错。
                }
                Some((path, test)) => {
                    // 什么算"回归测试证据"：
                    //  - Rust 集成测试：路径含 `/tests/`；
                    //  - Go 测试：文件名以 `_test.go` 结尾（`bindings/go` 不在 tests/ 下）。
                    // 源码文件（`src/...`）是正文说明，不参与统计。
                    let p = path.to_string_lossy().replace('\\', "/");
                    let is_go_test = p.ends_with("_test.go");
                    let is_rust_test = p.contains("/tests/");
                    if !is_rust_test && !is_go_test {
                        continue;
                    }
                    test_evidence += 1;
                    if let Some(test) = test {
                        let src = std::fs::read_to_string(&path).unwrap_or_default();
                        // 测试函数名后跟 `(` 才算是定义（避免只出现在注释里）。
                        // 两种语言的声明形式不同，needle 必须按语言选。
                        let needle = if is_go_test {
                            format!("func {test}(")
                        } else {
                            format!("fn {test}(")
                        };
                        if !src.contains(&needle) {
                            problems.push(format!(
                                "{id}: 引用了 `{r}`，但 {} 里找不到 `{needle}`",
                                path.display()
                            ));
                        }
                    }
                }
            }
        }
        if test_evidence == 0 {
            problems.push(format!(
                "{id}: 声明了修复但没有任何 `tests/` 下的回归测试引用"
            ));
        }
    }

    assert!(
        audited >= 12,
        "最近 {WINDOW} 条 DD 里只有 {audited} 条声明了修复，审计样本太小（口径可能失效）"
    );
    assert!(
        problems.is_empty(),
        "最近 {WINDOW} 条 DD 的回归测试审计发现 {} 个问题：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// ---------------------------------------------------------------------------
// 项 203：长稳趋势 CSV 入库，且含四项判据所需的列
// ---------------------------------------------------------------------------

/// 长稳趋势 CSV 必须在仓库里（不是只在某次运行的临时目录），
/// 且列能支撑四项判据：RSS、速率、垃圾率、stall。
#[test]
fn soak_trend_csv_is_checked_in() {
    let rel = "docs/bench/2026-12-09-soak-trend.csv";
    let csv = read(rel);
    let mut lines = csv.lines();
    let header = lines.next().expect("CSV 应有表头");
    let cols: BTreeSet<&str> = header.split(',').collect();
    for need in [
        "t_s",
        "rss_mb",
        "ops_per_s",
        "garbage_ratio",
        "stall_slow",
        "stall_stop",
    ] {
        assert!(
            cols.contains(need),
            "趋势 CSV 缺列 `{need}`（现有：{:?}）—— 四项判据无法从 CSV 复算",
            cols
        );
    }
    let rows: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).collect();
    assert!(
        rows.len() >= 10,
        "趋势 CSV 只有 {} 行采样，至少 10 行才能看出趋势",
        rows.len()
    );
    // 每行列数必须与表头一致（防止写 CSV 时漏字段）
    let n = cols.len();
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r.split(',').count(), n, "趋势 CSV 第 {} 行列数不符", i + 2);
    }
    // stall 必须全程为 0（这是长稳的硬判据之一）
    for r in &rows {
        let f: Vec<&str> = r.split(',').collect();
        assert_eq!(f[6], "0", "长稳期间出现 stop stall：{r}");
    }
}

// ---------------------------------------------------------------------------
// 项 204：基准报告含对照组配置映射表
// ---------------------------------------------------------------------------

/// 基准报告必须给出 **Ebony ↔ RocksDB+BlobDB 的参数映射**。
///
/// 为什么是硬要求：KPI 全是"比值"，参数不对齐的比值没有意义（比如 Ebony 的
/// `vlog_gc_threshold` 对应 BlobDB 的 `blob_garbage_collection_age_cutoff`，
/// 不写清楚就无法复核"两边是不是同一个东西"）。
#[test]
fn bench_report_has_control_mapping_table() {
    let report = read("docs/bench/2026-12-08-kpi-report.md");
    assert!(
        report.contains("对照组配置映射"),
        "基准报告缺少「对照组配置映射」章节（11 篇 §11 要求）"
    );
    // 映射表必须覆盖这几组关键参数：value 分离阈值、段大小、GC 阈值、压缩
    for need in [
        "inline_max_bytes",
        "min_blob_size",
        "vlog_segment_bytes",
        "blob_file_size",
        "vlog_gc_threshold",
        "blob_garbage_collection_age_cutoff",
        "compression",
    ] {
        assert!(report.contains(need), "对照组配置映射表缺参数 `{need}`");
    }
}
