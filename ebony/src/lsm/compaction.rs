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
pub type KeepHook<'a> = &'a dyn Fn(&[u8]) -> bool;
/// 判断"该 key 的最新版本是否已过期"的钩子。
pub type ExpiredHook<'a> = &'a dyn Fn(&[u8], ValueRef, Option<&[u8]>) -> bool;

#[derive(Clone, Copy, Default)]
pub struct CompactHooks<'a> {
    /// 返回 `false` = 丢弃该 key 的全部版本（`drop_range` / `drop_prefix`）。
    pub keep: Option<KeepHook<'a>>,
    /// 返回 `true` = 该 key 的最新版本已过期，连同更旧版本一起丢弃（TTL）。
    pub expired: Option<ExpiredHook<'a>>,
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
pub fn run_compaction_filtered(
    io: &dyn IoBackend,
    dir: &Path,
    plan: &Compaction,
    ids: &AtomicU64,
    sst_opts: SstWriteOptions,
    target_file_bytes: u64,
    hooks: CompactHooks<'_>,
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

    // 1) 打开全部输入并按新鲜度排序（rank 越小越新）
    let mut cursors: Vec<FileCursor> = Vec::with_capacity(plan.inputs.len() + plan.overlaps.len());
    for f in &plan.inputs {
        cursors.push(FileCursor::open(io, dir, f)?);
    }
    for f in &plan.overlaps {
        cursors.push(FileCursor::open(io, dir, f)?);
    }
    // 先按层（小层更新）再按 seqno_max 降序，得到 rank
    cursors.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then_with(|| b.seqno_max.cmp(&a.seqno_max))
            .then_with(|| b.sst_id.cmp(&a.sst_id))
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
    let mut gp_idx = 0usize;
    let mut gp_overlap_bytes = 0u64;

    while let Some(item) = heap.pop() {
        // 取出"要保留的条目"的引用信息（inline 值需要拥有，避免与 &mut 冲突）
        let (value_ref, inline, max_seqno) = {
            let entry = current[item.source]
                .as_ref()
                .expect("堆里有它就必须有当前条目");
            let v = &entry.1;
            (
                v.value_ref,
                v.inline.clone(),
                cursors[item.source].max_seqno,
            )
        };

        // 同 key 的其余来源全部丢弃（它们是旧版本）
        loop {
            let same_key = matches!(heap.peek(), Some(next) if next.key == item.key);
            if !same_key {
                break;
            }
            let dup = heap.pop().expect("peek 之后必然可 pop");
            dropped += 1;
            // 计量（05 篇 §5）：被丢弃的旧版本若引用 vLog，其 `phys_len` 要还给旧段。
            // 这是 compaction 作为计量点的全部意义 —— 漏了它，旧段的 live 永远偏高。
            if let Some((k, v)) = current[dup.source].as_ref() {
                let r = v.value_ref;
                if r.is_vlog() {
                    let phys =
                        crate::types::vlog_entry::encoded_len(k.len(), r.len() as usize) as u64;
                    dropped_vlog.push((r.seg_id(), phys));
                }
            }
            let next = cursors[dup.source].next_entry()?;
            if let Some((k, _)) = &next {
                heap.push(HeapItem {
                    key: k.clone(),
                    rank: cursors[dup.source].rank,
                    source: dup.source,
                });
            }
            current[dup.source] = next;
        }

        // 推进当前来源
        let next = cursors[item.source].next_entry()?;
        if let Some((k, _)) = &next {
            heap.push(HeapItem {
                key: k.clone(),
                rank: cursors[item.source].rank,
                source: item.source,
            });
        }
        current[item.source] = next;

        // 墓碑：最底层才丢（DD-012）
        if value_ref.is_tombstone() && plan.is_bottommost {
            dropped += 1;
            continue;
        }

        // 显式过滤（drop_range / drop_prefix）：被过滤的 entry 连同它的 vLog
        // 引用一起作废。同 key 的其它来源已在上面作为"旧版本"丢弃，因此过滤
        // 一个 key 就等于删掉它的**全部**版本。
        if let Some(f) = hooks.keep {
            if !f(&item.key) {
                dropped += 1;
                if value_ref.is_vlog() {
                    let phys = crate::types::vlog_entry::encoded_len(
                        item.key.len(),
                        value_ref.len() as usize,
                    ) as u64;
                    dropped_vlog.push((value_ref.seg_id(), phys));
                }
                continue;
            }
        }

        // TTL 回收（DD-095）：最新版本已过期 ⇒ 连同更旧版本一起丢弃。
        // 只有最新版本未过期时才需要保留，因此旧版本是否过期不影响判定。
        if let Some(f) = hooks.expired {
            if f(&item.key, value_ref, inline.as_deref()) {
                dropped += 1;
                if value_ref.is_vlog() {
                    let phys = crate::types::vlog_entry::encoded_len(
                        item.key.len(),
                        value_ref.len() as usize,
                    ) as u64;
                    dropped_vlog.push((value_ref.seg_id(), phys));
                }
                continue;
            }
        }

        // grandparent 重叠推进：跨过一个 gp 文件的 largest_key 就把它整块计入
        //
        // 注意：SST entry 的 key **就是 user key**（DD-015：不带 seqno），
        // 所以这里不需要 internal_key 的拆解。
        let user_key = item.key.as_slice();
        while gp_idx < plan.grandparents.len()
            && user_key > plan.grandparents[gp_idx].largest_key.as_slice()
        {
            gp_overlap_bytes += plan.grandparents[gp_idx].file_size;
            gp_idx += 1;
        }

        // 输出切分：超目标 **或** grandparent 重叠超限，就在 key 边界处换文件
        // （只在 key 边界切，04 篇 §6.3）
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
        if writer.is_none() {
            let id = ids.fetch_add(1, Ordering::Relaxed);
            writer = Some(SstWriter::create(io, dir, id, sst_opts)?);
        }
        let w = writer.as_mut().expect("刚创建");
        w.add(&item.key, value_ref, inline.as_deref(), max_seqno)?;
        written += 1;
    }

    if let Some(w) = writer.take() {
        let info = w.finish()?;
        output_bytes += info.file_size;
        outputs.push(info);
    }

    // C7：全部输出文件已写完、manifest 尚未提交 —— 崩溃后这些输出是孤儿
    // （输入文件完好，重启后 compaction 重做）。
    io.crash_point(CrashPoint::DuringCompaction)?;

    // 3) 组装 edit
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

/// 一个输入文件的**流式游标**：一次只驻留一个数据 block。
///
/// 这是 DD-033 的落地方式：峰值内存 ≈ `来源数 × block`，与文件大小无关。
struct FileCursor {
    sst_id: u64,
    level: u8,
    seqno_max: u64,
    rank: u64,
    max_seqno: u64,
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
            max_seqno: f.seqno_max,
            reader,
            block_idx: 0,
            block_iter: Vec::new().into_iter(),
        })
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
