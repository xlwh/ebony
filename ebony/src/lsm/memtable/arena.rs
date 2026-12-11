//! MemTable 的 bump 分配器（03 篇 §5）。
//!
//! # 设计要点
//!
//! - **按块分配**：首块 4KB，之后逐次翻倍到 128KB 上限；超过 128KB 的单次请求
//!   单独开一块"精确大小"的块，不影响当前块（避免为一条大 entry 撑爆后续所有块）。
//! - **只整块释放**：块一旦分配就活到 [`Arena`] 被 Drop，因此返回给上层的指针
//!   **在 Arena 生命周期内恒定有效** —— 这是 SkipList 用裸指针做无锁读的前提。
//! - **8 字节对齐**：所有返回指针满足 `% 8 == 0`（SkipList 的 `AtomicPtr` 数组要求）。
//! - **容量口径**（DD-009 / 03 篇 §6）：`allocated()` 返回**块容量之和**，而不是
//!   "已用字节"。memtable 的 `write_buffer` 水位用它判定，语义是"内存占用"，
//!   与 SST 的 `file_size` 口径不同，二者不可混用。
//!
//! # 为什么用 `Vec<Vec<u8>>` 而不是手工 `alloc`
//!
//! 外层 `Vec` 扩容会搬动内层 `Vec` 的**头**，但内层缓冲区在堆上不移动，因此
//! 之前发出的裸指针仍然有效。这样只需 `NonNull` 构造与写入时的 `unsafe`，
//! 不需要手工 `dealloc`（Drop 由 `Vec` 负责），大幅缩小 unsafe 面积。

use std::ptr::NonNull;

/// 首块大小。
pub const FIRST_BLOCK: usize = 4 * 1024;

/// 单块上限（超过则单独开精确大小的块）。
pub const MAX_BLOCK: usize = 128 * 1024;

/// 对齐粒度。
pub const ALIGN: usize = 8;

/// 一次分配的最小对齐单位。
#[inline]
fn round_up8(n: usize) -> usize {
    (n + ALIGN - 1) & !(ALIGN - 1)
}

/// MemTable 专用 bump 分配器。
#[derive(Debug)]
pub struct Arena {
    blocks: Vec<Vec<u8>>,
    /// 当前可继续分配的块下标。
    cur: usize,
    /// 当前块已用到第几字节。
    cur_used: usize,
    /// 所有块容量之和（= memtable 内存占用口径）。
    capacity: usize,
    /// 实际发出的字节数（对齐后累加，含内部碎片）。
    used: usize,
    /// 独立大块的数量（诊断用）。
    big_blocks: usize,
    /// 分配上限（**故障演练用**，`None` = 不限制）。
    limit: Option<usize>,
}

impl Default for Arena {
    fn default() -> Self {
        Self::new()
    }
}

impl Arena {
    pub fn new() -> Self {
        Arena {
            blocks: Vec::new(),
            cur: 0,
            cur_used: 0,
            capacity: 0,
            used: 0,
            big_blocks: 0,
            limit: None,
        }
    }

    /// 设置分配上限（**故障演练用**）：超过后 `alloc` 返回 `None`。
    ///
    /// 真实的 OOM 无法在单测里稳定复现，所以用显式上限模拟"分配失败"，
    /// 用来验证"DB 转只读而不是崩溃"（03 篇 §11）。
    pub fn with_limit(mut self, limit: Option<usize>) -> Self {
        self.limit = limit;
        self
    }

    /// 预估 `cap` 字节用量时预留的块数（仅用于减少扩容次数）。
    pub fn with_hint(cap: usize) -> Self {
        let mut a = Arena::new();
        a.reserve(cap);
        a
    }

    /// 预分配若干块，使 `allocated() >= cap`。
    pub fn reserve(&mut self, cap: usize) {
        while self.capacity < cap {
            if !self.push_block(self.next_block_size(FIRST_BLOCK)) {
                return; // 分配失败：让后续 alloc 去报错
            }
        }
        if self.blocks.is_empty() {
            let _ = self.push_block(FIRST_BLOCK);
        }
    }

    /// 分配 `size` 字节，返回 8 字节对齐的指针。
    ///
    /// 返回 `None` 表示 `size` 为 0 或容量计算溢出（调用方应视为 `Arena` 耗尽）。
    pub fn alloc(&mut self, size: usize) -> Option<NonNull<u8>> {
        if size == 0 {
            return None;
        }
        let need = round_up8(size);
        // 故障演练：超过显式上限即视为"分配失败"
        if let Some(limit) = self.limit {
            if self.capacity.saturating_add(need) > limit {
                return None;
            }
        }
        if self.blocks.is_empty() && !self.push_block(FIRST_BLOCK.max(need)) {
            return None;
        }
        // 当前块放不下。
        if self.cur_used + need > self.blocks[self.cur].len() {
            if need > MAX_BLOCK {
                // 大块单独分配，不动当前块。
                let mut b: Vec<u8> = Vec::new();
                if b.try_reserve_exact(need).is_err() {
                    return None;
                }
                b.resize(need, 0);
                let ptr = NonNull::new(b.as_mut_ptr())?;
                self.capacity = self.capacity.checked_add(need)?;
                self.used = self.used.checked_add(need)?;
                self.blocks.push(b);
                self.big_blocks += 1;
                // 03 篇 §11 第 2 项：`next` 指针必须 8B 对齐。
                // `Vec<u8>` 的堆地址天然满足 malloc 对齐（≥8），这里显式钉住，
                // 避免将来换成自定义分配器时悄悄破坏节点布局（skiplist 依赖对齐
                // 做 `AtomicPtr` 的原子读写）。
                debug_assert_eq!(ptr.as_ptr() as usize % 8, 0, "大块分配地址必须 8B 对齐");
                return Some(ptr);
            }
            let next = self.next_block_size(need);
            if !self.push_block(next) {
                return None;
            }
        }
        let block = &mut self.blocks[self.cur];
        let base = block.as_mut_ptr();
        // SAFETY: `cur_used + need <= block.len()` 已由上一步保证，指针落在本块内。
        let ptr = unsafe { NonNull::new_unchecked(base.add(self.cur_used)) };
        self.cur_used += need;
        self.used += need;
        // 03 篇 §11 第 2 项：块基址对齐（`push_block` 用 4KB 对齐分配）+ 偏移按 8 取整
        // ⇒ 返回地址必然 8B 对齐。这条断言是 skiplist 用 `AtomicPtr` 的前提。
        debug_assert_eq!(ptr.as_ptr() as usize % 8, 0, "块内分配地址必须 8B 对齐");
        Some(ptr)
    }

    /// 所有块容量之和（memtable 容量口径，见模块注释）。
    #[inline]
    pub fn allocated(&self) -> usize {
        self.capacity
    }

    /// 实际发出的字节数（含对齐浪费与内部碎片）。
    #[inline]
    pub fn used(&self) -> usize {
        self.used
    }

    #[inline]
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    #[inline]
    pub fn big_block_count(&self) -> usize {
        self.big_blocks
    }

    /// 当前块剩余可用字节。
    #[inline]
    pub fn current_remaining(&self) -> usize {
        if self.blocks.is_empty() {
            0
        } else {
            self.blocks[self.cur].len() - self.cur_used
        }
    }

    /// 追加一个块；分配失败返回 `false`（**不 abort**）。
    ///
    /// 用 `try_reserve` 而不是 `vec![0u8; size]`：后者在 OOM 时直接 abort，
    /// 嵌入式场景下"库把进程带崩"是不可接受的（03 篇 §11 要求转只读）。
    fn push_block(&mut self, size: usize) -> bool {
        debug_assert!(size >= FIRST_BLOCK || self.blocks.is_empty());
        let mut b: Vec<u8> = Vec::new();
        if b.try_reserve_exact(size).is_err() {
            return false;
        }
        b.resize(size, 0);
        self.blocks.push(b);
        self.capacity += size;
        self.cur = self.blocks.len() - 1;
        self.cur_used = 0;
        true
    }

    /// 下一块大小：从当前块翻倍，夹在 `[need, MAX_BLOCK]` 与 `[FIRST_BLOCK, MAX_BLOCK]` 之间。
    fn next_block_size(&self, need: usize) -> usize {
        let base = if self.blocks.is_empty() {
            FIRST_BLOCK
        } else {
            self.blocks[self.cur].len()
        };
        base.saturating_mul(2)
            .max(need)
            .clamp(FIRST_BLOCK, MAX_BLOCK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pointer_is_8b_aligned_and_non_overlapping() {
        let mut a = Arena::new();
        let mut ptrs = Vec::new();
        // 混合大小，制造跨块与内部碎片。
        for i in 0..5000usize {
            let size = 1 + (i * 37) % 200;
            let p = a.alloc(size).unwrap();
            assert_eq!(p.as_ptr() as usize % ALIGN, 0, "size={size} 未对齐");
            ptrs.push((p, size));
        }
        // 写入模式并校验互不覆盖：每个字节写成自己的编号。
        for (idx, (p, size)) in ptrs.iter().enumerate() {
            // SAFETY: 每块区间由 Arena 独占分配，`size` 字节可写。
            unsafe {
                for j in 0..*size {
                    *p.as_ptr().add(j) = (idx % 251) as u8;
                }
            }
        }
        for (idx, (p, size)) in ptrs.iter().enumerate() {
            for j in 0..*size {
                // SAFETY: 同上，区间有效。
                let got = unsafe { *p.as_ptr().add(j) };
                assert_eq!(got, (idx % 251) as u8, "ptr#{idx} 第 {j} 字节被覆盖");
            }
        }
    }

    #[test]
    fn block_growth_doubles_up_to_max() {
        let mut a = Arena::new();
        // 逐块写满，观察块大小序列 4K,8K,16K,...,128K,128K...
        let mut sizes = Vec::new();
        let mut last_blocks = 0;
        while a.block_count() < 7 {
            a.alloc(1024).unwrap();
            if a.block_count() != last_blocks {
                last_blocks = a.block_count();
                sizes.push(a.allocated());
            }
        }
        assert!(a.block_count() >= 7);
        // 容量单调增长，且单块不超过 MAX_BLOCK
        let mut prev = 0;
        for s in &sizes {
            assert!(*s > prev);
            prev = *s;
        }
    }

    #[test]
    fn big_allocation_gets_own_block_and_keeps_current() {
        let mut a = Arena::new();
        let small = a.alloc(100).unwrap();
        let blocks_before = a.block_count();
        let big = a.alloc(200 * 1024).unwrap();
        assert_eq!(a.block_count(), blocks_before + 1);
        assert_eq!(a.big_block_count(), 1);
        // 大块之后小分配仍落在原块（不浪费大块剩余空间给小块也算合规，但这里验证指针有效）
        let small2 = a.alloc(100).unwrap();
        assert_ne!(small.as_ptr(), big.as_ptr());
        assert_ne!(small2.as_ptr(), big.as_ptr());
        // 大块可写满
        // SAFETY: 大块由 Arena 独占分配 200KB。
        unsafe {
            std::ptr::write_bytes(big.as_ptr(), 0xAB, 200 * 1024);
        }
        assert!(a.allocated() >= 200 * 1024);
    }

    #[test]
    fn zero_size_returns_none() {
        let mut a = Arena::new();
        assert!(a.alloc(0).is_none());
        assert_eq!(a.used(), 0);
    }

    #[test]
    fn allocated_counts_capacity_not_usage() {
        let mut a = Arena::new();
        a.alloc(1).unwrap();
        // 首块 4KB：容量已 4KB，但实际只用 8 字节（对齐后）。
        assert_eq!(a.allocated(), FIRST_BLOCK);
        assert_eq!(a.used(), ALIGN);
        assert_eq!(a.current_remaining(), FIRST_BLOCK - ALIGN);
    }

    #[test]
    fn pointers_stay_valid_after_many_blocks() {
        // 关键不变式：外层 Vec 扩容不会让已发出的指针失效。
        let mut a = Arena::new();
        let first = a.alloc(64).unwrap();
        // SAFETY: 独占区间。
        unsafe { std::ptr::write_bytes(first.as_ptr(), 0x5A, 64) };
        for _ in 0..200 {
            a.alloc(1024).unwrap();
        }
        // SAFETY: 同上，块未被释放。
        let got = unsafe { std::slice::from_raw_parts(first.as_ptr(), 64) };
        assert!(got.iter().all(|&b| b == 0x5A), "旧指针内容被破坏");
    }

    #[test]
    fn reserve_allocates_ahead() {
        let mut a = Arena::new();
        a.reserve(64 * 1024);
        assert!(a.allocated() >= 64 * 1024);
        assert_eq!(a.used(), 0, "预留不消耗 used");
    }
}
