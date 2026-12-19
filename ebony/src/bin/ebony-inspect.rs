//! `ebony-inspect`：离线检查工具（10 篇 §7）。
//!
//! ```text
//! ebony-inspect verify   <dir>   # 10 项一致性检查（只读，不修改任何文件）
//! ebony-inspect stats    <dir>   # 目录/文件/层的规模统计
//! ebony-inspect manifest <dir>   # 打印当前版本的全景
//! ebony-inspect segments <dir>   # 打印 vLog 段列表
//! ebony-inspect sst      <dir> <sst_id>   # 打印单个 SST 的 footer/meta/块分布
//! ```
//!
//! 退出码：`0` 一切正常；`1` 发现问题；`2` 用法错误。
//!
//! # 为什么"只读"
//!
//! 检查工具绝不能修改库：修数据是 `--repair` 的事（P2 范围外）。本工具只打开文件
//! 读、只做校验，因此可以在生产库上随时运行（建议先停写）。

use ebony::io::{IoBackend, OpenOpts, SyncIo};
use ebony::lsm::manifest::{self, manifest_file_name};
use ebony::lsm::sst::SstReader;
use ebony::lsm::version::Version;
use ebony::lsm::wal::reader::list_wal_files;
use ebony::vlog::reader::list_segments;
use ebony::vlog::segment::segment_file_name;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("verify") => match args.get(2) {
            Some(dir) => run_verify(Path::new(dir)),
            None => usage(),
        },
        Some("stats") => match args.get(2) {
            Some(dir) => run_stats(Path::new(dir)),
            None => usage(),
        },
        Some("manifest") => match args.get(2) {
            Some(dir) => run_manifest(Path::new(dir)),
            None => usage(),
        },
        Some("segments") => match args.get(2) {
            Some(dir) => run_segments(Path::new(dir)),
            None => usage(),
        },
        Some("sst") => match (args.get(2), args.get(3)) {
            (Some(dir), Some(id)) => match id.parse::<u64>() {
                Ok(sst_id) => run_sst(Path::new(dir), sst_id),
                Err(_) => usage(),
            },
            _ => usage(),
        },
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "用法：\n  \
         ebony-inspect verify   <dir>\n  \
         ebony-inspect stats    <dir>\n  \
         ebony-inspect manifest <dir>\n  \
         ebony-inspect segments <dir>\n  \
         ebony-inspect sst      <dir> <sst_id>"
    );
    ExitCode::from(2)
}

// ---------------------------------------------------------------------------
// verify：10 项检查
// ---------------------------------------------------------------------------

fn run_verify(dir: &Path) -> ExitCode {
    let io = SyncIo::new();
    // 检查逻辑在库里（DD-094），`ebony-inspect` 只负责排版：CLI 与
    // `DB::verify()` / `ebony_verify` 必须走同一份实现，否则"工具说没问题、
    // 绑定说有问题"会变成长期存在的假告警。
    let report = ebony::verify::verify_dir(&io, dir);
    for c in &report.checks {
        let mark = if c.ok { "PASS" } else { "FAIL" };
        if c.detail.is_empty() {
            println!("[{mark}] {}", c.name);
        } else {
            println!("[{mark}] {}：{}", c.name, c.detail);
        }
    }
    let failed = report.checks.iter().filter(|c| !c.ok).count();
    println!(
        "\n共 {} 项检查，{} 项通过，{} 项失败",
        report.checks.len(),
        report.checks.len() - failed,
        failed
    );
    // manifest 都无法解析时没有后续检查可做，按原行为直接失败。
    if report.ok() && !report.fatal {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------

fn run_stats(dir: &Path) -> ExitCode {
    let io = SyncIo::new();
    let version = match manifest::recover(&io, dir) {
        Ok(Some(rec)) => rec.version,
        Ok(None) => Version::new(),
        Err(e) => {
            eprintln!("读取 manifest 失败: {e}");
            return ExitCode::from(1);
        }
    };
    println!("目录: {}", dir.display());
    println!("SST 文件: {}", version.files.len());
    for level in 0..=version.max_level() {
        let n = version.level_file_count(level);
        if n > 0 {
            println!(
                "  L{level}: {n} 个文件, {} 字节",
                version.level_bytes(level)
            );
        }
    }
    println!("SST 总字节: {}", version.total_bytes());
    println!("vLog 段: {}", version.segments.len());
    let mut seg_bytes = 0u64;
    let mut seg_live = 0u64;
    for s in &version.segments {
        seg_bytes += s.committed_len;
        seg_live += s.live_bytes;
    }
    println!("vLog 已提交字节: {seg_bytes}（存活 {seg_live}）");
    println!("seqno: {}", version.seqno);
    println!("WAL 起点: {}", version.log_number);
    match list_wal_files(&io, dir) {
        Ok(w) => println!("WAL 文件: {w:?}"),
        Err(e) => println!("WAL 文件: 读取失败 {e}"),
    }
    match list_segments(&io, dir) {
        Ok(s) => println!("磁盘上的段: {s:?}"),
        Err(e) => println!("磁盘上的段: 读取失败 {e}"),
    }
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------
// manifest / segments / sst
// ---------------------------------------------------------------------------

fn run_manifest(dir: &Path) -> ExitCode {
    let io = SyncIo::new();
    match manifest::recover(&io, dir) {
        Ok(Some(rec)) => {
            println!(
                "代数 {}（文件 {}），有效长度 {}，尾部{}",
                rec.number,
                manifest_file_name(rec.number),
                rec.valid_end,
                if rec.had_tail_error {
                    "有撕裂"
                } else {
                    "完整"
                }
            );
            println!(
                "seqno={} log_number={}",
                rec.version.seqno, rec.version.log_number
            );
            for level in 0..=rec.version.max_level() {
                let files = rec.version.files_at_level(level);
                if files.is_empty() {
                    continue;
                }
                println!("L{level}:");
                for f in files {
                    println!(
                        "  sst {:08} size={} keys=[{}..{}] seqno=[{}..{}] entries={}",
                        f.sst_id,
                        f.file_size,
                        String::from_utf8_lossy(&f.smallest_key),
                        String::from_utf8_lossy(&f.largest_key),
                        f.seqno_min,
                        f.seqno_max,
                        f.entry_count
                    );
                }
            }
            for s in &rec.version.segments {
                println!(
                    "seg {}: committed={} total={} live={} discardable={} state={:?}",
                    s.seg_id,
                    s.committed_len,
                    s.total_bytes,
                    s.live_bytes,
                    s.discardable_bytes,
                    s.state
                );
            }
            ExitCode::SUCCESS
        }
        Ok(None) => {
            println!("无 manifest（空库）");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("读取 manifest 失败: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_segments(dir: &Path) -> ExitCode {
    let io = SyncIo::new();
    match list_segments(&io, dir) {
        Ok(ids) => {
            println!("磁盘上的段（{} 个）:", ids.len());
            for id in ids {
                let p: PathBuf = dir.join(segment_file_name(id));
                let size = io
                    .open(&p, OpenOpts::read_only())
                    .and_then(|f| f.size())
                    .unwrap_or(0);
                println!("  seg {id:08}: {size} 字节");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("列出段失败: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_sst(dir: &Path, sst_id: u64) -> ExitCode {
    let io = SyncIo::new();
    let path = dir.join(format!("{sst_id:08}.sst"));
    match SstReader::open(&io, &path) {
        Ok(r) => {
            println!("SST {sst_id:08}: {}", path.display());
            println!("  大小: {}", r.size());
            println!("  条目: {}", r.entry_count());
            println!("  块数: {}", r.block_count());
            let f = r.footer();
            println!(
                "  footer: version={} flags=0b{:04b} entries_have_seqno={} level={} \
                 index=({}, {}) bloom=({}, {}) meta=({}, {})",
                f.format_version,
                f.flags,
                r.entries_have_seqno(),
                f.level,
                f.index.offset,
                f.index.len,
                f.bloom.offset,
                f.bloom.len,
                f.meta.offset,
                f.meta.len
            );
            let m = r.meta();
            println!(
                "  meta: keys=[{}..{}] seqno=[{}..{}] puts={} deletes={}",
                String::from_utf8_lossy(&m.min_key),
                String::from_utf8_lossy(&m.max_key),
                m.seqno_min,
                m.seqno_max,
                m.counts.puts,
                m.counts.deletes
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("打开 SST 失败: {e}");
            ExitCode::from(1)
        }
    }
}
