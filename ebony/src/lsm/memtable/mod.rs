//! MemTable：SkipList + Arena 的写入缓冲（03 篇）。
//!
//! 不变量（03 篇 §1）：
//!
//! | 编号 | 内容 |
//! |---|---|
//! | M1 | 同一 memtable 内 `(user_key, seqno)` 唯一；seqno 单调递增写入 |
//! | M2 | 所有 key 走**两段式比较**（DD-024），禁止裸 `memcmp` |
//! | M3 | 遍历顺序为 `(user_key ASC, seqno DESC, kind ASC)` 的严格全序 |
//! | M4 | `approximate_size() >= write_buffer` 时触发 switch |
//! | M5 | 一个 memtable 只对应一个 `log_number`；flush 完成前其 WAL 不得删除 |
//! | M6 | 内存一经分配即不归还（Arena 整体释放在 Drop 时） |
//!
//! 本类型**不做并发控制**：同一 memtable 的写入由上层锁串行化（慢路径 `write_mutex`、
//! 快路径分片锁），读方可以并发（SkipList 的读路径是无锁的）。快路径的跳表检索
//! 允许在分片锁外做只读遍历（`search_insert_pos`），锁内用 `insert_encoded_at` 校验后
//! 挂链，校验失败再回退锁内完整搜索（`insert_encoded`）。`switch` 与 immutable 队列
//! 由 P1 的写路径管理。

pub mod arena;
pub mod skiplist;

pub use arena::Arena;
pub use skiplist::{
    Entry, MemError, MemPayload, OwnedSkipIter, SkipIter, SkipIterRev, SkipList, MAX_HEIGHT,
};

use crate::types::internal_key::{append_into, user_key_of, ValueKind};
use crate::types::value_ref::ValueRef;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// 单个 memtable。
///
/// `#[repr(align(64))]` + 末尾填充：让 `size_hint` 独占一条缓存行，写入方每 op
/// 更新 `count` 时不会把其它线程水位判断要读的提示值一起失效。
#[repr(align(64))]
pub struct MemTable {
    /// 用 `Arc` 持有：`StreamIter` 的自有迭代器需要在不借用 `&MemTable` 的前提下
    /// 保证节点内存存活（`MemTable` 只增不删，写路径经 `insert(&self)` 走内部可变性）。
    list: Arc<SkipList>,
    /// 本 memtable 对应的 WAL 文件号（M5）。
    log_number: u64,
    /// 已写入的最大 seqno（原子：读侧统计用）。
    max_seqno: AtomicU64,
    /// 条目数（原子：读侧统计用）。
    count: AtomicU64,
    /// 占位到 64 字节边界，使 `size_hint` 落在下一条缓存行。
    _pad: [u8; 32],
    /// 容量粗提示（约 8KB 粒度，写方持分片锁刷新）：快路径水位判断只读它，
    /// 避免逐 op 触摸 arena 里被其它线程频繁改写的字段。精确口径仍是
    /// [`Self::approximate_size`]（统计 / 冻结判据用）。
    size_hint: AtomicUsize,
}

impl std::fmt::Debug for MemTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemTable")
            .field("log_number", &self.log_number)
            .field("count", &self.count.load(Ordering::Relaxed))
            .field("max_seqno", &self.max_seqno.load(Ordering::Relaxed))
            .field("approximate_size", &self.approximate_size())
            .finish()
    }
}

impl MemTable {
    pub fn new(log_number: u64) -> Self {
        Self::with_seed(log_number, 0x9E37_79B9_7F4A_7C15)
    }

    /// 带分配上限的构造（**故障演练用**）：超过上限后写入返回 `MemError::AllocFailed`。
    pub fn with_alloc_limit(log_number: u64, limit: Option<usize>) -> Self {
        MemTable {
            list: Arc::new(SkipList::with_seed_and_limit(0x9E37_79B9_7F4A_7C15, limit)),
            log_number,
            max_seqno: AtomicU64::new(0),
            count: AtomicU64::new(0),
            _pad: [0u8; 32],
            size_hint: AtomicUsize::new(0),
        }
    }

    pub fn with_seed(log_number: u64, seed: u64) -> Self {
        MemTable {
            list: Arc::new(SkipList::with_seed(seed)),
            log_number,
            max_seqno: AtomicU64::new(0),
            count: AtomicU64::new(0),
            _pad: [0u8; 32],
            size_hint: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub fn log_number(&self) -> u64 {
        self.log_number
    }

    #[inline]
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// 已写入的最大 seqno；空表为 0。
    #[inline]
    pub fn max_seqno(&self) -> u64 {
        self.max_seqno.load(Ordering::Relaxed)
    }

    /// 容量口径（M4 / DD-009）：Arena 已分配块容量之和。
    ///
    /// 与 `arena_used()` 的区别：这里含内部碎片与未用满的块尾，是**真实内存占用**，
    /// 用于和 `write_buffer` 比较。
    #[inline]
    pub fn approximate_size(&self) -> usize {
        self.list.arena_allocated()
    }

    #[inline]
    pub fn used_bytes(&self) -> usize {
        self.list.arena_used()
    }

    /// 容量粗提示（约 8KB 粒度）：仅供写路径水位判断，精确统计请用
    /// [`Self::approximate_size`]。
    #[inline]
    pub fn size_hint(&self) -> usize {
        self.size_hint.load(Ordering::Relaxed)
    }

    /// 写入方在分片锁内按需刷新容量提示（约 8KB 粒度）。
    ///
    /// 分片被多线程共享时，每次刷新都会让其它线程读它的缓存行失效；粒度从
    /// 2KB 放大到 8KB 把这种跨核校验次数降到 1/4，水位判断仍足够灵敏。
    #[inline]
    fn refresh_size_hint(&self) {
        const STEP: usize = 8 * 1024;
        let used = self.list.arena_allocated();
        if used >= self.size_hint.load(Ordering::Relaxed) + STEP {
            self.size_hint.store(used, Ordering::Relaxed);
        }
    }

    /// 写入一条 Put。
    ///
    /// # 前置条件
    /// 调用方持有 `write_mutex`（单写者）。
    pub fn put(
        &self,
        seqno: u64,
        user_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<Option<ValueRef>, MemError> {
        debug_assert!(payload != MemPayload::Tombstone, "put 不应写墓碑");
        self.insert(seqno, user_key, payload)
    }

    /// 写入一条墓碑（返回同 key 的最新旧版本 `ValueRef`，无则 `None`）。
    pub fn delete(
        &self,
        seqno: u64,
        user_key: &[u8],
    ) -> Result<Option<ValueRef>, MemError> {
        self.insert(seqno, user_key, MemPayload::Tombstone)
    }

    fn insert(
        &self,
        seqno: u64,
        user_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<Option<ValueRef>, MemError> {
        let kind = match payload {
            MemPayload::Tombstone => ValueKind::Deletion,
            _ => ValueKind::Value,
        };
        // 短 key（≤ 71 字节）用栈缓冲编码内部 key，避免每次写都在分片锁内
        // 堆分配一次 `Vec`；长 key 才回退堆缓冲。
        let mut stack = [0u8; 80];
        let need = crate::types::internal_key::ikey_len(user_key.len());
        let mut heap;
        let ikey: &[u8] = if need <= stack.len() {
            let n = crate::types::internal_key::encode_into_slice(
                &mut stack, user_key, seqno, kind,
            );
            &stack[..n]
        } else {
            heap = Vec::with_capacity(need);
            append_into(&mut heap, user_key, seqno, kind);
            &heap
        };
        // 分配失败：直接返回，**不更新 count/max_seqno**（否则统计与实际不一致）
        let old_ref = self.list.insert(ikey, payload)?;
        self.refresh_size_hint();

        self.count.fetch_add(1, Ordering::Relaxed);
        // max_seqno 用 fetch_max 语义（MSRV 1.75 无 fetch_max 时手写循环）。
        let mut cur = self.max_seqno.load(Ordering::Relaxed);
        while seqno > cur {
            match self.max_seqno.compare_exchange_weak(
                cur,
                seqno,
                // 纯统计字段（读侧宽松读），用 Relaxed 即可，省掉成功路径的屏障。
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        Ok(old_ref)
    }

    /// 快路径：写入已编码好的内部 key（编码放在分片锁外，缩短临界区）。
    ///
    /// 调用方插入成功后须调用 [`Self::note_written`] 更新条目计数与最大 seqno；
    /// 这两项是读侧近似统计，短暂滞后不影响正确性。
    pub fn put_encoded(
        &self,
        internal_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<Option<ValueRef>, MemError> {
        debug_assert!(payload != MemPayload::Tombstone, "put 不应写墓碑");
        let old = self.list.insert(internal_key, payload)?;
        self.refresh_size_hint();
        Ok(old)
    }

    /// 快路径：写入已编码好的墓碑内部 key。
    pub fn delete_encoded(&self, internal_key: &[u8]) -> Result<Option<ValueRef>, MemError> {
        let old = self.list.insert(internal_key, MemPayload::Tombstone)?;
        self.refresh_size_hint();
        Ok(old)
    }

    /// 快路径：**锁外**只读遍历定位插入点（不修改表，可并发调用）。
    #[inline]
    pub(crate) fn search_insert_pos(&self, internal_key: &[u8]) -> skiplist::InsertPos {
        self.list.search_insert_pos(internal_key)
    }

    /// 快路径：按锁外定位到的位置做乐观插入（调用方持分片锁）。
    ///
    /// `Done` 时已完成插入并刷新容量提示；`Retry` 表示位置已失效（如高度变化或
    /// 邻接关系被并发插入改动），调用方须在同一把锁内改用 [`Self::insert_encoded`]。
    #[inline]
    pub(crate) fn insert_encoded_at(
        &self,
        pos: &skiplist::InsertPos,
        internal_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<skiplist::InsertAtOutcome, MemError> {
        let out = self.list.insert_at(pos, internal_key, payload)?;
        if matches!(out, skiplist::InsertAtOutcome::Done(_)) {
            self.refresh_size_hint();
        }
        Ok(out)
    }

    /// 通用插入：写入已编码好的内部 key（乐观插入校验失败时的锁内回退）。
    pub(crate) fn insert_encoded(
        &self,
        internal_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<Option<ValueRef>, MemError> {
        let old = self.list.insert(internal_key, payload)?;
        self.refresh_size_hint();
        Ok(old)
    }

    /// 写入成功后更新条目计数与最大 seqno（快路径放在分片锁外做）。
    pub fn note_written(&self, seqno: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        // max_seqno 用 fetch_max 语义（MSRV 1.75 无 fetch_max 时手写循环）。
        let mut cur = self.max_seqno.load(Ordering::Relaxed);
        while seqno > cur {
            match self.max_seqno.compare_exchange_weak(
                cur,
                seqno,
                // 纯统计字段（读侧宽松读），用 Relaxed 即可，省掉成功路径的屏障。
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// 点查：返回该 user_key 的**最新**版本（可能墓碑）。
    pub fn get(&self, user_key: &[u8]) -> Option<Entry<'_>> {
        let e = self.list.seek_user_key_ge(user_key)?;
        if e.user_key() == user_key {
            Some(e)
        } else {
            None
        }
    }

    /// 点查（快照读，DD-130）：返回 `seqno <= read_seq` 的**最新**版本。
    ///
    /// 跳表里同 key 按 seqno 降序排列，因此找到第一条可见版本即可返回；
    /// 全部版本的 seqno 都大于 `read_seq`（快照早于该 key 的首次写入）时返回 `None`。
    pub fn get_at(&self, user_key: &[u8], read_seq: u64) -> Option<Entry<'_>> {
        for e in self.list.iter_user_key_from(user_key) {
            if e.user_key() != user_key {
                return None;
            }
            if e.seqno() <= read_seq {
                return Some(e);
            }
        }
        None
    }

    /// 从 `user_key` 起顺序迭代（含所有版本）。
    pub fn iter(&self) -> SkipIter<'_> {
        self.list.iter()
    }

    /// 从 `user_key` 起迭代。
    pub fn iter_from(&self, user_key: &[u8]) -> SkipIter<'_> {
        let probe = crate::types::internal_key::lookup_key(user_key);
        self.list.iter_from(&probe)
    }

    /// **自有**正向迭代器（F4）：从 `user_key` 起，持 `Arc` 不借用 `self`。
    ///
    /// `lo = None` 表示从最小 key 开始。`StreamIter` 用它作为 memtable 来源。
    pub fn owned_iter(&self, lo: Option<&[u8]>) -> OwnedSkipIter {
        let list = Arc::clone(&self.list);
        match lo {
            None => OwnedSkipIter::new(list),
            Some(k) => {
                let probe = crate::types::internal_key::lookup_key(k);
                OwnedSkipIter::from_internal_key(list, &probe)
            }
        }
    }

    /// 反向迭代：从 `< user_key` 的最后一条开始递减（M3）。
    pub fn iter_before(&self, user_key: &[u8]) -> SkipIterRev<'_> {
        let probe = crate::types::internal_key::lookup_key(user_key);
        self.list.iter_before(&probe)
    }

    /// 反向迭代：从最大 key 开始递减（M3）。
    pub fn iter_rev(&self) -> SkipIterRev<'_> {
        self.list.iter_rev()
    }

    /// 只返回每个 user_key 的**首版**（即最新版本）的迭代器。
    ///
    /// flush 用它把 memtable 压成 SST：SST 不含 seqno（DD-015），因此同一 user_key
    /// 只能保留一条 —— 保留最新那条，旧版本在 flush 时被丢弃（其 vLog 垃圾由 GC 回收）。
    pub fn iter_first_versions(&self) -> FirstVersionIter<'_> {
        FirstVersionIter {
            inner: self.list.iter(),
            last_user_key: Vec::new(),
            started: false,
        }
    }

    /// 底层 SkipList（读路径直接用它做 seek）。
    #[inline]
    pub fn skiplist(&self) -> &SkipList {
        &self.list
    }
}

/// 只产出每个 user_key 首版的迭代器（见 [`MemTable::iter_first_versions`]）。
pub struct FirstVersionIter<'a> {
    inner: SkipIter<'a>,
    last_user_key: Vec<u8>,
    started: bool,
}

impl<'a> Iterator for FirstVersionIter<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        for e in self.inner.by_ref() {
            let uk = e.user_key();
            if self.started && uk == self.last_user_key.as_slice() {
                continue; // 同一 user_key 的旧版本，跳过
            }
            self.last_user_key.clear();
            self.last_user_key.extend_from_slice(uk);
            self.started = true;
            return Some(e);
        }
        None
    }
}

/// 判断一条 memtable entry 的 user_key（供上层断言用）。
#[inline]
pub fn entry_user_key<'a>(e: &Entry<'a>) -> &'a [u8] {
    user_key_of(e.internal_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::value_ref::ValueRef;

    #[test]
    fn put_get_delete_roundtrip() {
        let m = MemTable::new(1);
        m.put(1, b"a", MemPayload::Inline(b"v1")).unwrap();
        m.put(2, b"b", MemPayload::Ref(ValueRef::vlog(3, 4096, 1024)))
            .unwrap();
        m.delete(3, b"a").unwrap();

        // 最新的 a 是墓碑
        let e = m.get(b"a").unwrap();
        assert!(e.is_deletion());
        assert_eq!(e.seqno(), 3);
        // b 仍是值
        let e = m.get(b"b").unwrap();
        assert_eq!(e.value_ref, ValueRef::vlog(3, 4096, 1024));
        // 不存在的 key
        assert!(m.get(b"zzz").is_none());
        assert_eq!(m.count(), 3);
        assert_eq!(m.max_seqno(), 3);
    }

    #[test]
    fn ordering_is_key_asc_seqno_desc() {
        let m = MemTable::new(1);
        m.put(1, b"k", MemPayload::Inline(b"old")).unwrap();
        m.put(3, b"k", MemPayload::Inline(b"new")).unwrap();
        m.put(2, b"k", MemPayload::Inline(b"mid")).unwrap();
        m.put(4, b"j", MemPayload::Inline(b"other")).unwrap();

        let seqs: Vec<u64> = m.iter().map(|e| e.seqno()).collect();
        assert_eq!(seqs, vec![4, 3, 2, 1], "j(4) 在 k 之前，k 内 seqno 降序");
        // get 返回最新
        assert_eq!(m.get(b"k").unwrap().seqno(), 3);
    }

    #[test]
    fn first_versions_iter_skips_old_versions() {
        let m = MemTable::new(1);
        for (seq, k, v) in [
            (1u64, "a", "a1"),
            (2, "a", "a2"),
            (3, "b", "b1"),
            (4, "b", "b2"),
            (5, "c", "c1"),
        ] {
            m.put(seq, k.as_bytes(), MemPayload::Inline(v.as_bytes()))
                .unwrap();
        }
        let got: Vec<(Vec<u8>, u64)> = m
            .iter_first_versions()
            .map(|e| (e.user_key().to_vec(), e.seqno()))
            .collect();
        assert_eq!(
            got,
            vec![(b"a".to_vec(), 2), (b"b".to_vec(), 4), (b"c".to_vec(), 5)],
            "每个 key 只保留最新版本"
        );
    }

    #[test]
    fn approximate_size_tracks_capacity() {
        let m = MemTable::new(1);
        let before = m.approximate_size();
        for i in 0..500u64 {
            m.put(
                i + 1,
                format!("key{i:06}").as_bytes(),
                MemPayload::Inline(b"value"),
            )
            .unwrap();
        }
        assert!(m.approximate_size() > before);
        assert!(m.used_bytes() <= m.approximate_size());
        assert!(m.approximate_size() >= 4 * 1024, "首块 4KB");
    }

    #[test]
    fn max_seqno_monotonic_even_if_written_out_of_order() {
        let m = MemTable::new(1);
        m.put(10, b"a", MemPayload::Inline(b"x")).unwrap();
        m.put(5, b"b", MemPayload::Inline(b"y")).unwrap();
        assert_eq!(m.max_seqno(), 10);
    }

    #[test]
    fn iter_from_starts_at_key() {
        let m = MemTable::new(1);
        for i in 0..5u64 {
            m.put(i + 1, format!("k{i}").as_bytes(), MemPayload::Inline(b"v"))
                .unwrap();
        }
        let keys: Vec<String> = m
            .iter_from(b"k2")
            .map(|e| String::from_utf8_lossy(e.user_key()).to_string())
            .collect();
        assert_eq!(keys, vec!["k2", "k3", "k4"]);
    }

    #[test]
    fn empty_memtable_behaviour() {
        let m = MemTable::new(7);
        assert!(m.is_empty());
        assert_eq!(m.count(), 0);
        assert_eq!(m.max_seqno(), 0);
        assert_eq!(m.log_number(), 7);
        assert!(m.get(b"x").is_none());
        assert_eq!(m.iter().count(), 0);
        assert_eq!(m.iter_first_versions().count(), 0);
    }
}
