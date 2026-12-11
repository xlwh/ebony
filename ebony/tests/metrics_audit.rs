//! 10 篇 §11 的两条指标纪律：
//!
//! 1. **每个指标都有唯一采集点** —— 同名指标不得被两处上报；
//! 2. **label 基数审计** —— 所有 label 组合数 ≤ 32。
//!
//! 做法不是"人工 review"，而是把两条纪律变成可执行断言：
//! - 解析 `src/metrics.rs` 模块文档里的指标表（**唯一命名表**）；
//! - 与 `render_prometheus()` 的实际输出做**集合相等**比对；
//! - 再扫全 crate 源码，确认每个指标名字面量只出现在**一处**（定义表里）。
//!
//! 任何"代码里加了指标但没写文档"、"两处上报同名指标"、"文档写了但没实现"
//! 都会让本用例失败。

use ebony::{Options, DB};
use std::collections::{BTreeMap, BTreeSet};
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
            std::env::temp_dir().join(format!("ebony-maudit-{}-{}-{}", std::process::id(), tag, n));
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
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o
}

/// 从 `src/metrics.rs` 的模块文档里解析指标表：`//! | `name` | type | 含义 |`。
fn documented_metrics() -> BTreeMap<String, String> {
    let src = std::fs::read_to_string("src/metrics.rs").expect("应能读到 src/metrics.rs");
    let mut out = BTreeMap::new();
    for line in src.lines() {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix("//!") else {
            continue;
        };
        let rest = rest.trim();
        if !rest.starts_with("| `ebony_") {
            continue;
        }
        let cells: Vec<&str> = rest.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 2 {
            continue;
        }
        let name = cells[0].trim_matches('`').to_string();
        let ty = cells[1].to_string();
        assert!(
            out.insert(name.clone(), ty.clone()).is_none(),
            "文档里指标 {name} 重复定义（唯一命名表被破坏）"
        );
    }
    out
}

/// 解析渲染输出：返回 `name → (type, value)`，并检查格式。
fn parse_rendered(text: &str) -> BTreeMap<String, (String, String)> {
    let mut types: BTreeMap<String, String> = BTreeMap::new();
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut it = rest.split_whitespace();
            let name = it.next().expect("# TYPE 后应有指标名").to_string();
            let ty = it.next().expect("# TYPE 后应有类型").to_string();
            assert!(
                types.insert(name.clone(), ty).is_none(),
                "指标 {name} 的 # TYPE 出现了两次（唯一采集点被破坏）"
            );
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        assert!(
            !line.contains('{'),
            "本引擎不使用 label；出现 label 的行需要重新做基数审计：{line}"
        );
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts.len(), 2, "指标行格式必须是 `name value`：{line}");
        assert!(parts[1].parse::<u64>().is_ok(), "指标值必须是整数：{line}");
        assert!(
            values
                .insert(parts[0].to_string(), parts[1].to_string())
                .is_none(),
            "指标 {} 输出了两次（唯一采集点被破坏）",
            parts[0]
        );
    }
    let mut out = BTreeMap::new();
    for (name, ty) in types {
        let v = values
            .remove(&name)
            .unwrap_or_else(|| panic!("指标 {name} 有 # TYPE 但没有取值行"));
        out.insert(name, (ty, v));
    }
    assert!(
        values.is_empty(),
        "有取值行却没有 # TYPE 的指标：{values:?}"
    );
    out
}

#[test]
fn every_metric_is_documented_unique_and_rendered() {
    let d = TempDir::new("audit");
    let db = DB::open(opts(d.dir())).unwrap();
    // 跑一点真实负载，确保所有计数器都被走到（否则"没渲染"可能是被优化掉了）
    for i in 0..50u32 {
        db.put(format!("k{i:03}").as_bytes(), &[7u8; 200]).unwrap();
        let _ = db.get(format!("k{i:03}").as_bytes()).unwrap();
    }
    db.flush().unwrap();
    let _ = db.scan().unwrap();
    let text = db.metrics().render_prometheus();

    let documented = documented_metrics();
    let rendered = parse_rendered(&text);

    assert!(!documented.is_empty(), "应解析出指标文档表");

    let doc_names: BTreeSet<&String> = documented.keys().collect();
    let code_names: BTreeSet<&String> = rendered.keys().collect();

    let missing_in_code: Vec<&&String> = doc_names.difference(&code_names).collect();
    assert!(
        missing_in_code.is_empty(),
        "文档里写了但代码没实现（或忘了渲染）的指标：{missing_in_code:?}"
    );
    let missing_in_doc: Vec<&&String> = code_names.difference(&doc_names).collect();
    assert!(
        missing_in_doc.is_empty(),
        "代码里渲染了但**没写进唯一命名表**的指标：{missing_in_doc:?}"
    );

    // 类型必须与文档一致（counter 不能渲染成 gauge）
    for (name, (ty, _)) in &rendered {
        let want = documented
            .get(name)
            .unwrap_or_else(|| panic!("指标 {name} 未在文档中登记"));
        assert_eq!(
            ty, want,
            "指标 {name} 的类型与文档不一致（代码 {ty} / 文档 {want}）"
        );
        assert!(
            name.starts_with("ebony_"),
            "指标名必须以 ebony_ 开头：{name}"
        );
    }
}

/// label 基数审计：本引擎不使用 label，因此每个指标只有 **1** 个组合。
#[test]
fn label_cardinality_is_within_limit() {
    let d = TempDir::new("card");
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..200u32 {
        db.put(format!("k{i:03}").as_bytes(), &[1u8; 64]).unwrap();
    }
    db.flush().unwrap();
    let text = db.metrics().render_prometheus();

    // 每个指标名出现一次 = 1 个 label 组合；总数即指标个数
    let mut combos: BTreeMap<String, usize> = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let name = line.split_whitespace().next().unwrap();
        *combos.entry(name.to_string()).or_insert(0) += 1;
    }
    let total: usize = combos.values().sum();
    assert_eq!(
        total,
        combos.len(),
        "每个指标只应有 1 个 label 组合（无 label）"
    );
    assert!(
        total <= 32,
        "label 组合总数 {total} 超过上限 32（10 篇 §11）"
    );
}

/// 唯一采集点：每个指标名字面量在 crate 源码里**只出现一次**。
///
/// 这条能抓住"两个模块各自上报同名指标"——那会让口径悄悄漂移，
/// 而且从监控上看不出来。
#[test]
fn metric_names_appear_exactly_once_in_source() {
    let documented = documented_metrics();
    assert!(!documented.is_empty());

    // 收集 src/ 下全部 .rs 源码
    let mut sources = String::new();
    let mut stack = vec![PathBuf::from("src")];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).expect("读 src 目录") {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                sources.push_str(&std::fs::read_to_string(&path).unwrap());
                sources.push('\n');
            }
        }
    }

    for name in documented.keys() {
        // 统计形如 "ebony_xxx" 的**字面量**出现次数（带引号，避免注释误伤）
        let needle = format!("\"{name}\"");
        let count = sources.matches(&needle).count();
        assert_eq!(
            count, 1,
            "指标 {name} 在源码里出现了 {count} 次，应恰好 1 次（唯一采集点）"
        );
    }
}

/// 10 篇 §11：面板必须能解释一次 stall —— 这里先保证**面板引用的指标都真实存在**。
///
/// 看板是运维的第一入口。引用了不存在的指标，面板会静默空白（Grafana 不报错），
/// 比没有面板更糟：人会以为"没有数据 = 没有问题"。
#[test]
fn dashboard_references_only_real_metrics() {
    let path = "../docs/ops/ebony-dashboard.json";
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("应能读到看板 {path}: {e}"));

    // 看板必须有 4 张图（10 篇 §11：写/读/层级停顿/vLog）
    let panels = text.matches("\"id\":").count();
    assert_eq!(panels, 4, "看板应有 4 张图，实际 {panels}");

    // 抽出所有 ebony_ 开头的指标名（只取合法字符）
    let rendered = {
        let d = TempDir::new("dash");
        let db = DB::open(opts(d.dir())).unwrap();
        parse_rendered(&db.metrics().render_prometheus())
    };
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 6 <= bytes.len() {
        if &bytes[i..i + 6] == b"ebony_" {
            let mut j = i + 6;
            while j < bytes.len()
                && (bytes[j].is_ascii_lowercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_')
            {
                j += 1;
            }
            referenced.insert(text[i..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    assert!(!referenced.is_empty(), "看板里应引用指标");

    let missing: Vec<&String> = referenced
        .iter()
        .filter(|n| !rendered.contains_key(*n))
        .collect();
    assert!(
        missing.is_empty(),
        "看板引用了不存在的指标（面板会静默空白）：{missing:?}"
    );
}
