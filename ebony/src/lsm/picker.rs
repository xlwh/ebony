//! Compaction picker（04 篇 §3/§4、DD-010）。
//!
//! 职责：**纯函数**地看一个 [`Version`]，决定"现在该压哪一层、拿哪些文件"。
//! 不做 IO、不改状态 —— 这样评分逻辑可以被穷举测试。
//!
//! # 评分（04 篇 §4）
//!
//! | 层 | 分数 |
//! |---|---|
//! | L0 | `文件数 / l0_soft_files`（默认 8） |
//! | L1..Ln | `层字节数 / level_target_bytes(L)` |
//!
//! 取分数最高且 `>= 1.0` 的层；若都不足 1.0 但有 `>= 0.9` 的，也压它（防饿死）。
//!
//! # 输入选择
//!
//! - **L0 取全部文件**：L0 各文件 key 区间任意重叠，只取部分会让"同一 key 的多版本"
//!   散落在不同 L0 文件里，下游无法安全丢弃旧版本。全取是 04 篇 §3"L0 必须取所有
//!   重叠文件"的最简安全实现。
//! - **L>=1 从 `compact_pointer` 开始**取第一个文件（公平轮转），再把下层与它重叠的
//!   文件全部带上。
//! - **trivial move**：单文件 + 下层无重叠 ⇒ 只改 manifest，零字节重写（04 篇 §6.4）。
//!
//! # 未实现（P4）
//!
//! `max_grandparent_overlap_bytes` 的输出切分约束、`max_compaction_bytes` 的输入
//! 扩张、tiered/fifo 层的评分 —— 这些在 P4 随 Options 一起接入（DD-032 已登记
//! P2 的调度简化）。

use crate::lsm::version::Version;
use crate::types::version_edit::FileMeta;

/// 层的组织方式（04 篇 §3.2）。
///
/// # FIFO 只能用在 L0
///
/// FIFO 的语义是"按写入时间淘汰最老的文件"。这个前提只在 **L0** 成立：
/// L0 的每个文件都是一次 flush 的产物，文件之间天然按时间有序。
///
/// 更深层的文件是 compaction 的产物，**按 key 区间**切分；按时间淘汰会整段
/// 删掉某个 key 区间（连同里面最新的值），属于数据丢失。因此 `Fifo` 配在
/// L0 以外的层会被 `Options` 校验拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelKind {
    /// 层内文件 key 区间不重叠，容量超限时与下一层合并。
    Leveled,
    /// 层内允许多个 run（每次 compaction 产出一个 run），run 数超限时合并**本层**所有 run。
    Tiered,
    /// 只按写入时间淘汰最老的文件，不做合并（最深层专用，用于 TTL 型负载）。
    Fifo,
}

impl LevelKind {
    pub fn as_u8(self) -> u8 {
        match self {
            LevelKind::Leveled => 0,
            LevelKind::Tiered => 1,
            LevelKind::Fifo => 2,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(LevelKind::Leveled),
            1 => Some(LevelKind::Tiered),
            2 => Some(LevelKind::Fifo),
            _ => None,
        }
    }
}

/// 分层参数（09 篇 §2 的 `LevelPolicy` 子集）。
#[derive(Debug, Clone)]
pub struct LevelOptions {
    pub max_level: u8,
    /// 相邻层容量倍数 `T`（默认 10）。
    pub level_multiplier: u64,
    /// L1 的目标字节数（默认 256MB）。
    pub base_level_bytes: u64,
    pub l0_soft_files: usize,
    pub l0_slow_files: usize,
    pub l0_stop_files: usize,
    /// 单次 compaction 的输入上限（默认 4GB）。
    pub max_compaction_bytes: u64,
    /// 每层的组织方式（下标 = 层号；缺省全 Leveled）。
    pub level_kinds: Vec<LevelKind>,
    /// tiered 层允许的最大 run 数（超过就合并本层）。
    pub tiered_runs: usize,
    /// fifo 层的容量上限（超过就淘汰最老文件）；0 表示不限制。
    pub fifo_max_bytes: u64,
    /// 是否允许 trivial move（单文件 + 下层无重叠 ⇒ 只改 manifest，零字节重写）。
    pub trivial_move: bool,
    /// 输出文件与 **grandparent（L+2）** 的重叠上限（04 篇 §6.2）。
    ///
    /// 超过就在 key 边界切分：把"将来压到 L+2 时要重读的字节量"控制在可预期范围内，
    /// 否则一次深层 compaction 可能拖进几 GB 输入（`max_compaction_bytes` 也拦不住，
    /// 因为那是"单次输入"上限，而 grandparent 重叠是"未来"的成本）。
    pub max_grandparent_overlap_bytes: u64,
}

impl Default for LevelOptions {
    fn default() -> Self {
        LevelOptions {
            max_level: 7,
            level_multiplier: 10,
            base_level_bytes: 256 * 1024 * 1024,
            l0_soft_files: 8,
            l0_slow_files: 20,
            l0_stop_files: 36,
            max_compaction_bytes: 4 * 1024 * 1024 * 1024,
            level_kinds: Vec::new(),
            tiered_runs: 4,
            fifo_max_bytes: 0,
            trivial_move: true,
            // 祖父层重叠上限：**绝对值** 320MB，与 `target_file_bytes` 无关。
            // （历史上按"10 × 默认 32MB"取这个数，但二者并不联动：把
            //  `target_file_bytes` 改小后这个上限只是变得更宽松，不是错误。）
            max_grandparent_overlap_bytes: 320 * 1024 * 1024,
        }
    }
}

impl LevelOptions {
    /// 第 `level` 层的目标字节数（L0 用文件数控制，返回 0）。
    pub fn level_target_bytes(&self, level: u8) -> u64 {
        if level == 0 {
            return 0;
        }
        let mut target = self.base_level_bytes;
        for _ in 1..level {
            target = target.saturating_mul(self.level_multiplier);
        }
        target
    }

    /// 第 `level` 层的组织方式（未配置时为 Leveled）。
    pub fn kind_of(&self, level: u8) -> LevelKind {
        self.level_kinds
            .get(level as usize)
            .copied()
            .unwrap_or(LevelKind::Leveled)
    }

    /// 写停顿水位（04 篇 §8）。
    pub fn stall_level(&self, l0_files: usize) -> StallLevel {
        if l0_files >= self.l0_stop_files {
            StallLevel::Stop
        } else if l0_files >= self.l0_slow_files {
            StallLevel::Slow
        } else if l0_files >= self.l0_soft_files {
            StallLevel::Soft
        } else {
            StallLevel::None
        }
    }
}

/// L0 文件数对应的停顿等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StallLevel {
    None,
    /// 开始主动调度 compaction（不影响写入）。
    Soft,
    /// 写入路径加入延迟。
    Slow,
    /// 阻塞写入直到 L0 降下来。
    Stop,
}

impl StallLevel {
    /// 稳定的短名，用于**结构化日志与指标标签**（改它等于改可观测性契约）。
    pub fn name(self) -> &'static str {
        match self {
            StallLevel::None => "none",
            StallLevel::Soft => "soft",
            StallLevel::Slow => "slow",
            StallLevel::Stop => "stop",
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            StallLevel::None => 0,
            StallLevel::Soft => 1,
            StallLevel::Slow => 2,
            StallLevel::Stop => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => StallLevel::None,
            1 => StallLevel::Soft,
            2 => StallLevel::Slow,
            _ => StallLevel::Stop,
        }
    }

    /// 进入该等级所需的 L0 文件数（滞回的"上沿"）。
    pub fn entry_threshold(self, levels: &LevelOptions) -> usize {
        match self {
            StallLevel::None => 0,
            StallLevel::Soft => levels.l0_soft_files,
            StallLevel::Slow => levels.l0_slow_files,
            StallLevel::Stop => levels.l0_stop_files,
        }
    }
}

/// 为什么选这次 compaction（指标与日志用）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PickReason {
    /// L0 文件数超软限。
    L0FileCount { files: usize },
    /// 某层字节数超目标。
    LevelBytes { level: u8, bytes: u64, target: u64 },
    /// 防饿死回退（分数不足 1.0 但仍选最高）。
    AntiStarvation { level: u8, score: f64 },
    /// 人工触发（`compact_range`）：不参与评分，直接压指定区间的文件。
    Manual,
}

/// 一次 compaction 计划。
#[derive(Debug, Clone, PartialEq)]
pub struct Compaction {
    pub level: u8,
    pub output_level: u8,
    /// 本层输入文件。
    pub inputs: Vec<FileMeta>,
    /// 下层重叠文件。
    pub overlaps: Vec<FileMeta>,
    /// grandparent（输出层的下一层）中与输出 key range 重叠的文件。
    ///
    /// 只用于**输出切分**（04 篇 §6.2），不参与合并。
    pub grandparents: Vec<FileMeta>,
    /// 单个输出文件允许的 grandparent 重叠字节上限（0 = 不限制）。
    pub max_grandparent_overlap_bytes: u64,
    /// 是否可只改 manifest（零字节重写）。
    pub is_trivial_move: bool,
    /// 输出是否为最底层（决定墓碑能否丢弃，DD-012）。
    pub is_bottommost: bool,
    /// 是否直接丢弃输入（fifo 淘汰，不产出新文件）。
    pub drop_inputs: bool,
    pub reason: PickReason,
}

impl Compaction {
    /// 输入字节数（用于限速与日志）。
    pub fn input_bytes(&self) -> u64 {
        self.inputs.iter().map(|f| f.file_size).sum::<u64>()
            + self.overlaps.iter().map(|f| f.file_size).sum::<u64>()
    }

    /// 输入的 key 区间（闭区间）。
    pub fn key_range(&self) -> (Vec<u8>, Vec<u8>) {
        let mut lo: Option<&[u8]> = None;
        let mut hi: Option<&[u8]> = None;
        for f in self.inputs.iter().chain(self.overlaps.iter()) {
            if lo.is_none() || f.smallest_key.as_slice() < lo.unwrap() {
                lo = Some(&f.smallest_key);
            }
            if hi.is_none() || f.largest_key.as_slice() > hi.unwrap() {
                hi = Some(&f.largest_key);
            }
        }
        (
            lo.map(|v| v.to_vec()).unwrap_or_default(),
            hi.map(|v| v.to_vec()).unwrap_or_default(),
        )
    }
}

/// 选一次 compaction；没有需要压的层返回 `None`。
pub fn pick(v: &Version, opts: &LevelOptions) -> Option<Compaction> {
    let mut best: Option<(u8, f64, PickReason)> = None;
    // L0：默认按文件数；若 L0 被配成 fifo，则按容量
    let l0_files = v.level_file_count(0);
    if l0_files > 0 {
        let score = if opts.kind_of(0) == LevelKind::Fifo && opts.fifo_max_bytes > 0 {
            v.level_bytes(0) as f64 / opts.fifo_max_bytes as f64
        } else {
            l0_files as f64 / opts.l0_soft_files.max(1) as f64
        };
        if score >= 1.0 {
            best = Some((0, score, PickReason::L0FileCount { files: l0_files }));
        }
    }
    // L1..max：按层类型评分
    for level in 1..=opts.max_level {
        let bytes = v.level_bytes(level);
        if bytes == 0 {
            continue;
        }
        let score = match opts.kind_of(level) {
            // leveled：字节 / 目标
            LevelKind::Leveled => {
                let target = opts.level_target_bytes(level);
                if target == 0 {
                    continue;
                }
                bytes as f64 / target as f64
            }
            // tiered：run 数 / 允许的 run 数（每个文件视作一个 run）
            LevelKind::Tiered => {
                let runs = v.level_file_count(level) as f64;
                runs / opts.tiered_runs.max(1) as f64
            }
            // fifo：字节 / 容量（容量为 0 表示不淘汰）
            LevelKind::Fifo => {
                if opts.fifo_max_bytes == 0 {
                    continue;
                }
                bytes as f64 / opts.fifo_max_bytes as f64
            }
        };
        if score >= 1.0 && best.as_ref().map_or(true, |(_, s, _)| score > *s) {
            best = Some((
                level,
                score,
                PickReason::LevelBytes {
                    level,
                    bytes,
                    target: opts.level_target_bytes(level),
                },
            ));
        }
    }
    // 防饿死：都不足 1.0 时，只要最高分 >= 0.9 也压
    if best.is_none() {
        let mut fallback: Option<(u8, f64)> = None;
        let l0_score = l0_files as f64 / opts.l0_soft_files.max(1) as f64;
        if l0_files > 0 {
            fallback = Some((0, l0_score));
        }
        for level in 1..=opts.max_level {
            let bytes = v.level_bytes(level);
            let target = opts.level_target_bytes(level);
            if bytes == 0 || target == 0 {
                continue;
            }
            let score = bytes as f64 / target as f64;
            if fallback.as_ref().map_or(true, |(_, s)| score > *s) {
                fallback = Some((level, score));
            }
        }
        if let Some((level, score)) = fallback {
            if score >= 0.9 {
                best = Some((level, score, PickReason::AntiStarvation { level, score }));
            }
        }
    }

    let (level, _score, reason) = best?;
    build_compaction(v, opts, level, reason)
}

/// 根据层号与原因构造具体输入。
fn build_compaction(
    v: &Version,
    opts: &LevelOptions,
    level: u8,
    reason: PickReason,
) -> Option<Compaction> {
    let kind = opts.kind_of(level);

    // tiered：合并**本层**全部 run（输出仍在同一层）
    if kind == LevelKind::Tiered {
        let mut inputs: Vec<FileMeta> = v.files_at_level(level).into_iter().cloned().collect();
        if inputs.len() < 2 {
            return None; // 一个 run 没什么可合并的
        }
        inputs.sort_by_key(|f| (f.seqno_min, f.sst_id));
        return Some(Compaction {
            level,
            output_level: level,
            inputs,
            overlaps: Vec::new(),
            grandparents: Vec::new(),
            max_grandparent_overlap_bytes: opts.max_grandparent_overlap_bytes,
            is_trivial_move: false,
            is_bottommost: level == opts.max_level,
            drop_inputs: false,
            reason,
        });
    }

    let output_level = (level + 1).min(opts.max_level);
    if level == 0 {
        // L0 被配成 fifo：按 seqno 淘汰最老的文件（不产出）
        if kind == LevelKind::Fifo {
            let mut files: Vec<FileMeta> = v.files_at_level(0).into_iter().cloned().collect();
            files.sort_by_key(|f| (f.seqno_max, f.sst_id)); // 最老在前
            let mut total: u64 = files.iter().map(|f| f.file_size).sum();
            let mut victims = Vec::new();
            // 必须**至少保留最新一个文件**：单个文件就可能超过容量，
            // 若不加这道闸，淘汰循环会把包括最新数据在内的所有文件删光。
            let keep = files.len().saturating_sub(1);
            for (idx, f) in files.into_iter().enumerate() {
                if total <= opts.fifo_max_bytes || idx == keep {
                    break;
                }
                total -= f.file_size;
                victims.push(f);
            }
            if victims.is_empty() {
                return None;
            }
            return Some(Compaction {
                level: 0,
                output_level: 0,
                inputs: victims,
                overlaps: Vec::new(),
                grandparents: Vec::new(),
                max_grandparent_overlap_bytes: opts.max_grandparent_overlap_bytes,
                is_trivial_move: false,
                is_bottommost: false,
                drop_inputs: true,
                reason,
            });
        }

        // L0：取"最老文件 + 与它区间重叠的全部 L0 文件"这一个闭包。
        //
        // 旧实现把**整个 L0** 一次性吞下：100k×4KB（write_buffer=64MB）在写满
        // 8 个 L0 文件（655MB）时触发一次 655MB→640MB 的重写，耗时 1.09s，
        // 而这段时间完全落在触发它的那一个 `put` 上（同步 compaction）。
        // DD-127 起这段时间在后台 worker 上，写者只在 L0 触及 Stop 水位时才等。
        //
        // 闭包语义保证：同一个 key 的多版本只会出现在重叠的文件里，所以闭包内
        // 一定能看到该 key 的全部版本（墓碑/旧版本丢弃规则仍然安全）；闭包之外
        // 的文件与闭包区间不相交，可以留给下一轮。顺序写的场景（每次 flush 覆盖
        // 一段连续 key）闭包通常只有 1 个文件，于是退化成"单文件下移"，配合
        // 下面的 L0 trivial move 判定几乎零成本。
        let mut pending: Vec<FileMeta> = v.files_at_level(0).into_iter().cloned().collect();
        if pending.is_empty() {
            return None;
        }
        // 按 seqno_max 升序排列，输出顺序稳定（旧→新）
        pending.sort_by_key(|f| (f.seqno_max, f.sst_id));
        let mut inputs: Vec<FileMeta> = vec![pending.remove(0)];
        let (mut lo, mut hi) = range_of(&inputs);
        loop {
            let mut grew = false;
            let mut i = 0;
            while i < pending.len() {
                let f = &pending[i];
                if f.largest_key >= lo && f.smallest_key <= hi {
                    if f.smallest_key < lo {
                        lo = f.smallest_key.clone();
                    }
                    if f.largest_key > hi {
                        hi = f.largest_key.clone();
                    }
                    inputs.push(pending.remove(i));
                    grew = true;
                } else {
                    i += 1;
                }
            }
            if !grew {
                break;
            }
        }
        let overlaps = overlapping(v, output_level, &lo, &hi);
        // 合并范围必须把 overlaps 一起并进来：输出文件的 key 区间是
        // **inputs ∪ overlaps**，而 `is_bottommost`（墓碑能否丢，DD-012）与
        // grandparent 重叠都按这个完整区间判定。
        //
        // 漏掉这一步会让"闭包比 overlap 窄"时丢错墓碑：实测（differential seed 1）
        // 闭包 [k003,k034]、L1 重叠文件 [k001,k039]，k001 的墓碑只存在于 overlap 里，
        // 按闭包区间看 L2 的 k001 文件"不重叠"⇒ 墓碑被丢 ⇒ 删除的数据复活。
        absorb(&overlaps, &mut lo, &mut hi);
        let grandparents = overlapping(v, output_level.saturating_add(1), &lo, &hi);
        let is_bottommost = is_bottommost(v, opts, output_level, &lo, &hi);
        // 单文件 + 与目标层无重叠 ⇒ 下移是"改 manifest"而不是重写数据
        // （LevelDB 只在 L>=1 做 trivial move；L0 单文件下移同样安全：它就是该
        //  区间的唯一写入者，L0 里剩下的文件都在它之后、读路径仍先查 L0）。
        let is_trivial_move = opts.trivial_move && inputs.len() == 1 && overlaps.is_empty();
        return Some(Compaction {
            level,
            output_level,
            inputs,
            overlaps,
            grandparents,
            max_grandparent_overlap_bytes: opts.max_grandparent_overlap_bytes,
            is_trivial_move,
            is_bottommost,
            drop_inputs: false,
            reason,
        });
    }

    // L>=1：从 compact_pointer 开始取一个文件（公平轮转）
    let files = v.files_at_level(level);
    if files.is_empty() {
        return None;
    }
    let pointer = v.compact_pointer(level);
    let idx = files
        .iter()
        .position(|f| f.largest_key.as_slice() > pointer)
        .unwrap_or(0);
    let chosen = files[idx].clone();
    let mut inputs = vec![chosen];
    let (mut lo, mut hi) = range_of(&inputs);
    let overlaps = overlapping(v, output_level, &lo, &hi);
    // `max_compaction_bytes`：种子文件与下层有重叠（即这轮已经要真重写）时，
    // 把本层相邻文件并进同一轮（RocksDB 的 input expansion）——同一段下层数据
    // 只被重写一次，write amp 更低。输入总量用 `max_compaction_bytes` 封顶：
    // 单次 compaction 过长会拖慢 L0 排空、把写者推到 Stop 水位。
    //
    // 种子文件无论多大都要压（否则这一层永远压不下去）；trivial move 不扩张，
    // 免得把那条款路径变成真实重写。
    if !overlaps.is_empty() && opts.max_compaction_bytes > 0 {
        let mut total: u64 = inputs.iter().map(|f| f.file_size).sum();
        let mut next = idx + 1;
        while next < files.len() {
            let add = files[next].file_size;
            if total.saturating_add(add) > opts.max_compaction_bytes {
                break;
            }
            total += add;
            inputs.push(files[next].clone());
            next += 1;
        }
        if inputs.len() > 1 {
            let (nlo, nhi) = range_of(&inputs);
            lo = nlo;
            hi = nhi;
        }
    }
    let overlaps = if inputs.len() > 1 {
        overlapping(v, output_level, &lo, &hi)
    } else {
        overlaps
    };
    // 同 L0 分支：输出区间 = inputs ∪ overlaps，判定必须用完整区间。
    absorb(&overlaps, &mut lo, &mut hi);
    let grandparents = overlapping(v, output_level.saturating_add(1), &lo, &hi);

    // trivial move：单文件 + 下层无重叠
    let is_trivial_move = opts.trivial_move && overlaps.is_empty() && output_level > level;
    let is_bottommost = is_bottommost(v, opts, output_level, &lo, &hi);
    Some(Compaction {
        level,
        output_level,
        inputs,
        overlaps,
        grandparents,
        max_grandparent_overlap_bytes: opts.max_grandparent_overlap_bytes,
        is_trivial_move,
        is_bottommost,
        drop_inputs: false,
        reason,
    })
}

fn range_of(files: &[FileMeta]) -> (Vec<u8>, Vec<u8>) {
    let mut lo = files[0].smallest_key.clone();
    let mut hi = files[0].largest_key.clone();
    absorb(&files[1..], &mut lo, &mut hi);
    (lo, hi)
}

/// 把 `files` 的 key 区间并进 `[lo, hi]`（取并集的最小/最大）。
fn absorb(files: &[FileMeta], lo: &mut Vec<u8>, hi: &mut Vec<u8>) {
    for f in files {
        if f.smallest_key < *lo {
            *lo = f.smallest_key.clone();
        }
        if f.largest_key > *hi {
            *hi = f.largest_key.clone();
        }
    }
}

/// 某层与 `[lo, hi]` 有重叠的文件（按 key 升序）。
fn overlapping(v: &Version, level: u8, lo: &[u8], hi: &[u8]) -> Vec<FileMeta> {
    v.files_at_level(level)
        .into_iter()
        .filter(|f| f.largest_key.as_slice() >= lo && f.smallest_key.as_slice() <= hi)
        .cloned()
        .collect()
}

/// 输出层是否已是最底层（决定墓碑能否丢弃，DD-012）。
fn is_bottommost(v: &Version, opts: &LevelOptions, output_level: u8, lo: &[u8], hi: &[u8]) -> bool {
    if output_level >= opts.max_level {
        return true;
    }
    // 输出层之外更深层没有覆盖该区间的文件，也视为最底层。
    for deeper in (output_level + 1)..=opts.max_level {
        if v.level_file_count(deeper) == 0 {
            continue;
        }
        if !overlapping(v, deeper, lo, hi).is_empty() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::version_edit::VersionEdit;

    fn meta(id: u64, level: u8, lo: &str, hi: &str, size: u64, seq: u64) -> FileMeta {
        FileMeta {
            sst_id: id,
            file_size: size,
            level,
            flags: 0,
            smallest_key: lo.as_bytes().to_vec(),
            largest_key: hi.as_bytes().to_vec(),
            seqno_min: 1,
            seqno_max: seq,
            entry_count: 10,
            deleted_count: 0,
            vlog_live_bytes: 0,
        }
    }

    fn version_with(files: Vec<FileMeta>) -> Version {
        let mut v = Version::new();
        for f in files {
            v.apply(&VersionEdit::AddFile(f));
        }
        v
    }

    #[test]
    fn level_targets_grow_by_multiplier() {
        let o = LevelOptions {
            base_level_bytes: 100,
            level_multiplier: 10,
            ..LevelOptions::default()
        };
        assert_eq!(o.level_target_bytes(0), 0);
        assert_eq!(o.level_target_bytes(1), 100);
        assert_eq!(o.level_target_bytes(2), 1000);
        assert_eq!(o.level_target_bytes(3), 10_000);
    }

    #[test]
    fn stall_levels() {
        let o = LevelOptions::default();
        assert_eq!(o.stall_level(0), StallLevel::None);
        assert_eq!(o.stall_level(7), StallLevel::None);
        assert_eq!(o.stall_level(8), StallLevel::Soft);
        assert_eq!(o.stall_level(20), StallLevel::Slow);
        assert_eq!(o.stall_level(36), StallLevel::Stop);
        assert_eq!(o.stall_level(100), StallLevel::Stop);
    }

    #[test]
    fn empty_version_picks_nothing() {
        let v = Version::new();
        assert!(pick(&v, &LevelOptions::default()).is_none());
    }

    #[test]
    fn l0_picks_oldest_file_when_ranges_are_disjoint() {
        let files: Vec<FileMeta> = (0..8)
            .map(|i| {
                meta(
                    i + 1,
                    0,
                    &format!("k{i:02}"),
                    &format!("k{i:02}z"),
                    1000,
                    i + 1,
                )
            })
            .collect();
        let v = version_with(files);
        let c = pick(&v, &LevelOptions::default()).expect("应选中 L0");
        assert_eq!(c.level, 0);
        assert_eq!(c.output_level, 1);
        // 区间互不相交 ⇒ 闭包只有最老的一个文件（避免一次性重写整个 L0）
        assert_eq!(c.inputs.len(), 1, "L0 只取最老文件的闭包");
        assert_eq!(c.inputs[0].seqno_max, 1);
        assert!(c.is_trivial_move, "单文件且与 L1 无重叠 ⇒ 下移不重写数据");
        assert!(matches!(c.reason, PickReason::L0FileCount { files: 8 }));
    }

    #[test]
    fn l0_picks_whole_overlap_closure() {
        // 8 个文件的区间互相重叠 ⇒ 闭包必须包含全部（同一 key 的多版本不能被拆批）
        let files: Vec<FileMeta> = (0..8)
            .map(|i| meta(i + 1, 0, "a", "z", 1000, i + 1))
            .collect();
        let v = version_with(files);
        let c = pick(&v, &LevelOptions::default()).expect("应选中 L0");
        assert_eq!(c.inputs.len(), 8, "重叠闭包必须全取");
        // 输入按 seqno 升序（旧→新）
        assert_eq!(c.inputs[0].seqno_max, 1);
        assert_eq!(c.inputs[7].seqno_max, 8);
        assert!(!c.is_trivial_move);
    }

    /// 回归：`is_bottommost` 必须按 **inputs ∪ overlaps** 的区间判定。
    ///
    /// 复现 differential seed 1 的数据丢失：闭包 `[k003,k034]`、L1 重叠文件
    /// `[k001,k039]`、L2 有 `[k001,k001]`。只看闭包区间会认为"L2 不重叠 ⇒ 可以丢墓碑"，
    /// 但 k001 的墓碑就在 overlap 文件里，丢掉后删除的 k001 会从 L2 的旧值复活。
    #[test]
    fn bottommost_covers_overlap_range() {
        let mut files = vec![
            meta(1, 0, "k007", "k029", 1000, 1), // 最老 ⇒ 闭包起点
            meta(2, 0, "k003", "k034", 1000, 2), // 与上重叠 ⇒ 进闭包，区间扩到 k003..k034
            meta(3, 1, "k001", "k039", 1000, 3), // L1 重叠：k001 的墓碑在这里
            meta(4, 2, "k001", "k001", 1000, 4), // L2 旧值：k001 不能复活
        ];
        // 凑到 8 个 L0 文件触发 L0 评分，且这 6 个区间与闭包不相交
        for i in 0..6u64 {
            files.push(meta(
                i + 5,
                0,
                &format!("z{i}"),
                &format!("z{i}z"),
                1000,
                i + 3,
            ));
        }
        let v = version_with(files);
        let c = pick(&v, &LevelOptions::default()).expect("应选中 L0");
        assert_eq!(c.level, 0);
        assert_eq!(c.inputs.len(), 2, "闭包只含两个重叠文件");
        assert_eq!(c.overlaps.len(), 1);
        assert!(
            !c.is_bottommost,
            "输出区间含 overlap 的 k001，L2 有旧值 ⇒ 绝不能当最底层丢墓碑"
        );
    }

    #[test]
    fn l0_below_soft_limit_is_not_picked() {
        let files: Vec<FileMeta> = (0..3)
            .map(|i| meta(i + 1, 0, &format!("k{i}"), &format!("k{i}z"), 1000, i + 1))
            .collect();
        let v = version_with(files);
        assert!(pick(&v, &LevelOptions::default()).is_none());
    }

    #[test]
    fn level_bytes_over_target_is_picked() {
        let o = LevelOptions {
            base_level_bytes: 1000,
            ..LevelOptions::default()
        };
        // L1 两个文件共 2000 字节 > target 1000
        let v = version_with(vec![
            meta(1, 1, "a", "m", 1000, 1),
            meta(2, 1, "n", "z", 1000, 2),
        ]);
        let c = pick(&v, &o).expect("应选中 L1");
        assert_eq!(c.level, 1);
        assert_eq!(c.output_level, 2);
        assert!(matches!(c.reason, PickReason::LevelBytes { level: 1, .. }));
    }

    #[test]
    fn compact_pointer_rotates_selection() {
        let o = LevelOptions {
            base_level_bytes: 100,
            ..LevelOptions::default()
        };
        let mut v = version_with(vec![
            meta(1, 1, "a", "c", 100, 1),
            meta(2, 1, "d", "f", 100, 2),
            meta(3, 1, "g", "i", 100, 3),
        ]);
        // 第一次：从最小的文件开始
        let c1 = pick(&v, &o).unwrap();
        assert_eq!(c1.inputs[0].sst_id, 1);
        // 记录指针到第一个文件末尾 → 下次应选第二个
        v.apply(&VersionEdit::CompactionProgress(
            crate::types::version_edit::CompactionProgress {
                level: 1,
                start_key: Vec::new(),
                end_key: b"c".to_vec(),
                done_bytes: 0,
            },
        ));
        let c2 = pick(&v, &o).unwrap();
        assert_eq!(c2.inputs[0].sst_id, 2, "指针应让选择轮转");
        // 指针越过全部 → 回绕到第一个
        v.apply(&VersionEdit::CompactionProgress(
            crate::types::version_edit::CompactionProgress {
                level: 1,
                start_key: Vec::new(),
                end_key: b"zzz".to_vec(),
                done_bytes: 0,
            },
        ));
        let c3 = pick(&v, &o).unwrap();
        assert_eq!(c3.inputs[0].sst_id, 1, "指针越界应回绕");
    }

    #[test]
    fn trivial_move_when_no_overlap() {
        let o = LevelOptions {
            base_level_bytes: 100,
            ..LevelOptions::default()
        };
        // L1 有 a~c，L2 有 x~z（不重叠）
        let v = version_with(vec![
            meta(1, 1, "a", "c", 200, 1),
            meta(2, 2, "x", "z", 100, 2),
        ]);
        let c = pick(&v, &o).unwrap();
        assert_eq!(c.level, 1);
        assert!(c.is_trivial_move, "无重叠应走 trivial move");
        assert!(c.overlaps.is_empty());
        assert_eq!(c.input_bytes(), 200);
    }

    #[test]
    fn trivial_move_disabled_forces_rewrite() {
        let o = LevelOptions {
            trivial_move: false,
            base_level_bytes: 1000,
            ..LevelOptions::default()
        };
        // L1 单文件，L2 为空 → 正常情况下是 trivial move
        let v = version_with(vec![meta(1, 1, "a", "z", 2000, 1)]);
        let c = pick(&v, &o).expect("L1 应触发");
        assert!(
            !c.is_trivial_move,
            "trivial_move=false 时必须真重写，不能零字节下推"
        );
    }

    #[test]
    fn max_compaction_bytes_caps_input_expansion() {
        // L1 三个文件各 100B，L2 有重叠 ⇒ 触发真重写，允许把相邻文件一起并进来
        let v = version_with(vec![
            meta(1, 1, "a", "c", 100, 1),
            meta(2, 1, "d", "f", 100, 2),
            meta(3, 1, "g", "i", 100, 3),
            meta(4, 2, "b", "h", 100, 4),
        ]);
        // 默认 4GB 上限 ⇒ 三个文件并成一轮
        let o = LevelOptions {
            base_level_bytes: 100,
            ..LevelOptions::default()
        };
        let c = pick(&v, &o).unwrap();
        assert_eq!(c.inputs.len(), 3, "上限足够大时应把相邻文件并进同一轮");
        assert_eq!(c.overlaps.len(), 1);

        // 上限 250 ⇒ 只能并进第二个文件（100+100 ≤ 250 < 300）
        let capped = LevelOptions {
            base_level_bytes: 100,
            max_compaction_bytes: 250,
            ..LevelOptions::default()
        };
        let c2 = pick(&v, &capped).unwrap();
        assert_eq!(c2.inputs.len(), 2, "输入总量应被 max_compaction_bytes 封顶");
        assert_eq!(c2.inputs[0].sst_id, 1);
        assert_eq!(c2.inputs[1].sst_id, 2);

        // 种子文件本身超过上限也必须压（否则这一层永远压不下去）
        let tiny = LevelOptions {
            base_level_bytes: 100,
            max_compaction_bytes: 1,
            ..LevelOptions::default()
        };
        let c3 = pick(&v, &tiny).unwrap();
        assert_eq!(c3.inputs.len(), 1, "种子文件不受上限约束");
    }

    #[test]
    fn overlap_detected_and_not_trivial() {
        let o = LevelOptions {
            base_level_bytes: 100,
            ..LevelOptions::default()
        };
        let v = version_with(vec![
            meta(1, 1, "a", "m", 200, 1),
            meta(2, 2, "k", "z", 100, 2), // 与 a~m 重叠
        ]);
        let c = pick(&v, &o).unwrap();
        assert!(!c.is_trivial_move);
        assert_eq!(c.overlaps.len(), 1);
        assert_eq!(c.overlaps[0].sst_id, 2);
    }

    #[test]
    fn bottommost_detection() {
        let o = LevelOptions {
            base_level_bytes: 100,
            ..LevelOptions::default()
        };
        // L1 压到 L2，L3 有更深文件且区间重叠 → 非 bottommost
        let v = version_with(vec![
            meta(1, 1, "a", "m", 200, 1),
            meta(2, 2, "a", "c", 100, 2),
            meta(3, 3, "b", "d", 100, 3),
        ]);
        let c = pick(&v, &o).unwrap();
        assert_eq!(c.level, 1);
        assert!(!c.is_bottommost, "L3 有重叠文件，不是最底层");

        // 去掉 L3 后应变为 bottommost
        let v2 = version_with(vec![
            meta(1, 1, "a", "m", 200, 1),
            meta(2, 2, "a", "c", 100, 2),
        ]);
        let c2 = pick(&v2, &o).unwrap();
        assert!(c2.is_bottommost);
    }

    #[test]
    fn anti_starvation_picks_at_090() {
        let o = LevelOptions {
            base_level_bytes: 1000,
            l0_soft_files: 8,
            ..LevelOptions::default()
        };
        // L1 有 950 字节（0.95 分）：不足 1.0 但应被防饿死选中
        let v = version_with(vec![meta(1, 1, "a", "z", 950, 1)]);
        let c = pick(&v, &o).expect("0.95 分应触发防饿死");
        assert!(matches!(c.reason, PickReason::AntiStarvation { .. }));
        assert_eq!(c.level, 1);
    }

    #[test]
    fn tiered_level_merges_all_runs_in_place() {
        let o = LevelOptions {
            level_kinds: vec![LevelKind::Leveled, LevelKind::Leveled, LevelKind::Tiered],
            tiered_runs: 2,
            base_level_bytes: 1 << 40, // 让 L1 不触发
            ..LevelOptions::default()
        };
        // L2 有 3 个文件（3 个 run）> tiered_runs=2 → 应合并本层
        let v = version_with(vec![
            meta(1, 2, "a", "c", 100, 1),
            meta(2, 2, "d", "f", 100, 2),
            meta(3, 2, "g", "i", 100, 3),
        ]);
        let c = pick(&v, &o).expect("tiered 应触发");
        assert_eq!(c.level, 2);
        assert_eq!(c.output_level, 2, "tiered 合并后仍在同一层");
        assert_eq!(c.inputs.len(), 3, "应合并本层全部 run");
        assert!(c.overlaps.is_empty(), "tiered 不与下一层合并");
        assert!(!c.drop_inputs);
    }

    #[test]
    fn fifo_on_l0_evicts_oldest_files() {
        let o = LevelOptions {
            level_kinds: vec![LevelKind::Fifo],
            fifo_max_bytes: 250,
            ..LevelOptions::default()
        };
        // L0 三个文件各 100 字节 = 300 > 250 → 淘汰最老的 1 个
        let v = version_with(vec![
            meta(1, 0, "a", "c", 100, 1),
            meta(2, 0, "d", "f", 100, 2),
            meta(3, 0, "g", "i", 100, 3),
        ]);
        let c = pick(&v, &o).expect("fifo 应触发");
        assert_eq!(c.level, 0);
        assert!(c.drop_inputs, "fifo 是淘汰而非合并");
        assert_eq!(c.inputs.len(), 1, "只需淘汰到容量以内");
        assert_eq!(c.inputs[0].sst_id, 1, "应淘汰最老的文件（seqno 最小）");
    }

    #[test]
    fn fifo_on_l0_within_capacity_does_not_pick() {
        let o = LevelOptions {
            level_kinds: vec![LevelKind::Fifo],
            fifo_max_bytes: 10_000,
            ..LevelOptions::default()
        };
        let v = version_with(vec![meta(1, 0, "a", "z", 1000, 1)]);
        assert!(pick(&v, &o).is_none(), "容量内不应淘汰");
    }

    #[test]
    fn level_kind_lookup_defaults_to_leveled() {
        let o = LevelOptions::default();
        assert_eq!(o.kind_of(0), LevelKind::Leveled);
        assert_eq!(o.kind_of(7), LevelKind::Leveled);
        let o2 = LevelOptions {
            level_kinds: vec![LevelKind::Leveled, LevelKind::Tiered],
            ..LevelOptions::default()
        };
        assert_eq!(o2.kind_of(1), LevelKind::Tiered);
        assert_eq!(
            o2.kind_of(2),
            LevelKind::Leveled,
            "未配置的层回退为 Leveled"
        );
    }

    #[test]
    fn l0_beats_lower_level_when_score_higher() {
        let o = LevelOptions {
            base_level_bytes: 1000,
            l0_soft_files: 8,
            ..LevelOptions::default()
        };
        // L0 16 个文件 = 2.0 分；L1 1500 字节 = 1.5 分
        let mut files: Vec<FileMeta> = (0..16)
            .map(|i| {
                meta(
                    i + 1,
                    0,
                    &format!("a{i:02}"),
                    &format!("a{i:02}z"),
                    10,
                    i + 1,
                )
            })
            .collect();
        files.push(meta(100, 1, "b", "y", 1500, 100));
        let v = version_with(files);
        let c = pick(&v, &o).unwrap();
        assert_eq!(c.level, 0, "L0 分数更高应优先");
    }
}
