//! 一致性校验（DD-094）：只读地检查一个库目录的 10 项不变量。
//!
//! 实现从 `ebony-inspect verify` 抽出来，作为**库函数**供两处复用：
//!
//! - `ebony-inspect verify <dir>`（离线工具，行为与输出格式保持不变）；
//! - `DB::verify()` → C ABI `ebony_verify` / Go `DB.Verify()`（运行期可观测）。
//!
//! # 只读承诺
//!
//! 这里**绝不修改任何文件**：修复是 `--repair` 的事（P2 范围外）。因此可以在
//! 生产库上随时运行（建议先停写，或只在只读打开上跑）。

use crate::io::{IoBackend, OpenOpts};
use crate::lsm::manifest;
use crate::lsm::sst::SstReader;
use crate::lsm::wal;
use crate::lsm::wal::reader::list_wal_files;
use crate::vlog::reader::segment_exists;
use crate::vlog::segment::segment_file_name;
use std::path::Path;

/// 单项检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyCheck {
    /// 检查项名称（与 `ebony-inspect` 的输出逐字一致，绑定层不要改）。
    pub name: &'static str,
    pub ok: bool,
    /// 细节：失败时给出文件/段/块编号，成功时给出规模。
    pub detail: String,
}

/// 校验报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub checks: Vec<VerifyCheck>,
    /// manifest 都无法解析（或库为空）：后续检查没有意义，提前结束。
    pub fatal: bool,
}

impl VerifyReport {
    /// 是否有检查失败（`fatal` 也算失败）。
    pub fn ok(&self) -> bool {
        !self.fatal && self.checks.iter().all(|c| c.ok)
    }
}

struct Report {
    checks: Vec<VerifyCheck>,
    fatal: bool,
}

impl Report {
    fn new() -> Self {
        Report {
            checks: Vec::new(),
            fatal: false,
        }
    }
    fn pass(&mut self, name: &'static str, detail: impl Into<String>) {
        self.checks.push(VerifyCheck {
            name,
            ok: true,
            detail: detail.into(),
        });
    }
    fn fail(&mut self, name: &'static str, detail: impl Into<String>) {
        self.checks.push(VerifyCheck {
            name,
            ok: false,
            detail: detail.into(),
        });
    }
}

/// 校验 `dir`（只读）。
pub fn verify_dir(io: &dyn IoBackend, dir: &Path) -> VerifyReport {
    let mut r = Report::new();

    // 1) manifest 可恢复
    let recovered = match manifest::recover(io, dir) {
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
        r.fatal = true;
        return VerifyReport {
            checks: r.checks,
            fatal: true,
        };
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
    // 9) 逐条 seqno 与 meta.seqno_range 自洽（DD-128）：v2 文件里
    //    `seqno_range` 必须恰好是条目 seqno 的 [min, max]。
    let mut seqno_bad = Vec::new();
    let mut v1_files = 0usize;
    let mut total_entries = 0u64;
    for f in &version.files {
        let p = dir.join(format!("{:08}.sst", f.sst_id));
        if !io.exists(&p) {
            continue;
        }
        match SstReader::open(io, &p) {
            Ok(reader) => {
                total_entries += reader.entry_count();
                // bloom 块 CRC 失败时读侧会降级（不影响正确性），但 verify 必须报出来
                if !reader.bloom_verified() {
                    bloom_bad.push(f.sst_id);
                }
                let mut entry_min = u64::MAX;
                let mut entry_max = 0u64;
                for idx in 0..reader.block_count() {
                    match reader.read_block_entries(idx) {
                        Ok(entries) => {
                            for (_, v) in &entries {
                                entry_min = entry_min.min(v.seqno);
                                entry_max = entry_max.max(v.seqno);
                            }
                        }
                        Err(_) => {
                            block_fail.push((f.sst_id, idx));
                            break;
                        }
                    }
                }
                let meta = reader.meta();
                if reader.entries_have_seqno() {
                    // 空文件（entry_count=0）没有条目可校验，跳过。
                    if entry_min != u64::MAX
                        && (entry_min != meta.seqno_min || entry_max != meta.seqno_max)
                    {
                        seqno_bad.push((
                            f.sst_id,
                            meta.seqno_min,
                            meta.seqno_max,
                            entry_min,
                            entry_max,
                        ));
                    }
                } else {
                    // v1 文件：entry 无逐条 seqno，meta 只做区间合法性检查。
                    v1_files += 1;
                    if meta.seqno_min > meta.seqno_max {
                        seqno_bad.push((f.sst_id, meta.seqno_min, meta.seqno_max, 0, 0));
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

    // 9) seqno 区间自洽（v2 逐条 seqno；v1 文件按文件级虚拟 seqno 兼容读取）
    if seqno_bad.is_empty() {
        r.pass(
            "SST seqno 区间自洽",
            if v1_files == 0 {
                "全部 v2 文件：seqno_range = [min(entry), max(entry)]".to_string()
            } else {
                format!("v2 逐条校验通过，另有 {v1_files} 个 v1 文件（文件级虚拟 seqno）")
            },
        );
    } else {
        r.fail(
            "SST seqno 区间自洽",
            format!("(sst, meta_min, meta_max, entry_min, entry_max) = {seqno_bad:?}"),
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
        if !segment_exists(io, dir, s.seg_id) {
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
    match list_wal_files(io, dir) {
        Ok(files) => {
            let mut bad = Vec::new();
            for log in &files {
                match wal::replay(io, dir, *log, None) {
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

    VerifyReport {
        checks: r.checks,
        fatal: false,
    }
}
