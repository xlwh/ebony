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
use ebony::lsm::wal;
use ebony::lsm::wal::reader::list_wal_files;
use ebony::vlog::reader::{list_segments, segment_exists};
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

struct Report {
    checks: Vec<(String, bool, String)>,
}

impl Report {
    fn new() -> Self {
        Report { checks: Vec::new() }
    }
    fn pass(&mut self, name: &str, detail: impl Into<String>) {
        self.checks.push((name.to_string(), true, detail.into()));
    }
    fn fail(&mut self, name: &str, detail: impl Into<String>) {
        self.checks.push((name.to_string(), false, detail.into()));
    }
    fn ok(&self) -> bool {
        self.checks.iter().all(|(_, ok, _)| *ok)
    }
    fn print(&self) {
        for (name, ok, detail) in &self.checks {
            let mark = if *ok { "PASS" } else { "FAIL" };
            if detail.is_empty() {
                println!("[{mark}] {name}");
            } else {
                println!("[{mark}] {name}：{detail}");
            }
        }
        let failed = self.checks.iter().filter(|(_, ok, _)| !ok).count();
        println!(
            "\n共 {} 项检查，{} 项通过，{} 项失败",
            self.checks.len(),
            self.checks.len() - failed,
            failed
        );
    }
}

fn run_verify(dir: &Path) -> ExitCode {
    let io: SyncIo = SyncIo::new();
    let mut r = Report::new();

    // 1) manifest 可恢复
    let recovered = match manifest::recover(&io, dir) {
        Ok(Some(rec)) => {
            r.pass(
                "manifest 可解析",
                format!("代数 {}，有效长度 {}", rec.number, rec.valid_end),
            );
            if rec.had_tail_error {
                r.fail("manifest 尾部", "存在无法解析的尾部（需截断）");
            } else {
                r.pass("manifest 尾部", "完整");
            }
            Some(rec)
        }
        Ok(None) => {
            r.pass("manifest 可解析", "无 manifest（空库或已被清理）");
            None
        }
        Err(e) => {
            r.fail("manifest 可解析", e.to_string());
            None
        }
    };

    let Some(rec) = recovered else {
        r.print();
        return ExitCode::from(1);
    };
    let version = &rec.version;

    // 2) 引用的 SST 都存在
    let mut missing_sst = Vec::new();
    for f in &version.files {
        let p = dir.join(format!("{:08}.sst", f.sst_id));
        if !io.exists(&p) {
            missing_sst.push(f.sst_id);
        }
    }
    if missing_sst.is_empty() {
        r.pass("SST 文件齐全", format!("{} 个文件", version.files.len()));
    } else {
        r.fail("SST 文件齐全", format!("缺失 {missing_sst:?}"));
    }

    // 3) 每个 SST 可打开（footer/index CRC）
    // 4) 每个 SST 的所有 block 可读（逐块 CRC）
    let mut open_fail = Vec::new();
    let mut block_fail = Vec::new();
    let mut bloom_bad = Vec::new();
    let mut total_entries = 0u64;
    for f in &version.files {
        let p = dir.join(format!("{:08}.sst", f.sst_id));
        if !io.exists(&p) {
            continue;
        }
        match SstReader::open(&io, &p) {
            Ok(reader) => {
                total_entries += reader.entry_count();
                // bloom 块 CRC 失败时读侧会降级（不影响正确性），但 verify 必须报出来
                if !reader.bloom_verified() {
                    bloom_bad.push(f.sst_id);
                }
                for idx in 0..reader.block_count() {
                    if reader.read_block_entries(idx).is_err() {
                        block_fail.push((f.sst_id, idx));
                        break;
                    }
                }
            }
            Err(e) => open_fail.push((f.sst_id, e.to_string())),
        }
    }
    if open_fail.is_empty() {
        r.pass(
            "SST 可打开",
            format!("{} 个，共 {total_entries} 条", version.files.len()),
        );
    } else {
        r.fail("SST 可打开", format!("{open_fail:?}"));
    }
    if block_fail.is_empty() {
        r.pass("SST block 可读", "全部 block CRC 通过");
    } else {
        r.fail("SST block 可读", format!("损坏 {block_fail:?}"));
    }
    // bloom 块 CRC（DD-057）：损坏不影响正确性（已降级），但会丢性能，必须可见
    if bloom_bad.is_empty() {
        r.pass("SST bloom 完整", "全部 bloom 块 CRC 通过");
    } else {
        r.fail(
            "SST bloom 完整",
            format!("bloom 损坏（已降级为可能存在，性能受损）{bloom_bad:?}"),
        );
    }

    // 5) 同层 key 区间不重叠（L0 允许重叠，L1+ 不允许）
    let mut overlaps = Vec::new();
    for level in 1..=version.max_level() {
        let files = version.files_at_level(level);
        for w in files.windows(2) {
            if w[0].largest_key >= w[1].smallest_key {
                overlaps.push((level, w[0].sst_id, w[1].sst_id));
            }
        }
    }
    if overlaps.is_empty() {
        r.pass("层内区间不重叠", "L1+ 均有序");
    } else {
        r.fail("层内区间不重叠", format!("重叠 {overlaps:?}"));
    }

    // 6) 引用的 vLog 段存在
    let mut missing_seg = Vec::new();
    for s in &version.segments {
        if !segment_exists(&io, dir, s.seg_id) {
            missing_seg.push(s.seg_id);
        }
    }
    if missing_seg.is_empty() {
        r.pass("vLog 段齐全", format!("{} 个段", version.segments.len()));
    } else {
        r.fail("vLog 段齐全", format!("缺失 {missing_seg:?}"));
    }

    // 7) vLog committed_len <= 文件大小
    let mut bad_len = Vec::new();
    for s in &version.segments {
        let p = dir.join(segment_file_name(s.seg_id));
        if let Ok(f) = io.open(&p, OpenOpts::read_only()) {
            if let Ok(size) = f.size() {
                if s.committed_len > size {
                    bad_len.push((s.seg_id, s.committed_len, size));
                }
            }
        }
    }
    if bad_len.is_empty() {
        r.pass("vLog 长度自洽", "committed_len <= 文件大小");
    } else {
        r.fail(
            "vLog 长度自洽",
            format!("(seg, committed, size) = {bad_len:?}"),
        );
    }

    // 8) WAL 可解析
    match list_wal_files(&io, dir) {
        Ok(files) => {
            let mut bad = Vec::new();
            for log in &files {
                match wal::replay(&io, dir, *log, None) {
                    Ok(res) => {
                        if res.had_tail_error {
                            bad.push((*log, "尾部撕裂".to_string()));
                        }
                    }
                    Err(e) => bad.push((*log, e.to_string())),
                }
            }
            if bad.is_empty() {
                r.pass("WAL 可解析", format!("{} 个文件", files.len()));
            } else {
                r.fail("WAL 可解析", format!("{bad:?}"));
            }
        }
        Err(e) => r.fail("WAL 可解析", e.to_string()),
    }

    // 额外：孤儿文件提示（不算失败）
    let mut orphans = Vec::new();
    if let Ok(names) = io.list_dir(dir) {
        for name in names {
            if let Some(id) = name
                .strip_suffix(".sst")
                .and_then(|s| s.parse::<u64>().ok())
            {
                if version.file(id).is_none() {
                    orphans.push(id);
                }
            }
        }
    }
    if !orphans.is_empty() {
        r.pass(
            "孤儿 SST（信息）",
            format!("{orphans:?} 未被 manifest 引用，下次启动会清理"),
        );
    }

    r.print();
    if r.ok() {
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
                "  footer: version={} level={} index=({}, {}) bloom=({}, {}) meta=({}, {})",
                f.format_version,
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
