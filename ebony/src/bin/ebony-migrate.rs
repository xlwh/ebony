//! 格式迁移 CLI（DD-128）：把 v1 目录**原地**升到格式 v2。
//!
//! ```text
//! ebony-migrate --to-v2 <dir>
//! ```
//!
//! 迁移逻辑在库里（[`ebony::migrate::to_v2`]），本程序只负责参数解析、抢目录
//! 独占锁与排版输出；用法与崩溃语义见库文档。
//!
//! 退出码：`0` 成功（含"本来就全是 v2"）；`1` 失败；`2` 用法错误。

use ebony::io::SyncIo;
use ebony::lock;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut to_v2 = false;
    let mut dir: Option<&str> = None;
    for a in &args[1..] {
        match a.as_str() {
            "--to-v2" => to_v2 = true,
            "-h" | "--help" => return usage(),
            s if s.starts_with('-') => {
                eprintln!("未知参数：{s}");
                return usage();
            }
            s => {
                if dir.is_some() {
                    eprintln!("多余参数：{s}");
                    return usage();
                }
                dir = Some(s);
            }
        }
    }
    let Some(dir) = dir else {
        return usage();
    };
    if !to_v2 {
        // 迁移会原地重写 SST，必须显式点名目标版本，避免"手滑跑错工具"。
        eprintln!("必须显式指定 --to-v2");
        return usage();
    }
    match run_to_v2(Path::new(dir)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("迁移失败：{e}");
            ExitCode::from(1)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("用法：\n  ebony-migrate --to-v2 <dir>");
    ExitCode::from(2)
}

fn run_to_v2(dir: &Path) -> Result<(), String> {
    let io: std::sync::Arc<dyn ebony::io::IoBackend> = std::sync::Arc::new(SyncIo::new());
    // 独占锁：迁移原地重写 SST，绝不能与运行中的引擎并发。
    let _lock =
        lock::acquire(dir, lock::LockMode::Exclusive, Duration::ZERO).map_err(|e| e.to_string())?;
    let report = ebony::migrate::to_v2(&io, dir).map_err(|e| e.to_string())?;
    println!(
        "完成：迁移 {} 个文件，跳过 {} 个已是 v2 的文件（{}）",
        report.migrated,
        report.already_v2,
        dir.display()
    );
    Ok(())
}
