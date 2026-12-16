//! 代价模型与调参建议（09 篇 §4、§6）。
//!
//! 模型只做**字节记账**：把"一次逻辑写入在稳态下会被重写几次"拆成
//! LSM 部分与 vLog 部分，再分别乘上各自的字节数。
//!
//! # 为什么是近似而不是仿真
//!
//! 精确的 WA 依赖 compaction 调度顺序、key 分布、GC 时机，只有跑基准才知道。
//! 这里的模型用途是**给调参一个方向**：改 `level_multiplier` 会让 WA 往哪边走、
//! 改 `gc_threshold` 会让 SA 怎么变。数值误差 ±30% 完全可接受（09 篇 §4.3 的
//! 口径），但不能出现"方向错"。
//!
//! # 记账口径（与 01/09 篇一致）
//!
//! | 结构 | 每 entry 字节 |
//! |---|---|
//! | SST entry | `klen + 52`（16B `ValueRef` + 4B 头 + restart/索引/bloom 摊销） |
//! | memtable entry | `klen + 57`（多 5B 的对齐与节点头摊销） |
//! | vLog entry | `11 + klen + vlen + pad(→4B)` |

use crate::db::Options;

/// 负载画像。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Workload {
    /// 平均 key 长度。
    pub key_bytes: u64,
    /// 平均 value 长度。
    pub value_bytes: u64,
    /// 逻辑数据量（key 个数）。
    pub key_count: u64,
    /// 翻新率：一次全量重写中被覆盖的比例（0.0~1.0）。
    pub churn: f64,
}

impl Default for Workload {
    fn default() -> Self {
        Workload {
            key_bytes: 24,
            value_bytes: 4096,
            key_count: 100_000_000,
            churn: 0.5,
        }
    }
}

/// 估算结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CostEstimate {
    /// LSM 部分的写放大。
    pub write_amp_lsm: f64,
    /// vLog 部分的写放大（纯 LSM 时为 1.0）。
    pub write_amp_vlog: f64,
    /// 综合写放大（按字节加权）。
    pub write_amp: f64,
    /// 空间放大（物理占用 / 逻辑数据）。
    pub space_amp: f64,
    /// 读放大（最坏情况下要碰的文件数）。
    pub read_amp: f64,
    /// LSM 侧每个 key 的字节数。
    pub lsm_bytes_per_key: u64,
    /// vLog 侧每个 key 的字节数（纯 LSM 时为 0）。
    pub vlog_bytes_per_key: u64,
    /// 实际用到的层数。
    pub active_levels: u8,
    /// 逻辑数据总量。
    pub logical_bytes: u64,
}

/// 单条 SST entry 的额外开销（16B `ValueRef` + 4B entry 头 + 块内摊销）。
///
/// 摊销部分按 16KB block 实测标定（DD-065）：block trailer 14B + restart 表
/// 4B/16 条 + index/bloom ≈ 3B + 4KB 对齐填充摊销 ≈ 2B，合计 ≈ 19B，
/// 加 16+4 得 **≈ 39B**；实测 flush 出的 SST 每条约 35B（block 更满时摊销更小），
/// 取 35 与实测一致。原值 52 高估 49%，会让模型 WA 系统性偏高。
pub const SST_ENTRY_OVERHEAD: u64 = 35;
/// 单条 memtable entry 的额外开销。
pub const MEMTABLE_ENTRY_OVERHEAD: u64 = 57;
/// vLog entry 的定长头。
pub const VLOG_ENTRY_HEADER: u64 = 11;

/// vLog entry 的对齐填充（按 4B 对齐的平均值）。
#[inline]
fn vlog_padding(klen: u64, vlen: u64) -> u64 {
    let body = 7 + klen + vlen;
    (4 - body % 4) % 4
}

/// 估算一次负载的代价。
pub fn estimate(opts: &Options, w: &Workload) -> CostEstimate {
    let klen = w.key_bytes;
    let vlen = w.value_bytes;

    // 1) 值放在哪里：inline 还是 vLog
    let inline = !opts.vlog_enabled || vlen <= opts.inline_max_bytes as u64;
    let lsm_bytes_per_key = if inline {
        klen + SST_ENTRY_OVERHEAD + vlen
    } else {
        klen + SST_ENTRY_OVERHEAD
    };
    let vlog_bytes_per_key = if inline {
        0
    } else {
        VLOG_ENTRY_HEADER + klen + vlen + vlog_padding(klen, vlen)
    };

    // 2) 实际用到的层数：数据量 / L1 目标，按 T 逐层放大
    let total_lsm = lsm_bytes_per_key * w.key_count;
    let base = opts.levels.base_level_bytes.max(1);
    let t = opts.levels.level_multiplier.max(2) as f64;
    let mut active_levels: u8 = 1; // L0 计入
    let mut capacity = base;
    while capacity < total_lsm && active_levels < opts.levels.max_level {
        capacity = (capacity as f64 * t) as u64;
        active_levels += 1;
    }

    // 3) WA_lsm：1 次 flush + 数据每被"提升一层"重写一次
    //
    // 提升次数 = floor(log_T(总字节 / L1 目标))：容量按 T 逐层放大，数据每涨 T 倍
    // 才多压一层。**不能用 `active_levels - 1`**（DD-065）：那会把"用到了几层"
    // 当成"重写了几遍"，在 `log_T` 有小数时系统性高估（实测差 44%）。
    let promotions = if total_lsm <= base {
        0.0
    } else {
        ((total_lsm as f64 / base as f64).ln() / t.ln()).floor()
    };
    // trivial move 口径（DD-066）：单文件且与下游无重叠时只改 manifest，**不写字节**。
    // 因此"提升一层 = 重写一遍"只有在真的需要归并时才成立：
    //   - `churn = 0`（顺序追加）：flush 出的文件区间单调递增，与下游不重叠
    //     ⇒ 每次提升都是 trivial ⇒ 重写字节为 0；
    //   - `churn > 0`：覆盖写的 flush 区间会横跨下游已有区间（随机更新时几乎覆盖
    //     整个 key space），归并无法避免 ⇒ 按完整层数记账。
    //
    // 这里不做"按 churn 线性折算"：随机更新只要命中一处，L0 闭包就会把整段重叠文件
    // 拖进来，收益是**断崖式消失**而不是线性衰减（实测 1M × 64B 顺序写端到端 WA = 1.47，
    // 剔除 entry 开销后正好等于"只算 flush"；旧模型给 2.95 是把它当成了必然归并）。
    let rewrite_promotions = if opts.levels.trivial_move && w.churn <= 0.0 {
        0.0
    } else {
        promotions
    };
    let wa_lsm = 1.0 + rewrite_promotions;

    // 4) WA_vlog：GC 拷贝 + ref 回写。垃圾率稳态 ≈ churn，阈值 r 决定"多脏才回收"
    //    拷贝量 ≈ 存活数据 × 回收轮数 ≈ churn / r
    let r = opts.vlog_gc_threshold.clamp(0.01, 0.99);
    let wa_vlog = if vlog_bytes_per_key == 0 {
        1.0
    } else {
        1.0 + (w.churn.clamp(0.0, 1.0) / r).min(1.0 / r)
    };

    // 5) 综合 WA：按各自字节加权
    let lsm_total = lsm_bytes_per_key as f64 * w.key_count as f64;
    let vlog_total = vlog_bytes_per_key as f64 * w.key_count as f64;
    let logical = (klen + vlen) as f64 * w.key_count as f64;
    let write_amp = if logical == 0.0 {
        1.0
    } else {
        (wa_lsm * lsm_total + wa_vlog * vlog_total) / logical
    };

    // 6) SA：LSM 稳态 ≈ 1 + 1/(T-1)；vLog 的垃圾量由**GC 阈值**决定，不是 churn
    //
    // 段在垃圾率达到 r 时被回收 ⇒ 稳态下垃圾 ≤ r/(1-r) × live
    // ⇒ `vlog_sa ≤ 1/(1-r)`。churn 只决定"多快到达 r"（也就是 GC 跑多勤），
    // 它已经体现在 `wa_vlog` 里；把它同时算进 SA 会高估 2~3 倍（DD-065 实测 250%）。
    let lsm_sa = 1.0 + 1.0 / (t - 1.0);
    let vlog_sa = if vlog_bytes_per_key == 0 {
        1.0
    } else {
        1.0 / (1.0 - r)
    };
    let space_amp = if logical == 0.0 {
        1.0
    } else {
        (lsm_sa * lsm_total + vlog_sa * vlog_total) / logical
    };

    // 7) RA：最坏要逐层看一遍，加上 L0 的文件数
    let read_amp = f64::from(active_levels) + opts.levels.l0_soft_files as f64;

    CostEstimate {
        write_amp_lsm: wa_lsm,
        write_amp_vlog: wa_vlog,
        write_amp,
        space_amp,
        read_amp,
        lsm_bytes_per_key,
        vlog_bytes_per_key,
        active_levels,
        logical_bytes: logical as u64,
    }
}

/// 一条调参建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// 建议调整的参数名。
    pub knob: &'static str,
    /// 现状。
    pub current: String,
    /// 建议值。
    pub recommended: String,
    /// 为什么。
    pub reason: String,
}

/// 基于估算结果给出建议（09 篇 §6 的建议器规则）。
pub fn suggest(opts: &Options, w: &Workload, est: &CostEstimate) -> Vec<Suggestion> {
    let mut out = Vec::new();

    // 1) 写放大过高 → 加大层倍数（层数变少）或改用 tiered
    if est.write_amp > 2.5 {
        let bigger = (opts.levels.level_multiplier * 2).min(32);
        out.push(Suggestion {
            knob: "levels.level_multiplier",
            current: opts.levels.level_multiplier.to_string(),
            recommended: bigger.to_string(),
            reason: format!(
                "写放大 {:.2} 偏高：加大层倍数可减少层数（当前 {} 层）",
                est.write_amp, est.active_levels
            ),
        });
    }

    // 2) 空间放大过高 → 降低 GC 阈值
    if est.space_amp > 1.4 && opts.vlog_enabled {
        let lower = (opts.vlog_gc_threshold * 0.5).max(0.05);
        out.push(Suggestion {
            knob: "vlog_gc_threshold",
            current: format!("{:.2}", opts.vlog_gc_threshold),
            recommended: format!("{lower:.2}"),
            reason: format!(
                "空间放大 {:.2} 偏高：降低 GC 阈值会让 vLog 垃圾更早被回收（代价是 GC 更频繁）",
                est.space_amp
            ),
        });
    }

    // 3) 读放大过高 → 提高 bloom 精度 / 收紧 L0
    if est.read_amp > 12.0 {
        let bits = (opts.bloom_bits_per_key + 4).min(24);
        out.push(Suggestion {
            knob: "bloom_bits_per_key",
            current: opts.bloom_bits_per_key.to_string(),
            recommended: bits.to_string(),
            reason: format!(
                "读放大 {:.0} 偏高：提高 bloom 精度可减少无效 block 读",
                est.read_amp
            ),
        });
    }

    // 4) inline 阈值与典型 value 不匹配
    if opts.vlog_enabled && w.value_bytes <= opts.inline_max_bytes as u64 {
        out.push(Suggestion {
            knob: "inline_max_bytes",
            current: opts.inline_max_bytes.to_string(),
            recommended: (w.value_bytes as usize / 2).max(64).to_string(),
            reason: format!(
                "典型 value 只有 {}B 却全部内联：调低阈值才能让 KV 分离生效",
                w.value_bytes
            ),
        });
    }

    // 5) 写缓冲太小（相对 L1 目标）
    if (opts.write_buffer_bytes as u64) * 8 < opts.levels.base_level_bytes {
        out.push(Suggestion {
            knob: "write_buffer_bytes",
            current: opts.write_buffer_bytes.to_string(),
            recommended: (opts.levels.base_level_bytes / 8).to_string(),
            reason: "写缓冲相对 L1 目标过小：flush 过于频繁，会推高写放大".into(),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::OptionsBuilder;

    fn big_value_opts() -> Options {
        OptionsBuilder::new("/tmp/cost")
            .vlog_enabled(true)
            .inline_max_bytes(512)
            .build()
            .unwrap()
    }

    #[test]
    fn byte_accounting_matches_docs() {
        let w = Workload {
            key_bytes: 24,
            value_bytes: 4096,
            key_count: 1000,
            churn: 0.5,
        };
        let o = big_value_opts();
        let est = estimate(&o, &w);
        // 4KB value 走 vLog → LSM 侧只剩 key + 每条开销
        //
        // 用常量而不是硬编码数字：开销常数是按实测标定的（DD-065 从 52 调到 35），
        // 硬编码会让"调整常数"和"改测试"绑在一起，掩盖口径变化。
        assert_eq!(est.lsm_bytes_per_key, 24 + SST_ENTRY_OVERHEAD);
        // vLog 侧 = 11 + 24 + 4096 + pad
        let expect_vlog = 11 + 24 + 4096 + vlog_padding(24, 4096);
        assert_eq!(est.vlog_bytes_per_key, expect_vlog);
    }

    #[test]
    fn small_values_are_inline() {
        let o = big_value_opts();
        let w = Workload {
            key_bytes: 16,
            value_bytes: 64, // <= inline_max_bytes
            key_count: 1000,
            churn: 0.5,
        };
        let est = estimate(&o, &w);
        assert_eq!(est.vlog_bytes_per_key, 0, "小 value 应内联");
        assert_eq!(est.lsm_bytes_per_key, 16 + SST_ENTRY_OVERHEAD + 64);
        assert!((est.write_amp_vlog - 1.0).abs() < 1e-9);
    }

    #[test]
    fn kv_separation_reduces_write_amp() {
        let w = Workload::default(); // 4KB value
        let with_vlog = estimate(&big_value_opts(), &w);
        let mut pure_lsm = big_value_opts();
        pure_lsm.vlog_enabled = false;
        let without = estimate(&pure_lsm, &w);
        assert!(
            with_vlog.write_amp < without.write_amp,
            "KV 分离应降低写放大：{:.2} vs {:.2}",
            with_vlog.write_amp,
            without.write_amp
        );
    }

    #[test]
    fn more_levels_means_more_write_amp() {
        let w = Workload::default();
        let mut small = big_value_opts();
        small.levels.base_level_bytes = 64 * 1024 * 1024; // L1 小 → 层数多
        let mut large = big_value_opts();
        large.levels.base_level_bytes = 64 * 1024 * 1024 * 1024; // L1 大 → 层数少
        let a = estimate(&small, &w);
        let b = estimate(&large, &w);
        assert!(a.active_levels > b.active_levels);
        assert!(a.write_amp_lsm > b.write_amp_lsm);
    }

    #[test]
    fn trivial_move_skips_rewrite_for_sequential_writes() {
        let mut o = big_value_opts();
        o.levels.base_level_bytes = 1024 * 1024; // 1MB ⇒ 数据远超 L1，必然多次提升
        let w = Workload {
            key_bytes: 16,
            value_bytes: 1024,
            key_count: 1_000_000,
            churn: 0.0,
        };
        let est = estimate(&o, &w);
        assert!(
            (est.write_amp_lsm - 1.0).abs() < 1e-9,
            "churn=0 且开 trivial move 时提升层不写字节：{:.3}",
            est.write_amp_lsm
        );
        let mut no_tm = o.clone();
        no_tm.levels.trivial_move = false;
        assert!(
            estimate(&no_tm, &w).write_amp_lsm > 1.0,
            "关掉 trivial move 后同一负载必须重写"
        );
    }

    #[test]
    fn lower_gc_threshold_increases_vlog_write_amp() {
        let w = Workload::default();
        let mut aggressive = big_value_opts();
        aggressive.vlog_gc_threshold = 0.05;
        let mut lazy = big_value_opts();
        lazy.vlog_gc_threshold = 0.5;
        let a = estimate(&aggressive, &w);
        let b = estimate(&lazy, &w);
        assert!(
            a.write_amp_vlog > b.write_amp_vlog,
            "更激进的 GC 阈值应带来更高 vLog 写放大"
        );
    }

    #[test]
    fn space_amp_is_at_least_one() {
        let est = estimate(&big_value_opts(), &Workload::default());
        assert!(est.space_amp >= 1.0, "空间放大不应小于 1");
        assert!(est.read_amp >= 1.0);
    }

    #[test]
    fn read_amp_counts_levels_and_l0() {
        let o = big_value_opts();
        let est = estimate(&o, &Workload::default());
        assert!(
            (est.read_amp - (f64::from(est.active_levels) + o.levels.l0_soft_files as f64)).abs()
                < 1e-9
        );
    }

    #[test]
    fn suggester_flags_high_write_amp() {
        let w = Workload::default();
        let mut o = big_value_opts();
        o.levels.base_level_bytes = 64 * 1024 * 1024; // 层数多 → WA 高
        let est = estimate(&o, &w);
        let s = suggest(&o, &w, &est);
        assert!(
            s.iter().any(|x| x.knob == "levels.level_multiplier"),
            "写放大高应建议加大层倍数：{s:?}"
        );
    }

    #[test]
    fn suggester_flags_inline_threshold_mismatch() {
        let mut o = big_value_opts();
        o.inline_max_bytes = 4096;
        o.block_bytes = 16384;
        let w = Workload {
            key_bytes: 16,
            value_bytes: 1024, // <= inline 阈值 → 全内联，KV 分离失效
            key_count: 1000,
            churn: 0.5,
        };
        let est = estimate(&o, &w);
        let s = suggest(&o, &w, &est);
        assert!(
            s.iter().any(|x| x.knob == "inline_max_bytes"),
            "应提示 inline 阈值与典型 value 不匹配：{s:?}"
        );
    }

    #[test]
    fn suggester_quiet_for_balanced_defaults() {
        let o = big_value_opts();
        let w = Workload::default();
        let est = estimate(&o, &w);
        let s = suggest(&o, &w, &est);
        // 默认配置下不应建议改 inline 阈值（4KB > 512）
        assert!(!s.iter().any(|x| x.knob == "inline_max_bytes"));
    }
}
