//! 4KB 对齐缓冲池（08 篇 §5）。
//!
//! O_DIRECT 要求缓冲区地址、偏移、长度都按逻辑块（4KB）对齐。本模块提供：
//!
//! - [`AlignedBuf`]：**保证 `as_ptr() % 4096 == 0`** 的缓冲区；
//! - [`AlignedBufPool`]：按 6 个尺寸档位（4KB/16KB/64KB/256KB/1MB/4MB）复用底层
//!   `Vec<u8>`，每档上限 256 块，Drop 自动归还。
//!
//! # 实现选择
//!
//! 不用 `std::alloc::alloc` 手工分配（需要 unsafe + 手工 Drop），而是**多分配
//! `ALIGN` 字节再取对齐起点**：浪费 ≤4KB/块，但全程 safe，且对齐保证由
//! [`AlignedBuf::is_aligned`] 在测试里逐块校验。
//!
//! # 为什么"复用整块 Vec"而不是"复用对齐指针"
//!
//! 归还时把 `Vec` 放回桶里，下次 `get` 用同一块内存重新算对齐偏移即可。
//! 块大小只增不减（桶里放的是最大用过的那块），因此不会出现"归还的小块被当大块用"。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 对齐粒度。
pub const ALIGN: usize = 4096;

/// 尺寸档位（字节）。
const CLASSES: [usize; 6] = [
    4096,
    16 * 1024,
    64 * 1024,
    256 * 1024,
    1024 * 1024,
    4 * 1024 * 1024,
];

/// 每档最多缓存的块数。
const MAX_PER_CLASS: usize = 256;

/// 池的统计信息（10 篇指标 `ebony_bufpool_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolStats {
    /// 命中（从桶里取到可复用块）次数。
    pub hits: u64,
    /// 未命中（新分配）次数。
    pub misses: u64,
    /// 当前缓存的块数。
    pub cached: u64,
    /// 因桶满而丢弃的归还次数。
    pub dropped: u64,
}

/// 对齐缓冲池。用 `Arc` 共享，[`AlignedBuf`] 借此自动归还。
#[derive(Debug)]
pub struct AlignedBufPool {
    free: [Mutex<Vec<Vec<u8>>>; CLASSES.len()],
    hits: AtomicU64,
    misses: AtomicU64,
    dropped: AtomicU64,
    max_per_class: usize,
}

impl Default for AlignedBufPool {
    fn default() -> Self {
        Self::new()
    }
}

impl AlignedBufPool {
    pub fn new() -> Self {
        Self::with_capacity_per_class(MAX_PER_CLASS)
    }

    pub fn with_capacity_per_class(max_per_class: usize) -> Self {
        AlignedBufPool {
            free: std::array::from_fn(|_| Mutex::new(Vec::new())),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            max_per_class,
        }
    }

    /// 取一块至少 `len` 字节、4KB 对齐的缓冲区。
    pub fn get(self: &Arc<Self>, len: usize) -> AlignedBuf {
        let class = class_for(len);
        let mut raw = match class {
            Some(c) => {
                // LOCK-ORDER: L1 buf-pool
                let mut bucket = self.free[c].lock().expect("buf_pool 桶锁中毒");
                match bucket.pop() {
                    Some(buf) if buf.len() >= CLASSES[c] + ALIGN => {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        buf
                    }
                    _ => {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        vec![0u8; CLASSES[c] + ALIGN]
                    }
                }
            }
            None => {
                // 超过最大档位：不池化，按需分配（多留 ALIGN 保证能对齐）。
                self.misses.fetch_add(1, Ordering::Relaxed);
                vec![0u8; len + ALIGN]
            }
        };
        let offset = align_offset(raw.as_ptr());
        // 调用方可能复用同一块写脏数据：清零保证语义与"新分配"一致。
        raw[offset..offset + len].fill(0);
        AlignedBuf {
            raw,
            offset,
            len,
            class,
            pool: Some(Arc::clone(self)),
        }
    }

    /// 当前统计。
    pub fn stats(&self) -> PoolStats {
        let cached = self
            .free
            .iter()
            // LOCK-ORDER: L1 buf-pool
            .map(|b| b.lock().expect("buf_pool 桶锁中毒").len() as u64)
            .sum();
        PoolStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            cached,
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

/// 计算需要多大偏移才能让 `ptr + offset` 落在 4KB 边界。
#[inline]
fn align_offset(ptr: *const u8) -> usize {
    let addr = ptr as usize;
    (ALIGN - (addr % ALIGN)) % ALIGN
}

/// 找到能容纳 `len` 的最小档位；超过最大档返回 `None`。
#[inline]
fn class_for(len: usize) -> Option<usize> {
    CLASSES.iter().position(|&c| c >= len)
}

/// 一块 4KB 对齐的缓冲区。Drop 时自动归还到池。
#[derive(Debug)]
pub struct AlignedBuf {
    raw: Vec<u8>,
    offset: usize,
    len: usize,
    class: Option<usize>,
    pool: Option<Arc<AlignedBufPool>>,
}

impl AlignedBuf {
    /// 分配一块**不池化**的对齐缓冲（池不可用时用）。
    pub fn alloc(len: usize) -> Self {
        let raw = vec![0u8; len + ALIGN];
        let offset = align_offset(raw.as_ptr());
        AlignedBuf {
            raw,
            offset,
            len,
            class: None,
            pool: None,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 是否真的 4KB 对齐（测试与 debug 断言用）。
    #[inline]
    pub fn is_aligned(&self) -> bool {
        self.as_slice().as_ptr() as usize % ALIGN == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.raw[self.offset..self.offset + self.len]
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.raw[self.offset..self.offset + self.len]
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let (Some(class), Some(pool)) = (self.class, self.pool.take()) else {
            return;
        };
        // LOCK-ORDER: L1 buf-pool
        let mut bucket = match pool.free[class].lock() {
            Ok(b) => b,
            Err(_) => return, // 锁中毒：放弃归还，内存交给分配器
        };
        if bucket.len() >= pool.max_per_class {
            pool.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        bucket.push(std::mem::take(&mut self.raw));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_4k_aligned() {
        let pool = Arc::new(AlignedBufPool::new());
        for len in [
            0usize,
            1,
            4095,
            4096,
            4097,
            16 * 1024,
            100_000,
            5 * 1024 * 1024,
        ] {
            let buf = pool.get(len);
            assert!(buf.is_aligned(), "len={len} 未对齐");
            assert_eq!(buf.len(), len);
        }
    }

    #[test]
    fn class_selection() {
        assert_eq!(class_for(0), Some(0));
        assert_eq!(class_for(1), Some(0));
        assert_eq!(class_for(4096), Some(0));
        assert_eq!(class_for(4097), Some(1));
        assert_eq!(class_for(4 * 1024 * 1024), Some(5));
        assert_eq!(class_for(4 * 1024 * 1024 + 1), None);
    }

    #[test]
    fn reuse_after_drop() {
        let pool = Arc::new(AlignedBufPool::new());
        {
            let mut b = pool.get(8192);
            b.as_mut_slice()[0] = 1;
        }
        let s1 = pool.stats();
        assert_eq!(s1.misses, 1);
        assert_eq!(s1.cached, 1);
        let b = pool.get(8192);
        let s2 = pool.stats();
        assert_eq!(s2.hits, 1, "第二次应命中复用");
        assert_eq!(s2.cached, 0);
        assert_eq!(b.as_slice()[0], 0, "复用块必须清零");
    }

    #[test]
    fn buffers_do_not_share_memory() {
        let pool = Arc::new(AlignedBufPool::new());
        let mut a = pool.get(4096);
        let mut b = pool.get(4096);
        a.as_mut_slice().fill(0xAA);
        b.as_mut_slice().fill(0xBB);
        assert!(a.as_slice().iter().all(|&x| x == 0xAA));
        assert!(b.as_slice().iter().all(|&x| x == 0xBB));
    }

    #[test]
    fn oversized_is_not_pooled() {
        let pool = Arc::new(AlignedBufPool::new());
        let len = 8 * 1024 * 1024;
        {
            let b = pool.get(len);
            assert!(b.is_aligned());
            assert_eq!(b.len(), len);
        }
        let s = pool.stats();
        assert_eq!(s.cached, 0, "超过最大档位的块不归还");
        assert_eq!(s.misses, 1);
    }

    #[test]
    fn bucket_capacity_is_bounded() {
        let pool = Arc::new(AlignedBufPool::with_capacity_per_class(2));
        let bufs: Vec<_> = (0..5).map(|_| pool.get(4096)).collect();
        drop(bufs);
        let s = pool.stats();
        assert_eq!(s.cached, 2);
        assert_eq!(s.dropped, 3);
    }

    #[test]
    fn unpooled_alloc_is_aligned() {
        let b = AlignedBuf::alloc(1000);
        assert!(b.is_aligned());
        assert_eq!(b.len(), 1000);
    }

    #[test]
    fn concurrent_get_put() {
        use std::thread;
        let pool = Arc::new(AlignedBufPool::new());
        let mut handles = Vec::new();
        for t in 0..4u8 {
            let pool = Arc::clone(&pool);
            handles.push(thread::spawn(move || {
                for _ in 0..100 {
                    let mut b = pool.get(4096);
                    assert!(b.is_aligned());
                    b.as_mut_slice()[0] = t;
                    assert_eq!(b.as_slice()[0], t);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let s = pool.stats();
        assert_eq!(s.hits + s.misses, 400);
    }
}
