//! Compaction 执行（04 篇 §5/§6）。
//!
//! 输入 → 输出：
//!
//! ```text
//! inputs(level)  ┐
//!                ├─ k 路归并（按 user_key 升序，同 key 取最freshest）→ 输出 SST × n
//! overlaps(L+1)  ┘
//! ```
//!
//! # 新鲜度（DD-015 的核心）
//!
//! SST entry 里**没有 seqno**，所以"同 key 哪个版本更新"完全靠**来源顺序**判定：
//! 层号小的更新；同层内 `seqno_max` 大的更新。归并时给每个来源一个 `rank`
//! （越小越新），同 key 只保留 rank 最小的那条 —— 这与 07 篇读路径的
//! freshness 序完全一致，两处必须用同一套规则。
//!
//! # 丢弃规则
//!
//! - 同 key 的旧版本：丢弃（其 vLog 实体由 GC 回收，P3）。
//! - 墓碑：**只有 `is_bottommost` 时**才能丢弃（DD-012）；否则必须保留，
//!   否则更深的旧值会"复活"。
//!
//! # 提交
//!
//! 一次 compaction 只产生**一个** `VersionEdit` 序列（`AddFile×n + DelFile×m`），
//! 由调用方一次性 append 到 manifest（06 篇的原子提交）。
//!
//! # 流式归并（DD-033 已落地）
//!
//! 每个输入文件是一个 [`FileCursor`]：**一次只驻留一个数据 block**，堆里只放
//! 「每个来源的当前 key」。峰值内存 ≈ `来源数 × (block + 一条 entry)`，
//! 与文件大小、compaction 输入总量都无关。
//!
//! 早期实现把整文件读进 `Vec`（32MB × 10 文件 = 320MB 峰值），对 1TB 级
//! 数据库不可接受；语义（新鲜度、墓碑丢弃、输出切分）完全不变。

use crate::io::{CrashPoint, IoBackend};
use crate::lsm::picker::Compaction;
use crate::lsm::sst::{SstError, SstInfo, SstReader, SstValue, SstWriteOptions, SstWriter};
use crate::lsm::version::Version;
use crate::types::value_ref::ValueRef;
use crate::types::version_edit::{CompactionProgress, FileMeta, VersionEdit};
use std::collections::BinaryHeap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// compaction 错误。
#[derive(Debug)]
pub enum CompactionError {
    Sst(SstError),
    /// 输入文件在 manifest 里存在但磁盘上缺失（数据不一致）。
    MissingInput(u64),
    /// IO 层失败（含注入的崩溃点，11 篇 §5 的 C7）。
    Io(crate::io::IoError),
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactionError::Sst(e) => write!(f, "compaction sst: {e}"),
            CompactionError::MissingInput(id) => write!(f, "compaction 输入缺失: sst {id}"),
            CompactionError::Io(e) => write!(f, "compaction io: {e}"),
        }
    }
}

impl std::error::Error for CompactionError {}

impl From<crate::io::IoError> for CompactionError {
    fn from(e: crate::io::IoError) -> Self {
        CompactionError::Io(e)
    }
}

impl From<SstError> for CompactionError {
    fn from(e: SstError) -> Self {
        CompactionError::Sst(e)
    }
}

/// compaction 结果。
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    /// 一次性提交的 edit 序列。
    pub edits: Vec<VersionEdit>,
    /// 产出文件。
    pub outputs: Vec<SstInfo>,
    /// 被丢弃的条目数（旧版本 + 丢弃的墓碑）。
    pub dropped_entries: u64,
    /// 被丢弃的 vLog 引用：`(seg_id, 字节数)`，供上层扣减该段 `live_bytes`。
    ///
    /// 05 篇 §5 明确要求 compaction 是计量点之一：旧版本一旦随 flush 进了 SST，
    /// 写路径就再也看不见它的旧 ref，只能在 compaction 丢弃它时扣减。
    /// 缺了这一步，`live_bytes` 会**永久偏高**、`discardable` 偏低，
    /// GC 的垃圾率永远达不到阈值 —— 只能靠探测兜底（DD-041）硬扛。
    pub dropped_vlog: Vec<(u32, u64)>,
    /// 写出条目数。
    pub written_entries: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
}

/// compaction 的附加判定钩子。
///
/// 引擎本身不认识"范围删除"与 TTL：两者都是 DB 层的语义，compaction 只负责在
/// **每个 key 的最新版本**上问一句"还留吗"。同 key 的旧版本已在归并阶段丢弃，
/// 所以钩子返回"丢"就等于删掉该 key 的全部版本（DD-096 / DD-095）。
/// 判断"该 key 还留吗"的钩子。
///
/// 带 `Sync`：S5 的分片并行 compaction 会让多个分片**同时**问同一个钩子。
/// 钩子必须是纯函数式读取（只读共享状态），不能有内部可变性。
pub type KeepHook<'a> = &'a (dyn Fn(&[u8]) -> bool + Sync);
/// 判断"该 key 的最新版本是否已过期"的钩子（`Sync` 原因同上）。
pub type ExpiredHook<'a> = &'a (dyn Fn(&[u8], ValueRef, Option<&[u8]>) -> bool + Sync);

#[derive(Clone, Copy)]
pub struct CompactHooks<'a> {
    /// 返回 `false` = 丢弃该 key 的全部版本（`drop_range` / `drop_prefix`）。
    pub keep: Option<KeepHook<'a>>,
    /// 返回 `true` = 该 key 的最新版本已过期，连同更旧版本一起丢弃（TTL）。
    pub expired: Option<ExpiredHook<'a>>,
    /// 仍在活跃水位以上的版本下界（DD-130）：`seqno >= min_retained_seqno`
    /// 的版本全部保留（快照要读它们）。默认 `u64::MAX` = 没有历史读者，
    /// 只需兜底保留最新版本。
    ///
    /// `Default` 刻意保持既有测试语义（每个 key 只留最新一条），
    /// DB 内部会在 compaction 时显式传入真实水位。
    ///
    /// 水位那一刻可见的版本（`seqno <= min` 的最大者）由 compaction 自动多留一条
    /// —— 少了它，`snapshot_at(min)` 会读不到 key。见 `merge_part`。
    pub min_retained_seqno: u64,
}

impl Default for CompactHooks<'_> {
    fn default() -> Self {
        CompactHooks {
            keep: None,
            expired: None,
            min_retained_seqno: u64::MAX,
        }
    }
}

/// 执行一次 compaction。
///
/// `next_sst_id` 会被推进（产出文件依次取号）。DB 内部走共享的原子分配器
/// （[`run_compaction_filtered`]），这里是"本地递增号"的便捷包装，测试用。
pub fn run_compaction(
    io: &dyn IoBackend,
    dir: &Path,
    plan: &Compaction,
    next_sst_id: &mut u64,
    sst_opts: SstWriteOptions,
    target_file_bytes: u64,
) -> Result<CompactionOutcome, CompactionError> {
    let ids = AtomicU64::new(*next_sst_id);
    let out = run_compaction_filtered(
        io,
        dir,
        plan,
        &ids,
        sst_opts,
        target_file_bytes,
        CompactHooks::default(),
    );
    *next_sst_id = ids.load(Ordering::Relaxed);
    out
}

/// 同 [`run_compaction`]，但可以按 user key 过滤（[`CompactHooks`]）。
///
/// 只有 DB 层的范围删除（`drop_range` / `drop_prefix`）与 TTL 回收用它。
///
/// `ids` 是**共享**的 SST 号分配器（DD-127）：后台 compaction 与 flush 可以
/// 并行，各自在取号时才 `fetch_add`，因此无论产出几个文件都不会撞号。
///
/// 本函数固定单分片（`merge_threads = 1`）；并行版本见
/// [`run_compaction_parallel`]。
pub fn run_compaction_filtered(
    io: &dyn IoBackend,
    dir: &Path,
    plan: &Compaction,
    ids: &AtomicU64,
    sst_opts: SstWriteOptions,
    target_file_bytes: u64,
    hooks: CompactHooks<'_>,
) -> Result<CompactionOutcome, CompactionError> {
    run_compaction_parallel(io, dir, plan, ids, sst_opts, target_file_bytes, hooks, 1)
}

/// 执行一次 compaction，并把归并按 key 区间拆成最多 `merge_threads` 个分片并行。
///
/// # 为什么切 key 区间是安全的
///
/// 分片区间是**互不相交的半开区间** `[lo, hi)`：任一 user key 恰好落在一个分片里，
/// 它的全部版本（L 层 + L+1 层）也都在同一分片内被归并。所以"同 key 取最新版本"
/// 的新鲜度规则、墓碑只在最底层丢弃（DD-012）、输出切分点仍由该 key 的**完整**
/// 版本集合决定 —— 并行与单线程的逻辑结果一致（输出文件的边界可能不同）。
///
/// 每个分片对本片的输入游标做一次 seek（`block_index_for`），只扫自己的区间：
/// 跨分片边界的那一两个 L+1 文件会被相邻两片各读一段，重复量 ≈ 一个 block。
///
/// # 什么时候退化为单分片
///
/// - `merge_threads <= 1`；
/// - 输入文件不足 2 个（没有并行度）；
/// - `drop_inputs`（fifo 淘汰）/ `trivial_move`：只改 manifest，没有可并行的工作。
pub fn run_compaction_parallel(
    io: &dyn IoBackend,
    dir: &Path,
    plan: &Compaction,
    ids: &AtomicU64,
    sst_opts: SstWriteOptions,
    target_file_bytes: u64,
    hooks: CompactHooks<'_>,
    merge_threads: usize,
) -> Result<CompactionOutcome, CompactionError> {
    let input_bytes = plan.input_bytes();

    // fifo 淘汰：直接删输入文件，不产出新文件（数据被丢弃是语义的一部分）
    if plan.drop_inputs {
        let mut edits = Vec::with_capacity(plan.inputs.len() + 1);
        for f in &plan.inputs {
            edits.push(VersionEdit::DelFile {
                level: plan.level,
                sst_id: f.sst_id,
            });
        }
        return Ok(CompactionOutcome {
            edits,
            outputs: Vec::new(),
            dropped_entries: 0,
            dropped_vlog: Vec::new(),
            written_entries: 0,
            input_bytes,
            output_bytes: 0,
        });
    }

    // trivial move：只改 manifest（04 篇 §6.4）
    if plan.is_trivial_move {
        let mut f = plan.inputs[0].clone();
        f.level = plan.output_level;
        let edits = vec![
            VersionEdit::DelFile {
                level: plan.level,
                sst_id: f.sst_id,
            },
            VersionEdit::AddFile(f.clone()),
            pointer_edit(plan),
        ];
        return Ok(CompactionOutcome {
            edits,
            outputs: vec![SstInfo {
                sst_id: f.sst_id,
                file_size: f.file_size,
                level: f.level,
                smallest_key: f.smallest_key,
                largest_key: f.largest_key,
                seqno_min: f.seqno_min,
                seqno_max: f.seqno_max,
                entry_count: f.entry_count,
                deleted_count: f.deleted_count,
                vlog_live_bytes: f.vlog_live_bytes,
            }],
            dropped_entries: 0,
            dropped_vlog: Vec::new(),
            written_entries: 0,
            input_bytes,
            output_bytes: 0,
        });
    }

    // 分片归并（单分片时就是原来的全量归并，不额外起线程）
    let shards = plan_shards(plan, merge_threads);
    let run = |sh: &Shard<'_>| -> Result<MergePart, CompactionError> {
        merge_part(
            io,
            dir,
            plan,
            ids,
            sst_opts,
            target_file_bytes,
            hooks,
            &sh.files,
            (sh.lo.as_deref(), sh.hi.as_deref()),
        )
    };
    let parts: Vec<MergePart> = if shards.len() == 1 {
        vec![run(&shards[0])?]
    } else {
        std::thread::scope(|s| -> Result<Vec<MergePart>, CompactionError> {
            let handles: Vec<_> = shards.iter().map(|sh| s.spawn(move || run(sh))).collect();
            let mut out = Vec::with_capacity(handles.len());
            for h in handles {
                // 分片内 panic 是 bug：照原样往上抛，别吞成 IO 错误
                out.push(h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))?);
            }
            Ok(out)
        })?
    };

    // 各分片各写各的文件：合并后按 key 重排（版本层要求 AddFile 有序）
    let mut outputs: Vec<SstInfo> = Vec::new();
    let mut dropped = 0u64;
    let mut dropped_vlog: Vec<(u32, u64)> = Vec::new();
    let mut written = 0u64;
    let mut output_bytes = 0u64;
    for p in parts {
        outputs.extend(p.outputs);
        dropped += p.dropped;
        dropped_vlog.extend(p.dropped_vlog);
        written += p.written;
        output_bytes += p.output_bytes;
    }
    outputs.sort_by(|a, b| a.smallest_key.cmp(&b.smallest_key));

    // C7：全部输出文件已写完、manifest 尚未提交 —— 崩溃后这些输出是孤儿
    // （输入文件完好，重启后 compaction 重做）。
    io.crash_point(CrashPoint::DuringCompaction)?;

    // 组装 edit
    let mut edits = Vec::with_capacity(outputs.len() + plan.inputs.len() + plan.overlaps.len() + 1);
    for f in &plan.inputs {
        edits.push(VersionEdit::DelFile {
            level: plan.level,
            sst_id: f.sst_id,
        });
    }
    for f in &plan.overlaps {
        edits.push(VersionEdit::DelFile {
            level: plan.output_level,
            sst_id: f.sst_id,
        });
    }
    for o in &outputs {
        edits.push(VersionEdit::AddFile(o.to_file_meta()));
    }
    edits.push(pointer_edit(plan));

    Ok(CompactionOutcome {
        edits,
        outputs,
        dropped_entries: dropped,
        dropped_vlog,
        written_entries: written,
        input_bytes,
        output_bytes,
    })
}

/// 一个归并分片：`[lo, hi)`（`None` = 该侧无界）+ 要打开的输入文件。
struct Shard<'a> {
    files: Vec<&'a FileMeta>,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
}

/// 把一次 compaction 的 key 空间切成互不相交的分片。
///
/// 切点只取 **L 层文件边界**（`plan.inputs` 跳过第一个之后的每个 `smallest_key`）：
/// L 层文件互不重叠且按 key 升序，切点天然合法，且每个 L 层文件必然整体落在
/// 某一片里。L+1 层（`overlaps`）文件按区间相交分派，可能被相邻两片共同读取。
fn plan_shards(plan: &Compaction, merge_threads: usize) -> Vec<Shard<'_>> {
    let all: Vec<&FileMeta> = plan.inputs.iter().chain(plan.overlaps.iter()).collect();
    let single = || {
        vec![Shard {
            files: all.clone(),
            lo: None,
            hi: None,
        }]
    };
    if merge_threads <= 1 || all.len() < 2 {
        return single();
    }
    let mut cuts: Vec<&[u8]> = plan
        .inputs
        .iter()
        .skip(1)
        .map(|f| f.smallest_key.as_slice())
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    if cuts.is_empty() {
        return single();
    }
    // 按"文件数"均分（文件大小都≈target_file_bytes，所以≈按字节均分）
    let n = merge_threads.min(cuts.len() + 1);
    let mut bounds: Vec<Vec<u8>> = Vec::with_capacity(n - 1);
    for k in 1..n {
        let b = cuts[(cuts.len() * k / n).min(cuts.len() - 1)].to_vec();
        if bounds.last() != Some(&b) {
            bounds.push(b);
        }
    }

    let mut out: Vec<Shard<'_>> = Vec::with_capacity(bounds.len() + 1);
    let mut lo: Option<Vec<u8>> = None;
    for b in bounds {
        out.push(Shard {
            files: shard_files(&all, lo.as_deref(), Some(b.as_slice())),
            lo: lo.clone(),
            hi: Some(b.clone()),
        });
        lo = Some(b);
    }
    out.push(Shard {
        files: shard_files(&all, lo.as_deref(), None),
        lo,
        hi: None,
    });
    out
}

/// 与 `[lo, hi)` 相交的输入文件（`None` 侧无界）。
fn shard_files<'a>(
    all: &[&'a FileMeta],
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
) -> Vec<&'a FileMeta> {
    all.iter()
        .copied()
        .filter(|f| {
            lo.map_or(true, |lo| f.largest_key.as_slice() >= lo)
                && hi.map_or(true, |hi| f.smallest_key.as_slice() < hi)
        })
        .collect()
}

/// 一个分片的归并产物（各分片并发产出，最后统一合并）。
struct MergePart {
    outputs: Vec<SstInfo>,
    dropped: u64,
    dropped_vlog: Vec<(u32, u64)>,
    written: u64,
    output_bytes: u64,
}

/// 在 `range` 内做一次 k 路归并并写出 SST。
///
/// `range = (None, None)` 表示整段 key 空间；`(Some(lo), Some(hi))` 表示只处理
/// `lo <= key < hi` 的条目（游标先 seek 到 `lo`，越过 `hi` 立即收尾）。
#[allow(clippy::too_many_arguments)]
fn merge_part(
    io: &dyn IoBackend,
    dir: &Path,
    plan: &Compaction,
    ids: &AtomicU64,
    sst_opts: SstWriteOptions,
    target_file_bytes: u64,
    hooks: CompactHooks<'_>,
    files: &[&FileMeta],
    range: (Option<&[u8]>, Option<&[u8]>),
) -> Result<MergePart, CompactionError> {
    // 1) 打开输入并按新鲜度排序（rank 越小越新）
    let mut cursors: Vec<FileCursor> = Vec::with_capacity(files.len());
    for f in files {
        let mut c = FileCursor::open(io, dir, f)?;
        if let Some(lo) = range.0 {
            c.seek(lo);
        }
        cursors.push(c);
    }
    // 先按层（小层更新）再按 seqno_max 降序，得到 rank
    cursors.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then_with(|| b.seqno_max.cmp(&a.seqno_max))
            .then_with(|| a.sst_id.cmp(&b.sst_id))
    });
    for (rank, c) in cursors.iter_mut().enumerate() {
        c.rank = rank as u64;
    }

    // 2) k 路归并（流式：每个来源只驻留一个 block + 一条当前条目）
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    let mut current: Vec<Option<(Vec<u8>, SstValue)>> = Vec::with_capacity(cursors.len());
    for (si, c) in cursors.iter_mut().enumerate() {
        let first = c.next_entry()?;
        if let Some((k, _)) = &first {
            heap.push(HeapItem {
                key: k.clone(),
                rank: c.rank,
                source: si,
            });
        }
        current.push(first);
    }

    let mut writer: Option<SstWriter<'_>> = None;
    let mut outputs: Vec<SstInfo> = Vec::new();
    let mut dropped = 0u64;
    // 被丢弃的 vLog 引用 → (seg_id, phys_len)，交给上层扣减该段 live_bytes
    let mut dropped_vlog: Vec<(u32, u64)> = Vec::new();
    let mut written = 0u64;
    let mut output_bytes = 0u64;

    // grandparent（L+2）重叠记账：把"将来压到 L+2 时要重读的字节量"限制在
    // `max_grandparent_overlap_bytes` 以内（04 篇 §6.2）。grandparents 已按
    // smallest_key 升序，键也是升序推进，所以单指针顺序扫即可。
    //
    // 分片时起点要跳过整段落在 `lo` 之前的 gp，并把"包含 lo 的那个 gp"整块计入，
    // 否则会少算重叠、写出过大的文件。
    let mut gp_idx = 0usize;
    let mut gp_overlap_bytes = 0u64;
    if let Some(lo) = range.0 {
        while gp_idx < plan.grandparents.len()
            && plan.grandparents[gp_idx].largest_key.as_slice() < lo
        {
            gp_idx += 1;
        }
        if let Some(gp) = plan.grandparents.get(gp_idx) {
            if gp.smallest_key.as_slice() <= lo && lo <= gp.largest_key.as_slice() {
                gp_overlap_bytes = gp.file_size;
            }
        }
    }

    while let Some(item) = heap.pop() {
        // 越过本分片右边界：堆里剩下的 key 都更大，直接收尾
        if let Some(hi) = range.1 {
            if item.key.as_slice() >= hi {
                break;
            }
        }
        // seek 落在 block 起点，block 里可能有比 `lo` 小的条目：跳过（不计数）
        if let Some(lo) = range.0 {
            if item.key.as_slice() < lo {
                advance_source(&mut current, &mut cursors, &mut heap, item.source)?;
                continue;
            }
        }

        // ---- 收集同一个 user_key 的**全部版本** ----
        //
        // DD-130：v2 输出文件允许同 key 多版本，来源也可能是"同文件里连着的
        // 多条同 key 记录"。所有版本先在内存里排好序，再按水位统一决定去留。
        let key = item.key.clone();
        let mut group: Vec<GroupEntry> = Vec::new();
        collect_entry(&mut group, &mut current, &mut cursors, &mut heap, item)?;
        loop {
            let same_key = matches!(heap.peek(), Some(next) if next.key == key);
            if !same_key {
                break;
            }
            let dup = heap.pop().expect("peek 之后必然可 pop");
            collect_entry(&mut group, &mut current, &mut cursors, &mut heap, dup)?;
        }
        let total = group.len() as u64;

        // 同 key 版本按 seqno 降序（新→旧），同 seqno 保留来源更浅（rank 小）的那条。
        group.sort_by(|a, b| b.seqno.cmp(&a.seqno).then_with(|| a.rank.cmp(&b.rank)));
        group.dedup_by_key(|e| e.seqno);

        let newest = &group[0];
        // 显式过滤（drop_range / drop_prefix）：整组丢弃（含全部旧版本）。
        let drop_all = hooks.keep.is_some_and(|f| !f(&key))
            // TTL 回收（DD-095）：最新版本已过期 ⇒ 连同更旧版本一起丢弃。
            || hooks
                .expired
                .is_some_and(|f| f(&key, newest.value_ref, newest.inline.as_deref()));

        // 保留规则（DD-130）：
        //   ① 最新版本永远保留；
        //   ② 水位以上的版本全部保留（`seqno >= min`）；
        //   ③ 若水位那一刻看不到最新版本（`min < newest.seqno`），再多留**一条**：
        //      它正是"水位视图可见的版本"（`seqno <= min` 的最大者）。少了它
        //      `snapshot_at(min)` 会读不到 key；多了纯属浪费。
        let mut keep: Vec<GroupEntry> = Vec::with_capacity(group.len());
        if !drop_all {
            let min = hooks.min_retained_seqno;
            let mut anchor = usize::from(group[0].seqno > min);
            for (i, e) in group.into_iter().enumerate() {
                let keep_it = if i == 0 || e.seqno >= min {
                    true
                } else if anchor > 0 {
                    anchor -= 1;
                    true
                } else {
                    false
                };
                if keep_it {
                    keep.push(e);
                } else {
                    account_dropped(&e, key.len(), &mut dropped_vlog);
                }
            }
        } else {
            for e in &group {
                account_dropped(e, key.len(), &mut dropped_vlog);
            }
        }
        // 墓碑：最底层且组内**只剩墓碑**时才整体丢弃（DD-012 + DD-130）；
        // 只要还保留了更旧的值版本就必须留着墓碑，否则老版本会"复活"。
        if plan.is_bottommost && keep.iter().all(|e| e.value_ref.is_tombstone()) {
            for e in &keep {
                account_dropped(e, key.len(), &mut dropped_vlog);
            }
            keep.clear();
        }
        // 被丢弃条目的计数（含旧版本与丢弃的墓碑）。
        dropped += total - keep.len() as u64;

        // ---- 写出保留的版本（seqno 降序，满足 v2 writer 的同 key 递减约束）----
        let user_key = key.as_slice();
        // grandparent 重叠推进：跨过一个 gp 文件的 largest_key 就把它整块计入
        while gp_idx < plan.grandparents.len()
            && user_key > plan.grandparents[gp_idx].largest_key.as_slice()
        {
            gp_overlap_bytes += plan.grandparents[gp_idx].file_size;
            gp_idx += 1;
        }

        // 输出切分：超目标 **或** grandparent 重叠超限，就在 key 边界处换文件
        // （只在 key 边界切，04 篇 §6.3；同一个 key 的多版本必须写进同一个文件）
        let gp_full = plan.max_grandparent_overlap_bytes > 0
            && gp_overlap_bytes >= plan.max_grandparent_overlap_bytes;
        let should_rotate = writer
            .as_ref()
            .is_some_and(|w| w.current_size() >= target_file_bytes || gp_full);
        if should_rotate {
            let done = writer.take().expect("writer 存在");
            let info = done.finish()?;
            output_bytes += info.file_size;
            outputs.push(info);
            // 新输出文件重新记账：只保留"当前 key 落在其中的那个 gp 文件"
            gp_overlap_bytes = 0;
            for gp in &plan.grandparents[..gp_idx] {
                if user_key >= gp.smallest_key.as_slice() && user_key <= gp.largest_key.as_slice() {
                    gp_overlap_bytes = gp.file_size;
                }
            }
        }
        if keep.is_empty() {
            continue;
        }
        if writer.is_none() {
            let id = ids.fetch_add(1, Ordering::Relaxed);
            writer = Some(SstWriter::create(io, dir, id, sst_opts)?);
        }
        let w = writer.as_mut().expect("刚创建");
        for e in &keep {
            w.add(&key, e.value_ref, e.inline.as_deref(), e.seqno)?;
            written += 1;
        }
    }

    if let Some(w) = writer.take() {
        let info = w.finish()?;
        output_bytes += info.file_size;
        outputs.push(info);
    }

    Ok(MergePart {
        outputs,
        dropped,
        dropped_vlog,
        written,
        output_bytes,
    })
}

/// 一个输入文件的**流式游标**：一次只驻留一个数据 block。
///
/// 这是 DD-033 的落地方式：峰值内存 ≈ `来源数 × block`，与文件大小无关。
struct FileCursor {
    sst_id: u64,
    level: u8,
    seqno_max: u64,
    rank: u64,
    reader: SstReader,
    /// 下一个要读的 block 下标。
    block_idx: usize,
    /// 当前 block 的剩余条目（`IntoIter` 让 `next()` 直接**移动**出条目，不拷贝）。
    block_iter: std::vec::IntoIter<(Vec<u8>, SstValue)>,
}

impl FileCursor {
    fn open(io: &dyn IoBackend, dir: &Path, f: &FileMeta) -> Result<Self, CompactionError> {
        let path = dir.join(format!("{:08}.sst", f.sst_id));
        // 顺序消费者：不建整文件映射（见 `SstReader::open_sequential` 的说明）。
        let reader = SstReader::open_sequential(io, &path).map_err(|e| match e {
            SstError::NotFound => CompactionError::MissingInput(f.sst_id),
            other => CompactionError::Sst(other),
        })?;
        Ok(FileCursor {
            sst_id: f.sst_id,
            level: f.level,
            seqno_max: f.seqno_max,
            rank: 0,
            reader,
            block_idx: 0,
            block_iter: Vec::new().into_iter(),
        })
    }

    /// 跳到第一个可能包含 `key` 的 block（分片归并用）。
    ///
    /// 之后的 [`next_entry`](Self::next_entry) 从该 block 的第一个条目开始返回，
    /// 可能吐出比 `key` 小的条目 —— 调用方按 `[lo, hi)` 自己判边界。
    fn seek(&mut self, key: &[u8]) {
        self.block_idx = self
            .reader
            .block_index_for(key)
            .unwrap_or(self.reader.block_count());
        self.block_iter = Vec::new().into_iter();
    }

    /// 取下一条 entry（按文件内 key 升序）；耗尽返回 `None`。
    fn next_entry(&mut self) -> Result<Option<(Vec<u8>, SstValue)>, CompactionError> {
        loop {
            if let Some(e) = self.block_iter.next() {
                return Ok(Some(e));
            }
            if self.block_idx >= self.reader.block_count() {
                return Ok(None);
            }
            let entries = self.reader.read_block_entries(self.block_idx)?;
            self.block_idx += 1;
            self.block_iter = entries.into_iter();
        }
    }
}

/// 归并堆元素：key 升序，同 key 取 rank 小的（更新的）。
#[derive(Debug, Clone, Eq, PartialEq)]
struct HeapItem {
    key: Vec<u8>,
    rank: u64,
    source: usize,
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap 是最大堆：反转比较，让"最小 key / 最小 rank"优先。
        other
            .key
            .cmp(&self.key)
            .then_with(|| other.rank.cmp(&self.rank))
    }
}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 同 key 组内的一个版本（DD-130）。
struct GroupEntry {
    /// 来源新鲜度（越小越新），同 seqno 时用于定胜负。
    rank: u64,
    seqno: u64,
    value_ref: ValueRef,
    inline: Option<Vec<u8>>,
}

/// 把丢弃条目的 vLog 引用记到 `out`（05 篇 §5 的计量点）。
fn account_dropped(e: &GroupEntry, key_len: usize, out: &mut Vec<(u32, u64)>) {
    if e.value_ref.is_vlog() {
        let phys =
            crate::types::vlog_entry::encoded_len(key_len, e.value_ref.len() as usize) as u64;
        out.push((e.value_ref.seg_id(), phys));
    }
}

/// 取走 `current[source]` 的当前条目，并把该来源的下一条推进堆里。
fn advance_source(
    current: &mut [Option<(Vec<u8>, SstValue)>],
    cursors: &mut [FileCursor],
    heap: &mut BinaryHeap<HeapItem>,
    source: usize,
) -> Result<Option<(Vec<u8>, SstValue)>, CompactionError> {
    let entry = current[source].take();
    let next = cursors[source].next_entry()?;
    if let Some((k, _)) = &next {
        heap.push(HeapItem {
            key: k.clone(),
            rank: cursors[source].rank,
            source,
        });
    }
    current[source] = next;
    Ok(entry)
}

/// 把堆里弹出的当前条目收进同 key 组，并推进来源。
fn collect_entry(
    group: &mut Vec<GroupEntry>,
    current: &mut [Option<(Vec<u8>, SstValue)>],
    cursors: &mut [FileCursor],
    heap: &mut BinaryHeap<HeapItem>,
    item: HeapItem,
) -> Result<(), CompactionError> {
    let rank = item.rank;
    if let Some((_, v)) = advance_source(current, cursors, heap, item.source)? {
        group.push(GroupEntry {
            rank,
            seqno: v.seqno,
            value_ref: v.value_ref,
            inline: v.inline,
        });
    }
    Ok(())
}

fn pointer_edit(plan: &Compaction) -> VersionEdit {
    let (_, hi) = plan.key_range();
    VersionEdit::CompactionProgress(CompactionProgress {
        level: plan.level,
        start_key: Vec::new(),
        end_key: hi,
        done_bytes: 0,
    })
}

/// 应用 compaction 的 edit 序列到版本（调用方在 manifest 落盘后执行）。
pub fn apply_outcome(v: &mut Version, outcome: &CompactionOutcome) {
    for e in &outcome.edits {
        v.apply(e);
    }
}
