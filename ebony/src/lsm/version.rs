//! `Version`：某一时刻的全部 SST 文件 + seqno + WAL 起点（04 篇 §2）。
//!
//! P1 只用到 **L0**；P2 会加入 `levels: Vec<Level>`、run 与 `compact_pointer`。
//! 为避免届时大改，本结构从第一天起就按"文件带 level 字段、按层过滤"的方式组织。
//!
//! # DD-015 的硬约束
//!
//! [`Version::l0_sorted`] 必须返回 **按 `seqno_max` 降序**（新文件在前）的 L0 列表。
//! 这是"SST 里没有 seqno、靠遍历顺序判定新鲜度"的前提（07 篇 R1/R2）。

use std::collections::{BTreeMap, BTreeSet};

use crate::types::version_edit::{FileMeta, SegmentMeta, VersionEdit};

/// 一个不可变版本快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Version {
    /// 全部 SST 文件（含 level 字段；P1 全是 0）。
    pub files: Vec<FileMeta>,
    /// 全部 vLog 段（P3 使用；P1 为空）。
    pub segments: Vec<SegmentMeta>,
    /// 段间引用表：`seg_id -> 本段 entry 引用到的其它段号`（升序去重）。
    ///
    /// GC 的 pin 依据：出现在任意值里的段**不可回收**。来自 `SegmentRefs` edit，
    /// 与段的 `committed_len` 同一次 commit 落盘，因此崩溃恢复后 pin 不会丢。
    pub seg_refs: BTreeMap<u32, Vec<u32>>,
    /// 已持久化的最大 seqno。
    pub seqno: u64,
    /// WAL 重放起点（该号及之后的 WAL 需要重放）。
    pub log_number: u64,
    /// 下一个可用的 SST id。
    pub next_sst_id: u64,
    /// 每层上次 compaction 的右端点（`compact_pointer`，04 篇 §4 的公平轮转）。
    pub compact_pointers: Vec<Vec<u8>>,
    /// **读路径预排序索引**（M2，见 docs/plans/2026-12-09-extreme-perf-plan.md）：
    /// `by_level[l]` 是 `files` 的下标序列 —— L0 按新→旧（seqno_max 降序），
    /// L1+ 按 `smallest_key` 升序。由 `apply` 在文件集变化时自动重建，
    /// **点查只读不建**：旧实现每次 `get` 对每层 filter+collect+sort 再克隆
    /// `FileMeta`，未命中读里占了 ~28%（perf 实测，见计划 M2）。
    by_level: Vec<Vec<usize>>,
}

impl Version {
    pub fn new() -> Self {
        Version {
            files: Vec::new(),
            segments: Vec::new(),
            seg_refs: BTreeMap::new(),
            seqno: 0,
            log_number: 0,
            next_sst_id: 1,
            compact_pointers: Vec::new(),
            by_level: Vec::new(),
        }
    }

    /// 应用一条 manifest edit。
    ///
    /// 对同一 edit 重复应用是**幂等**的（Add 已存在则覆盖、Del 不存在则忽略），
    /// 这让"崩溃后重复回放"不会破坏状态。
    pub fn apply(&mut self, e: &VersionEdit) {
        match e {
            VersionEdit::SetSeqno(s) => {
                self.seqno = self.seqno.max(*s);
            }
            VersionEdit::AddFile(m) => {
                match self.files.iter_mut().find(|f| f.sst_id == m.sst_id) {
                    Some(slot) => *slot = m.clone(),
                    None => self.files.push(m.clone()),
                }
                self.next_sst_id = self.next_sst_id.max(m.sst_id + 1);
            }
            VersionEdit::DelFile { sst_id, .. } => {
                self.files.retain(|f| f.sst_id != *sst_id);
            }
            VersionEdit::AddSegment(s) => {
                match self.segments.iter_mut().find(|x| x.seg_id == s.seg_id) {
                    Some(slot) => *slot = *s,
                    None => self.segments.push(*s),
                }
            }
            VersionEdit::UpdateSegment {
                seg_id,
                committed_len,
                discardable_bytes,
            } => {
                if let Some(s) = self.segments.iter_mut().find(|x| x.seg_id == *seg_id) {
                    s.committed_len = *committed_len;
                    s.discardable_bytes = *discardable_bytes;
                }
            }
            VersionEdit::DropSegment(seg_id) => {
                self.segments.retain(|s| s.seg_id != *seg_id);
                self.seg_refs.remove(seg_id);
                // 被删段不该还被别人引用（GC 选段已排除 in-degree>0）；这里防御性清掉
                // 指向它的边，避免恢复出"指向不存在段"的悬空 pin。
                for v in self.seg_refs.values_mut() {
                    v.retain(|t| t != seg_id);
                }
                self.seg_refs.retain(|_, v| !v.is_empty());
            }
            VersionEdit::SegmentRefs { seg_id, refs } => {
                let mut norm = refs.clone();
                norm.sort_unstable();
                norm.dedup();
                if norm.is_empty() {
                    self.seg_refs.remove(seg_id);
                } else {
                    self.seg_refs.insert(*seg_id, norm);
                }
            }
            VersionEdit::SetLogNumber(n) => {
                self.log_number = self.log_number.max(*n);
            }
            VersionEdit::CompactionProgress(p) => {
                // 只持久化"轮转指针"（右端点）；已完成字节数仅用于诊断。
                let idx = p.level as usize;
                if self.compact_pointers.len() <= idx {
                    self.compact_pointers.resize(idx + 1, Vec::new());
                }
                self.compact_pointers[idx] = p.end_key.clone();
            }
            VersionEdit::SnapshotMarker { .. } => {}
        }
        // M2：文件集变了就重建读路径索引（见 docs/plans/2026-12-09-extreme-perf-plan.md）。
        // 版本在两次 edit 之间不可变，所有点查共享同一份；
        // 段编辑（Add/Update/DropSegment）不动 files，跳过重建。
        if matches!(e, VersionEdit::AddFile(_) | VersionEdit::DelFile { .. }) {
            self.rebuild_read_index();
        }
    }

    /// 重建 [`Self::by_level`]。排序口径与 `l0_sorted`/`files_at_level` 完全一致：
    /// L0 按 `seqno_max` 降序（同号则 `sst_id` 降序，DD-015 R2 新文件优先），
    /// L1+ 按 `smallest_key` 升序。
    fn rebuild_read_index(&mut self) {
        let max_level = self.files.iter().map(|f| f.level).max().unwrap_or(0) as usize;
        let mut by_level: Vec<Vec<usize>> = vec![Vec::new(); max_level + 1];
        for (i, f) in self.files.iter().enumerate() {
            by_level[f.level as usize].push(i);
        }
        if let Some(l0) = by_level.first_mut() {
            let files = &self.files;
            l0.sort_by(|&a, &b| {
                files[b]
                    .seqno_max
                    .cmp(&files[a].seqno_max)
                    .then(files[b].sst_id.cmp(&files[a].sst_id))
            });
        }
        for level_files in by_level.iter_mut().skip(1) {
            let files = &self.files;
            level_files.sort_by(|&a, &b| files[a].smallest_key.cmp(&files[b].smallest_key));
        }
        self.by_level = by_level;
    }

    /// 读路径专用：该层文件的预排序下标（零分配、零排序）。
    /// L0 新文件在前；L1+ 按 `smallest_key` 升序。
    pub fn level_idx(&self, level: u8) -> &[usize] {
        match self.by_level.get(level as usize) {
            Some(v) => v.as_slice(),
            None => &[],
        }
    }

    /// 读路径专用：按下标取文件元数据（配合 [`Self::level_idx`]）。
    pub fn file_at(&self, idx: usize) -> &FileMeta {
        &self.files[idx]
    }

    /// 该层的文件（按 `smallest_key` 升序）。
    pub fn files_at_level(&self, level: u8) -> Vec<&FileMeta> {
        let mut v: Vec<&FileMeta> = self.files.iter().filter(|f| f.level == level).collect();
        v.sort_by(|a, b| a.smallest_key.cmp(&b.smallest_key));
        v
    }

    /// L0 文件：**按 `seqno_max` 降序**（DD-015 R2：新文件在前）。
    pub fn l0_sorted(&self) -> Vec<&FileMeta> {
        let mut v: Vec<&FileMeta> = self.files.iter().filter(|f| f.level == 0).collect();
        // seqno_max 降序；相同则 sst_id 降序（后写的更新）。
        v.sort_by(|a, b| {
            b.seqno_max
                .cmp(&a.seqno_max)
                .then_with(|| b.sst_id.cmp(&a.sst_id))
        });
        v
    }

    /// 某层的总字节数。
    pub fn level_bytes(&self, level: u8) -> u64 {
        self.files
            .iter()
            .filter(|f| f.level == level)
            .map(|f| f.file_size)
            .sum()
    }

    /// 某层的文件数。
    pub fn level_file_count(&self, level: u8) -> usize {
        self.files.iter().filter(|f| f.level == level).count()
    }

    /// 现有文件占用的最大层号（空库为 0）。
    pub fn max_level(&self) -> u8 {
        self.files.iter().map(|f| f.level).max().unwrap_or(0)
    }

    /// 某层的 `compact_pointer`（空表示从头开始）。
    pub fn compact_pointer(&self, level: u8) -> &[u8] {
        self.compact_pointers
            .get(level as usize)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.file_size).sum()
    }

    pub fn l0_count(&self) -> usize {
        self.files.iter().filter(|f| f.level == 0).count()
    }

    pub fn file(&self, sst_id: u64) -> Option<&FileMeta> {
        self.files.iter().find(|f| f.sst_id == sst_id)
    }

    /// 被 pin 的段集合：in-degree > 0（至少被某个段的 entry 引用一次）。
    ///
    /// GC 选段必须排除这些段——删掉目标段会让引用方读到悬空偏移。
    pub fn pinned_segments(&self) -> BTreeSet<u32> {
        let mut set = BTreeSet::new();
        for refs in self.seg_refs.values() {
            for r in refs {
                set.insert(*r);
            }
        }
        set
    }

    /// 段 `seg_id` 的 out-refs（升序去重）；`None` 表示该段没有跨段引用。
    pub fn segment_out_refs(&self, seg_id: u32) -> Option<&[u32]> {
        self.seg_refs.get(&seg_id).map(|v| v.as_slice())
    }

    /// 当前状态对应的"全量快照 edit 序列"（写 manifest 快照用）。
    pub fn snapshot_edits(&self) -> Vec<VersionEdit> {
        let mut out = Vec::with_capacity(self.files.len() + self.segments.len() + 2);
        out.push(VersionEdit::SetSeqno(self.seqno));
        out.push(VersionEdit::SetLogNumber(self.log_number));
        for f in &self.files {
            out.push(VersionEdit::AddFile(f.clone()));
        }
        for s in &self.segments {
            out.push(VersionEdit::AddSegment(*s));
        }
        for (seg_id, refs) in &self.seg_refs {
            if !refs.is_empty() {
                out.push(VersionEdit::SegmentRefs {
                    seg_id: *seg_id,
                    refs: refs.clone(),
                });
            }
        }
        for (level, end_key) in self.compact_pointers.iter().enumerate() {
            if !end_key.is_empty() {
                out.push(VersionEdit::CompactionProgress(
                    crate::types::version_edit::CompactionProgress {
                        level: level as u8,
                        start_key: Vec::new(),
                        end_key: end_key.clone(),
                        done_bytes: 0,
                    },
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod read_index_tests {
    use super::*;

    fn meta(sst_id: u64, level: u8, seqno_max: u64, smallest: &str) -> FileMeta {
        FileMeta {
            sst_id,
            file_size: 1024,
            level,
            flags: 0,
            smallest_key: smallest.as_bytes().to_vec(),
            largest_key: smallest.as_bytes().to_vec(),
            seqno_min: 1,
            seqno_max,
            entry_count: 10,
            deleted_count: 0,
            vlog_live_bytes: 0,
        }
    }

    /// **牙齿**：预排序索引的顺序必须与旧实现（`l0_sorted`/`files_at_level`
    /// 逐次 filter+sort）完全一致。任何一侧的排序口径漂移都会让本测试变红。
    #[test]
    fn level_idx_matches_legacy_order() {
        let mut v = Version::new();
        // L0：3 个文件，seqno 乱序写入
        for (id, seq) in [(5u64, 30u64), (2, 90), (9, 60)] {
            v.apply(&VersionEdit::AddFile(meta(id, 0, seq, "k")));
        }
        // L2：3 个文件，smallest_key 乱序写入
        for (id, k) in [(11u64, "m"), (12, "a"), (13, "z")] {
            v.apply(&VersionEdit::AddFile(meta(id, 2, 1, k)));
        }
        // L5：1 个文件（稀疏层也要覆盖）
        v.apply(&VersionEdit::AddFile(meta(20, 5, 1, "b")));

        // L0：期望 seqno_max 降序（同号 sst_id 降序）
        let legacy_l0: Vec<u64> = v.l0_sorted().iter().map(|f| f.sst_id).collect();
        let idx_l0: Vec<u64> = v
            .level_idx(0)
            .iter()
            .map(|&i| v.file_at(i).sst_id)
            .collect();
        assert_eq!(legacy_l0, idx_l0, "L0 索引序与旧口径不一致");
        assert_eq!(idx_l0, vec![2, 9, 5], "L0 应按 seqno_max 降序");

        // L2：期望 smallest_key 升序
        let legacy_l2: Vec<u64> = v.files_at_level(2).iter().map(|f| f.sst_id).collect();
        let idx_l2: Vec<u64> = v
            .level_idx(2)
            .iter()
            .map(|&i| v.file_at(i).sst_id)
            .collect();
        assert_eq!(legacy_l2, idx_l2, "L2 索引序与旧口径不一致");
        assert_eq!(idx_l2, vec![12, 11, 13], "L2 应按 smallest_key 升序");

        // L5：单文件
        assert_eq!(
            v.level_idx(5)
                .iter()
                .map(|&i| v.file_at(i).sst_id)
                .collect::<Vec<_>>(),
            vec![20]
        );

        // 删掉一个 L0 文件后索引必须同步
        v.apply(&VersionEdit::DelFile {
            level: 0,
            sst_id: 9,
        });
        assert_eq!(
            v.level_idx(0)
                .iter()
                .map(|&i| v.file_at(i).sst_id)
                .collect::<Vec<_>>(),
            vec![2, 5],
            "DelFile 后索引未同步"
        );
    }

    /// 空层与越界层的索引必须返回空切片而不是 panic。
    #[test]
    fn level_idx_empty_for_missing_levels() {
        let mut v = Version::new();
        v.apply(&VersionEdit::AddFile(meta(1, 0, 1, "k")));
        assert!(v.level_idx(0).len() == 1);
        assert!(v.level_idx(1).is_empty(), "未配置的层应为空");
        assert!(v.level_idx(99).is_empty(), "越界层应为空而不是 panic");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::version_edit::SegmentState;

    fn meta(id: u64, level: u8, seq_max: u64, key: &str) -> FileMeta {
        FileMeta {
            sst_id: id,
            file_size: 1024,
            level,
            flags: 0,
            smallest_key: key.as_bytes().to_vec(),
            largest_key: key.as_bytes().to_vec(),
            seqno_min: 1,
            seqno_max: seq_max,
            entry_count: 10,
            deleted_count: 0,
            vlog_live_bytes: 0,
        }
    }

    #[test]
    fn apply_add_del_and_seqno() {
        let mut v = Version::new();
        v.apply(&VersionEdit::SetSeqno(10));
        v.apply(&VersionEdit::AddFile(meta(1, 0, 5, "a")));
        v.apply(&VersionEdit::AddFile(meta(2, 0, 9, "b")));
        assert_eq!(v.files.len(), 2);
        assert_eq!(v.seqno, 10);
        assert_eq!(v.next_sst_id, 3);

        v.apply(&VersionEdit::DelFile {
            level: 0,
            sst_id: 1,
        });
        assert_eq!(v.files.len(), 1);
        assert_eq!(v.total_bytes(), 1024);
    }

    #[test]
    fn apply_is_idempotent() {
        let e = VersionEdit::AddFile(meta(1, 0, 5, "a"));
        let mut a = Version::new();
        a.apply(&e);
        a.apply(&e);
        assert_eq!(a.files.len(), 1, "重复 AddFile 不应产生重复条目");

        let d = VersionEdit::DelFile {
            level: 0,
            sst_id: 99,
        };
        a.apply(&d); // 删除不存在的文件不应 panic
        assert_eq!(a.files.len(), 1);
    }

    #[test]
    fn l0_sorted_is_newest_first() {
        let mut v = Version::new();
        v.apply(&VersionEdit::AddFile(meta(1, 0, 5, "a")));
        v.apply(&VersionEdit::AddFile(meta(2, 0, 20, "b")));
        v.apply(&VersionEdit::AddFile(meta(3, 0, 12, "c")));
        let ids: Vec<u64> = v.l0_sorted().iter().map(|f| f.sst_id).collect();
        assert_eq!(ids, vec![2, 3, 1], "必须按 seqno_max 降序（新文件在前）");
    }

    #[test]
    fn levels_filtered_and_sorted() {
        let mut v = Version::new();
        v.apply(&VersionEdit::AddFile(meta(1, 1, 5, "c")));
        v.apply(&VersionEdit::AddFile(meta(2, 1, 6, "a")));
        v.apply(&VersionEdit::AddFile(meta(3, 0, 7, "z")));
        let keys: Vec<Vec<u8>> = v
            .files_at_level(1)
            .iter()
            .map(|f| f.smallest_key.clone())
            .collect();
        assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
        assert_eq!(v.l0_count(), 1);
    }

    #[test]
    fn log_number_is_monotonic() {
        let mut v = Version::new();
        v.apply(&VersionEdit::SetLogNumber(5));
        v.apply(&VersionEdit::SetLogNumber(3));
        assert_eq!(v.log_number, 5, "不应回退");
    }

    #[test]
    fn segments_apply() {
        let mut v = Version::new();
        let s = SegmentMeta {
            seg_id: 1,
            committed_len: 100,
            total_bytes: 200,
            discardable_bytes: 10,
            live_bytes: 90,
            state: SegmentState::Sealed,
            vlog_format: 0,
        };
        v.apply(&VersionEdit::AddSegment(s));
        assert_eq!(v.segments.len(), 1);
        v.apply(&VersionEdit::UpdateSegment {
            seg_id: 1,
            committed_len: 150,
            discardable_bytes: 20,
        });
        assert_eq!(v.segments[0].committed_len, 150);
        v.apply(&VersionEdit::DropSegment(1));
        assert!(v.segments.is_empty());
    }

    #[test]
    fn snapshot_edits_reproduce_state() {
        let mut v = Version::new();
        v.apply(&VersionEdit::SetSeqno(42));
        v.apply(&VersionEdit::SetLogNumber(7));
        v.apply(&VersionEdit::AddFile(meta(1, 0, 5, "a")));
        v.apply(&VersionEdit::AddFile(meta(2, 1, 9, "b")));

        let mut rebuilt = Version::new();
        for e in v.snapshot_edits() {
            rebuilt.apply(&e);
        }
        assert_eq!(rebuilt, v, "快照 edit 序列必须能完整重建版本");
    }
}
