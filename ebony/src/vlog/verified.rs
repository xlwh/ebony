//! **已验证 entry 集合**（DD-088）。
//!
//! # 为什么不是"缓存 value"
//!
//! 第一版把已校验的 value 字节整块缓存起来，实测**零收益**（1250ns vs 1250ns）：
//! 命中确实省掉了 CRC（4KB 约 375ns），但缓存副本是 5 万块独立 4KB 堆分配，
//! 散落在 195MB 里 —— 从**连续 mmap** 拷出来只要 291ns，从散落堆块拷要 375~417ns，
//! 局部性惩罚基本抵消了 CRC 的收益，还多占 195MB 内存。
//!
//! # 正确形态：只记"这条验过了"
//!
//! CRC 校验的结果是个**布尔值**，不是数据。记一个 `(seg_id, offset)` 只要约 16 字节，
//! 5 万条 ≈ 1MB（对比 195MB），而省下的仍然是那 375ns。
//!
//! # 正确性
//!
//! vLog 段只追加、不原地改写 ⇒ 同一 `(seg_id, offset)` 的字节在被校验过之后不会变。
//! 唯一的例外是**段 id 复用**：GC 删除段后 id 会还给新段。因此 `drop_segment`
//! 必须清掉该段的记录 —— 否则新段的内容会被误认为已校验（这正是 DD-087 里
//! mmap 缓存踩过的同一个坑）。
//!
//! # 只在值足够大时才值得
//!
//! 查一次集合要一把锁 + 一次哈希（约 30~50ns）。100B 值的 CRC 只要约 10ns，
//! 查集合反而更亏。所以设了长度门槛 [`SKIP_CRC_MIN_LEN`]，小值一律照常校验。

use std::collections::HashSet;
use std::sync::Mutex;

/// 值长度达到这个阈值才启用"跳过 CRC"。
///
/// 4KB 的 CRC 实测 375ns，集合查询约 30~50ns，远大于门槛收益；
/// 100B 的 CRC 只要约 10ns，查集合反而亏。取 1KB 作为保守分界。
pub const SKIP_CRC_MIN_LEN: u32 = 1024;

const SHARDS: usize = 64;

struct VerifiedShard {
    set: HashSet<(u32, u64)>,
    /// 分片内累计计数：命中路径在持锁时改普通整数，避免全局原子成为热点。
    skipped: u64,
    inserted: u64,
}

/// 分片 + 有界集合：记录哪些 `(seg_id, offset)` 已经通过 CRC 校验。
pub struct VerifiedSet {
    shards: Vec<Mutex<VerifiedShard>>,
    cap_per_shard: usize,
}

impl std::fmt::Debug for VerifiedSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedSet")
            .field("shards", &self.shards.len())
            .field("cap_per_shard", &self.cap_per_shard)
            .finish()
    }
}

impl VerifiedSet {
    /// `capacity` 为**总条目上限**，0 表示关闭（`contains` 恒 false、`insert` 不存）。
    pub fn new(capacity: usize) -> Self {
        let n = SHARDS;
        VerifiedSet {
            shards: (0..n)
                .map(|_| {
                    Mutex::new(VerifiedShard {
                        set: HashSet::new(),
                        skipped: 0,
                        inserted: 0,
                    })
                })
                .collect(),
            cap_per_shard: capacity / n,
        }
    }

    fn shard_of(&self, seg_id: u32, offset: u64) -> &Mutex<VerifiedShard> {
        // 完整 finalizer：offset 是 4 字节对齐的，低位恒为 0，
        // 只做线性组合会让所有条目挤进 1/4 的分片（DD-088 踩过）。
        let mut h = (seg_id as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(offset);
        h ^= h >> 30;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^= h >> 31;
        &self.shards[(h as usize) % self.shards.len()]
    }

    /// 这条 entry 是否已经校验过。
    pub fn contains(&self, seg_id: u32, offset: u64) -> bool {
        if self.cap_per_shard == 0 {
            return false;
        }
        let shard = self.shard_of(seg_id, offset);
        // LOCK-ORDER: L6 vlog-read
        let mut sh = shard.lock().expect("verified 集合锁中毒");
        let hit = sh.set.contains(&(seg_id, offset));
        if hit {
            sh.skipped += 1;
        }
        hit
    }

    /// 记录一条已校验的 entry。
    pub fn insert(&self, seg_id: u32, offset: u64) {
        if self.cap_per_shard == 0 {
            return;
        }
        let shard = self.shard_of(seg_id, offset);
        // LOCK-ORDER: L6 vlog-read
        let mut sh = shard.lock().expect("verified 锁中毒");
        if sh.set.len() >= self.cap_per_shard {
            // 满了就整片清空：记录是幂等的，丢掉只是下次重新校验一遍，不影响正确性。
            sh.set.clear();
        }
        if sh.set.insert((seg_id, offset)) {
            sh.inserted += 1;
        }
    }

    /// 段被回收时清掉它的全部记录（**段 id 会复用，必须清**）。
    pub fn drop_segment(&self, seg_id: u32) {
        for shard in &self.shards {
            // LOCK-ORDER: L6 vlog-read
            let mut sh = shard.lock().expect("verified 集合锁中毒");
            if sh.set.iter().any(|(s, _)| *s == seg_id) {
                sh.set.retain(|(s, _)| *s != seg_id);
            }
        }
    }

    /// 因已校验而跳过 CRC 的次数。
    pub fn skipped(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| {
                // LOCK-ORDER: L6 vlog-read
                s.lock().expect("verified 集合锁中毒").skipped
            })
            .sum()
    }

    /// 已记录的条目数（近似，逐片累加）。
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| {
                // LOCK-ORDER: L6 vlog-read
                s.lock().expect("verified 集合锁中毒").set.len()
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_set_never_reports_verified() {
        let v = VerifiedSet::new(0);
        v.insert(1, 0);
        assert!(!v.contains(1, 0), "容量 0 时不得报告已校验");
        assert_eq!(v.len(), 0);
    }

    #[test]
    fn records_and_reports() {
        let v = VerifiedSet::new(1024);
        assert!(!v.contains(7, 4096));
        v.insert(7, 4096);
        assert!(v.contains(7, 4096));
        assert!(!v.contains(7, 8192), "不同 offset 不能误报");
        assert!(!v.contains(8, 4096), "不同 seg 不能误报");
        assert_eq!(v.skipped(), 1);
    }

    /// **牙齿**：段 id 会被 GC 复用，复用时必须清掉旧记录。
    ///
    /// 与 DD-087 里 mmap 缓存踩的坑同源：不清就会把新段的内容当成"已校验"，
    /// 位翻转被静默放过。
    #[test]
    fn drop_segment_clears_only_that_segment() {
        let v = VerifiedSet::new(1024);
        v.insert(1, 0);
        v.insert(1, 4096);
        v.insert(2, 0);
        assert_eq!(v.len(), 3);

        v.drop_segment(1);
        assert!(!v.contains(1, 0), "段 1 的记录必须被清掉");
        assert!(!v.contains(1, 4096));
        assert!(v.contains(2, 0), "别的段不受影响");
        assert_eq!(v.len(), 1);
    }

    /// **牙齿**：offset 是 4 字节对齐的（低位恒为 0），
    /// 弱哈希会让所有条目挤进少数分片（DD-088 踩过，导致缓存只用上 1/4）。
    #[test]
    fn aligned_offsets_spread_over_all_shards() {
        let v = VerifiedSet::new(1 << 20);
        for i in 0..4096u64 {
            v.insert(1, i * 4116); // 4 字节对齐
        }
        let mut used = 0;
        for s in &v.shards {
            // LOCK-ORDER: L6 vlog-read
            let g = s.lock().unwrap();
            if !g.set.is_empty() {
                used += 1;
            }
        }
        assert_eq!(
            used, SHARDS,
            "对齐 offset 应铺满全部分片，实际只用了 {used}"
        );
    }

    #[test]
    fn full_shard_is_cleared_instead_of_growing() {
        let v = VerifiedSet::new(SHARDS); // 每片 1 条
        for i in 0..1000u64 {
            v.insert(1, i * 4116);
        }
        assert!(
            v.len() <= SHARDS,
            "超容量后应整片清空，不得无限增长（实际 {}）",
            v.len()
        );
    }
}
