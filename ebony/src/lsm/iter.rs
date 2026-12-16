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

use crate::lsm::memtable::{Entry, SkipIter, SkipIterRev};
use crate::lsm::sst::{SstError, SstReader, SstValue};
use crate::types::value_ref::ValueRef;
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

/// memtable 游标：缓冲一条 peek 结果（跳表迭代器本身不可 Clone）。
struct MemCursor<I> {
    it: I,
    peeked: Option<MergedEntry>,
}

impl<'a, I: Iterator<Item = Entry<'a>>> MemCursor<I> {
    fn ensure(&mut self) {
        if self.peeked.is_none() {
            self.peeked = self.it.next().map(|e: Entry<'_>| MergedEntry {
                key: e.user_key().to_vec(),
                value_ref: e.value_ref,
                inline: e.inline.map(|v| v.to_vec()),
                is_deletion: e.is_deletion(),
            });
        }
    }

    fn peek_key(&mut self) -> Option<&[u8]> {
        self.ensure();
        self.peeked.as_ref().map(|e| e.key.as_slice())
    }

    fn take(&mut self) -> Option<MergedEntry> {
        self.ensure();
        self.peeked.take()
    }
}

/// SST 游标：一次只驻留一个 block。
///
/// `block` 用 [`std::vec::IntoIter`] 而不是 `Vec + pos`：取条目时 `next()` 直接
/// **移动**所有权，不再 clone。旧实现 `block[pos].clone()` 会把 key 和 value
/// 各复制一遍——4KB 内联值下等于每条记录多一次 4KB memcpy（scan 家族的主要浪费）。
struct SstCursor {
    reader: Arc<SstReader>,
    block_idx: usize,
    block: std::vec::IntoIter<(Vec<u8>, SstValue)>,
    done: bool,
}

impl SstCursor {
    fn new(reader: Arc<SstReader>) -> Self {
        SstCursor {
            reader,
            block_idx: 0,
            block: Vec::new().into_iter(),
            done: false,
        }
    }

    /// 定位到第一条 `key >= target` 的 entry（DD-076）。
    ///
    /// 先用 index 的 `upper_bound` 找到候选 block（**不再从第 0 块开始**），
    /// 再在块内线性推进。修复前范围扫描是 O(总键数)：1M 键下每次 seek 要 154ms。
    fn seek(&mut self, target: &[u8]) -> Result<(), SstError> {
        let Some(idx) = self.reader.block_index_for(target) else {
            // 目标超出本文件的 key 上界 ⇒ 该来源已读完
            self.block = Vec::new().into_iter();
            self.block_idx = self.reader.block_count();
            self.done = true;
            return Ok(());
        };
        self.block = self.reader.read_block_entries(idx)?.into_iter();
        self.block_idx = idx + 1;
        self.done = false;
        while let Some((k, _)) = self.block.as_slice().first() {
            if k.as_slice() >= target {
                break;
            }
            self.block.next();
        }
        self.ensure()
    }

    /// 保证游标停在一条有效记录上（或标记读完）。
    fn ensure(&mut self) -> Result<(), SstError> {
        while self.block.as_slice().is_empty() && !self.done {
            if self.block_idx >= self.reader.block_count() {
                self.done = true;
                break;
            }
            self.block = self.reader.read_block_entries(self.block_idx)?.into_iter();
            self.block_idx += 1;
        }
        Ok(())
    }

    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        self.ensure()?;
        Ok(self.block.as_slice().first().map(|(k, _)| k.as_slice()))
    }

    fn take(&mut self) -> Result<Option<(Vec<u8>, SstValue)>, SstError> {
        self.ensure()?;
        Ok(self.block.next())
    }
}

/// SST 反向游标（M3）：一次驻留一个 block，块内从尾部往前取。
///
/// 与正向游标同理，取条目走 `pop()`（移动所有权），只有 `seek_before` 时
/// `truncate` 到前驱位置。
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

    fn take(&mut self) -> Result<Option<(Vec<u8>, SstValue)>, SstError> {
        self.ensure()?;
        Ok(self.block.pop())
    }
}

/// 一个来源的游标。
enum Cursor<'a> {
    Mem(MemCursor<SkipIter<'a>>),
    MemRev(MemCursor<SkipIterRev<'a>>),
    Sst(SstCursor),
    SstRev(SstCursorRev),
}

impl Cursor<'_> {
    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.peek_key()),
            Cursor::MemRev(c) => Ok(c.peek_key()),
            Cursor::Sst(c) => c.peek_key(),
            Cursor::SstRev(c) => c.peek_key(),
        }
    }

    fn take(&mut self) -> Result<Option<MergedEntry>, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.take()),
            Cursor::MemRev(c) => Ok(c.take()),
            Cursor::Sst(c) => Ok(c.take()?.map(|(k, v)| MergedEntry {
                key: k,
                value_ref: v.value_ref,
                inline: v.inline,
                is_deletion: v.value_ref.is_tombstone(),
            })),
            Cursor::SstRev(c) => Ok(c.take()?.map(|(k, v)| MergedEntry {
                key: k,
                value_ref: v.value_ref,
                inline: v.inline,
                is_deletion: v.value_ref.is_tombstone(),
            })),
        }
    }
}

/// 合并迭代器。
pub struct MergingIter<'a> {
    cursors: Vec<Cursor<'a>>,
    /// 复用缓冲区：每轮找最小 key 时不再新分配一个 `Vec`
    /// （旧实现每条输出记录一次 `k.to_vec()`，10 万条 = 10 万次分配）。
    key_buf: Vec<u8>,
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
            key_buf: Vec::new(),
        }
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

    /// 取下一条（跳过被覆盖的旧版本与墓碑）。
    pub fn next_entry(&mut self) -> Result<Option<MergedEntry>, SstError> {
        // 复用 key 缓冲区；出错时也要放回去（否则每遇一次 IO 错就退化成新分配）。
        let mut key = std::mem::take(&mut self.key_buf);
        let r = self.next_entry_with(&mut key);
        self.key_buf = key;
        r
    }

    fn next_entry_with(&mut self, key: &mut Vec<u8>) -> Result<Option<MergedEntry>, SstError> {
        loop {
            // 1) 找当前最小 key
            key.clear();
            let mut found = false;
            for c in self.cursors.iter_mut() {
                if let Some(k) = c.peek_key()? {
                    if !found || k < key.as_slice() {
                        key.clear();
                        key.extend_from_slice(k);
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
            let mut winner: Option<MergedEntry> = None;
            for c in self.cursors.iter_mut() {
                loop {
                    let hit = c.peek_key()?.map(|k| k == key.as_slice()).unwrap_or(false);
                    if !hit {
                        break;
                    }
                    let entry = c.take()?.expect("peek 命中后 take 必然成功");
                    if winner.is_none() {
                        winner = Some(entry);
                    }
                    // 其余同 key 条目都是旧版本，直接丢弃
                }
            }

            match winner {
                Some(e) if !e.is_deletion => return Ok(Some(e)),
                // 墓碑：该 key 不产出，继续下一个 key
                Some(_) => continue,
                None => continue,
            }
        }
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
    /// 同 [`MergingIter::key_buf`]：复用找最大 key 的缓冲区。
    key_buf: Vec<u8>,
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
            key_buf: Vec::new(),
        }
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

    /// 取下一条（跳过被覆盖的旧版本与墓碑）。
    pub fn next_entry(&mut self) -> Result<Option<MergedEntry>, SstError> {
        let mut key = std::mem::take(&mut self.key_buf);
        let r = self.next_entry_with(&mut key);
        self.key_buf = key;
        r
    }

    fn next_entry_with(&mut self, key: &mut Vec<u8>) -> Result<Option<MergedEntry>, SstError> {
        loop {
            // 1) 找当前最大 key
            key.clear();
            let mut found = false;
            for c in self.cursors.iter_mut() {
                if let Some(k) = c.peek_key()? {
                    if !found || k > key.as_slice() {
                        key.clear();
                        key.extend_from_slice(k);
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
            let mut winner: Option<MergedEntry> = None;
            let mut locked = false;
            for c in self.cursors.iter_mut() {
                let mut got_any = false;
                loop {
                    let hit = c.peek_key()?.map(|k| k == key.as_slice()).unwrap_or(false);
                    if !hit {
                        break;
                    }
                    let entry = c.take()?.expect("peek 命中后 take 必然成功");
                    got_any = true;
                    if !locked {
                        winner = Some(entry);
                    }
                }
                if got_any {
                    locked = true;
                }
            }

            match winner {
                Some(e) if !e.is_deletion => return Ok(Some(e)),
                // 墓碑：该 key 不产出，继续下一个 key
                Some(_) => continue,
                None => continue,
            }
        }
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
        mem.put(10, b"k", MemPayload::Inline(b"from-mem")).unwrap();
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
        mem.delete(10, b"b").unwrap();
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
        mem.delete(10, b"a").unwrap();
        mem.delete(11, b"b").unwrap();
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
        mem.delete(20, b"c").unwrap();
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
