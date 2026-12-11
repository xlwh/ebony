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

use crate::lsm::memtable::{Entry, SkipIter};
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
struct MemCursor<'a> {
    it: SkipIter<'a>,
    peeked: Option<MergedEntry>,
}

impl MemCursor<'_> {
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
struct SstCursor {
    reader: Arc<SstReader>,
    block_idx: usize,
    block: Vec<(Vec<u8>, SstValue)>,
    pos: usize,
    done: bool,
}

impl SstCursor {
    fn new(reader: Arc<SstReader>) -> Self {
        SstCursor {
            reader,
            block_idx: 0,
            block: Vec::new(),
            pos: 0,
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
            self.block.clear();
            self.pos = 0;
            self.block_idx = self.reader.block_count();
            self.done = true;
            return Ok(());
        };
        self.block = self.reader.read_block_entries(idx)?;
        self.block_idx = idx + 1;
        self.pos = 0;
        self.done = false;
        while self.pos < self.block.len() && self.block[self.pos].0.as_slice() < target {
            self.pos += 1;
        }
        self.ensure()
    }

    /// 保证 `pos` 指向一条有效记录（或标记读完）。
    fn ensure(&mut self) -> Result<(), SstError> {
        while self.pos >= self.block.len() && !self.done {
            if self.block_idx >= self.reader.block_count() {
                self.done = true;
                break;
            }
            self.block = self.reader.read_block_entries(self.block_idx)?;
            self.block_idx += 1;
            self.pos = 0;
        }
        Ok(())
    }

    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        self.ensure()?;
        Ok(self.block.get(self.pos).map(|(k, _)| k.as_slice()))
    }

    fn take(&mut self) -> Result<Option<(Vec<u8>, SstValue)>, SstError> {
        self.ensure()?;
        let item = self.block.get(self.pos).cloned();
        if item.is_some() {
            self.pos += 1;
        }
        Ok(item)
    }
}

/// 一个来源的游标。
enum Cursor<'a> {
    Mem(MemCursor<'a>),
    Sst(SstCursor),
}

impl Cursor<'_> {
    fn peek_key(&mut self) -> Result<Option<&[u8]>, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.peek_key()),
            Cursor::Sst(c) => c.peek_key(),
        }
    }

    fn take(&mut self) -> Result<Option<MergedEntry>, SstError> {
        match self {
            Cursor::Mem(c) => Ok(c.take()),
            Cursor::Sst(c) => Ok(c.take()?.map(|(k, v)| MergedEntry {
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
        MergingIter { cursors }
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
        loop {
            // 1) 找当前最小 key
            let mut min_key: Option<Vec<u8>> = None;
            for c in self.cursors.iter_mut() {
                if let Some(k) = c.peek_key()? {
                    if min_key.as_ref().map_or(true, |m| k < m.as_slice()) {
                        min_key = Some(k.to_vec());
                    }
                }
            }
            let Some(target) = min_key else {
                return Ok(None); // 全部读完
            };

            // 2) 取走所有持有该 key 的条目；游标顺序即新鲜度，第一个是赢家。
            //
            // 注意：**同一个游标里也可能有多条同 key 记录**（memtable 保留了同一
            // user_key 的多个 seqno 版本），所以每个游标要一直取到 key 变化为止，
            // 否则旧版本会在下一轮被当成新 key 再输出一次。
            let mut winner: Option<MergedEntry> = None;
            for c in self.cursors.iter_mut() {
                loop {
                    let hit = c
                        .peek_key()?
                        .map(|k| k == target.as_slice())
                        .unwrap_or(false);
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
}
