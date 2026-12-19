//! vLog 段的命名与状态机（05 篇 §3、01 篇 §5.2）。
//!
//! # 段状态机
//!
//! ```text
//! Active ──写满/手动──> Sealed ──GC 选中──> GcSource ──ref 回写完成──> PendingDrop ──manifest commit──> Dead
//!    │                    │                    │                          │
//!    └── 仍可读 ──────────┴────────────────────┴──────────────────────────┘
//! ```
//!
//! 关键约束（05 篇 §3）：
//!
//! - **`Active` 不参与 GC 候选**（它还在被追加）；
//! - `GcSource` 期间旧段**必须仍可读**（读侧可能还持有旧 ref）；
//! - 进入 `PendingDrop` 后**不能再被新 ref 引用**，但要等 manifest 提交才能 unlink
//!   （否则崩溃后 manifest 还指着它，会变成"引用了不存在的段"）；
//! - `Dead` 表示可以复用 `seg_id`。
//!
//! 段的元数据**只存在 manifest 里**（01 篇 §5.2），文件本身没有 header，
//! 因此段文件损坏只影响其内部 entry，不影响库的元数据。

use crate::types::version_edit::{SegmentMeta, SegmentState};

/// 段文件后缀。
pub const SEGMENT_SUFFIX: &str = ".vlog";

/// `%08u32.vlog`。
pub fn segment_file_name(seg_id: u32) -> String {
    format!("{seg_id:08}{SEGMENT_SUFFIX}")
}

/// 从文件名解析 `seg_id`。
pub fn parse_segment_file_name(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(SEGMENT_SUFFIX)?;
    if stem.len() != 8 {
        return None;
    }
    stem.parse::<u32>().ok()
}

/// 段的"可读性"与"可复用性"判定，集中在一处，避免各处散落 `match state`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentPolicy;

impl SegmentPolicy {
    /// 读路径是否可以打开这个段。
    pub fn is_readable(state: SegmentState) -> bool {
        state.is_readable()
    }

    /// 是否允许写入新的 entry（只有 Active）。
    pub fn is_writable(state: SegmentState) -> bool {
        state == SegmentState::Active
    }

    /// 是否可以进入 GC 候选（Active 除外）。
    pub fn is_gc_candidate(state: SegmentState) -> bool {
        matches!(state, SegmentState::Sealed | SegmentState::GcSource)
    }

    /// 是否可以 unlink（必须已过 manifest commit）。
    pub fn is_deletable(state: SegmentState) -> bool {
        matches!(state, SegmentState::PendingDrop | SegmentState::Dead)
    }

    /// 是否可以把 `seg_id` 分配给新段。
    pub fn can_reuse_id(state: SegmentState) -> bool {
        state == SegmentState::Dead
    }
}

/// 段的聚合视图（便于统计与断言）。
#[derive(Debug, Clone, Default)]
pub struct SegmentSummary {
    pub total_segments: usize,
    pub active: usize,
    pub total_bytes: u64,
    pub live_bytes: u64,
    pub discardable_bytes: u64,
    pub committed_bytes: u64,
}

impl SegmentSummary {
    pub fn from_metas(metas: &[SegmentMeta]) -> Self {
        let mut s = SegmentSummary::default();
        for m in metas {
            s.total_segments += 1;
            if m.state == SegmentState::Active {
                s.active += 1;
            }
            s.total_bytes += m.total_bytes;
            s.live_bytes += m.live_bytes;
            s.discardable_bytes += m.discardable_bytes;
            s.committed_bytes += m.committed_len;
        }
        s
    }

    /// 全局垃圾率（0.0~1.0）。总字节为 0 时返回 0。
    pub fn garbage_ratio(&self) -> f64 {
        if self.total_bytes == 0 {
            0.0
        } else {
            self.discardable_bytes as f64 / self.total_bytes as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_roundtrip() {
        // 段号是 8 位十进制（≤ 99_999_999），更大的值会破坏文件名定长
        for id in [0u32, 1, 42, 99_999_999] {
            let name = segment_file_name(id);
            assert_eq!(name.len(), 13);
            assert_eq!(parse_segment_file_name(&name), Some(id));
        }
        assert_eq!(parse_segment_file_name("1.vlog"), None);
        assert_eq!(parse_segment_file_name("00000001.sst"), None);
        assert_eq!(parse_segment_file_name("0000000a.vlog"), None);
    }

    #[test]
    fn policy_matrix() {
        use SegmentState::*;
        // 可读
        for s in [Active, Sealed, GcSource, PendingDrop] {
            assert!(SegmentPolicy::is_readable(s), "{s:?} 应可读");
        }
        assert!(!SegmentPolicy::is_readable(Dead));

        // 可写：只有 Active
        assert!(SegmentPolicy::is_writable(Active));
        for s in [Sealed, GcSource, PendingDrop, Dead] {
            assert!(!SegmentPolicy::is_writable(s));
        }

        // GC 候选：Active 除外
        assert!(!SegmentPolicy::is_gc_candidate(Active));
        assert!(SegmentPolicy::is_gc_candidate(Sealed));
        assert!(SegmentPolicy::is_gc_candidate(GcSource));

        // 可删：PendingDrop / Dead
        assert!(SegmentPolicy::is_deletable(PendingDrop));
        assert!(SegmentPolicy::is_deletable(Dead));
        assert!(!SegmentPolicy::is_deletable(GcSource));

        // id 复用：只有 Dead
        assert!(SegmentPolicy::can_reuse_id(Dead));
        assert!(!SegmentPolicy::can_reuse_id(PendingDrop));
    }

    #[test]
    fn summary_and_ratio() {
        let metas = vec![
            SegmentMeta {
                seg_id: 1,
                committed_len: 1000,
                total_bytes: 1000,
                discardable_bytes: 100,
                live_bytes: 900,
                state: SegmentState::Sealed,
                vlog_format: 0,
            },
            SegmentMeta {
                seg_id: 2,
                committed_len: 500,
                total_bytes: 1000,
                discardable_bytes: 500,
                live_bytes: 500,
                state: SegmentState::Active,
                vlog_format: 0,
            },
        ];
        let s = SegmentSummary::from_metas(&metas);
        assert_eq!(s.total_segments, 2);
        assert_eq!(s.active, 1);
        assert_eq!(s.total_bytes, 2000);
        assert_eq!(s.live_bytes, 1400);
        assert_eq!(s.discardable_bytes, 600);
        assert_eq!(s.committed_bytes, 1500);
        assert!((s.garbage_ratio() - 0.3).abs() < 1e-9);
    }

    #[test]
    fn empty_summary_ratio_is_zero() {
        assert_eq!(SegmentSummary::default().garbage_ratio(), 0.0);
    }
}
