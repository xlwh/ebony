//! 合并迭代器（07 篇 §7）：把 memtable 与多层 SST 合成一个有序流。
//!
//! # 新鲜度（与 07 篇 / compaction 完全一致的规则）
//!
//! SST entry 里没有 seqno（DD-015），所以"同 key 哪个更新"由**来源顺序**决定：
//!
//! 1. memtable 最新（rank 0）；
//! 2. L0 文件按 `seqno_max` 降序（新文件在前）；
//! 3. L1..Ln 按层号升序；
//! 4. 同层内按 `seqno_max` 降序。
//!
//! 归并时同 key 取 rank 最小的一条，其余全部跳过（它们是旧版本）。
//!
//! # 墓碑
//!
//! 同 key 的最新版本是墓碑 ⇒ 该 key 在结果里**不出现**（07 篇 R4：墓碑即终点）。
//! 但**不能提前终止**遍历：墓碑只影响它自己那个 key。
//!
//! # 内存
//!
//! SST 游标一次只驻留**一个 block**（≤ `block_bytes`），memtable 游标是跳表引用。
//! 因此归并的内存占用与"总数据量"无关，只与"来源数 × 单块大小"有关。

use crate::lsm::memtable::{Entry, OwnedSkipIter, SkipIter, SkipIterRev};
use crate::lsm::sst::reader::RawBlock;
use crate::lsm::sst::{SstError, SstReader, SstValue};
use crate::types::sst_block::{decode_entry_impl, locate_in_table, Block, COMPRESSION_NONE};
use crate::types::value_ref::{ValueRef, EXPIRY_PREFIX};
use std::sync::Arc;

/// 归并输出的一条记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedEntry {
    pub key: Vec<u8>,
    pub value_ref: ValueRef,
    pub inline: Option<Vec<u8>>,
    /// 最新版本是墓碑（本条目不会被产出，但内部推进需要知道）。
    pub is_deletion: bool,
}

/// 归并输出的**复用缓冲**：扫描热路径用它做到"每行零分配"。
///
/// 旧实现每输出一行都要新建 `key: Vec` + `inline: Vec`（100B 值一趟 10 万行 =
/// 20 万次分配），这些分配在 scan/seek 里占了大头；现在两块缓冲跨行复用。
#[derive(Debug, Default)]
pub struct RowBuf {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    /// 本行最新版本的引用。
    pub value_ref: Option<ValueRef>,
    /// 本行最新版本的 seqno（v1 文件为文件级虚拟 seqno）。
    pub seqno: u64,
    /// `value` 里是否已装好内联值（vLog 值需要调用方另行解析）。
    pub has_value: bool,
    /// key-only 模式下从内联 TTL 前缀解出的绝对过期时刻（unix 毫秒，DD-095）；
    /// 普通模式不用这个字段（值体本身就在 `value` 里，调用方自己解析）。
    pub expires_at: Option<u64>,
}

impl RowBuf {
    #[inline]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    #[inline]
    pub fn value(&self) -> &[u8] {
        &self.value
    }
}

/// [`MergingIter::next_row`] 借出的单行视图（借用自 [`RowBuf`]）。
pub struct Row<'a> {
    pub key: &'a [u8],
    /// 内联值字节；`None` 表示要按 `value_ref` 去 vLog 取。
    ///
    /// key-only 模式下恒为 `None`（TTL 前缀除外，见 `expires_at`）。
    pub value: Option<&'a [u8]>,
    pub value_ref: ValueRef,
    /// key-only 模式下、内联 TTL 行从 8 字节前缀解出的绝对过期时刻
    /// （unix 毫秒）。`None` 表示本行没有 TTL，或 TTL 值在 vLog 里
    /// （需要调用方按 `value_ref` 读前缀）。
    pub expires_at: Option<u64>,
}

/// 取走一条同 key 记录时对值的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    /// 旧版本：只推进游标，不复制任何字节。
    Skip,
    /// 赢家：把内联值完整复制进 `RowBuf`。
    Full,
    /// 赢家（key-only）：只记录 `value_ref`；内联 TTL 行额外复制 8 字节前缀。
    KeyOnly,
}

/// 从 TTL 值前缀解出绝对过期时刻（小端 u64，DD-095）。
#[inline]
fn expiry_prefix(v: &[u8]) -> Option<u64> {
    let head: [u8; EXPIRY_PREFIX] = v.get(..EXPIRY_PREFIX)?.try_into().ok()?;
    Some(u64::from_le_bytes(head))
}

/// memtable 游标：缓冲一条 peek 结果（跳表迭代器本身不可 Clone）。
///
/// 缓冲的是 [`Entry`]（纯引用 + `Copy`），因此 peek 直接返回跳表内存里的 key，
/// 不做任何拷贝。
struct MemCursor<'a, I> {
    it: I,
    peeked: Option<Entry<'a>>,
}

impl<'a, I: Iterator<Item = Entry<'a>>> MemCursor<'a, I> {
    fn ensure(&mut self) {
        if self.peeked.is_none() {
            self.peeked = self.it.next();
        }
    }

    fn peek_key(&mut self) -> Option<&[u8]> {
        self.ensure();
        self.peeked.as_ref().map(|e| e.user_key())
    }

    /// 当前条目的 seqno（无条目时 0）。
    fn peek_seqno(&mut self) -> u64 {
        self.ensure();
        self.peeked.as_ref().map_or(0, |e| e.seqno())
    }

    /// 吐掉当前条目；`mode` 决定值复制到什么程度（见 [`Take`]）。
    fn take_into(&mut self, out: &mut RowBuf, mode: Take) {
        self.ensure();
        let Some(e) = self.peeked.take() else {
            return;
        };
        if mode == Take::Skip {
            return;
        }
        out.value_ref = Some(e.value_ref);
        out.value.clear();
        out.has_value = false;
        out.expires_at = None;
        let Some(v) = e.inline else {
            return;
        };
        match mode {
            Take::Skip => unreachable!("上面已返回"),
            Take::Full => {
                out.value.extend_from_slice(v);
                out.has_value = true;
            }
            Take::KeyOnly => {
                if e.value_ref.is_expire() {
                    let n = v.len().min(EXPIRY_PREFIX);
                    out.value.extend_from_slice(&v[..n]);
                    out.expires_at = expiry_prefix(v);
                }
            }
        }
    }
}

/// **自有** memtable 游标（F4）：持 [`OwnedSkipIter`]，不借用 `&MemTable`。
///
/// 与 [`MemCursor`] 的差别只有一处：它不能把借用跳表内存的 [`Entry`] 缓冲在自己
/// 里面（那会变成自引用），因此**当前条目的 user key 拷进复用缓冲**，SEQNO 与
/// `value_ref` 只记值；值字节仍在 `take_into` 时才从 arena 拷一次（不额外中转）。
///
/// 代价是每条一次 key 拷贝（user key 通常 <32B），换来整个迭代器可以与 `DB`
/// 无关地长期存活 —— 这正是 `StreamIter` 不重新定位的前提。
struct MemCursorOwned {
    it: OwnedSkipIter,
    /// 当前条目是否已装进下面的字段。
    ready: bool,
    /// 当前条目的 user key（复用缓冲）。
    key: Vec<u8>,
    seqno: u64,
    value_ref: ValueRef,
}

impl MemCursorOwned {
    fn new(it: OwnedSkipIter) -> Self {
        let mut c = MemCursorOwned {
            it,
            ready: false,
            key: Vec::new(),
            seqno: 0,
            value_ref: ValueRef::TOMBSTONE,
        };
        c.reload();
        c
    }

    /// 把迭代器当前条目装进字段（只复制 key）。
    fn reload(&mut self) {
        match self.it.peek() {
            Some(e) => {
                self.key.clear();
                self.key.extend_from_slice(e.user_key());
                self.seqno = e.seqno();
                self.value_ref = e.value_ref;
                self.ready = true;
            }
            None => self.ready = false,
        }
    }

    fn peek_key(&mut self) -> Option<&[u8]> {
        if self.ready {
            Some(self.key.as_slice())
        } else {
            None
        }
    }

    fn peek_seqno(&mut self) -> u64 {
        if self.ready {
            self.seqno
        } else {
            0
        }
    }

    /// 吐掉当前条目；`mode` 决定值复制到什么程度（语义同 [`MemCursor::take_into`]）。
    fn take_into(&mut self, out: &mut RowBuf, mode: Take) {
        if mode != Take::Skip {
            out.value_ref = Some(self.value_ref);
            out.value.clear();
            out.has_value = false;
            out.expires_at = None;
            // peek 借用立刻用完：只把需要的字节拷进 `out`。
            if let Some(e) = self.it.peek() {
                if let Some(v) = e.inline {
                    match mode {
                        Take::Skip => unreachable!("上面已返回"),
                        Take::Full => {
                            out.value.extend_from_slice(v);
                            out.has_value = true;
                        }
                        Take::KeyOnly => {
                            if self.value_ref.is_expire() {
                                let n = v.len().min(EXPIRY_PREFIX);
                                out.value.extend_from_slice(&v[..n]);
                                out.expires_at = expiry_prefix(v);
                            }
                        }
                    }
                }
            }
        }
        self.it.advance();
        self.reload();
    }
}

/// 当前 block 的 payload（entries + restart 表）来源。
enum BlockSrc {
    /// 还没有加载块。
    None,
    /// 未压缩块：payload 是映射文件里的连续一段，**零拷贝**。
    Mapped { off: u64, len: usize },
    /// 自有 payload：压缩块解压结果，或没有 mmap 时的 `pread` 结果。
    Owned { bytes: Arc<Vec<u8>>, len: usize },
    /// block cache 命中：直接持有缓存条目（`len` 是 entries 区终点）。
    Cached {
        blk: Arc<crate::lsm::cache::CachedBlock>,
        len: usize,
    },
}

/// SST 正向游标：一次只驻留一个 block，**块内逐条惰性解码**。
///
/// 旧实现每进一个块就把整块条目物化成 `Vec<(Vec<u8>, SstValue)>`：每条一次 key
/// 分配 + 一次内联值分配，4KB 值下等于每次扫描多两次 4KB memcpy。现在只保留
/// "当前条目的 key"（复用缓冲）与内联值的**偏移区间**，值字节在真正要输出时才
/// 从映射页拷一次。
struct SstCursor {
    reader: Arc<SstReader>,
    /// 下一个要加载的块下标。
    next_block: usize,
    src: BlockSrc,
    /// 当前块 restart 表（裸字节，跨块复用同一个 `Vec`）。
    restarts: Vec<u8>,
    /// 当前块 entries 区长度（payload 内偏移）。
    entries_end: usize,
    /// 当前块 entries 区起点（v1 为 0，v2 为 9）。
    entries_start: usize,
    /// v2 块基准 seqno；v1 块为 `None`（entry seqno 取文件级虚拟值）。
    base_seqno: Option<u64>,
    /// 下一个待解码条目相对 entries 区起点的偏移。
    cur: usize,
    /// 当前条目的 key（复用缓冲）。
    key: Vec<u8>,
    /// 当前条目的 seqno。
    seqno: u64,
    value_ref: ValueRef,
    /// 当前条目内联值的 `(payload 内偏移, 长度)`；`None` 表示走 vLog。
    inline: Option<(usize, usize)>,
    /// `key/value_ref/inline` 是否已装好一条待产出的条目。
    ready: bool,
    done: bool,
}

impl SstCursor {
    fn new(reader: Arc<SstReader>) -> Self {
        SstCursor {
            reader,
            next_block: 0,
            src: BlockSrc::None,
            restarts: Vec::new(),
            entries_end: 0,
            entries_start: 0,
            base_seqno: None,
            cur: 0,
            key: Vec::new(),
            seqno: 0,
            value_ref: ValueRef::TOMBSTONE,
            inline: None,
            ready: false,
            done: false,
        }
    }

    /// 当前块 entries 区（v2 已跳过 9B 头；不含 trailer / restart 表）。
    #[inline]
    fn entries(&self) -> &[u8] {
        let payload = match &self.src {
            BlockSrc::Mapped { off, len } => self.reader.mapped_slice(*off, *len).unwrap_or(&[]),
            BlockSrc::Owned { bytes, len } => &bytes[..*len],
            BlockSrc::Cached { blk, len } => &blk.raw[..*len],
            BlockSrc::None => return &[],
        };
        &payload[self.entries_start..self.entries_end]
    }

    /// 加载一个块：CRC 一次性校验 + 解析 restart 表 + 选定零拷贝来源。
    fn load_block(&mut self, idx: usize) -> Result<(), SstError> {
        // 顺序扫描不写 block cache：每块只碰一次，写缓存只会把缓存冲刷一遍。
        let (raw, verified) = self.reader.raw_block(idx, false)?;
        if !verified {
            Block::verify(raw.as_slice())?;
            self.reader.mark_verified(idx); // 一块只校验一次
        }
        let mut payload: Option<Vec<u8>> = None;
        {
            let blk = Block::parse_assuming_valid(raw.as_slice())?;
            self.restarts.clear();
            self.restarts.extend_from_slice(blk.restarts());
            self.entries_end = blk.entries_end();
            self.entries_start = blk.entries_start();
            self.base_seqno = blk.has_seqno().then_some(blk.base_seqno());
            if blk.compression() != COMPRESSION_NONE {
                // 压缩块无法借用映射页：解压一次，块内仍然零分配。
                payload = Some(blk.into_payload());
            }
        }
        self.cur = 0;
        self.src = match (payload, raw) {
            (Some(bytes), _) => BlockSrc::Owned {
                len: bytes.len(),
                bytes: Arc::new(bytes),
            },
            (None, RawBlock::Mapped { off, .. }) => BlockSrc::Mapped {
                off,
                // 只借用 entries 区（含 v2 头），restart 表已单独复制。
                len: self.entries_end,
            },
            (None, RawBlock::Owned(bytes)) => BlockSrc::Owned {
                len: self.entries_end,
                bytes,
            },
            (None, RawBlock::Cached(blk)) => BlockSrc::Cached {
                len: self.entries_end,
                blk,
            },
        };
        Ok(())
    }

    /// 解码 `cur` 处条目写入当前状态，并把 `cur` 推进到下一条。
    fn decode_cur(&mut self) -> Result<bool, SstError> {
        let Self {
            reader,
            src,
            entries_end,
            entries_start,
            base_seqno,
            cur,
            key,
            seqno,
            value_ref,
            inline,
            ..
        } = self;
        let payload: &[u8] = match src {
            BlockSrc::Mapped { off, len } => reader.mapped_slice(*off, *len).unwrap_or(&[]),
            BlockSrc::Owned { bytes, len } => &bytes[..*len],
            BlockSrc::Cached { blk, len } => &blk.raw[..*len],
            BlockSrc::None => return Ok(false),
        };
        let data = &payload[*entries_start..*entries_end];
        if *cur >= data.len() {
            return Ok(false);
        }
        let (got, r, inl, next) = decode_entry_impl(data, *cur, key, *base_seqno)?;
        *seqno = if base_seqno.is_some() {
            got
        } else {
            reader.seqno_max()
        };
        *value_ref = r;
        *inline = inl.map(|v| (v.as_ptr() as usize - data.as_ptr() as usize, v.len()));
        *cur = next;
        Ok(true)
    }

    /// 保证游标停在一条有效记录上（或标记读完）。
    fn ensure(&mut self) -> Result<(), SstError> {
        loop {
            if self.ready || self.done {
                return Ok(());
            }
            if self.decode_cur()? {
                self.ready = true;
                return Ok(());
            }
            if self.next_block >= self.reader.block_count() {
                self.done = true;
                return Ok(());
            }
            let idx = self.next_block;
            self.next_block += 1;
            self.load_block(idx)?;
        }
    }

    /// 定位到第一条 `key >= target` 的 entry（DD-076）。
    ///
    /// 先用 index 的 `upper_bound` 找到候选 block，再在块内做 restart 二分 +
    /// 线性推进；与旧实现相比省掉了"整块物化"。
    fn seek(&mut self, target: &[u8]) -> Result<(), SstError> {
        let Some(idx) = self.reader.block_index_for(target) else {
            // 目标超出本文件的 key 上界 ⇒ 该来源已读完
            self.done = true;
            self.ready = false;
            return Ok(());
        };
        self.next_block = idx + 1;
        self.done = false;
        self.ready = false;
        self.load_block(idx)?;
        self.seek_in_block(target)
    }

    fn seek_in_block(&mut self, target: &[u8]) -> Result<(), SstError> {
        let Self {
            reader,
            src,
            restarts,
            entries_start,
            entries_end,
            base_seqno,
            cur,
            key,
            ..
        } = self;
        let payload: &[u8] = match src {
            BlockSrc::Mapped { off, len } => reader.mapped_slice(*off, *len).unwrap_or(&[]),
            BlockSrc::Owned { bytes, len } => &bytes[..*len],
            BlockSrc::Cached { blk, len } => &blk.raw[..*len],
            BlockSrc::None => return Ok(()),
        };
        let data = &payload[*entries_start..*entries_end];
        // 块内二分：先按 restart 表跳到最近的锚点，再线性推进到 `>= target`。
        let mut scratch = std::mem::take(key);
        let start = locate_in_table(data, restarts, target, &mut scratch, *base_seqno)?;
        *key = scratch;
        *cur = start;
        Ok(())
    }

    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        self.ensure()?;
        Ok(if self.ready {
            Some(self.key.as_slice())
        } else {
            None
        })
    }

    /// 当前条目的 seqno（v1 块为文件级虚拟 seqno）。
    fn peek_seqno(&mut self) -> Result<u64, SstError> {
        self.ensure()?;
        Ok(if self.ready { self.seqno } else { 0 })
    }

    /// 吐掉当前条目；`mode` 决定值复制到什么程度（见 [`Take`]）。
    fn take_into(&mut self, out: &mut RowBuf, mode: Take) -> Result<(), SstError> {
        self.ensure()?;
        if !self.ready {
            return Ok(());
        }
        self.ready = false;
        if mode == Take::Skip {
            return Ok(());
        }
        out.value_ref = Some(self.value_ref);
        out.seqno = self.seqno;
        out.value.clear();
        out.has_value = false;
        out.expires_at = None;
        if let Some((off, len)) = self.inline {
            let data = self.entries();
            match mode {
                Take::Skip => unreachable!("上面已返回"),
                Take::Full => {
                    out.value.extend_from_slice(&data[off..off + len]);
                    out.has_value = true;
                }
                Take::KeyOnly => {
                    if self.value_ref.is_expire() {
                        let n = len.min(EXPIRY_PREFIX);
                        out.value.extend_from_slice(&data[off..off + n]);
                        out.expires_at = expiry_prefix(&data[off..off + len]);
                    }
                }
            }
        }
        Ok(())
    }
}

/// SST 反向游标（M3）：一次驻留一个 block，块内从尾部往前取。
///
/// 反向遍历需要随机定位（块内任意位置），无法像正向那样惰性解码，因此仍物化
/// 单块条目；`take_into` 走 `pop()`（移动所有权），不复制。
struct SstCursorRev {
    reader: Arc<SstReader>,
    /// 当前块下标。
    block_idx: usize,
    /// 当前块里尚未产出的前缀（尾部是下一条）。
    block: Vec<(Vec<u8>, SstValue)>,
    done: bool,
}

impl SstCursorRev {
    fn new(reader: Arc<SstReader>) -> Self {
        SstCursorRev {
            reader,
            block_idx: 0,
            block: Vec::new(),
            done: true,
        }
    }

    /// 定位到最后一处 `key < before` 的 entry（`before=None` ⇒ 文件末尾）。
    fn seek_before(&mut self, before: Option<&[u8]>) -> Result<(), SstError> {
        let n = self.reader.block_count();
        if n == 0 {
            self.block.clear();
            self.done = true;
            return Ok(());
        }
        // `block_index_for` = 第一个 `last_key >= before` 的块：前驱只可能在它或更早的块里。
        let mut idx = match before {
            Some(b) => self.reader.block_index_for(b).unwrap_or(n - 1).min(n - 1),
            None => n - 1,
        };
        loop {
            let mut block = self.reader.read_block_entries(idx)?;
            // 块内从尾部往回找第一条 `< before`。
            let mut pos = block.len();
            while pos > 0 {
                let key = block[pos - 1].0.as_slice();
                let inside = match before {
                    Some(b) => key < b,
                    None => true,
                };
                if inside {
                    break;
                }
                pos -= 1;
            }
            if pos > 0 {
                // 只保留前驱及其之前的部分，尾部留作 `pop()` 的产出端。
                block.truncate(pos);
                self.block = block;
                self.block_idx = idx;
                self.done = false;
                return Ok(());
            }
            if idx == 0 {
                self.block.clear();
                self.done = true;
                return Ok(());
            }
            idx -= 1;
        }
    }

    /// 保证游标停在一条有效记录上（或标记读完）。
    fn ensure(&mut self) -> Result<(), SstError> {
        while self.block.is_empty() && !self.done {
            if self.block_idx == 0 {
                self.done = true;
                break;
            }
            self.block_idx -= 1;
            self.block = self.reader.read_block_entries(self.block_idx)?;
        }
        Ok(())
    }

    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        self.ensure()?;
        Ok(self.block.last().map(|(k, _)| k.as_slice()))
    }

    /// 当前条目的 seqno（v1 块为文件级虚拟 seqno）。
    fn peek_seqno(&mut self) -> Result<u64, SstError> {
        self.ensure()?;
        Ok(self.block.last().map_or(0, |(_, v)| v.seqno))
    }

    fn take_into(&mut self, out: &mut RowBuf, mode: Take) -> Result<(), SstError> {
        self.ensure()?;
        let Some((_, v)) = self.block.pop() else {
            return Ok(());
        };
        if mode == Take::Skip {
            return Ok(());
        }
        out.value_ref = Some(v.value_ref);
        out.seqno = v.seqno;
        out.value.clear();
        out.has_value = false;
        out.expires_at = None;
        match mode {
            Take::Skip => unreachable!("上面已返回"),
            Take::Full => {
                out.has_value = v.inline.is_some();
                if let Some(b) = v.inline {
                    out.value.extend_from_slice(&b);
                }
            }
            Take::KeyOnly => {
                if v.value_ref.is_expire() {
                    if let Some(b) = v.inline {
                        let n = b.len().min(EXPIRY_PREFIX);
                        out.value.extend_from_slice(&b[..n]);
                        out.expires_at = expiry_prefix(&b);
                    }
                }
            }
        }
        Ok(())
    }
}

/// 一个来源的游标。
enum Cursor<'a> {
    Mem(MemCursor<'a, SkipIter<'a>>),
    MemRev(MemCursor<'a, SkipIterRev<'a>>),
    /// 自有 memtable 游标（F4）：不借用跳表，可与迭代器同寿。
    MemOwned(MemCursorOwned),
    Sst(SstCursor),
    SstRev(SstCursorRev),
}

impl Cursor<'_> {
    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.peek_key()),
            Cursor::MemRev(c) => Ok(c.peek_key()),
            Cursor::MemOwned(c) => Ok(c.peek_key()),
            Cursor::Sst(c) => c.peek_key(),
            Cursor::SstRev(c) => c.peek_key(),
        }
    }

    /// 当前条目的 seqno（DD-130 快照过滤用；v1 文件为虚拟 seqno）。
    fn peek_seqno(&mut self) -> Result<u64, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.peek_seqno()),
            Cursor::MemRev(c) => Ok(c.peek_seqno()),
            Cursor::MemOwned(c) => Ok(c.peek_seqno()),
            Cursor::Sst(c) => c.peek_seqno(),
            Cursor::SstRev(c) => c.peek_seqno(),
        }
    }

    fn take_into(&mut self, out: &mut RowBuf, mode: Take) -> Result<(), SstError> {
        match self {
            Cursor::Mem(c) => {
                c.take_into(out, mode);
                Ok(())
            }
            Cursor::MemRev(c) => {
                c.take_into(out, mode);
                Ok(())
            }
            Cursor::MemOwned(c) => {
                c.take_into(out, mode);
                Ok(())
            }
            Cursor::Sst(c) => c.take_into(out, mode),
            Cursor::SstRev(c) => c.take_into(out, mode),
        }
    }
}

/// 合并迭代器。
pub struct MergingIter<'a> {
    cursors: Vec<Cursor<'a>>,
    /// key-only 模式（DD-123）：只记录 `value_ref`，不复制值体。
    key_only: bool,
    /// 快照读的可见性上界（DD-130）：`Some(r)` 只产出 `seqno <= r` 的版本，
    /// `None` = 读最新（历史行为）。
    read_seq: Option<u64>,
    /// 是否把墓碑也作为一行产出（`watch(since_seqno)` 的窗口扫描要用）。
    emit_tombstones: bool,
    /// 最近一次产出行的赢家 seqno（`watch` 窗口扫描按它过滤窗口）。
    last_seqno: u64,
}

impl<'a> MergingIter<'a> {
    /// 构造：`mem` 为 memtable 迭代器，`ssts` 必须**按新鲜度排好序**（越新越靠前）。
    pub fn new(mem: Option<SkipIter<'a>>, ssts: Vec<Arc<SstReader>>) -> Self {
        let mut cursors = Vec::with_capacity(ssts.len() + 1);
        if let Some(it) = mem {
            cursors.push(Cursor::Mem(MemCursor { it, peeked: None }));
        }
        for r in ssts {
            cursors.push(Cursor::Sst(SstCursor::new(r)));
        }
        MergingIter {
            cursors,
            key_only: false,
            read_seq: None,
            emit_tombstones: false,
            last_seqno: 0,
        }
    }

    /// 让墓碑也作为一行产出（默认跳过）。`watch(since_seqno)` 需要它才能把
    /// 窗口内的删除表达成 `Delete` 变更。
    pub fn set_emit_tombstones(&mut self, on: bool) {
        self.emit_tombstones = on;
    }

    /// 最近一次产出行的赢家 seqno（配合 [`Self::set_emit_tombstones`] 使用）。
    pub fn last_seqno(&self) -> u64 {
        self.last_seqno
    }

    /// 打开 key-only 模式：跳过值体复制（TTL 行仍读 8 字节前缀）。
    pub fn set_key_only(&mut self, on: bool) {
        self.key_only = on;
    }

    /// 设置快照可见性上界（DD-130）：只产出 `seqno <= read_seq` 的版本。
    pub fn set_read_seq(&mut self, read_seq: Option<u64>) {
        self.read_seq = read_seq;
    }

    /// 在 memtable 之后、L0 之前插入一个**冻结 memtable** 来源（DD-125）。
    ///
    /// 顺序即新鲜度：`mem`（最新）→ `imm`（按调用顺序，新→旧）→ L0 → L1…。
    /// 因此调用方必须按**新→旧**顺序依次调用本方法。
    pub fn add_mem(&mut self, it: SkipIter<'a>) {
        // memtable 存在时插在它后面，否则插到最前面（没有 mem 来源的场景）。
        let at = usize::from(matches!(
            self.cursors.first(),
            Some(Cursor::Mem(_) | Cursor::MemOwned(_))
        ));
        self.cursors
            .insert(at, Cursor::Mem(MemCursor { it, peeked: None }));
    }

    /// 插入一个**自有** memtable 来源（F4 `StreamIter`）。
    ///
    /// 位置规则与 [`Self::add_mem`] 相同（mem 来源之后、L0 之前），调用顺序同样
    /// 必须按**新→旧**。与 `add_mem` 的区别是迭代器持 `Arc`、不借用跳表，
    /// 因此 `MergingIter` 可以不绑任何借用生命周期。
    pub fn add_owned_mem(&mut self, it: OwnedSkipIter) {
        let at = usize::from(matches!(
            self.cursors.first(),
            Some(Cursor::Mem(_) | Cursor::MemOwned(_))
        ));
        self.cursors
            .insert(at, Cursor::MemOwned(MemCursorOwned::new(it)));
    }

    /// 把所有 **SST** 游标定位到第一条 `key >= target`（DD-076）。
    ///
    /// memtable 游标由调用方用 `MemTable::iter_from` 定位（`SkipIter` 一经构造就绑定
    /// 了起点，无法在原位 seek）。
    pub fn seek(&mut self, target: &[u8]) -> Result<(), SstError> {
        for c in self.cursors.iter_mut() {
            if let Cursor::Sst(s) = c {
                s.seek(target)?;
            }
        }
        Ok(())
    }

    /// 取下一条可用记录，写进调用方的复用缓冲并借出视图（跳墓碑与旧版本）。
    ///
    /// 这是扫描热路径的零分配入口：`key`/`value` 都写进 `out` 里跨行复用的两块
    /// `Vec`，每行只做必要的 memcpy，不再新建任何 `Vec`。
    pub fn next_row<'b>(&mut self, out: &'b mut RowBuf) -> Result<Option<Row<'b>>, SstError> {
        loop {
            // 1) 找当前最小 key
            out.key.clear();
            let mut found = false;
            for c in self.cursors.iter_mut() {
                if let Some(k) = c.peek_key()? {
                    if !found || k < out.key.as_slice() {
                        out.key.clear();
                        out.key.extend_from_slice(k);
                        found = true;
                    }
                }
            }
            if !found {
                return Ok(None); // 全部读完
            }

            // 2) 取走所有持有该 key 的条目；游标顺序即新鲜度，第一个是赢家。
            //
            // 注意：**同一个游标里也可能有多条同 key 记录**（memtable 保留了同一
            // user_key 的多个 seqno 版本），所以每个游标要一直取到 key 变化为止，
            // 否则旧版本会在下一轮被当成新 key 再输出一次。
            out.value_ref = None;
            out.has_value = false;
            out.expires_at = None;
            // 快照读：同 key 的所有版本里，赢家 = `seqno <= read_seq` 的最大者；
            // 平局时来源序靠前（更浅的层）优先。`read_seq = None` 时退化为
            // "第一个来源的第一条"（与历史行为一致，因为来源按新鲜度排序）。
            let read_seq = self.read_seq;
            let mut best: Option<u64> = None;
            for c in self.cursors.iter_mut() {
                loop {
                    let hit = matches!(c.peek_key()?, Some(k) if k == out.key.as_slice());
                    if !hit {
                        break;
                    }
                    let seq = c.peek_seqno()?;
                    let visible = read_seq.map_or(true, |r| seq <= r);
                    let mode = if !visible {
                        Take::Skip
                    } else if best.map_or(true, |b| seq > b) {
                        best = Some(seq);
                        if self.key_only {
                            Take::KeyOnly
                        } else {
                            Take::Full
                        }
                    } else {
                        Take::Skip
                    };
                    c.take_into(&mut *out, mode)?;
                }
            }
            if best.is_none() {
                continue;
            }
            self.last_seqno = best.expect("刚判定非空");
            let is_tombstone = out.value_ref.map(|r| r.is_tombstone()).unwrap_or(true);
            if is_tombstone && !self.emit_tombstones {
                // 墓碑：该 key 不产出，继续下一个 key
                continue;
            }
            let value_ref = out.value_ref.expect("winner 必然写过 value_ref");
            return Ok(Some(Row {
                key: &out.key,
                value: if out.has_value {
                    Some(&out.value)
                } else {
                    None
                },
                value_ref,
                expires_at: out.expires_at,
            }));
        }
    }

    /// 取下一条（物化成 [`MergedEntry`]，非热路径用）。
    pub fn next_entry(&mut self) -> Result<Option<MergedEntry>, SstError> {
        let mut buf = RowBuf::default();
        Ok(self.next_row(&mut buf)?.map(|r| MergedEntry {
            key: r.key.to_vec(),
            value_ref: r.value_ref,
            inline: r.value.map(|v| v.to_vec()),
            is_deletion: false,
        }))
    }

    /// 收集剩余全部（便捷方法，非热路径）。
    pub fn collect_all(mut self) -> Result<Vec<MergedEntry>, SstError> {
        let mut out = Vec::new();
        while let Some(e) = self.next_entry()? {
            out.push(e);
        }
        Ok(out)
    }
}

/// 反向合并迭代器（M3）：按键**降序**产出。
///
/// 与 [`MergingIter`] 同构，差别有二：
///
/// 1. 每轮取**最大** key；
/// 2. 同一游标内同 key 有多条时（memtable 保留了多个 seqno 版本），反向遍历会先看到
///    **旧**版本 —— 因此赢家是**最后**取到的那条，而不是第一条（见下方注释）。
pub struct MergingIterRev<'a> {
    cursors: Vec<Cursor<'a>>,
    /// key-only 模式（DD-123）。
    key_only: bool,
    /// 快照可见性上界（DD-130），语义同 [`MergingIter::set_read_seq`]。
    read_seq: Option<u64>,
}

impl<'a> MergingIterRev<'a> {
    /// 构造：`mem` 为**已定位好起点**的反向 memtable 迭代器，
    /// `ssts` 必须**按新鲜度排好序**（越新越靠前），且需要随后调用
    /// [`Self::seek_before`] 定位 SST 游标。
    pub fn new(mem: Option<SkipIterRev<'a>>, ssts: Vec<Arc<SstReader>>) -> Self {
        let mut cursors = Vec::with_capacity(ssts.len() + 1);
        if let Some(it) = mem {
            cursors.push(Cursor::MemRev(MemCursor { it, peeked: None }));
        }
        for r in ssts {
            cursors.push(Cursor::SstRev(SstCursorRev::new(r)));
        }
        MergingIterRev {
            cursors,
            key_only: false,
            read_seq: None,
        }
    }

    /// 打开 key-only 模式：跳过值体复制（TTL 行仍读 8 字节前缀）。
    pub fn set_key_only(&mut self, on: bool) {
        self.key_only = on;
    }

    /// 设置快照可见性上界（DD-130）。
    pub fn set_read_seq(&mut self, read_seq: Option<u64>) {
        self.read_seq = read_seq;
    }

    /// 在 memtable 之后、L0 之前插入一个**冻结 memtable** 来源（DD-125）。
    ///
    /// 顺序即新鲜度（同 [`MergingIter::add_mem`]）：按**新→旧**顺序依次调用。
    pub fn add_mem(&mut self, it: SkipIterRev<'a>) {
        let at = usize::from(matches!(self.cursors.first(), Some(Cursor::MemRev(_))));
        self.cursors
            .insert(at, Cursor::MemRev(MemCursor { it, peeked: None }));
    }

    /// 把所有 **SST** 游标定位到最后一处 `key < before`（`None` = 文件末尾）。
    pub fn seek_before(&mut self, before: Option<&[u8]>) -> Result<(), SstError> {
        for c in self.cursors.iter_mut() {
            if let Cursor::SstRev(s) = c {
                s.seek_before(before)?;
            }
        }
        Ok(())
    }

    /// 取下一条可用记录（`out` 复用缓冲，语义同 [`MergingIter::next_row`]）。
    pub fn next_row<'b>(&mut self, out: &'b mut RowBuf) -> Result<Option<Row<'b>>, SstError> {
        loop {
            // 1) 找当前最大 key
            out.key.clear();
            let mut found = false;
            for c in self.cursors.iter_mut() {
                if let Some(k) = c.peek_key()? {
                    if !found || k > out.key.as_slice() {
                        out.key.clear();
                        out.key.extend_from_slice(k);
                        found = true;
                    }
                }
            }
            if !found {
                return Ok(None); // 全部读完
            }

            // 2) 取走所有持有该 key 的条目。
            //
            // 赢家规则与前向相反：反向迭代在同一 user_key 上先吐出**旧**版本
            // （内部 key 的 tag 是 `BE(!seqno)`，seqno 越小越靠后），所以同一游标内
            // **最后**取到的那条才是最新版本；且只有**最靠前（最新）的游标**有权定胜负。
            out.value_ref = None;
            out.has_value = false;
            out.expires_at = None;
            // 赢家 = `seqno <= read_seq` 的最大版本。反向迭代在同一 user_key 上
            // 先吐旧版本、后吐新版本，因此"后来者 seqno 更大就覆盖"正好留下最新可见版本。
            let read_seq = self.read_seq;
            let mut best: Option<u64> = None;
            for c in self.cursors.iter_mut() {
                loop {
                    let hit = matches!(c.peek_key()?, Some(k) if k == out.key.as_slice());
                    if !hit {
                        break;
                    }
                    let seq = c.peek_seqno()?;
                    let visible = read_seq.map_or(true, |r| seq <= r);
                    let mode = if !visible {
                        Take::Skip
                    } else if best.map_or(true, |b| seq > b) {
                        best = Some(seq);
                        if self.key_only {
                            Take::KeyOnly
                        } else {
                            Take::Full
                        }
                    } else {
                        Take::Skip
                    };
                    c.take_into(&mut *out, mode)?;
                }
            }
            if best.is_none() {
                continue;
            }
            if out.value_ref.map(|r| r.is_tombstone()).unwrap_or(true) {
                continue;
            }
            let value_ref = out.value_ref.expect("locked 必然写过 value_ref");
            return Ok(Some(Row {
                key: &out.key,
                value: if out.has_value {
                    Some(&out.value)
                } else {
                    None
                },
                value_ref,
                expires_at: out.expires_at,
            }));
        }
    }

    /// 取下一条（物化成 [`MergedEntry`]，非热路径用）。
    pub fn next_entry(&mut self) -> Result<Option<MergedEntry>, SstError> {
        let mut buf = RowBuf::default();
        Ok(self.next_row(&mut buf)?.map(|r| MergedEntry {
            key: r.key.to_vec(),
            value_ref: r.value_ref,
            inline: r.value.map(|v| v.to_vec()),
            is_deletion: false,
        }))
    }

    /// 收集剩余全部（便捷方法，非热路径），结果按键**降序**。
    pub fn collect_all(mut self) -> Result<Vec<MergedEntry>, SstError> {
        let mut out = Vec::new();
        while let Some(e) = self.next_entry()? {
            out.push(e);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{IoBackend, SyncIo};
    use crate::lsm::memtable::{MemPayload, MemTable};
    use crate::lsm::sst::{SstWriteOptions, SstWriter};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-iter-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn make_sst(
        io: &dyn IoBackend,
        dir: &Path,
        id: u64,
        entries: &[(&str, Option<&str>)],
    ) -> Arc<SstReader> {
        let mut w = SstWriter::create(
            io,
            dir,
            id,
            SstWriteOptions {
                block_bytes: 256, // 小块，强制多 block，覆盖游标跨块
                bloom_bits_per_key: 10,
                level: 0,
                ..SstWriteOptions::default()
            },
        )
        .unwrap();
        let mut seq = id * 100;
        for (k, v) in entries {
            seq += 1;
            match v {
                Some(val) => w
                    .add(
                        k.as_bytes(),
                        ValueRef::inline(val.len() as u32),
                        Some(val.as_bytes()),
                        seq,
                    )
                    .unwrap(),
                None => w.add(k.as_bytes(), ValueRef::TOMBSTONE, None, seq).unwrap(),
            }
        }
        w.finish().unwrap();
        Arc::new(SstReader::open(io, &dir.join(format!("{id:08}.sst"))).unwrap())
    }

    fn keys_of(entries: &[MergedEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| String::from_utf8_lossy(&e.key).to_string())
            .collect()
    }

    #[test]
    fn merges_memtable_and_sst_in_order() {
        let d = TempDir::new("basic");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        mem.put(10, b"b", MemPayload::Inline(b"mem-b")).unwrap();
        mem.put(11, b"d", MemPayload::Inline(b"mem-d")).unwrap();
        let sst = make_sst(
            &io,
            &d.path,
            1,
            &[("a", Some("sst-a")), ("c", Some("sst-c"))],
        );

        let it = MergingIter::new(Some(mem.iter()), vec![sst]);
        let got = it.collect_all().unwrap();
        assert_eq!(keys_of(&got), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn memtable_wins_over_sst_for_same_key() {
        let d = TempDir::new("memwins");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        // v2 的胜出规则是"同 key 取 seqno 最大者"，所以 memtable 的 seqno
        // 必须比 SST 新（真实写路径天然满足：seqno 全局单调递增）。
        mem.put(1000, b"k", MemPayload::Inline(b"from-mem"))
            .unwrap();
        let sst = make_sst(&io, &d.path, 1, &[("k", Some("from-sst"))]);

        let got = MergingIter::new(Some(mem.iter()), vec![sst])
            .collect_all()
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].inline.as_deref(), Some(&b"from-mem"[..]));
    }

    #[test]
    fn newer_sst_wins_over_older() {
        let d = TempDir::new("sstorder");
        let io = SyncIo::new();
        // 调用方保证 ssts 按新鲜度排序：新的在前
        let newer = make_sst(&io, &d.path, 2, &[("k", Some("new")), ("x", Some("nx"))]);
        let older = make_sst(&io, &d.path, 1, &[("k", Some("old")), ("y", Some("oy"))]);

        let got = MergingIter::new(None, vec![newer, older])
            .collect_all()
            .unwrap();
        let m: std::collections::BTreeMap<String, String> = got
            .iter()
            .map(|e| {
                (
                    String::from_utf8_lossy(&e.key).to_string(),
                    String::from_utf8_lossy(e.inline.as_deref().unwrap()).to_string(),
                )
            })
            .collect();
        assert_eq!(m["k"], "new", "新文件的值必须胜出");
        assert_eq!(m["x"], "nx");
        assert_eq!(m["y"], "oy");
    }

    #[test]
    fn tombstone_hides_key_but_not_others() {
        let d = TempDir::new("tomb");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        mem.delete(1000, b"b").unwrap();
        let sst = make_sst(
            &io,
            &d.path,
            1,
            &[("a", Some("va")), ("b", Some("vb")), ("c", Some("vc"))],
        );
        let got = MergingIter::new(Some(mem.iter()), vec![sst])
            .collect_all()
            .unwrap();
        assert_eq!(keys_of(&got), vec!["a", "c"], "b 被墓碑隐藏，a/c 不受影响");
    }

    #[test]
    fn multi_block_sst_streams_correctly() {
        let d = TempDir::new("multiblock");
        let io = SyncIo::new();
        // block_bytes=256，100 条 → 多个 block
        let entries: Vec<(String, String)> = (0..100)
            .map(|i| (format!("k{i:04}"), format!("v{i}")))
            .collect();
        let refs: Vec<(&str, Option<&str>)> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), Some(v.as_str())))
            .collect();
        let sst = make_sst(&io, &d.path, 1, &refs);
        assert!(sst.block_count() > 3, "应切成多块");

        let got = MergingIter::new(None, vec![sst]).collect_all().unwrap();
        assert_eq!(got.len(), 100);
        for (i, e) in got.iter().enumerate() {
            assert_eq!(e.key, format!("k{i:04}").into_bytes());
            assert_eq!(e.inline.as_deref(), Some(format!("v{i}").as_bytes()));
        }
    }

    #[test]
    fn empty_sources_yield_nothing() {
        let mem = MemTable::new(1);
        let it = MergingIter::new(Some(mem.iter()), vec![]);
        assert!(it.collect_all().unwrap().is_empty());
        let it = MergingIter::new(None, vec![]);
        assert!(it.collect_all().unwrap().is_empty());
    }

    #[test]
    fn all_tombstones_yield_nothing() {
        let d = TempDir::new("alltomb");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        mem.delete(1000, b"a").unwrap();
        mem.delete(1001, b"b").unwrap();
        let sst = make_sst(&io, &d.path, 1, &[("a", Some("x")), ("b", Some("y"))]);
        let got = MergingIter::new(Some(mem.iter()), vec![sst])
            .collect_all()
            .unwrap();
        assert!(got.is_empty());
    }

    // ------------------------------------------------------------------
    // 反向归并（M3）
    // ------------------------------------------------------------------

    #[test]
    fn reverse_merges_descending_with_memtable_winning() {
        let d = TempDir::new("revbasic");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        mem.put(10, b"b", MemPayload::Inline(b"mem-b")).unwrap();
        mem.put(11, b"d", MemPayload::Inline(b"mem-d")).unwrap();
        let newer = make_sst(&io, &d.path, 2, &[("c", Some("new-c"))]);
        let older = make_sst(&io, &d.path, 1, &[("a", Some("old-a"))]);

        let mut it = MergingIterRev::new(Some(mem.iter_rev()), vec![newer, older]);
        it.seek_before(None).unwrap();
        let got = it.collect_all().unwrap();
        assert_eq!(keys_of(&got), vec!["d", "c", "b", "a"], "反向必须降序");
        assert_eq!(got[1].inline.as_deref(), Some(&b"new-c"[..]));
        assert_eq!(got[3].inline.as_deref(), Some(&b"old-a"[..]));
    }

    #[test]
    fn reverse_picks_newest_version_of_same_key() {
        // 同一 key 在一个游标内有多个版本：反向必须取 seqno 最大的那个
        // （内部 key = user_key ‖ BE(!seqno) ‖ kind，反向下"最后取到"的才是最新）。
        let mem = MemTable::new(1);
        mem.put(5, b"k", MemPayload::Inline(b"v5")).unwrap();
        mem.put(9, b"k", MemPayload::Inline(b"v9")).unwrap();
        mem.put(7, b"k", MemPayload::Inline(b"v7")).unwrap();
        mem.put(8, b"a", MemPayload::Inline(b"va")).unwrap();

        let got = MergingIterRev::new(Some(mem.iter_rev()), vec![])
            .collect_all()
            .unwrap();
        assert_eq!(keys_of(&got), vec!["k", "a"]);
        assert_eq!(got[0].inline.as_deref(), Some(&b"v9"[..]), "必须取最新版本");
    }

    #[test]
    fn reverse_respects_tombstone_and_seek_before() {
        let d = TempDir::new("revtomb");
        let io = SyncIo::new();
        let mem = MemTable::new(1);
        mem.delete(1000, b"c").unwrap();
        let sst = make_sst(
            &io,
            &d.path,
            1,
            &[("a", Some("va")), ("c", Some("vc")), ("e", Some("ve"))],
        );
        let mut it = MergingIterRev::new(Some(mem.iter_rev()), vec![sst]);
        it.seek_before(Some(b"d")).unwrap();
        let got = it.collect_all().unwrap();
        assert_eq!(keys_of(&got), vec!["a"], "c 被墓碑隐藏，d 及以上被上界排除");

        // seek_before(None) = 从全表末尾开始。
        let empty = MemTable::new(1);
        let mut it = MergingIterRev::new(
            Some(empty.iter_rev()),
            vec![make_sst(&io, &d.path, 3, &[("x", Some("vx"))])],
        );
        it.seek_before(None).unwrap();
        let got = it.collect_all().unwrap();
        assert_eq!(keys_of(&got), vec!["x"]);
    }
}
