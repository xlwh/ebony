//! `Options` 的构造与校验（09 篇 §2/§3）。
//!
//! # 为什么要有 Builder + 校验
//!
//! 参数之间**存在硬约束**（例如 `level_base ≥ 2 × write_buffer`、`l0_soft < l0_slow < l0_stop`）。
//! 如果允许直接构造出一个自相矛盾的 `Options`，错误会在几小时后以"性能莫名其妙地差"
//! 或"compaction 永远追不上"的形式出现，极难定位。
//!
//! 因此所有非法组合都必须在 `build()` 时**立即失败并说清原因**。
//!
//! # 校验规则（09 篇 §3）
//!
//! | # | 规则 | 违反后果 |
//! |---|---|---|
//! | 1 | `write_buffer_bytes >= 4 × block_bytes` | 每次写都触发 flush，吞吐崩 |
//! | 2 | `block_bytes` 是 4KB 倍数且在 `[4KB, 256KB]` | 破坏 4KB 对齐/O_DIRECT 前提 |
//! | 3 | `inline_max_bytes <= block_bytes / 4` | 单条 entry 撑爆 block，索引失真 |
//! | 4 | `bloom_bits_per_key ∈ [1, 24]` | 位图过小假阳率高 / 过大浪费 |
//! | 5 | `level_base_bytes >= 2 × write_buffer_bytes` | L1 太小，compaction 追不上 flush |
//! | 6 | `l0_soft < l0_slow < l0_stop` | 水位失效，stall 逻辑错乱 |
//! | 7 | `target_file_bytes ∈ [block_bytes, level_base_bytes]` | 输出切分过碎或过大 |
//! | 8 | `vlog_segment_bytes >= 16 × target_file_bytes` | 段太碎，GC 频繁 |
//! | 9 | `io_rate_limit_bytes_per_sec` 为 0 或 `>= 8MB/s` | 限速过严导致后台完全饿死 |
//! | 10 | `vlog_gc_threshold ∈ (0, 1)` | 阈值非法导致 GC 永不触发或过于激进 |
//! | 15 | `vlog_compression ∈ {0,1}`、`level ∈ [-7,19]`、`min_len ≤ 64KB` | 非法档位/阈值静默失效 |
//! | 16 | `vlog_dedup ∈ {0,1}`、`dedup_min_len ∈ [64B, 64KB]` | 引用本身 12B，阈值过小纯放大 |
//! | 17 | `vlog_cdc ∈ {0,1}`、`cdc_min_len ∈ [64B, 1MB]`、`cdc_chunk ∈ [256B, 64KB]` | 块长越界导致命中率归零或表项过大 |
//! | 19 | `vlog_delta ∈ {0,1}`、`delta_min_len ∈ [64B, 64KB]` | 阈值过小纯放大（16B 头 + 后缀） |

use crate::db::Options;
use std::fmt;
use std::path::Path;

/// 校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionsError {
    /// 单个字段取值非法。
    Invalid { field: &'static str, reason: String },
    /// 两个字段之间的关系非法。
    Inconsistent {
        a: &'static str,
        b: &'static str,
        reason: String,
    },
}

impl fmt::Display for OptionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OptionsError::Invalid { field, reason } => {
                write!(f, "参数 {field} 非法：{reason}")
            }
            OptionsError::Inconsistent { a, b, reason } => {
                write!(f, "参数 {a} 与 {b} 冲突：{reason}")
            }
        }
    }
}

impl std::error::Error for OptionsError {}

/// 只读映射的预读建议（S3）。定义在 `io` 层（L1），这里再导出给调用方，
/// 文档见 [`crate::io::MapAdvice`]。
pub use crate::io::MapAdvice;

const MB: u64 = 1024 * 1024;

/// 校验一套 `Options`；`Ok(())` 表示可以安全打开。
pub fn validate(o: &Options) -> Result<(), OptionsError> {
    // 1
    //
    // 用**比例**而不是绝对值：写缓冲至少要能装下 4 个 block，否则 bloom/index
    // 的固定开销占比过高、且几乎每次写都会触发 flush。
    if o.write_buffer_bytes < 4 * o.block_bytes {
        return Err(OptionsError::Inconsistent {
            a: "write_buffer_bytes",
            b: "block_bytes",
            reason: format!(
                "写缓冲（{}）应至少容纳 4 个 block（{}）",
                o.write_buffer_bytes,
                4 * o.block_bytes
            ),
        });
    }
    // 2
    if o.block_bytes < 4096 || o.block_bytes > 256 * 1024 || o.block_bytes % 4096 != 0 {
        return Err(OptionsError::Invalid {
            field: "block_bytes",
            reason: format!(
                "必须是 4KB 的倍数且在 [4KB, 256KB]（当前 {}）",
                o.block_bytes
            ),
        });
    }
    // 3
    if o.inline_max_bytes > o.block_bytes / 4 {
        return Err(OptionsError::Inconsistent {
            a: "inline_max_bytes",
            b: "block_bytes",
            reason: format!(
                "inline 阈值（{}）不应超过 block 的 1/4（{}）",
                o.inline_max_bytes,
                o.block_bytes / 4
            ),
        });
    }
    // 4
    if o.bloom_bits_per_key == 0 || o.bloom_bits_per_key > 24 {
        return Err(OptionsError::Invalid {
            field: "bloom_bits_per_key",
            reason: format!("必须在 [1, 24]（当前 {}）", o.bloom_bits_per_key),
        });
    }
    // 5
    //
    // 约束是 `L1 目标 >= 写缓冲`：一次 flush 产生的 L0 文件不应该让 L1 立刻超标。
    // （不强求 2 倍：09 篇的默认值本身就是 256MB 对 256MB。）
    let base = o.levels.base_level_bytes;
    if base < o.write_buffer_bytes as u64 {
        return Err(OptionsError::Inconsistent {
            a: "levels.base_level_bytes",
            b: "write_buffer_bytes",
            reason: format!(
                "L1 目标（{base}）应至少等于写缓冲（{}），否则一次 flush 就会让 L1 超标",
                o.write_buffer_bytes
            ),
        });
    }
    // 6
    let (soft, slow, stop) = (
        o.levels.l0_soft_files,
        o.levels.l0_slow_files,
        o.levels.l0_stop_files,
    );
    if !(soft < slow && slow < stop) {
        return Err(OptionsError::Inconsistent {
            a: "levels.l0_soft_files",
            b: "levels.l0_stop_files",
            reason: format!("必须满足 soft < slow < stop（当前 {soft}/{slow}/{stop}）"),
        });
    }
    // 7
    //
    // 同样用比例：输出文件不小于一个 block，也不大于 L1 目标。
    let block = o.block_bytes as u64;
    if o.target_file_bytes < block || o.target_file_bytes > base {
        return Err(OptionsError::Invalid {
            field: "target_file_bytes",
            reason: format!(
                "应在 [block_bytes, level_base_bytes] = [{block}, {base}]（当前 {}）",
                o.target_file_bytes
            ),
        });
    }
    // 8（P1-⑦ 放宽）
    //
    // 原规则强制 `vlog_segment_bytes >= 16 × target_file_bytes`，把"小段
    // （16/32MB）"这种缩短 GC 锯齿的常见配置挡在门外。现在只要求段至少能装下
    // 2 个 block；段与目标文件的比例交给调用方按空间放大/GC 频率权衡（文档建议
    // 不小于 8~16×target，小段配合活跃段早封同样可用）。
    if o.vlog_segment_bytes < 2 * block {
        return Err(OptionsError::Inconsistent {
            a: "vlog_segment_bytes",
            b: "block_bytes",
            reason: format!(
                "段大小（{}）应至少容纳 2 个 block（{}）",
                o.vlog_segment_bytes,
                2 * block
            ),
        });
    }
    // 9
    if o.io_rate_limit_bytes_per_sec != 0 && o.io_rate_limit_bytes_per_sec < 8 * MB {
        return Err(OptionsError::Invalid {
            field: "io_rate_limit_bytes_per_sec",
            reason: format!(
                "为 0（关闭）或至少 8MB/s（当前 {}）；过严会让后台完全饿死",
                o.io_rate_limit_bytes_per_sec
            ),
        });
    }
    // 12（新增）：Slow 拖慢的步进上限。1s 已经是"几乎等于 Stop"，再大就等于
    // 用 sleep 冒充背压，还会把写路径的尾延迟拖成秒级。
    if o.slow_delay_us > 1_000_000 {
        return Err(OptionsError::Invalid {
            field: "slow_delay_us",
            reason: format!("<= 1000000（1s），当前 {}", o.slow_delay_us),
        });
    }
    // 12b（新增，P2）：活跃 memtable 分片数必须是 1/2/4/8/16，或 0 = 自动
    if o.write_memtables != 0
        && (!o.write_memtables.is_power_of_two() || o.write_memtables > 16)
    {
        return Err(OptionsError::Invalid {
            field: "write_memtables",
            reason: format!(
                "必须是 0（自动）或 2 的幂且 <= 16（1/2/4/8/16），当前 {}",
                o.write_memtables
            ),
        });
    }
    // 11（新增）：按层压缩级别的合法区间
    for (level, lvl) in o.level_compression.iter().enumerate() {
        if *lvl < 0 || *lvl > 22 {
            return Err(OptionsError::Invalid {
                field: "level_compression",
                reason: format!("第 {level} 层的 zstd 级别 {lvl} 超出 [0, 22]"),
            });
        }
    }
    // 11b：没有编入 zstd 编码器时，提前拒绝要求压缩的配置
    //
    // 默认值在无 `zstd` 构建里已经是空表（见 `Options::new`），所以这里只拦
    // "用户显式配了压缩"的情况；放在打开时失败，避免跑到深层 compaction 才报错。
    if !cfg!(feature = "zstd") {
        if let Some((level, lvl)) = o
            .level_compression
            .iter()
            .enumerate()
            .find(|(_, lvl)| **lvl > 0)
        {
            return Err(OptionsError::Invalid {
                field: "level_compression",
                reason: format!(
                    "本二进制未启用 `zstd` 特性，无法在第 {level} 层使用级别 {lvl}；\
                     请全部设为 0 或换用带 `zstd` 的构建"
                ),
            });
        }
    }
    // 12（新增）：按层 bloom 位数
    for (level, bits) in o.level_bloom_bits.iter().enumerate() {
        if *bits == 0 || *bits > 24 {
            return Err(OptionsError::Invalid {
                field: "level_bloom_bits",
                reason: format!("第 {level} 层的 bloom 位数 {bits} 超出 [1, 24]"),
            });
        }
    }

    // 14（新增）：单批上限不得小于一个 block，也不得超过写缓冲的 4 倍
    if o.max_batch_bytes < o.block_bytes as u64 {
        return Err(OptionsError::Inconsistent {
            a: "max_batch_bytes",
            b: "block_bytes",
            reason: format!(
                "单批上限（{}）不应小于一个 block（{}）",
                o.max_batch_bytes, o.block_bytes
            ),
        });
    }

    // 15（新增）：block cache 要么关闭（0），要么至少 1MB
    //
    // 小于 1MB 的预算会被分片切碎（每片只有几 KB），命中率必然为 0，
    // 属于"看起来开了其实没用"的配置，直接在打开时拒绝。
    if o.block_cache_bytes != 0 && o.block_cache_bytes < MB as usize {
        return Err(OptionsError::Invalid {
            field: "block_cache_bytes",
            reason: format!(
                "要么设为 0（关闭），要么至少 1MB（当前 {}）",
                o.block_cache_bytes
            ),
        });
    }

    // 13（新增）：fifo 只能配在 L0
    //
    // L0 的文件按时间有序（每次 flush 一个文件），按时间淘汰是安全的；
    // 更深层的文件按 key 区间切分，按时间淘汰会整段删掉某个区间（含最新值）。
    for (level, kind) in o.levels.level_kinds.iter().enumerate() {
        if *kind == crate::lsm::picker::LevelKind::Fifo && level != 0 {
            return Err(OptionsError::Invalid {
                field: "levels.level_kinds",
                reason: format!("fifo 只能用在 L0（该层文件按时间有序），当前配在 L{level}"),
            });
        }
    }

    // 10
    if !(o.vlog_gc_threshold > 0.0 && o.vlog_gc_threshold < 1.0) {
        return Err(OptionsError::Invalid {
            field: "vlog_gc_threshold",
            reason: format!("必须在 (0, 1) 开区间（当前 {}）", o.vlog_gc_threshold),
        });
    }
    // 15（P2）：vLog 逐条压缩
    if o.vlog_compression > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_compression",
            reason: format!("只支持 0（关）/ 1（zstd），当前 {}", o.vlog_compression),
        });
    }
    if o.vlog_compression_level < -7 || o.vlog_compression_level > 19 {
        return Err(OptionsError::Invalid {
            field: "vlog_compression_level",
            reason: format!(
                "必须在 [-7, 19]（负数 = zstd fast 档），当前 {}",
                o.vlog_compression_level
            ),
        });
    }
    if o.vlog_compression_min_len as u64 > 64 * 1024 {
        return Err(OptionsError::Invalid {
            field: "vlog_compression_min_len",
            reason: format!("不应超过 64KB（当前 {}）", o.vlog_compression_min_len),
        });
    }
    // 15b：无 zstd 的构建里请求 vLog 压缩，同样在打开时显式失败
    if !cfg!(feature = "zstd") && o.vlog_compression != 0 {
        return Err(OptionsError::Invalid {
            field: "vlog_compression",
            reason: "本二进制未启用 `zstd` 特性，无法压缩 vLog；请设为 0 或换用带 `zstd` 的构建"
                .to_string(),
        });
    }
    // 16（内容感知编码）：vLog 整值去重（可跨段）
    if o.vlog_dedup > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_dedup",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_dedup),
        });
    }
    // 引用条目自身要 12 字节，阈值再小就是纯放大；上限与压缩阈值同级（64KB）。
    if o.vlog_dedup_min_len < 64 || o.vlog_dedup_min_len as u64 > 64 * 1024 {
        return Err(OptionsError::Invalid {
            field: "vlog_dedup_min_len",
            reason: format!(
                "必须在 [64, 65536]（引用本身 12 字节，太小不划算），当前 {}",
                o.vlog_dedup_min_len
            ),
        });
    }
    // 17：vLog CDC 分块去重
    if o.vlog_cdc > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_cdc",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_cdc),
        });
    }
    if o.vlog_cdc_min_len < 64 || o.vlog_cdc_min_len as u64 > 1024 * 1024 {
        return Err(OptionsError::Invalid {
            field: "vlog_cdc_min_len",
            reason: format!(
                "必须在 [64, 1048576]，当前 {}",
                o.vlog_cdc_min_len
            ),
        });
    }
    if o.vlog_cdc_chunk < 256 || o.vlog_cdc_chunk > 64 * 1024 {
        return Err(OptionsError::Invalid {
            field: "vlog_cdc_chunk",
            reason: format!(
                "平均块长必须在 [256, 65536]，当前 {}",
                o.vlog_cdc_chunk
            ),
        });
    }
    // 18（P1-② / P2-①）：冷段写入优化选项
    if o.vlog_cold_compression > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_cold_compression",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_cold_compression),
        });
    }
    if o.vlog_cdc_cold_only > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_cdc_cold_only",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_cdc_cold_only),
        });
    }
    if o.vlog_cdc_compress > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_cdc_compress",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_cdc_compress),
        });
    }
    // 19（P2-②）：delta 前缀增量编码
    if o.vlog_delta > 1 {
        return Err(OptionsError::Invalid {
            field: "vlog_delta",
            reason: format!("只支持 0（关）/ 1（开），当前 {}", o.vlog_delta),
        });
    }
    if o.vlog_delta_min_len < 64 || o.vlog_delta_min_len as u64 > 64 * 1024 {
        return Err(OptionsError::Invalid {
            field: "vlog_delta_min_len",
            reason: format!(
                "必须在 [64, 65536]（delta 头本身 16B，太小不划算），当前 {}",
                o.vlog_delta_min_len
            ),
        });
    }
    if !cfg!(feature = "zstd") && (o.vlog_cold_compression != 0 || o.vlog_cdc_compress != 0) {
        return Err(OptionsError::Invalid {
            field: if o.vlog_cold_compression != 0 {
                "vlog_cold_compression"
            } else {
                "vlog_cdc_compress"
            },
            reason: "本二进制未启用 `zstd` 特性，无法压缩 vLog；请设为 0 或换用带 `zstd` 的构建"
                .to_string(),
        });
    }
    Ok(())
}

/// `Options` 构造器：所有 setter 都返回 `self`，最后用 [`build`](Self::build) 校验。
#[derive(Debug, Clone)]
pub struct OptionsBuilder {
    opts: Options,
}

impl OptionsBuilder {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        OptionsBuilder {
            opts: Options::new(dir),
        }
    }

    pub fn dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.opts.dir = dir.into();
        self
    }

    pub fn write_buffer_bytes(mut self, v: usize) -> Self {
        self.opts.write_buffer_bytes = v;
        self
    }

    pub fn block_bytes(mut self, v: usize) -> Self {
        self.opts.block_bytes = v;
        self
    }

    pub fn bloom_bits_per_key(mut self, v: u8) -> Self {
        self.opts.bloom_bits_per_key = v;
        self
    }

    pub fn inline_max_bytes(mut self, v: usize) -> Self {
        self.opts.inline_max_bytes = v;
        self
    }

    pub fn vlog_enabled(mut self, v: bool) -> Self {
        self.opts.vlog_enabled = v;
        self
    }

    pub fn sync_writes(mut self, v: bool) -> Self {
        self.opts.sync_writes = v;
        self
    }

    /// flush 是否同步落盘（默认 `true`）。`false` 的掉电语义见
    /// [`crate::db::Options::flush_sync`]。
    pub fn flush_sync(mut self, v: bool) -> Self {
        self.opts.flush_sync = v;
        self
    }

    /// 后台 flush（默认 `false`）：开启后 memtable 落盘由 `ebony-flush`
    /// worker 执行，写入不再为 SST 落盘时长买单（S5）。语义与代价见
    /// [`crate::db::Options::background_flush`]。
    pub fn background_flush(mut self, v: bool) -> Self {
        self.opts.background_flush = v;
        self
    }

    pub fn vlog_segment_bytes(mut self, v: u64) -> Self {
        self.opts.vlog_segment_bytes = v;
        self
    }

    pub fn vlog_gc_threshold(mut self, v: f64) -> Self {
        self.opts.vlog_gc_threshold = v;
        self
    }

    pub fn vlog_gc_min_bytes(mut self, v: u64) -> Self {
        self.opts.vlog_gc_min_bytes = v;
        self
    }

    /// vLog 逐条压缩：0 = 关（默认），1 = zstd（P2，方案 §2.6）。
    pub fn vlog_compression(mut self, v: u8) -> Self {
        self.opts.vlog_compression = v;
        self
    }

    /// 压缩级别；负数走 zstd `--fast=N` 档。
    pub fn vlog_compression_level(mut self, v: i32) -> Self {
        self.opts.vlog_compression_level = v;
        self
    }

    /// 小于该长度的值不压缩（默认 1KB）。
    pub fn vlog_compression_min_len(mut self, v: u32) -> Self {
        self.opts.vlog_compression_min_len = v;
        self
    }

    /// vLog 段内去重（内容感知编码）：0 = 关（默认），1 = 开。
    pub fn vlog_dedup(mut self, v: u8) -> Self {
        self.opts.vlog_dedup = v;
        self
    }

    /// 小于该长度的值不参与去重（默认 1KB，范围 [64, 64KB]）。
    pub fn vlog_dedup_min_len(mut self, v: u32) -> Self {
        self.opts.vlog_dedup_min_len = v;
        self
    }

    /// vLog CDC 分块去重（0 = 关，1 = 开）。
    pub fn vlog_cdc(mut self, v: u8) -> Self {
        self.opts.vlog_cdc = v;
        self
    }

    /// 小于该长度的值不做 CDC 切块（默认 1KB）。
    pub fn vlog_cdc_min_len(mut self, v: u32) -> Self {
        self.opts.vlog_cdc_min_len = v;
        self
    }

    /// CDC 目标平均块长（默认 2048，范围 [256, 64KB]）。
    pub fn vlog_cdc_chunk(mut self, v: u32) -> Self {
        self.opts.vlog_cdc_chunk = v;
        self
    }

    /// 冷段压缩（P2-①）：仅 GC 搬迁冷段时 zstd（0 = 关，1 = 开）。
    pub fn vlog_cold_compression(mut self, v: u8) -> Self {
        self.opts.vlog_cold_compression = v;
        self
    }

    /// CDC 仅对冷数据（GC 搬迁）启用（P1-②，0 = 关，1 = 开）。
    pub fn vlog_cdc_cold_only(mut self, v: u8) -> Self {
        self.opts.vlog_cdc_cold_only = v;
        self
    }

    /// CDC 块同时 zstd 压缩（P1-②，0 = 关，1 = 开）。
    pub fn vlog_cdc_compress(mut self, v: u8) -> Self {
        self.opts.vlog_cdc_compress = v;
        self
    }

    /// delta 前缀增量编码（P2-②，0 = 关，1 = 开）。
    pub fn vlog_delta(mut self, v: u8) -> Self {
        self.opts.vlog_delta = v;
        self
    }

    /// 小于该长度的值不做 delta 编码（默认 256B，范围 [64B, 64KB]）。
    pub fn vlog_delta_min_len(mut self, v: u32) -> Self {
        self.opts.vlog_delta_min_len = v;
        self
    }

    /// 自动 vLog GC（S5）：空闲窗口里由后台 worker 自己回收垃圾段。
    pub fn vlog_gc_auto(mut self, v: bool) -> Self {
        self.opts.vlog_gc_auto = v;
        self
    }

    /// 自动 GC 的空闲判据：距最近一次写入的毫秒数（S5）。
    pub fn vlog_gc_idle_ms(mut self, v: u64) -> Self {
        self.opts.vlog_gc_idle_ms = v;
        self
    }

    /// vLog 段专用的映射预读建议（默认跟随 `mmap_advice`）。
    pub fn vlog_mmap_advice(mut self, v: crate::io::MapAdvice) -> Self {
        self.opts.vlog_mmap_advice = Some(v);
        self
    }

    /// vLog reader 同时缓存的段句柄 / mmap 上限（默认 256，0 = 不限）。
    pub fn vlog_open_segments_max(mut self, v: usize) -> Self {
        self.opts.vlog_open_segments_max = v;
        self
    }

    /// 是否允许在 v2 目录里读 v1 SST 文件（默认 `true`，DD-128）。
    pub fn allow_v1_files_in_v2_dir(mut self, v: bool) -> Self {
        self.opts.allow_v1_files_in_v2_dir = v;
        self
    }

    /// compaction 归并并行度（S5，默认 1 = 单线程）。
    pub fn compaction_threads(mut self, v: usize) -> Self {
        self.opts.compaction_threads = v;
        self
    }

    /// 活跃 memtable 分片数（P2，默认 `1`）：见 [`crate::db::Options::write_memtables`]。
    /// 设为 `0` 表示自动（按可用核数取 ≤8 的最大 2 的幂）。
    pub fn write_memtables(mut self, v: usize) -> Self {
        self.opts.write_memtables = v;
        self
    }

    /// 自动选择活跃 memtable 分片数（等价 `write_memtables(0)`）。
    pub fn write_memtables_auto(mut self) -> Self {
        self.opts.write_memtables = 0;
        self
    }

    pub fn target_file_bytes(mut self, v: u64) -> Self {
        self.opts.target_file_bytes = v;
        self
    }

    pub fn base_level_bytes(mut self, v: u64) -> Self {
        self.opts.levels.base_level_bytes = v;
        self
    }

    pub fn level_multiplier(mut self, v: u64) -> Self {
        self.opts.levels.level_multiplier = v;
        self
    }

    pub fn max_level(mut self, v: u8) -> Self {
        self.opts.levels.max_level = v;
        self
    }

    pub fn l0_files(mut self, soft: usize, slow: usize, stop: usize) -> Self {
        self.opts.levels.l0_soft_files = soft;
        self.opts.levels.l0_slow_files = slow;
        self.opts.levels.l0_stop_files = stop;
        self
    }

    pub fn table_cache_open_files(mut self, v: usize) -> Self {
        self.opts.table_cache_open_files = v;
        self
    }

    pub fn io_rate_limit_bytes_per_sec(mut self, v: u64) -> Self {
        self.opts.io_rate_limit_bytes_per_sec = v;
        self
    }

    /// Slow 水位下每多 1 个 L0 文件的写延迟（微秒）。
    pub fn slow_delay_us(mut self, v: u64) -> Self {
        self.opts.slow_delay_us = v;
        self
    }

    pub fn compaction_enabled(mut self, v: bool) -> Self {
        self.opts.compaction_enabled = v;
        self
    }

    /// 只读打开（DD-093）。
    pub fn read_only(mut self, v: bool) -> Self {
        self.opts.read_only = v;
        self
    }

    /// 纯内存模式（M6）：数据只在进程内存里，`dir` 仅作文件名前缀（DD-111）。
    pub fn in_memory(mut self, v: bool) -> Self {
        self.opts.in_memory = v;
        self
    }

    /// 抢目录锁的最长等待（DD-093）：`Duration::ZERO` = 立即失败，
    /// `Duration::MAX` = 永久等待。
    pub fn lock_timeout(mut self, v: std::time::Duration) -> Self {
        self.opts.lock_timeout = v;
        self
    }

    /// [`DB::drop_range`] 单次重写字节上限（0 = 不限制）。
    pub fn drop_range_max_bytes(mut self, v: u64) -> Self {
        self.opts.drop_range_max_bytes = v;
        self
    }

    /// 校验并产出 `Options`。
    pub fn build(self) -> Result<Options, OptionsError> {
        validate(&self.opts)?;
        Ok(self.opts)
    }

    /// 不做校验直接取出（仅用于"先构造再统一校验"的场景，如 profile 组合）。
    pub fn build_unchecked(self) -> Options {
        self.opts
    }
}

impl Options {
    /// 便捷入口：`Options::builder(dir).write_buffer_bytes(..).build()?`。
    pub fn builder(dir: impl Into<std::path::PathBuf>) -> OptionsBuilder {
        OptionsBuilder::new(dir)
    }
}

/// 打开前的最小目录检查（不属于参数校验，但同样是"早失败"）。
pub fn check_dir(dir: &Path) -> Result<(), OptionsError> {
    if dir.as_os_str().is_empty() {
        return Err(OptionsError::Invalid {
            field: "dir",
            reason: "不能为空".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> OptionsBuilder {
        OptionsBuilder::new("/tmp/ebony-test")
            .write_buffer_bytes(64 * 1024 * 1024)
            .base_level_bytes(256 * 1024 * 1024)
            .target_file_bytes(32 * 1024 * 1024)
            .vlog_segment_bytes(512 * 1024 * 1024)
    }

    #[test]
    fn map_advice_parse_roundtrip() {
        for a in [MapAdvice::WillNeed, MapAdvice::Random, MapAdvice::None] {
            assert_eq!(MapAdvice::parse(a.as_str()), Some(a));
        }
        assert_eq!(MapAdvice::parse(" RANDOM "), Some(MapAdvice::Random));
        assert_eq!(MapAdvice::parse(""), None);
        assert_eq!(MapAdvice::parse("always"), None);
        // 默认值必须保持历史行为（整文件 WILLNEED）。
        assert_eq!(MapAdvice::default(), MapAdvice::WillNeed);
    }

    #[test]
    fn default_options_pass_validation() {
        assert!(validate(&Options::new("/tmp/x")).is_ok());
    }

    /// 无 `zstd` 构建：默认不要求压缩（否则默认参数连库都打不开），
    /// 但显式配了压缩级别必须在打开时就被拒绝。
    #[cfg(not(feature = "zstd"))]
    #[test]
    fn compression_rejected_without_zstd_feature() {
        let o = Options::new("/tmp/x");
        assert!(
            o.level_compression.iter().all(|lvl| *lvl == 0),
            "无 zstd 构建的默认值不能带压缩级别：{:?}",
            o.level_compression
        );
        assert!(validate(&o).is_ok());

        let mut bad = Options::new("/tmp/x");
        bad.level_compression = vec![0, 3];
        let e = validate(&bad).unwrap_err();
        assert!(
            matches!(
                e,
                OptionsError::Invalid {
                    field: "level_compression",
                    ..
                }
            ),
            "应提前拒绝而不是等 compaction 报错：{e}"
        );
    }

    #[test]
    fn builder_produces_valid_options() {
        let o = base().build().unwrap();
        assert_eq!(o.write_buffer_bytes, 64 * 1024 * 1024);
        assert_eq!(o.levels.base_level_bytes, 256 * 1024 * 1024);
    }

    #[test]
    fn tiny_write_buffer_rejected() {
        // block 默认 16KB → 写缓冲至少要 64KB
        let e = base().write_buffer_bytes(16 * 1024).build().unwrap_err();
        assert!(matches!(
            e,
            OptionsError::Inconsistent {
                a: "write_buffer_bytes",
                ..
            }
        ));
        assert!(base().write_buffer_bytes(64 * 1024).build().is_ok());
    }

    #[test]
    fn misaligned_block_rejected() {
        let e = base().block_bytes(5000).build().unwrap_err();
        assert!(matches!(
            e,
            OptionsError::Invalid {
                field: "block_bytes",
                ..
            }
        ));
    }

    #[test]
    fn inline_too_large_rejected() {
        let e = base().inline_max_bytes(8192).build().unwrap_err();
        assert!(matches!(
            e,
            OptionsError::Inconsistent {
                a: "inline_max_bytes",
                ..
            }
        ));
    }

    #[test]
    fn bloom_bits_out_of_range_rejected() {
        assert!(base().bloom_bits_per_key(0).build().is_err());
        assert!(base().bloom_bits_per_key(25).build().is_err());
        assert!(base().bloom_bits_per_key(24).build().is_ok());
    }

    #[test]
    fn level_base_too_small_rejected() {
        // write_buffer 64MB → base 必须 >= 64MB
        let e = base()
            .base_level_bytes(32 * 1024 * 1024)
            .build()
            .unwrap_err();
        assert!(matches!(
            e,
            OptionsError::Inconsistent {
                a: "levels.base_level_bytes",
                ..
            }
        ));
    }

    #[test]
    fn l0_watermarks_must_be_ordered() {
        assert!(base().l0_files(8, 20, 36).build().is_ok());
        assert!(base().l0_files(20, 8, 36).build().is_err());
        assert!(base().l0_files(8, 36, 20).build().is_err());
        assert!(base().l0_files(8, 8, 36).build().is_err(), "不允许相等");
    }

    #[test]
    fn target_file_bytes_range() {
        // block 默认 16KB
        assert!(
            base().target_file_bytes(8 * 1024).build().is_err(),
            "小于一个 block"
        );
        assert!(
            base().target_file_bytes(512 * 1024 * 1024).build().is_err(),
            "大于 base_level_bytes"
        );
        assert!(base().target_file_bytes(16 * 1024).build().is_ok());
    }

    #[test]
    fn vlog_segment_must_be_large_enough() {
        // P1-⑦ 放宽：不再要求 ≥16×target，小段（16/32MB）必须合法。
        assert!(base()
            .target_file_bytes(32 * 1024 * 1024)
            .vlog_segment_bytes(16 * 1024 * 1024)
            .build()
            .is_ok());
        // 但仍必须至少容纳 2 个 block（默认 block 16KB → 下限 32KB）。
        let e = base().vlog_segment_bytes(16 * 1024).build().unwrap_err();
        assert!(matches!(
            e,
            OptionsError::Inconsistent {
                a: "vlog_segment_bytes",
                b: "block_bytes",
                ..
            }
        ));
    }

    #[test]
    fn write_memtables_zero_is_auto_and_others_power_of_two() {
        assert!(base().write_memtables(0).build().is_ok(), "0 = 自动");
        assert!(base().write_memtables_auto().build().is_ok());
        assert!(base().write_memtables(4).build().is_ok());
        assert!(base().write_memtables(3).build().is_err());
        assert!(base().write_memtables(32).build().is_err());
        let auto = crate::db::auto_write_memtables();
        assert!(
            (1..=8).contains(&auto) && auto.is_power_of_two(),
            "自动分片数应是 [1,8] 内 2 的幂，实得 {auto}"
        );
    }

    #[test]
    fn rate_limit_zero_or_at_least_8mb() {
        assert!(base().io_rate_limit_bytes_per_sec(0).build().is_ok());
        assert!(base()
            .io_rate_limit_bytes_per_sec(8 * 1024 * 1024)
            .build()
            .is_ok());
        assert!(base()
            .io_rate_limit_bytes_per_sec(1024 * 1024)
            .build()
            .is_err());
    }

    #[test]
    fn gc_threshold_open_interval() {
        assert!(base().vlog_gc_threshold(0.2).build().is_ok());
        assert!(base().vlog_gc_threshold(0.0).build().is_err());
        assert!(base().vlog_gc_threshold(1.0).build().is_err());
    }

    #[test]
    fn error_messages_name_the_field() {
        let e = base().write_buffer_bytes(1024).build().unwrap_err();
        let msg = format!("{e}");
        assert!(
            msg.contains("write_buffer_bytes"),
            "错误信息应含字段名：{msg}"
        );
        assert!(msg.contains("4 个 block"), "错误信息应含约束：{msg}");
    }

    #[test]
    fn build_unchecked_skips_validation() {
        let o = base().write_buffer_bytes(1024).build_unchecked();
        assert_eq!(o.write_buffer_bytes, 1024);
        assert!(validate(&o).is_err());
    }

    #[test]
    fn check_dir_rejects_empty() {
        assert!(check_dir(Path::new("")).is_err());
        assert!(check_dir(Path::new("/tmp/x")).is_ok());
    }
}
