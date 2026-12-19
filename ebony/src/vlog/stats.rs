//! vLog 的 live / discardable 计量（05 篇 §5、DD-009）。
//!
//! # 口径（DD-009）
//!
//! - `total(seg)` = 该段的 `committed_len`（已提交字节，不含未提交尾部）；
//! - `discardable(seg)` = 段内**已确认无人引用**的字节数（保守估计，宁少勿多）；
//! - `live(seg)` = `total - discardable`。
//!
//! 「保守」的方向很重要：`discardable` 少估只会让 GC 少回收（浪费空间），
//! 多估会把还活着的 value 当垃圾清掉（**丢数据**）。因此这里只在两种情况下增加
//! `discardable`：
//!
//! 1. 某 key 被覆盖/删除，旧 ref 失效（由写路径上报旧 ref 的字节数）；
//! 2. GC 确认整段无存活 entry（整段计入垃圾）。
//!
//! # 为什么不做精确的 per-offset bitmap
//!
//! 精确追踪需要"每写入一个 ref 就在 bitmap 上打点"，等于给写路径加一次索引维护。
//! v1 用"段级累计 + GC 时逐条探测"（05 篇 §6.2 的按需扫描），P4 再考虑
//! compaction 顺手维护 per-seg live bitmap。

use std::collections::HashMap;

/// 段级计量。
#[derive(Debug, Clone, Default)]
pub struct VlogStats {
    /// seg_id → 已提交字节数。
    total: HashMap<u32, u64>,
    /// seg_id → 已确认垃圾字节数。
    discardable: HashMap<u32, u64>,
}

impl VlogStats {
    pub fn new() -> Self {
        VlogStats::default()
    }

    /// 记录/更新某段的总字节（来自 manifest 的 `committed_len`）。
    pub fn set_total(&mut self, seg_id: u32, total: u64) {
        self.total.insert(seg_id, total);
        // 垃圾数不应超过总数
        if let Some(d) = self.discardable.get_mut(&seg_id) {
            *d = (*d).min(total);
        }
    }

    /// 上报一段垃圾（覆盖写/删除导致的失效字节）。
    ///
    /// **I4 要求 `live + discardable ≤ total`**，所以段的 `total` 还未知时
    /// （`set_total` 尚未被调用）**必须忽略**这次上报：否则 discardable 会凭空
    /// 超过 total，`live_bytes` 被夹成 0、垃圾率算成"整段可回收"，GC 就可能把
    /// 活数据当垃圾清掉。方向永远是"宁少勿多"——少记垃圾只浪费空间。
    pub fn add_discardable(&mut self, seg_id: u32, bytes: u64) {
        let Some(total) = self.total.get(&seg_id).copied() else {
            return;
        };
        let e = self.discardable.entry(seg_id).or_insert(0);
        *e = (*e).saturating_add(bytes).min(total);
    }

    /// 直接设置某段的垃圾字节（GC 探测后得到的精确值）。
    ///
    /// 写路径的累计是**保守估计**（只在 memtable 里能查到旧 ref 时才累加），
    /// GC 逐条探测后可以拿到精确值，用它校正。
    pub fn set_discardable(&mut self, seg_id: u32, bytes: u64) {
        // 同 `add_discardable`：total 未知时不能写入，否则违反 I4
        let Some(total) = self.total.get(&seg_id).copied() else {
            return;
        };
        self.discardable.insert(seg_id, bytes.min(total));
    }

    /// 整段判死（GC 完成或段文件已被删除）。
    pub fn mark_dead(&mut self, seg_id: u32) {
        let total = self.total.get(&seg_id).copied().unwrap_or(0);
        self.discardable.insert(seg_id, total);
    }

    /// 移除段的全部记录（段文件已 unlink）。
    pub fn forget(&mut self, seg_id: u32) {
        self.total.remove(&seg_id);
        self.discardable.remove(&seg_id);
    }

    pub fn total_bytes(&self, seg_id: u32) -> u64 {
        self.total.get(&seg_id).copied().unwrap_or(0)
    }

    pub fn discardable_bytes(&self, seg_id: u32) -> u64 {
        self.discardable.get(&seg_id).copied().unwrap_or(0)
    }

    pub fn live_bytes(&self, seg_id: u32) -> u64 {
        self.total_bytes(seg_id)
            .saturating_sub(self.discardable_bytes(seg_id))
    }

    /// 单段垃圾率（0.0~1.0）。
    pub fn garbage_ratio(&self, seg_id: u32) -> f64 {
        let total = self.total_bytes(seg_id);
        if total == 0 {
            0.0
        } else {
            self.discardable_bytes(seg_id) as f64 / total as f64
        }
    }

    /// 全局垃圾字节数。
    /// 所有已登记段的 id（升序）。GC 的探测兜底按它挑最老的段。
    pub fn segment_ids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .total
            .iter()
            .filter(|(_, &t)| t > 0)
            .map(|(&id, _)| id)
            .collect();
        v.sort_unstable();
        v
    }

    pub fn global_discardable(&self) -> u64 {
        self.discardable.values().sum()
    }

    /// 全局总字节数。
    pub fn global_total(&self) -> u64 {
        self.total.values().sum()
    }

    pub fn global_live(&self) -> u64 {
        self.global_total()
            .saturating_sub(self.global_discardable())
    }

    pub fn global_garbage_ratio(&self) -> f64 {
        let t = self.global_total();
        if t == 0 {
            0.0
        } else {
            self.global_discardable() as f64 / t as f64
        }
    }

    /// 选 GC 候选：垃圾率最高、且超过阈值的段。
    ///
    /// - `exclude` 里的 seg_id（通常是 Active 段）不参与；
    /// - 全局垃圾量不足 `min_bytes` 时返回 `None`（05 篇 §6.1 的触发条件）。
    pub fn select_candidate(
        &self,
        threshold_ratio: f64,
        min_bytes: u64,
        exclude: &[u32],
    ) -> Option<u32> {
        if self.global_discardable() < min_bytes {
            return None;
        }
        self.total
            .keys()
            .filter(|id| !exclude.contains(id))
            .filter(|id| self.garbage_ratio(**id) >= threshold_ratio)
            .max_by(|a, b| {
                self.garbage_ratio(**a)
                    .partial_cmp(&self.garbage_ratio(**b))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    // 垃圾率相同则选 seg_id 小的，保证确定性
                    .then_with(|| b.cmp(a))
            })
            .copied()
    }

    /// 从 manifest 的段元数据重建计量。
    pub fn rebuild(metas: &[crate::types::version_edit::SegmentMeta]) -> Self {
        let mut s = VlogStats::new();
        for m in metas {
            s.set_total(m.seg_id, m.committed_len);
            if m.discardable_bytes > 0 {
                s.add_discardable(m.seg_id, m.discardable_bytes);
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats_with(segs: &[(u32, u64, u64)]) -> VlogStats {
        let mut s = VlogStats::new();
        for (id, total, garbage) in segs {
            s.set_total(*id, *total);
            if *garbage > 0 {
                s.add_discardable(*id, *garbage);
            }
        }
        s
    }

    #[test]
    fn live_and_ratio() {
        let s = stats_with(&[(1, 1000, 250)]);
        assert_eq!(s.total_bytes(1), 1000);
        assert_eq!(s.discardable_bytes(1), 250);
        assert_eq!(s.live_bytes(1), 750);
        assert!((s.garbage_ratio(1) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn discardable_cannot_exceed_total() {
        let mut s = stats_with(&[(1, 100, 0)]);
        s.add_discardable(1, 500);
        assert_eq!(s.discardable_bytes(1), 100, "垃圾数必须被总字节封顶");
        assert_eq!(s.live_bytes(1), 0);
    }

    #[test]
    fn mark_dead_makes_whole_segment_garbage() {
        let mut s = stats_with(&[(1, 1000, 100)]);
        s.mark_dead(1);
        assert_eq!(s.discardable_bytes(1), 1000);
        assert_eq!(s.live_bytes(1), 0);
    }

    #[test]
    fn global_aggregates() {
        let s = stats_with(&[(1, 1000, 500), (2, 1000, 0)]);
        assert_eq!(s.global_total(), 2000);
        assert_eq!(s.global_discardable(), 500);
        assert_eq!(s.global_live(), 1500);
        assert!((s.global_garbage_ratio() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn selection_respects_threshold_and_min_bytes() {
        // 全局垃圾 600 < min 1000 → 不选
        let s = stats_with(&[(1, 1000, 600)]);
        assert_eq!(s.select_candidate(0.2, 1000, &[]), None);
        // 放宽 min → 选中
        assert_eq!(s.select_candidate(0.2, 500, &[]), Some(1));
        // 垃圾率不足阈值 → 不选
        assert_eq!(s.select_candidate(0.9, 500, &[]), None);
    }

    #[test]
    fn selection_prefers_highest_ratio_and_excludes_active() {
        let s = stats_with(&[(1, 1000, 300), (2, 1000, 900), (3, 1000, 950)]);
        // 3 的垃圾率最高，但被排除（Active）
        assert_eq!(s.select_candidate(0.2, 100, &[3]), Some(2));
        // 不排除时选 3
        assert_eq!(s.select_candidate(0.2, 100, &[]), Some(3));
    }

    #[test]
    fn rebuild_from_manifest_metas() {
        use crate::types::version_edit::{SegmentMeta, SegmentState};
        let metas = vec![
            SegmentMeta {
                seg_id: 1,
                committed_len: 1000,
                total_bytes: 1000,
                discardable_bytes: 400,
                live_bytes: 600,
                state: SegmentState::Sealed,
                vlog_format: 0,
            },
            SegmentMeta {
                seg_id: 2,
                committed_len: 500,
                total_bytes: 500,
                discardable_bytes: 0,
                live_bytes: 500,
                state: SegmentState::Active,
                vlog_format: 0,
            },
        ];
        let s = VlogStats::rebuild(&metas);
        assert_eq!(s.total_bytes(1), 1000);
        assert_eq!(s.discardable_bytes(1), 400);
        assert_eq!(s.total_bytes(2), 500);
        assert_eq!(s.global_discardable(), 400);
    }
}
