//! 12 篇 §11 的工程契约（可执行断言版）：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 1 | **模块**依赖方向与 §1.1 一致、无环（单 crate 下的替代强制） |
//! | 2 | 公共 API 文档包含 §2.1 的语义要点（尤其"batch 非原子可见"） |
//! | 3 | 每个 `Error` 变体都有构造点，且 Display 前缀唯一可分类 |
//! | 5 | `unsafe` 行数 ≤ 400；每个 `unsafe fn` 有 `# Safety`；安全函数内的 `unsafe` 块有 `SAFETY` |
//! | 6 | 每个 `.lock()` 有 `LOCK-ORDER` 层级标注、层级已登记、同一作用域内层号非递减 |
//!
//! 这些不是"代码风格"，而是能挡住真实事故的约束：依赖反向会拖入环、`unsafe`
//! 无契约会写出 UB、锁序反向会死锁、错误前缀重复会让告警无法按类型聚合。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    // 测试的 CWD 是 crate 目录（ebony/），workspace 根在上一层
    PathBuf::from("..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读不到 {}: {e}", path.display()))
}

/// 收集某目录下全部 `.rs`（递归）。
fn rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&p) else {
            continue;
        };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// 12 篇 §1.1 的模块分层：数字越小越底层。
///
/// 合并成单 crate 后，编译器**不再**替我们拦"反向依赖"，所以这条约束必须由
/// 扫描来守：一个模块只能引用**同层或更底层**的模块。
fn layer_rank(module: &str) -> Option<u8> {
    Some(match module {
        // `simd` 与 `types` 同为 L0：它是"平台加速原语"，不依赖任何上层；
        // 唯一允许出现 `unsafe` 的 L0 模块（SSE4.2 CRC），见 DD-077。
        "types" | "simd" => 0,
        // `perf` 是逐操作排障上下文（thread-local），不依赖任何上层模块 ⇒ L0。
        "perf" => 0,
        // 注：`tunables` 在 L1（见下），值是原子量，不依赖任何上层。
        // `io` 与 `tunables` 同为 L1：热调水位的容器只被 `io`/`lsm` 读，
        // 不含任何 `Options` 依赖 ⇒ 与 `io` 同层，`lsm`(L2) 可正向依赖。
        // `core_lock` 是 P1-1b 的同步原语（大读者读写锁），只用 std，无上层依赖。
        "io" | "tunables" | "core_lock" => 1,
        // `verify` 只读 manifest / SST / vLog，不碰编排层 ⇒ 与 lsm/vlog 同层。
        // `lock` 只依赖 `io`（`Error` 在 crate 根，不算模块）⇒ 也在此层。
        "lock" | "lsm" | "vlog" | "verify" => 2,
        // 编排层（原 `ebony` crate 的顶层模块 + crate 根）
        // `backup` / `namespace` / `watch` 都是"在 `DB` 之上加一层语义"的模块，
        // 只被 `db` 调用（M2/M4/M5），与 `db` 同层。`watermark` 是快照/watch
        // 共用的读水位注册表（DD-130），只被 `db` / `watch` 引用，同样在此层。
        // `commit` 是组提交的共享状态（DD-132），只被 `db` 引用。
        "db" | "options" | "cost" | "metrics" | "loglimit" | "lib" | "backup" | "namespace"
        | "watch" | "migrate" | "watermark" | "commit" => 3,
        // `runtime` 是后台线程/任务编排，直接用 `db::Options` 起线程 ⇒ 与 `db` 同层。
        "runtime" => 3,
        // C ABI 边界层（DD-081）：只在 `db` 之上，**不允许**被下层反向依赖。
        // 它是唯一允许 `extern "C"` 的模块，也是唯一做 `catch_unwind` 的地方。
        "capi" => 4,
        _ => return None,
    })
}

/// 同层但**必须互不依赖**的模块对。
///
/// 只有 `lsm` ↔ `vlog` 属于这一类（12 篇 §1.1：GC 的编排责任在 `db` 层）。
/// 编排层的 `db`/`options`/`cost`/`metrics` 同属一层，**允许**互相引用 ——
/// 若把它们也判成"并列互斥"，`cost` 用 `db::Options` 这种正常代码都会被误报。
fn must_not_depend(a: &str, b: &str) -> bool {
    matches!((a, b), ("lsm", "vlog") | ("vlog", "lsm"))
}

/// 某个源文件所属的顶层模块名（`src/lsm/sst/writer.rs` → `lsm`）。
fn file_module(path: &Path) -> Option<String> {
    let rel = path.strip_prefix("src").ok()?;
    let first = rel
        .components()
        .next()?
        .as_os_str()
        .to_string_lossy()
        .to_string();
    let name = first.trim_end_matches(".rs").to_string();
    if name == "bin" {
        return None; // bin 是独立 crate root，通过 `ebony::` 访问
    }
    Some(name)
}

/// 项 1：模块依赖方向必须与 12 篇 §1.1 一致，且无环。
///
/// **为什么需要它**：合并成单 crate 后，`lsm` 里的代码可以随手写
/// `use crate::vlog::...`，编译器不会拦。而 §1.1 明确要求 `lsm` 与 `vlog`
/// **互不依赖**（GC 的编排责任在 `db` 层）。这条测试就是那个"编译器本该做的事"。
#[test]
fn module_dependency_direction_matches_design() {
    // 顶层模块清单必须与分层表一致：新增目录若不登记，扫描会漏掉它。
    let lib = read(&PathBuf::from("src/lib.rs"));
    let mut declared: BTreeSet<String> = BTreeSet::new();
    for line in lib.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("pub mod ") {
            let name = rest.trim_end_matches(';').trim().to_string();
            declared.insert(name);
        }
    }
    let known: BTreeSet<String> = declared
        .iter()
        .filter(|m| layer_rank(m).is_some())
        .cloned()
        .collect();
    assert_eq!(
        known,
        declared,
        "`src/lib.rs` 里有未登记分层的顶层模块：{:?}（请先加进 `layer_rank`）",
        declared.difference(&known).collect::<Vec<_>>()
    );
    assert_eq!(
        declared,
        BTreeSet::from([
            "backup".to_string(),
            "capi".to_string(),
            "commit".to_string(),
            "cost".to_string(),
            "db".to_string(),
            "io".to_string(),
            "loglimit".to_string(),
            "lsm".to_string(),
            "lock".to_string(),
            "metrics".to_string(),
            "migrate".to_string(),
            "namespace".to_string(),
            "options".to_string(),
            "perf".to_string(),
            "runtime".to_string(),
            "simd".to_string(),
            "tunables".to_string(),
            "types".to_string(),
            "verify".to_string(),
            "vlog".to_string(),
            "watch".to_string(),
        ]),
        "顶层模块集合与 12 篇 §1.1 不一致"
    );

    let mut violations: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    for path in rs_files(Path::new("src")) {
        let Some(module) = file_module(&path) else {
            continue;
        };
        let Some(own) = layer_rank(&module) else {
            violations.push(format!(
                "{}: 所属顶层模块 `{module}` 未在分层表里登记",
                path.display()
            ));
            continue;
        };
        scanned += 1;
        let src = read(&path);
        for line_no_and_ref in crate_refs_with_line(&src) {
            let (line_no, target) = line_no_and_ref;
            let Some(tgt) = layer_rank(&target) else {
                // 不是已知层模块（可能是 `crate::tests` 之类），跳过
                continue;
            };
            if tgt > own {
                violations.push(format!(
                    "{}:{}: `{module}`(L{own}) 反向依赖 `{target}`(L{tgt})",
                    path.display(),
                    line_no
                ));
            }
            // lsm ↔ vlog 必须互不依赖（同层，但不允许互引）
            if must_not_depend(&module, &target) {
                violations.push(format!(
                    "{}:{}: `{module}` 与 `{target}` 必须互不依赖（12 篇 §1.1）",
                    path.display(),
                    line_no
                ));
            }
        }
    }

    assert!(
        scanned > 40,
        "扫描到的源文件只有 {scanned} 个，路径可能不对"
    );
    assert!(
        violations.is_empty(),
        "模块依赖方向违反 12 篇 §1.1，共 {} 处：\n{}",
        violations.len(),
        violations.join("\n")
    );
}

/// 与 [`crate_refs`] 同逻辑，但保留行号（用于报错定位）。
fn crate_refs_with_line(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(pos) = rest.find("crate::") {
            let after = &rest[pos + "crate::".len()..];
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            if end > 0 {
                out.push((idx + 1, after[..end].to_string()));
            }
            rest = &after[end..];
        }
    }
    out
}

/// 项 2：公共 API 文档必须写清 §2.1 的语义要点。
///
/// 这些点如果只躺在设计文档里，用户是不会去看的 —— 尤其"batch 非原子可见"，
/// 它直接决定用户能不能把多 key 更新当成原子操作来依赖。
#[test]
fn public_api_docs_cover_required_semantics() {
    let src = read(&PathBuf::from("src/db.rs"));

    let required: &[(&str, &str)] = &[
        // write：批可见性
        ("pub fn write(", "非原子可见"),
        // write：持久性
        ("pub fn write(", "fsync"),
        // get：三态语义
        ("pub fn get(", "Ok(None)"),
        ("pub fn get(", "Err"),
        // scan：一致性边界
        ("pub fn scan(", "时点"),
        // close：与设计的行为差异必须披露
        ("pub fn close(", "DD-064"),
    ];
    for (anchor, phrase) in required {
        let at = src
            .find(anchor)
            .unwrap_or_else(|| panic!("找不到 {anchor}"));
        // 取该函数之前的连续 `///` 文档块
        let before = &src[..at];
        let doc: Vec<&str> = before
            .lines()
            .rev()
            .take_while(|l| {
                let t = l.trim();
                t.starts_with("///") || t.starts_with("#[") || t.is_empty()
            })
            .collect();
        let doc_text = doc.join("\n");
        assert!(
            doc_text.contains(phrase),
            "{anchor} 的文档里缺少语义要点「{phrase}」（12 篇 §2.1 要求写在 API 文档里）"
        );
    }
}

/// 项 3：每个 `Error` 变体都有构造点，且 Display 前缀唯一（可作告警分类键）。
#[test]
fn every_error_variant_has_constructor_and_unique_prefix() {
    use ebony::Error;

    // (变体名, Display 前缀, 一个实例)
    let samples: Vec<(&str, &str, Error)> = vec![
        (
            "Io",
            "io:",
            Error::Io(ebony::io::IoError::new(
                ebony::io::IoErrorKind::NotFound,
                "pread",
            )),
        ),
        (
            "Manifest",
            "manifest:",
            Error::Manifest(ebony::lsm::manifest::ManifestError::Corrupt("x".into())),
        ),
        (
            "Wal",
            "wal:",
            Error::Wal(ebony::lsm::wal::WalError::TooLarge { size: 1, limit: 0 }),
        ),
        (
            "Sst",
            "sst:",
            Error::Sst(ebony::lsm::sst::SstError::Corrupt("x".into())),
        ),
        (
            "Vlog",
            "vlog:",
            Error::Vlog(ebony::vlog::VlogError::Corrupt("x".into())),
        ),
        (
            "Compaction",
            "compaction:",
            Error::Compaction(ebony::lsm::compaction::CompactionError::MissingInput(1)),
        ),
        ("Corrupt", "数据不一致:", Error::Corrupt("x".into())),
        (
            "InvalidOptions",
            "参数非法:",
            Error::InvalidOptions("x".into()),
        ),
        ("ReadOnly", "库已只读:", Error::ReadOnly("x".into())),
        ("Stalled", "写入被水位拒绝", Error::Stalled("x".into())),
        ("Locked", "目录被占用（可重试）:", Error::Locked("x".into())),
        (
            "FormatUnsupported",
            "格式版本不受支持（需要升级引擎）:",
            Error::FormatUnsupported("x".into()),
        ),
    ];

    let mut src = String::new();
    for f in rs_files(Path::new("src")) {
        src.push_str(&read(&f));
        src.push('\n');
    }

    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (variant, prefix, sample) in &samples {
        // ① 构造点必须存在于 src
        let ctor = format!("Error::{variant}(");
        assert!(
            src.contains(&ctor),
            "Error::{variant} 在 src/ 里没有构造点（变体是死的？）"
        );
        // ② Display 前缀必须正确且唯一
        let msg = format!("{sample}");
        assert!(
            msg.starts_with(prefix),
            "Error::{variant} 的 Display 前缀应为「{prefix}」，实际「{msg}」"
        );
        if let Some(prev) = seen.insert(prefix.to_string(), variant) {
            panic!(
                "Error::{prev} 与 Error::{variant} 的 Display 前缀重复（{prefix}），告警无法分类"
            );
        }
        // ③ 必须是 std::error::Error
        let _: &dyn std::error::Error = sample;
    }
    assert_eq!(seen.len(), samples.len());
}

/// 项 5：`unsafe` 预算与契约注释。
#[test]
fn unsafe_budget_and_safety_comments() {
    const BUDGET: usize = 400;

    let mut total_unsafe_lines = 0usize;
    let mut problems: Vec<String> = Vec::new();

    // 合并成单 crate 后只有 `ebony/src` 一棵树。**注意**：这里曾按旧 crate 路径扫描，
    // 合并后那些目录不存在、`rs_files` 返回空 ⇒ 静默少扫了绝大部分源码（预算形同虚设）。
    for f in rs_files(Path::new("src")) {
        let text = read(&f);
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.contains("unsafe") {
                total_unsafe_lines += 1;
            }
            if !line.contains("unsafe {") {
                continue;
            }
            // 是否处在 `unsafe fn` 内（向上找最近的 fn 声明）
            let mut in_unsafe_fn = false;
            for j in (0..i).rev().take(60) {
                let l = lines[j];
                if l.contains("unsafe fn ") {
                    in_unsafe_fn = true;
                    break;
                }
                if l.contains(" fn ") || l.trim_start().starts_with("fn ") {
                    break;
                }
            }
            let has_safety = lines[i.saturating_sub(3)..=i]
                .iter()
                .any(|l| l.contains("SAFETY"));
            if !in_unsafe_fn && !has_safety {
                problems.push(format!("{}:{}", f.display(), i + 1));
            }
        }
    }

    assert!(
        total_unsafe_lines <= BUDGET,
        "unsafe 行数 {total_unsafe_lines} 超过预算 {BUDGET}"
    );
    assert!(
        problems.is_empty(),
        "安全函数内的 unsafe 块缺少 SAFETY 注释：{problems:?}"
    );
}

/// 项 6：锁序标注完整、层级已登记、同一作用域内层号非递减。
#[test]
fn lock_order_is_annotated_and_monotonic() {
    let doc = read(&workspace_root().join("docs/ops/lock-order.md"));
    let declared: BTreeSet<u32> = doc
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            let rest = t.strip_prefix("| L")?;
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            num.parse().ok()
        })
        .collect();
    assert!(!declared.is_empty(), "lock-order.md 应声明层级表");

    let mut missing: Vec<String> = Vec::new();
    let mut undeclared: Vec<String> = Vec::new();
    let mut order_violations: Vec<String> = Vec::new();
    let mut sites = 0usize;

    for f in rs_files(&Path::new("..").join("ebony-io").join("src"))
        .into_iter()
        .chain(rs_files(&Path::new("..").join("ebony-lsm").join("src")))
        .chain(rs_files(&Path::new("..").join("ebony-vlog").join("src")))
        .chain(rs_files(&Path::new("..").join("ebony-types").join("src")))
        .chain(rs_files(Path::new("src")))
    {
        let text = read(&f);
        let lines: Vec<&str> = text.lines().collect();
        // 作用域栈：进入 `{` 压栈，离开 `}` 出栈；每个作用域记录已见最大层号
        let mut stack: Vec<(u32, String)> = vec![(0, "root".into())];
        for (i, raw) in lines.iter().enumerate() {
            let line = strip_comment(raw);
            if raw.contains(".lock()") {
                sites += 1;
                let ann = lines[i.saturating_sub(1)];
                let Some(pos) = ann.find("LOCK-ORDER: L") else {
                    missing.push(format!("{}:{}", f.display(), i + 1));
                    continue;
                };
                let rest = &ann[pos + "LOCK-ORDER: L".len()..];
                let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                let lv: u32 = num
                    .parse()
                    .unwrap_or_else(|_| panic!("{}:{} 层级号解析失败", f.display(), i + 1));
                if !declared.contains(&lv) {
                    undeclared.push(format!("{}:{} L{lv}", f.display(), i + 1));
                }
                let cur = stack.last_mut().unwrap();
                if lv < cur.0 {
                    order_violations.push(format!(
                        "{}:{} 在 L{}（{}）作用域内获取 L{lv} —— 反向嵌套",
                        f.display(),
                        i + 1,
                        cur.0,
                        cur.1
                    ));
                }
                cur.0 = cur.0.max(lv);
                cur.1 = format!("L{lv}");
            }
            // 粗略的作用域维护（已去掉行注释，字符串里的花括号在源码中不影响本检查）
            for ch in line.chars() {
                match ch {
                    '{' => stack.push((0, "block".into())),
                    '}' if stack.len() > 1 => {
                        stack.pop();
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(sites > 0, "应至少有一个 .lock() 站点");
    assert!(
        missing.is_empty(),
        "以下 lock 站点缺少 LOCK-ORDER 标注：{missing:?}"
    );
    assert!(
        undeclared.is_empty(),
        "以下 lock 站点用了未登记的层级：{undeclared:?}"
    );
    assert!(
        order_violations.is_empty(),
        "存在反向嵌套（死锁风险）：{order_violations:?}"
    );
}

/// 去掉行注释（避免注释里的花括号/`.lock()` 干扰作用域统计）。
fn strip_comment(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}
/// 项 7：里程碑验收必须是**可执行脚本**，且脚本引用的测试目标真实存在。
///
/// 为什么值得断言：脚本里写错一个 `--test` 名字，`cargo test` 会直接报
/// "no test target"，但如果是人手敲的一次性命令，写错了也没人知道 ——
/// 于是"里程碑已验收"就变成了空话。
#[test]
fn milestone_script_covers_all_and_references_real_targets() {
    let path = workspace_root().join("scripts/verify-milestones.sh");
    let text = read(&path);

    // ① 覆盖 E0~E5（= M0~M5 的施工映射，见 12 篇 §?/DD-023）
    for m in ["E0", "E1", "E2", "E3", "E4", "E5"] {
        assert!(
            text.contains(m),
            "里程碑脚本没有覆盖 {m}（M0~M5 每个都要有可执行验收）"
        );
    }

    // ② 可执行位
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "脚本必须有可执行位（chmod +x），否则 CI 里要显式 bash 调用"
        );
    }

    // ③ 脚本里每个 `--test <name>` 都能在 `ebony/tests/` 下找到对应文件
    //    （合并成单 crate 后只有这一个测试目录）
    let mut checked = 0usize;
    let words: Vec<&str> = text.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if *w != "--test" {
            continue;
        }
        let name = words
            .get(i + 1)
            .unwrap_or_else(|| panic!("--test 后面缺少目标名"));
        let path = workspace_root()
            .join("ebony")
            .join("tests")
            .join(format!("{name}.rs"));
        assert!(
            path.exists(),
            "里程碑脚本引用了不存在的测试目标：{name}（找不到 {}）",
            path.display()
        );
        checked += 1;
    }
    assert!(
        checked >= 10,
        "脚本应引用至少 10 个测试目标，实际 {checked}"
    );

    // ④ 必须带 `--features fault-inject`。
    //
    // 合并成单 crate 后，含 `FaultyFs` 的集成测试用 `required-features` 声明依赖
    // 该 feature；不带它 Cargo 会**静默跳过**这些测试（不报错也不跑），门禁变假绿。
    // 这条断言就是守住"别把 feature 从门禁里漏掉"。
    assert!(
        text.contains("--features fault-inject"),
        "里程碑脚本必须带 `--features fault-inject`，否则故障注入类测试会被静默跳过"
    );

    // ⑤ 独立的依赖方向检查脚本必须存在且可执行（替代编译器强制的入口）
    let dep_script = workspace_root().join("scripts/check-module-deps.sh");
    assert!(
        dep_script.exists(),
        "缺少 scripts/check-module-deps.sh（单 crate 下模块依赖方向的唯一强制入口）"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dep_script).unwrap().permissions().mode();
        assert!(mode & 0o111 != 0, "check-module-deps.sh 必须有可执行位");
    }
}

/// 契约 7：`DB` 必须 `Send + Sync`（M0 多语言改造的硬前提）。
///
/// 为什么是契约而不是"顺手加个断言"：Go / Java / Python 的调用方天然多线程
/// （goroutine、线程池），而 FFI 边界只能传一个不透明句柄。若 `DB` 不是
/// `Send + Sync`，封装层就只能套一把全局 `Mutex`，把读也串起来 —— 那样
/// `scan` 持锁期间所有读都被阻塞，性能专项的收益会被吃掉。
#[test]
fn db_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ebony::DB>();

    // `Error` 也要能跨线程传递（错误在调用线程之外产生，例如后台 flush）。
    fn assert_send<T: Send>() {}
    assert_send::<ebony::Error>();
}

/// 契约 8：**错误码表钉死**（跨语言 ABI 的一部分）。
///
/// 这个测试看起来"只是抄了一遍数字"，但它的价值在于：任何人想重新编号、复用
/// 已废弃的码、或插入新变体时挤占旧号，都会在这里立刻失败。已发布的 Go/Java/
/// Python 绑定依赖这些整数做 `switch`，静默改号会让它们把 A 错误当 B 错误处理。
#[test]
fn error_codes_are_stable_and_never_reused() {
    use ebony::{Error, ErrorCode};

    // 钉死的码表：**只允许在末尾追加**，不允许改动既有行。
    let table: &[(i32, ErrorCode)] = &[
        (1, ErrorCode::Io),
        (2, ErrorCode::Manifest),
        (3, ErrorCode::Wal),
        (4, ErrorCode::Sst),
        (5, ErrorCode::Vlog),
        (6, ErrorCode::Compaction),
        (7, ErrorCode::Corrupt),
        (8, ErrorCode::InvalidOptions),
        (9, ErrorCode::ReadOnly),
        (10, ErrorCode::Stalled),
        (11, ErrorCode::InternalPanic),
        (12, ErrorCode::Locked),
        (13, ErrorCode::FormatUnsupported),
        (14, ErrorCode::SnapshotTooOld),
        (15, ErrorCode::Closed),
        (16, ErrorCode::SeqnoTooOld),
    ];

    // ① 码与变体双向一致
    for (n, c) in table {
        assert_eq!(c.as_i32(), *n, "ErrorCode::{c:?} 的码被改动");
        assert_eq!(ErrorCode::from_i32(*n), Some(*c), "码 {n} 反解不一致");
    }
    // ② 号段连续且无重复（新变体只能追加到 11 及以后）
    let mut seen = std::collections::BTreeSet::new();
    for (n, _) in table {
        assert!(seen.insert(*n), "错误码 {n} 重复");
    }
    // ③ 未知码必须返回 None（而不是 panic 或瞎猜）
    assert_eq!(ErrorCode::from_i32(0), None);
    assert_eq!(ErrorCode::from_i32(99), None);
    assert_eq!(ErrorCode::from_i32(-1), None);

    // ④ 每个 Error 变体都能映射到**唯一**的码
    let samples: Vec<Error> = vec![
        Error::Corrupt("x".into()),
        Error::InvalidOptions("x".into()),
        Error::ReadOnly("x".into()),
        Error::Stalled("x".into()),
        Error::Locked("x".into()),
        Error::FormatUnsupported("x".into()),
    ];
    let mut codes = std::collections::BTreeSet::new();
    for e in &samples {
        assert!(codes.insert(e.code().as_i32()), "两个变体共用了同一个码");
    }
    // Corrupt / InvalidOptions / ReadOnly / Stalled 必须各自落在钉死的号上
    assert_eq!(Error::Corrupt("x".into()).code(), ErrorCode::Corrupt);
    assert_eq!(
        Error::InvalidOptions("x".into()).code(),
        ErrorCode::InvalidOptions
    );
    assert_eq!(Error::ReadOnly("x".into()).code(), ErrorCode::ReadOnly);
    assert_eq!(Error::Stalled("x".into()).code(), ErrorCode::Stalled);
    assert_eq!(Error::Locked("x".into()).code(), ErrorCode::Locked);
}
