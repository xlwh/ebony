//! 可变高度无锁读 SkipList（03 篇 §3/§4）。
//!
//! # 节点布局（与 03 篇 §3 逐字节一致）
//!
//! ```text
//! offset 0          : height u8 | flags u8 | pad 6B              (8B)
//! offset 8          : next[0..height]  AtomicPtr<u8>             (8B × height)
//! offset 8+8h       : key_len u16 | value_kind u8 | value_len u32 | pad 3B  (16B)
//! offset 24+8h      : internal_key bytes                         (klen)
//! offset 24+8h+klen : payload（16B ValueRef 或 inline 字节）      (value_len)
//! ```
//!
//! # 并发协议（03 篇 §4）
//!
//! - **单写多读**：写者由上层锁串行化（慢路径 `write_mutex`、快路径分片锁）；本类型
//!   因此用 `&self` + 内部 `UnsafeCell` 暴露 `insert` / `insert_at`，并在文档里写死
//!   "调用方必须保证同一时刻只有一个写者"。
//! - **乐观插入**：快路径允许在锁外只读遍历（`search_insert_pos`，与读路径同样只经
//!   `AtomicPtr` Acquire），锁内用 `insert_at` 逐层校验邻接关系后再挂链；校验失败
//!   返回 `Retry`，由调用方在锁内回退完整搜索。节点只增不删、指针只前进 ⇒ 无 ABA。
//! - **发布序**：新节点先把自身字段写全，再自底向上 `Release` 挂到前驱的 `next[level]`；
//!   读者用 `Acquire` 读 `next`。因此读者一旦看到节点，其字段必然可见（不会读到半个节点）。
//! - **不删除节点**：memtable 只增不删，删除是写入墓碑；因此没有内存回收问题。
//!
//! # 不安全边界
//!
//! 本模块的 `unsafe` 只用于三件事：从 Arena 的裸内存读写节点字段、把 `next` 槽
//! 当作 `AtomicPtr` 访问、以及在"单写者"契约下取得 `&mut Inner`。全部集中在本文件，
//! 上层看不到裸指针。

use super::arena::Arena;
use crate::types::internal_key::{
    cmp_lookup_probe, compare, user_key_of, ValueKind, INTERNAL_TAG_SIZE,
};
use crate::types::value_ref::{ValueRef, VALUE_REF_SIZE};
use std::cell::UnsafeCell;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;

/// memtable 写入失败的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemError {
    /// Arena 分配失败（内存耗尽）。调用方应把库转为只读，而不是崩溃。
    AllocFailed,
}

impl std::fmt::Display for MemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MemError::AllocFailed => f.write_str("memtable 分配失败（内存耗尽）"),
        }
    }
}

impl std::error::Error for MemError {}

/// 最大层数（03 篇 §4：`MAX_HEIGHT = 12`）。
pub const MAX_HEIGHT: usize = 12;

/// 分支因子：`p = 1/4`。
const BRANCHING: u32 = 4;

const NODE_HEADER: usize = 8;
const META_SIZE: usize = 16;
/// 空指针常量。
const NULL: *mut u8 = ptr::null_mut();

/// 节点 flags bit0：payload 是 16B `ValueRef`（否则是 inline 字节）。
///
/// 没有这个标记时，"16 字节的 inline value"与"16 字节的 ValueRef"无法区分 ——
/// 这是 03 篇 §3 布局没写明、实现必须补上的一个 bit。
const FLAG_HAS_REF: u8 = 0b0000_0001;

/// 节点 flags bit1：payload 是"带 TTL 的内联值"，即 `[expire_ms:u64][value]`
/// （DD-095）。只有这种节点的 `ValueRef` 是 `RefKind::ExpireInline`。
const FLAG_TTL: u8 = 0b0000_0010;

/// 节点元数据里 `value_kind` 的偏移（相对 meta 起点）。
const META_KIND_OFF: usize = 2;
/// 节点元数据里 `value_len` 的偏移（相对 meta 起点）。
const META_VLEN_OFF: usize = 4;

#[inline]
fn next_off(level: usize) -> usize {
    NODE_HEADER + level * 8
}

#[inline]
fn meta_off(h: usize) -> usize {
    NODE_HEADER + h * 8
}

#[inline]
fn key_off(h: usize) -> usize {
    meta_off(h) + META_SIZE
}

// ---------------------------------------------------------------------------
// 裸节点访问（全部 unsafe，集中在此）
// ---------------------------------------------------------------------------

#[inline]
/// 读节点高度（首字节）。
///
/// # Safety
///
/// `p` 必须来自 [`Arena::alloc_node`] 且**仍存活**（arena 不做单节点回收，
/// 所以"存活"等价于"arena 未 drop"）。
unsafe fn n_height(p: *mut u8) -> usize {
    // SAFETY: `p` 是 `alloc_node` 返回的节点首地址，节点第 0 字节就是 height，
    // 由 `alloc_node` 在发布前写入（值域 1..=MAX_HEIGHT）；arena 只整块释放，
    // 所以该字节在节点存活期内一直可读。
    unsafe { *p as usize }
}

#[inline]
/// 读第 `level` 层的 `next` 指针（Acquire）。
///
/// # Safety
///
/// 同 [`n_height`]，且 `level < n_height(p)`；该槽位必须是按 [`next_off`]
/// 布局的 `AtomicPtr<u8>`。
unsafe fn n_load_next(p: *mut u8, level: usize) -> *mut u8 {
    // SAFETY: 节点布局把 `next[level]` 放在 `NODE_HEADER + level*8`，调用方已保证
    // `level < n_height(p)` ⇒ 该槽位落在本次分配内；偏移是 8 的倍数且 arena 返回 8B
    // 对齐地址，因此槽位本身也 8B 对齐，可以按 `AtomicPtr<u8>` 解释。
    let slot = unsafe { p.add(next_off(level)) } as *const AtomicPtr<u8>;
    // SAFETY: `slot` 指向节点内已初始化的 `AtomicPtr` 槽（`alloc_node` 逐个写过），
    // 节点在 arena 存活期内不回收，故引用有效；Acquire 与写者的 Release 配对。
    unsafe { (*slot).load(Ordering::Acquire) }
}

#[inline]
/// 写第 `level` 层的 `next` 指针（Release）。
///
/// # Safety
///
/// 同 [`n_load_next`]；调用方必须持有**单写者**身份（见 [`SkipList`] 的并发契约），
/// 否则 `Release` 无法与读者的 `Acquire` 配对。
unsafe fn n_store_next(p: *mut u8, level: usize, v: *mut u8) {
    // SAFETY: 槽位有效性同 `n_load_next`：`level < n_height(p)`、在分配内且 8B 对齐。
    let slot = unsafe { p.add(next_off(level)) } as *mut AtomicPtr<u8>;
    // SAFETY: `slot` 是节点内已初始化且独占写者访问的 `AtomicPtr` 槽（单写者由上层锁
    // 保证：慢路径 `write_mutex`、快路径分片锁）；Release 把已写全字段的新节点发布
    // 给读者的 Acquire。
    unsafe { (*slot).store(v, Ordering::Release) }
}

/// 向 CPU 发出预取提示：把节点首行（含 `height`/`next[]` 指针）拉进缓存。
///
/// 仅用于压低缓存缺失延迟：空指针直接跳过；非 x86_64 平台退化为无操作。
#[inline]
fn prefetch_node(p: *mut u8) {
    #[cfg(target_arch = "x86_64")]
    if !p.is_null() {
        // SAFETY: `_mm_prefetch` 只是预取提示，不读写内存也不产生异常；
        // 空指针已在外部排除。
        unsafe {
            std::arch::x86_64::_mm_prefetch(
                p as *const i8,
                std::arch::x86_64::_MM_HINT_T0,
            );
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// 并发预取节点 `x` 在所有更低层（`0..level`）的首跳候选节点。
///
/// 这些指针与 `x.next[level]` 同在 `x` 的节点内存里（已在缓存），读出来几乎免费；
/// 一次性把各层候选的缓存缺失并发发出，搜索便从"逐层串行缺失"变成"并行取回后
/// 逐层命中"。下降过程中 `x` 不变时这些候选仍然正确；`x` 前进时由调用方重新发。
#[inline]
fn prefetch_lower(x: *mut u8, level: usize) {
    let mut lv = 0;
    while lv < level {
        // SAFETY: `x` 是已发布节点或 head，且 `lv < level < searched_height <= MAX_HEIGHT`，
        // 所以 `x.next[lv]` 槽位有效。
        let p = unsafe { n_load_next(x, lv) };
        prefetch_node(p);
        lv += 1;
    }
}

#[inline]
/// 写第 `level` 层的 `next` 指针（Relaxed，仅用于**尚未发布**的节点）。
///
/// # Safety
///
/// 同 [`n_store_next`]，额外要求：该节点还没被任何读者看见（否则 Relaxed 会让
/// 读者看到未初始化的后继）。
unsafe fn n_store_next_relaxed(p: *mut u8, level: usize, v: *mut u8) {
    // SAFETY: 槽位有效性同 `n_load_next`：`level < n_height(p)`、在分配内且 8B 对齐。
    let slot = unsafe { p.add(next_off(level)) } as *mut AtomicPtr<u8>;
    // SAFETY: `slot` 是节点内已初始化的 `AtomicPtr` 槽；调用方保证该节点尚未发布
    // （没有读者能看见），因此 Relaxed 的弱序不会让任何人读到未初始化的后继。
    unsafe { (*slot).store(v, Ordering::Relaxed) }
}

#[inline]
/// 借出节点的 user key 切片。
///
/// # Safety
///
/// 同 [`n_height`]。返回的切片生命周期被标成 `'a`，实际绑定到 arena：
/// 调用方**不得**在 arena 释放后继续使用。
unsafe fn n_key<'a>(p: *mut u8) -> &'a [u8] {
    // SAFETY: `p` 是存活节点首地址（同 `n_height` 的前置条件）。
    let h = unsafe { n_height(p) };
    // SAFETY: `h` ∈ 1..=MAX_HEIGHT，meta 区（16B：klen/kind/vlen/pad）由 `alloc_node`
    // 写在 `NODE_HEADER + 8h` 处，仍在本次分配内；读 u8 无对齐要求。
    let meta = unsafe { p.add(meta_off(h)) };
    // SAFETY: klen 由 `alloc_node` 以小端 u16 写在 meta[0..2]，两字节都在同一 meta 记录内。
    let klen = unsafe { u16::from_le_bytes([*meta, *meta.add(1)]) } as usize;
    // SAFETY: key 起点 `24 + 8h` 在分配内；分配时 `size = key_off(h) + klen + payload`，
    // 保证 `[key_off(h), key_off(h)+klen)` 恰好是写满的 key 字节。
    let start = unsafe { p.add(key_off(h)) };
    // SAFETY: `start` 指向分配内 `klen` 个已初始化的 key 字节（alloc_node 的
    // copy_nonoverlapping 写入）；节点生命周期等同 arena，故切片在 `'a` 内有效。
    unsafe { std::slice::from_raw_parts(start, klen) }
}

#[inline]
/// 读节点的 value 形态。
///
/// # Safety
///
/// 同 [`n_height`]。
unsafe fn n_kind(p: *mut u8) -> ValueKind {
    // SAFETY: `p` 是存活节点首地址（同 `n_height` 的前置条件）。
    let h = unsafe { n_height(p) };
    // SAFETY: meta 区落在本次分配内（同 `n_key` 的推导）。
    let meta = unsafe { p.add(meta_off(h)) };
    // SAFETY: kind 字节由 `alloc_node` 写在 `meta + META_KIND_OFF`（= +2），
    // 未越出 16B 的 meta 记录。
    let b = unsafe { *meta.add(META_KIND_OFF) };
    ValueKind::from_u8(b).unwrap_or(ValueKind::Value)
}

#[inline]
/// 节点是否带 `ValueRef`。
///
/// # Safety
///
/// 同 [`n_height`]。
unsafe fn n_has_ref(p: *mut u8) -> bool {
    // SAFETY: flags 是节点第 1 字节，属 `alloc_node` 一次写满的 8B 头部；`p` 存活。
    unsafe { (*p.add(1)) & FLAG_HAS_REF != 0 }
}

#[inline]
/// 节点是否是"带 TTL 的内联值"（payload 前 8B 是 `expire_ms`）。
///
/// # Safety
///
/// 同 [`n_height`]。
unsafe fn n_is_ttl(p: *mut u8) -> bool {
    // SAFETY: 同 `n_has_ref`：读的是节点第 1 字节（flags），该字节已初始化且 `p` 存活。
    unsafe { (*p.add(1)) & FLAG_TTL != 0 }
}

#[inline]
/// 读 inline value 长度。
///
/// # Safety
///
/// 同 [`n_height`]。
unsafe fn n_value_len(p: *mut u8) -> usize {
    // SAFETY: `p` 是存活节点首地址（同 `n_height` 的前置条件）。
    let h = unsafe { n_height(p) };
    // SAFETY: meta 区落在本次分配内（同 `n_key` 的推导）。
    let meta = unsafe { p.add(meta_off(h)) };
    let mut raw = [0u8; 4];
    for (i, b) in raw.iter_mut().enumerate() {
        // SAFETY: vlen 的 4 字节写在 `meta + META_VLEN_OFF .. + 4`，全部落在 16B 的
        // meta 记录内（META_VLEN_OFF = 4），未越出分配。
        *b = unsafe { *meta.add(META_VLEN_OFF + i) };
    }
    u32::from_le_bytes(raw) as usize
}

#[inline]
/// 借出节点的 inline value 切片。
///
/// # Safety
///
/// 同 [`n_key`]。
unsafe fn n_payload<'a>(p: *mut u8) -> &'a [u8] {
    // SAFETY: `p` 是存活节点首地址（同 `n_height` 的前置条件）。
    let h = unsafe { n_height(p) };
    // SAFETY: 同 `n_key`：切片的起点与长度都来自该节点的已初始化内存，这里只取其长度。
    let klen = unsafe { n_key(p) }.len();
    // SAFETY: vlen 由 `alloc_node` 写入，等于当次写入的 payload 字节数。
    let vlen = unsafe { n_value_len(p) };
    // SAFETY: 分配时 `size = key_off(h) + klen + vlen`，故 key 末尾再走 vlen 仍不越界。
    let start = unsafe { p.add(key_off(h) + klen) };
    // SAFETY: payload 的 vlen 字节在分配时已初始化（vlen = 0 时长度为 0 的切片也合法）；
    // 节点随 arena 存活，故切片在 `'a` 内有效。
    unsafe { std::slice::from_raw_parts(start, vlen) }
}

// ---------------------------------------------------------------------------
// 写入载荷
// ---------------------------------------------------------------------------

/// 写入 memtable 的值形态。
///
/// 用枚举而不是 `&[u8]`，是为了让"引用 / 内联 / 墓碑"在类型层面就分开，
/// 从而把 `flags` 的 bit0 写对（见 [`FLAG_HAS_REF`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemPayload<'a> {
    /// 值在 vLog，payload 为 16B 引用。
    Ref(ValueRef),
    /// 值内联，payload 为原始字节。
    Inline(&'a [u8]),
    /// 带 TTL 的内联值（DD-095）：落盘/落 memtable 时写成
    /// `[expire_ms:u64][value]`，引用 kind 为 `ExpireInline`。
    InlineTtl { expire_ms: u64, value: &'a [u8] },
    /// 墓碑，无 payload。
    Tombstone,
}

impl MemPayload<'_> {
    #[inline]
    fn kind(&self) -> ValueKind {
        match self {
            MemPayload::Tombstone => ValueKind::Deletion,
            _ => ValueKind::Value,
        }
    }
}

// ---------------------------------------------------------------------------
// 迭代项
// ---------------------------------------------------------------------------

/// 迭代/查询返回的一条记录（借用 SkipList 内部内存）。
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub internal_key: &'a [u8],
    pub kind: ValueKind,
    /// 值引用：inline 时 `inline` 为 `Some`。
    pub value_ref: ValueRef,
    pub inline: Option<&'a [u8]>,
}

impl<'a> Entry<'a> {
    #[inline]
    pub fn user_key(&self) -> &'a [u8] {
        user_key_of(self.internal_key)
    }

    #[inline]
    pub fn seqno(&self) -> u64 {
        crate::types::internal_key::seqno_of(self.internal_key).unwrap_or(0)
    }

    #[inline]
    pub fn is_deletion(&self) -> bool {
        self.kind == ValueKind::Deletion
    }
}

// ---------------------------------------------------------------------------
// SkipList
// ---------------------------------------------------------------------------

/// 内部可变状态（写者独占）。
#[derive(Debug)]
struct Inner {
    arena: Arena,
    rng: u64,
}

/// 乐观插入的搜索位置：锁外只读遍历得到、锁内校验后挂链。
///
/// 指针指向的节点在 arena 存活期内不会消失或移动，因此锁外取得、锁内使用是安全的；
/// 锁内使用前必须逐层校验 `prev[lv].next[lv] == succ[lv]`（见 [`SkipList::insert_at`]）。
#[derive(Clone, Copy)]
pub(crate) struct InsertPos {
    prev: [*mut u8; MAX_HEIGHT],
    succ: [*mut u8; MAX_HEIGHT],
    /// 搜索时表的高度；低于它的层都已填好 `prev/succ`。
    searched_height: usize,
}

/// [`SkipList::insert_at`] 的结果。
pub(crate) enum InsertAtOutcome {
    /// 已插入（负载着被覆盖的旧版本 `ValueRef`，无则 `None`）。
    Done(Option<ValueRef>),
    /// 搜索位置已失效（高度变化或邻接关系被并发插入改动），调用方须在锁内回退完整搜索。
    Retry,
}

/// 单写多读 SkipList。
pub struct SkipList {
    inner: UnsafeCell<Inner>,
    /// 当前生效的最大层数（1..=MAX_HEIGHT）。
    ///
    /// 独立为原子字段：乐观插入需在锁外只读访问它（见 [`Self::search_insert_pos`]），
    /// 不能放在写者独占的 `UnsafeCell` 里。写者先在各层用 Release 挂好新节点，再
    /// Release 发布 `height`；读者 Acquire 读到新高度后即可安全从该层下降。
    height: AtomicUsize,
    /// 条目数（统计用，读侧无锁近似读取）。
    len: AtomicUsize,
    /// 头节点（`MAX_HEIGHT` 层，key 为空，不作为数据返回）。
    head: NonNull<u8>,
    /// 头节点内存由 `head_arena` 持有，保证与 `self` 同寿。
    _head_arena: Box<Arena>,
}

// SAFETY:
// - 读路径只通过 `AtomicPtr`（Acquire/Release）、原子 `height/len` 与不可变字段访问内存；
// - 写路径由上层锁串行化（见模块文档），因此 `UnsafeCell` 不会被并发写。
unsafe impl Send for SkipList {}
// SAFETY: 与 `Send` 同一条契约：并发读只经 `AtomicPtr`（Acquire/Release）访问已发布
// 节点，节点只增不删；写只由唯一的写者（上层锁）持有 `&mut Inner`，因此共享
// `&SkipList` 不会产生数据竞争。
unsafe impl Sync for SkipList {}

impl std::fmt::Debug for SkipList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkipList")
            .field("len", &self.len())
            .field("height", &self.height())
            .field("arena_allocated", &self.arena_allocated())
            .finish()
    }
}

impl Default for SkipList {
    fn default() -> Self {
        Self::new()
    }
}

impl SkipList {
    pub fn new() -> Self {
        Self::with_seed(0x9E37_79B9_7F4A_7C15)
    }

    pub fn with_seed(seed: u64) -> Self {
        Self::with_seed_and_limit(seed, None)
    }

    /// 带分配上限的构造（**故障演练用**，见 `Arena::with_limit`）。
    pub fn with_seed_and_limit(seed: u64, limit: Option<usize>) -> Self {
        let mut head_arena = Box::new(Arena::new());
        let head = NonNull::new(
            alloc_node(&mut head_arena, MAX_HEIGHT, b"", ValueKind::Value, &[], 0)
                .expect("head 节点分配失败（连 MAX_HEIGHT 个头节点都放不下）"),
        )
        .expect("head 分配不应返回空指针");
        SkipList {
            inner: UnsafeCell::new(Inner {
                arena: Arena::new().with_limit(limit),
                rng: seed | 1,
            }),
            height: AtomicUsize::new(1),
            len: AtomicUsize::new(0),
            head,
            _head_arena: head_arena,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn height(&self) -> usize {
        self.height.load(Ordering::Acquire)
    }

    /// 逐层节点数（**仅测试**）：`counts[k]` = 出现在第 k 层的节点数。
    ///
    /// 高度按 p=1/4 生成，因此期望 `counts[k+1] / counts[k] ≈ 1/4`
    /// （03 篇 §11 要求实测分布与 `1/4^k` 偏差 < 5%）。
    #[cfg(test)]
    pub fn level_counts(&self) -> [usize; MAX_HEIGHT] {
        let mut counts = [0usize; MAX_HEIGHT];
        for (level, count) in counts.iter_mut().enumerate() {
            let mut x = self.head.as_ptr();
            loop {
                // SAFETY: `x` 要么是 head，要么是已发布节点；`level < MAX_HEIGHT`
                // 且 head 的高度固定为 MAX_HEIGHT，故槽位一定在节点内。
                let next = unsafe { n_load_next(x, level) };
                if next.is_null() {
                    break;
                }
                *count += 1;
                x = next;
            }
        }
        counts
    }

    /// memtable 容量口径（DD-009）：Arena 已分配块容量之和。
    pub fn arena_allocated(&self) -> usize {
        // SAFETY: 同 `height()`：只读 arena 的计数器，写者持有 `&mut self`。
        unsafe { (*self.inner.get()).arena.allocated() }
    }

    #[inline]
    pub fn arena_used(&self) -> usize {
        // SAFETY: 同 `arena_allocated()`。
        unsafe { (*self.inner.get()).arena.used() }
    }

    /// 插入一条记录。
    ///
    /// # 前置条件
    /// 调用方必须保证**同一时刻只有一个线程**在调用本方法（由 `write_mutex` 保证）。
    /// 返回被本条覆盖的旧版本 `ValueRef`（插入点后继若同 user_key，即该 key 此前
    /// 的最新版本；同 key 按 seqno 降序，新 seqno 排在旧版本之前）。上层据此做
    /// vLog 垃圾计量，省掉分片锁内第二次跳表查找。
    ///
    /// # Panics
    /// - `internal_key` 短于 9 字节；
    /// - `kind == Deletion` 却传了非空 payload。
    pub fn insert(
        &self,
        internal_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<Option<ValueRef>, MemError> {
        assert!(
            internal_key.len() >= INTERNAL_TAG_SIZE,
            "internal key 过短: {}",
            internal_key.len()
        );
        let kind = payload.kind();
        let has_ref = matches!(payload, MemPayload::Ref(_));
        let ttl = matches!(payload, MemPayload::InlineTtl { .. });
        let ref_buf;
        let ttl_buf;
        let bytes: &[u8] = match &payload {
            MemPayload::Ref(r) => {
                ref_buf = r.encode();
                &ref_buf
            }
            MemPayload::Inline(v) => v,
            MemPayload::InlineTtl { expire_ms, value } => {
                ttl_buf = [&expire_ms.to_le_bytes()[..], value].concat();
                &ttl_buf
            }
            MemPayload::Tombstone => &[],
        };
        let cur_height = self.height.load(Ordering::Relaxed);
        // SAFETY: 单写者契约（见方法文档）。
        let inner = unsafe { &mut *self.inner.get() };

        let height = random_height(&mut inner.rng);
        // 分配失败：**不写任何东西**直接返回，由上层把库转只读。
        let Some(node) = alloc_node(
            &mut inner.arena,
            height,
            internal_key,
            kind,
            bytes,
            if has_ref { FLAG_HAS_REF } else { 0 } | if ttl { FLAG_TTL } else { 0 },
        ) else {
            return Err(MemError::AllocFailed);
        };

        let mut prev = [NULL; MAX_HEIGHT];
        let mut succ = [NULL; MAX_HEIGHT];
        let mut x = self.head.as_ptr();

        // 自顶向下找到每层的前驱。
        let top = cur_height.max(height);
        let mut level = top - 1;
        loop {
            // SAFETY: `x` 是已发布节点或 head；`level < top <= MAX_HEIGHT`。
            let mut next = unsafe { n_load_next(x, level) };
            while !next.is_null() {
                // SAFETY: next 是已发布节点，字段可见（Acquire 已保证）。
                let nk = unsafe { n_key(next) };
                if compare(nk, internal_key) == std::cmp::Ordering::Less {
                    x = next;
                    // SAFETY: `next` 刚被判定非空且已发布。
                    next = unsafe { n_load_next(x, level) };
                } else {
                    break;
                }
            }
            if level < height {
                prev[level] = x;
                succ[level] = next;
            }
            if level == 0 {
                break;
            }
            level -= 1;
        }

        // 插入点后继若与本次同 user_key，就是该 key 的最新旧版本。
        let old_ref = if succ[0].is_null() {
            None
        } else {
            // SAFETY: `succ[0]` 是搜索得到的已发布节点（NULL 已排除）。
            let nk = unsafe { n_key(succ[0]) };
            if user_key_of(nk) == user_key_of(internal_key) {
                // SAFETY: `succ[0]` 已发布且非空。
                Some(unsafe { self.entry_of(succ[0]) }.value_ref)
            } else {
                None
            }
        };
        // 先写全自身 next，再自底向上发布（Release）。
        for (lv, s) in succ.iter().enumerate().take(height) {
            // SAFETY: `node` 是本函数刚分配、**尚未发布**的节点（还没挂进任何链表），
            // 因此用 Relaxed 写后继是安全的：没有读者能看到它。
            unsafe { n_store_next_relaxed(node, lv, *s) };
        }
        for (lv, p) in prev.iter().enumerate().take(height) {
            // SAFETY: `p` 是本层已发布的前驱（或 head）；写者唯一（`&mut self`），
            // 用 Release 发布 `node`，读者用 Acquire 读后继即可看到完整节点。
            unsafe { n_store_next(*p, lv, node) };
        }

        self.len.fetch_add(1, Ordering::Relaxed);
        if height > cur_height {
            self.height.store(height, Ordering::Release);
        }
        Ok(old_ref)
    }

    /// 乐观插入第一步：**锁外**只读遍历定位插入点（不修改表，可并发调用）。
    ///
    /// 与 [`Self::insert`] 的搜索段同路：自顶向下记录每层的前驱 `prev` 与后继
    /// `succ`；高于当前表高的层留空，由 [`Self::insert_at`] 按需补 `head/NULL`。
    pub(crate) fn search_insert_pos(&self, internal_key: &[u8]) -> InsertPos {
        let mut prev = [NULL; MAX_HEIGHT];
        let mut succ = [NULL; MAX_HEIGHT];
        let searched_height = self.height().max(1);
        let mut x = self.head.as_ptr();
        let mut level = searched_height - 1;
        loop {
            // 预取所有更低层的首跳候选：它们的缺失并发出，下降后逐层命中。
            prefetch_lower(x, level);
            // SAFETY: `x` 是已发布节点或 head；`level < searched_height <= MAX_HEIGHT`。
            let mut next = unsafe { n_load_next(x, level) };
            while !next.is_null() {
                // SAFETY: `next` 非空且经 Acquire 读到，是已发布节点，字段可见。
                let nk = unsafe { n_key(next) };
                if compare(nk, internal_key) == std::cmp::Ordering::Less {
                    x = next;
                    prefetch_lower(x, level);
                    // SAFETY: `x` 已发布（或 head），`level < MAX_HEIGHT`。
                    next = unsafe { n_load_next(x, level) };
                } else {
                    break;
                }
            }
            prev[level] = x;
            succ[level] = next;
            if level == 0 {
                break;
            }
            level -= 1;
        }
        InsertPos {
            prev,
            succ,
            searched_height,
        }
    }

    /// 乐观插入第二步：**锁内**校验位置并挂链（调用方保证单写者）。
    ///
    /// 先校验两件事，任一不满足即返回 [`InsertAtOutcome::Retry`]（不改动表）：
    /// 1. 表高未增长（`height() == pos.searched_height`），否则高于搜索时的层缺 `prev/succ`；
    /// 2. 对每个搜索过的层 `lv`，`prev[lv].next[lv]` 仍等于 `succ[lv]` —— 说明搜索后
    ///    没有别的写者把节点插进 `(prev, succ)` 间隙。节点只增不删、指针只前进，
    ///    因此无需版本号，也不会出现 ABA。
    ///
    /// 校验通过后插入的线性化点即校验时刻：各层 `prev < key <= succ` 的次序仍成立，
    /// 与完整搜索后立刻插入等价（`old_ref` 同样由 `succ[0]` 判定）。
    pub(crate) fn insert_at(
        &self,
        pos: &InsertPos,
        internal_key: &[u8],
        payload: MemPayload<'_>,
    ) -> Result<InsertAtOutcome, MemError> {
        assert!(
            internal_key.len() >= INTERNAL_TAG_SIZE,
            "internal key 过短: {}",
            internal_key.len()
        );
        let cur_height = self.height();
        if cur_height > pos.searched_height {
            return Ok(InsertAtOutcome::Retry);
        }
        let kind = payload.kind();
        let has_ref = matches!(payload, MemPayload::Ref(_));
        let ttl = matches!(payload, MemPayload::InlineTtl { .. });
        let ref_buf;
        let ttl_buf;
        let bytes: &[u8] = match &payload {
            MemPayload::Ref(r) => {
                ref_buf = r.encode();
                &ref_buf
            }
            MemPayload::Inline(v) => v,
            MemPayload::InlineTtl { expire_ms, value } => {
                ttl_buf = [&expire_ms.to_le_bytes()[..], value].concat();
                &ttl_buf
            }
            MemPayload::Tombstone => &[],
        };
        // SAFETY: 单写者契约（调用方持分片锁或 `write_mutex`）。
        let inner = unsafe { &mut *self.inner.get() };

        let height = random_height(&mut inner.rng);
        // 只校验本次真正要挂链的层（0..height）：其余层既不读也不写 `prev/succ`。
        for lv in 0..height.min(pos.searched_height) {
            // SAFETY: `pos.prev[lv]` 是搜索时位于第 `lv` 层的已发布节点或 head，
            // 节点不删除，`lv < searched_height <= MAX_HEIGHT`，槽位有效。
            let actual = unsafe { n_load_next(pos.prev[lv], lv) };
            if actual != pos.succ[lv] {
                return Ok(InsertAtOutcome::Retry);
            }
        }

        // 分配失败：**不写任何东西**直接返回，由上层把库转只读。
        let Some(node) = alloc_node(
            &mut inner.arena,
            height,
            internal_key,
            kind,
            bytes,
            if has_ref { FLAG_HAS_REF } else { 0 } | if ttl { FLAG_TTL } else { 0 },
        ) else {
            return Err(MemError::AllocFailed);
        };

        let mut prev = [NULL; MAX_HEIGHT];
        let mut succ = [NULL; MAX_HEIGHT];
        let n = height.min(pos.searched_height);
        prev[..n].copy_from_slice(&pos.prev[..n]);
        succ[..n].copy_from_slice(&pos.succ[..n]);
        // 新节点比当前表高：高出的层只有 head 作前驱、无后继（表高未变，见上面的检查）。
        let head = self.head.as_ptr();
        for p in prev.iter_mut().take(height).skip(pos.searched_height) {
            *p = head;
        }

        // 插入点后继若与本次同 user_key，就是该 key 的最新旧版本。
        let old_ref = if succ[0].is_null() {
            None
        } else {
            // SAFETY: `succ[0]` 是搜索得到的已发布节点（NULL 已排除）。
            let nk = unsafe { n_key(succ[0]) };
            if user_key_of(nk) == user_key_of(internal_key) {
                // SAFETY: `succ[0]` 已发布且非空。
                Some(unsafe { self.entry_of(succ[0]) }.value_ref)
            } else {
                None
            }
        };
        // 先写全自身 next，再自底向上发布（Release）。
        for (lv, s) in succ.iter().enumerate().take(height) {
            // SAFETY: `node` 是本函数刚分配、尚未发布的节点，用 Relaxed 写后继安全。
            unsafe { n_store_next_relaxed(node, lv, *s) };
        }
        for (lv, p) in prev.iter().enumerate().take(height) {
            // SAFETY: `p` 是已发布前驱（或 head）；写者唯一，用 Release 发布 `node`。
            unsafe { n_store_next(*p, lv, node) };
        }
        self.len.fetch_add(1, Ordering::Relaxed);
        if height > cur_height {
            self.height.store(height, Ordering::Release);
        }
        Ok(InsertAtOutcome::Done(old_ref))
    }

    /// 返回第一个 `internal_key >= target` 的记录。
    pub fn seek_ge(&self, target: &[u8]) -> Option<Entry<'_>> {
        let node = self.find_ge(target)?;
        // SAFETY: `find_ge` 返回的必是已发布且非空的节点。
        Some(unsafe { self.entry_of(node) })
    }

    /// 精确定位：返回与 `target` 内部 key 完全相等的记录。
    pub fn get_exact(&self, target: &[u8]) -> Option<Entry<'_>> {
        let node = self.find_ge(target)?;
        // SAFETY: node 非空且已发布。
        if unsafe { n_key(node) } == target {
            // SAFETY: 同上；且此时 key 已确认匹配。
            Some(unsafe { self.entry_of(node) })
        } else {
            None
        }
    }

    /// 返回第一个 user_key >= `user_key` 的记录（任意 seqno）。
    ///
    /// 不构造 probe key：直接按 user_key 比较（见
    /// [`cmp_lookup_probe`](crate::types::internal_key::cmp_lookup_probe)），
    /// 每次点查省一次 key 分配。
    pub fn seek_user_key_ge(&self, user_key: &[u8]) -> Option<Entry<'_>> {
        let node = self.find_ge_by(|nk| cmp_lookup_probe(nk, user_key))?;
        // SAFETY: `find_ge_by` 返回的必是已发布且非空的节点。
        Some(unsafe { self.entry_of(node) })
    }

    /// 顺序迭代器（从最小 key 开始）。
    pub fn iter(&self) -> SkipIter<'_> {
        SkipIter {
            list: self,
            // SAFETY: head 是固定高度的哨兵节点，第 0 层槽位必然存在。
            cur: unsafe { n_load_next(self.head.as_ptr(), 0) },
        }
    }

    /// 从 `>= target` 开始迭代。
    pub fn iter_from(&self, target: &[u8]) -> SkipIter<'_> {
        SkipIter {
            list: self,
            cur: self.find_ge(target).unwrap_or(NULL),
        }
    }

    /// 从第一个 user_key `>= user_key` 的记录开始迭代。
    ///
    /// 与 `iter_from(lookup_key(user_key))` 等价，但不构造 probe key：
    /// 点查（`MemTable::get_at`）每个 memtable 都走一次，省一次堆分配。
    pub fn iter_user_key_from(&self, user_key: &[u8]) -> SkipIter<'_> {
        SkipIter {
            list: self,
            cur: self
                .find_ge_by(|nk| cmp_lookup_probe(nk, user_key))
                .unwrap_or(NULL),
        }
    }

    /// 返回最后一个 `internal_key < target` 的记录（反向迭代用，M3）。
    pub fn seek_lt(&self, target: &[u8]) -> Option<Entry<'_>> {
        let node = self.find_lt(target)?;
        // SAFETY: `find_lt` 返回的必是已发布且非空的节点。
        Some(unsafe { self.entry_of(node) })
    }

    /// 反向迭代器：从 `< target` 的最后一条开始递减。
    pub fn iter_before(&self, target: &[u8]) -> SkipIterRev<'_> {
        SkipIterRev {
            list: self,
            cur: self.find_lt(target).unwrap_or(NULL),
        }
    }

    /// 反向迭代器：从全表最后一条开始递减。
    pub fn iter_rev(&self) -> SkipIterRev<'_> {
        SkipIterRev {
            list: self,
            cur: self.find_last(),
        }
    }

    /// 返回最后一个 `< target` 的节点（严格前驱）。
    ///
    /// 采用"每次从 head 重新下降"的做法（与 LevelDB 的 `Iterator::Prev` 同路数）：
    /// 跳表只有正向指针，记录路径需要额外的逐层栈，收益不抵复杂度。
    /// 单步代价 O(log n)，反向遍历整体 O(n log n)。
    fn find_lt(&self, target: &[u8]) -> Option<*mut u8> {
        let head = self.head.as_ptr();
        let mut x = head;
        let mut level = self.height() - 1;
        loop {
            // SAFETY: `x` 是已发布节点或 head；`level < height <= MAX_HEIGHT`。
            let mut next = unsafe { n_load_next(x, level) };
            // 只在 `next.key < target` 时右移 ⇒ 全过程 `x.key < target`
            // （或 `x` 仍是 head）。走到第 0 层尽头时 `x` 即严格前驱。
            while !next.is_null() {
                // SAFETY: `next` 非空且已发布（Acquire 读到的指针）。
                if compare(unsafe { n_key(next) }, target) != std::cmp::Ordering::Less {
                    break;
                }
                x = next;
                // SAFETY: 同上。
                next = unsafe { n_load_next(x, level) };
            }
            if level == 0 {
                return if x == head { None } else { Some(x) };
            }
            level -= 1;
        }
    }

    /// 返回全表最后一个节点（沿最高层一路向右）。
    fn find_last(&self) -> *mut u8 {
        let mut x = self.head.as_ptr();
        let mut level = self.height() - 1;
        loop {
            // SAFETY: `x` 是已发布节点或 head；`level < height <= MAX_HEIGHT`。
            let mut next = unsafe { n_load_next(x, level) };
            while !next.is_null() {
                x = next;
                // SAFETY: 同上。
                next = unsafe { n_load_next(x, level) };
            }
            if level == 0 {
                return if x == self.head.as_ptr() { NULL } else { x };
            }
            level -= 1;
        }
    }

    fn find_ge(&self, target: &[u8]) -> Option<*mut u8> {
        self.find_ge_by(|nk| compare(nk, target))
    }

    /// 通用版 `find_ge`：用 `cmp` 判断节点 key 与目标的关系（`Less` 表示继续向前）。
    #[inline]
    fn find_ge_by<F>(&self, cmp: F) -> Option<*mut u8>
    where
        F: Fn(&[u8]) -> std::cmp::Ordering,
    {
        let mut x = self.head.as_ptr();
        let height = self.height();
        let mut level = height - 1;
        loop {
            // SAFETY: `x` 是已发布节点或 head；`level < height <= MAX_HEIGHT`。
            let mut next = unsafe { n_load_next(x, level) };
            while !next.is_null() {
                // SAFETY: `next` 非空且已发布（Acquire 读到的指针）。
                let nk = unsafe { n_key(next) };
                if cmp(nk) == std::cmp::Ordering::Less {
                    x = next;
                    // SAFETY: 同上。
                    next = unsafe { n_load_next(x, level) };
                } else {
                    break;
                }
            }
            if level == 0 {
                return if next.is_null() { None } else { Some(next) };
            }
            level -= 1;
        }
    }

    /// # Safety
    /// `node` 必须是本表已发布的节点。
    unsafe fn entry_of<'a>(&'a self, node: *mut u8) -> Entry<'a> {
        // SAFETY: 调用方保证 `node` 是本表已发布节点（`alloc_node` 分配、字段写全后
        // 经 Release 发布），节点存活期等同 arena。
        let internal_key = unsafe { n_key(node) };
        // SAFETY: 同上，节点内存有效且 kind 字节已初始化。
        let kind = unsafe { n_kind(node) };
        // SAFETY: 同上，payload 区在分配内。
        let payload = unsafe { n_payload(node) };
        // SAFETY: 同上，flags 属节点头 8B。
        let has_ref = unsafe { n_has_ref(node) };
        // SAFETY: 同上。
        let is_ttl = unsafe { n_is_ttl(node) };
        let (value_ref, inline) = if kind == ValueKind::Deletion {
            (ValueRef::TOMBSTONE, None)
        } else if has_ref {
            // 写入侧保证 has_ref 时 payload 恰好 16B 且可解码。
            debug_assert_eq!(payload.len(), VALUE_REF_SIZE);
            match ValueRef::decode(payload) {
                Ok(r) => (r, None),
                Err(_) => (ValueRef::inline(payload.len() as u32), Some(payload)),
            }
        } else if is_ttl {
            // payload = [expire_ms][value]，引用长度按**整段**记账（DD-095）。
            (ValueRef::expire_inline(payload.len() as u32), Some(payload))
        } else {
            (ValueRef::inline(payload.len() as u32), Some(payload))
        };
        Entry {
            internal_key,
            kind,
            value_ref,
            inline,
        }
    }
}

/// 顺序迭代器。
#[derive(Debug)]
pub struct SkipIter<'a> {
    list: &'a SkipList,
    cur: *mut u8,
}

impl<'a> Iterator for SkipIter<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cur.is_null() {
            return None;
        }
        // SAFETY: cur 是已发布节点。
        let e = unsafe { self.list.entry_of(self.cur) };
        // SAFETY: `self.cur` 是已发布节点（迭代器只沿 `next[0]` 前进，读到非空即已发布），
        // 第 0 层槽位必然存在。
        self.cur = unsafe { n_load_next(self.cur, 0) };
        Some(e)
    }
}

/// **自有**正向迭代器（F4）：持 `Arc<SkipList>` 保证节点存活，自身不借用 `&SkipList`。
///
/// 与 [`SkipIter`] 的差别只有所有权：节点访问方式与可见性契约完全相同（节点只增不删、
/// 读经 `Acquire`）。因此它可以被放进跨批存活、与 `DB` 无借用关系的结构里
/// （`StreamIter` 的 memtable 来源）。
///
/// 借用期说明：`peek` 返回的 [`Entry`] 借用**本结构**，调用方必须立即用掉；
/// 这也是这里不实现 `Iterator`（其 `Item` 无法借用 `&mut self`）而用
/// `peek` / `advance` 两段式的原因。
pub struct OwnedSkipIter {
    list: Arc<SkipList>,
    /// 当前节点；`NULL` 表示已读完。
    cur: *mut u8,
}

// SAFETY: 迭代器只沿已发布节点的 `next[0]` 前进（节点只增不删），`Arc` 保证
// arena 与 head 存活到最后一个句柄释放；原指针不指向任何线程局部状态。
unsafe impl Send for OwnedSkipIter {}

impl OwnedSkipIter {
    /// 从最小 key 开始。
    pub fn new(list: Arc<SkipList>) -> Self {
        // SAFETY: head 是固定高度的哨兵节点，第 0 层槽位必然存在。
        let cur = unsafe { n_load_next(list.head.as_ptr(), 0) };
        OwnedSkipIter { list, cur }
    }

    /// 从第一条 `internal_key >= target` 开始（与 [`SkipList::iter_from`] 同口径）。
    pub fn from_internal_key(list: Arc<SkipList>, target: &[u8]) -> Self {
        let cur = list.find_ge(target).unwrap_or(NULL);
        OwnedSkipIter { list, cur }
    }

    /// 当前条目；`None` 表示已读完。
    pub fn peek(&mut self) -> Option<Entry<'_>> {
        if self.cur.is_null() {
            return None;
        }
        // SAFETY: cur 是已发布节点（构造时来自 head 的第 0 层或 `find_ge`）。
        Some(unsafe { self.list.entry_of(self.cur) })
    }

    /// 前进一条（已读完时为空操作）。
    pub fn advance(&mut self) {
        if self.cur.is_null() {
            return;
        }
        // SAFETY: 与 `SkipIter::next` 相同：cur 是已发布节点，第 0 层槽位必然存在。
        self.cur = unsafe { n_load_next(self.cur, 0) };
    }
}

impl std::fmt::Debug for OwnedSkipIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedSkipIter")
            .field("done", &self.cur.is_null())
            .finish()
    }
}

/// 反向迭代器（M3）：从大到小。
#[derive(Debug)]
pub struct SkipIterRev<'a> {
    list: &'a SkipList,
    cur: *mut u8,
}

impl<'a> Iterator for SkipIterRev<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cur.is_null() {
            return None;
        }
        // SAFETY: cur 是已发布节点。
        let e = unsafe { self.list.entry_of(self.cur) };
        // SAFETY: 同上；每步从 head 重新下降找严格前驱。
        let key = unsafe { n_key(self.cur) };
        self.cur = self.list.find_lt(key).unwrap_or(NULL);
        Some(e)
    }
}

/// 从 Arena 分配并初始化一个节点。
fn alloc_node(
    arena: &mut Arena,
    height: usize,
    internal_key: &[u8],
    kind: ValueKind,
    payload: &[u8],
    flags: u8,
) -> Option<*mut u8> {
    assert!((1..=MAX_HEIGHT).contains(&height), "层数越界: {height}");
    assert!(internal_key.len() <= u16::MAX as usize, "key 过长");
    let size = key_off(height) + internal_key.len() + payload.len();
    // 分配失败**不 panic**：交给上层把库转只读（03 篇 §11）。
    let p = arena.alloc(size)?.as_ptr();

    // SAFETY: 本函数独占刚分配的 `size` 字节。
    unsafe {
        *p = height as u8;
        *p.add(1) = flags;
        // pad 6B 已为 0
        for lv in 0..height {
            n_store_next_relaxed(p, lv, NULL);
        }
        let meta = p.add(meta_off(height));
        let klen = internal_key.len() as u16;
        *meta = (klen & 0xFF) as u8;
        *meta.add(1) = (klen >> 8) as u8;
        *meta.add(META_KIND_OFF) = kind.as_u8();
        let vlen = payload.len() as u32;
        for i in 0..4 {
            *meta.add(META_VLEN_OFF + i) = ((vlen >> (8 * i)) & 0xFF) as u8;
        }
        let dst = p.add(key_off(height));
        ptr::copy_nonoverlapping(internal_key.as_ptr(), dst, internal_key.len());
        if !payload.is_empty() {
            ptr::copy_nonoverlapping(payload.as_ptr(), dst.add(internal_key.len()), payload.len());
        }
    }
    Some(p)
}

/// 随机层数：`p = 1/4`，上限 [`MAX_HEIGHT`]。
fn random_height(rng: &mut u64) -> usize {
    let mut h = 1;
    let mut x = *rng;
    while h < MAX_HEIGHT {
        // xorshift64* 取低位判定
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        if (x.wrapping_mul(0x2545_F491_4F6C_DD1D) % u64::from(BRANCHING)) != 0 {
            break;
        }
        h += 1;
    }
    *rng = x;
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::internal_key::encode as encode_ikey;

    #[test]
    fn height_distribution_follows_p_quarter() {
        // 03 篇 §11：高度按 p=1/4 生成 ⇒ 各层节点数约为上一层的 1/4。
        let sl = SkipList::with_seed(0x1234_5678);
        let n = 100_000usize;
        for i in 0..n {
            let k = encode_ikey(&(i as u64).to_be_bytes(), i as u64, ValueKind::Value);
            sl.insert(&k, MemPayload::Inline(b"v")).unwrap();
        }
        let counts = sl.level_counts();
        assert_eq!(counts[0], n, "第 0 层应包含全部节点");

        // 期望值 ≥ 2000 的层用 5% 容差（样本足够，方差小）
        for k in 0..MAX_HEIGHT - 1 {
            let expected = n as f64 * 0.25f64.powi(k as i32 + 1);
            if expected >= 2000.0 {
                let ratio = counts[k + 1] as f64 / counts[k] as f64;
                assert!(
                    (ratio - 0.25).abs() < 0.0125,
                    "第 {k}→{} 层比值 {ratio:.4} 偏离 1/4 超过 5%（{} / {}）",
                    k + 1,
                    counts[k + 1],
                    counts[k]
                );
            }
        }
        // 高层单调不增
        for k in 0..MAX_HEIGHT - 1 {
            assert!(
                counts[k + 1] <= counts[k],
                "第 {} 层节点数不应多于第 {k} 层",
                k + 1
            );
        }
        // 最大高度应与 log_4(n) 同量级（n=1e5 ⇒ 约 8~10）
        let h = sl.height();
        assert!(
            (7..=MAX_HEIGHT).contains(&h),
            "1e5 条插入后的高度应在 7..=12，实际 {h}"
        );
    }

    fn ikey(k: &str, seq: u64) -> Vec<u8> {
        encode_ikey(k.as_bytes(), seq, ValueKind::Value)
    }

    fn put(list: &SkipList, k: &str, seq: u64, v: &[u8]) {
        list.insert(&ikey(k, seq), MemPayload::Inline(v)).unwrap();
    }

    #[test]
    fn insert_and_iterate_in_order() {
        let list = SkipList::new();
        for i in (0..100u64).rev() {
            put(&list, &format!("k{i:03}"), i, b"v");
        }
        assert_eq!(list.len(), 100);
        let keys: Vec<String> = list
            .iter()
            .map(|e| String::from_utf8_lossy(e.user_key()).to_string())
            .collect();
        let mut expect: Vec<String> = (0..100).map(|i| format!("k{i:03}")).collect();
        expect.sort();
        assert_eq!(keys, expect, "迭代必须按 user_key 升序");
    }

    #[test]
    fn same_key_orders_by_seqno_desc() {
        let list = SkipList::new();
        list.insert(&ikey("a", 1), MemPayload::Inline(b"old"))
            .unwrap();
        list.insert(&ikey("a", 5), MemPayload::Inline(b"new"))
            .unwrap();
        list.insert(&ikey("a", 3), MemPayload::Inline(b"mid"))
            .unwrap();
        let seqs: Vec<u64> = list.iter().map(|e| e.seqno()).collect();
        assert_eq!(seqs, vec![5, 3, 1], "同一 key 必须 seqno 降序");
    }

    #[test]
    fn seek_ge_and_exact() {
        let list = SkipList::new();
        for i in [10u64, 20, 30] {
            put(&list, &format!("k{i}"), i, b"v");
        }
        assert_eq!(list.seek_ge(&ikey("k20", 20)).unwrap().seqno(), 20);
        // 不存在于中间的值 → 下一个
        let probe = encode_ikey(b"k15", 0, ValueKind::Value);
        assert_eq!(list.seek_ge(&probe).unwrap().user_key(), b"k20");
        // 超出最大值 → None
        assert!(list.seek_ge(&ikey("z", 0)).is_none());
        // 精确
        assert!(list.get_exact(&ikey("k20", 20)).is_some());
        assert!(list.get_exact(&ikey("k20", 21)).is_none());
    }

    #[test]
    fn reverse_iter_is_exact_mirror_of_forward() {
        let list = SkipList::new();
        // 大量乱序插入 ⇒ 跳表高位节点被真实用到，能暴露"下降到达的节点未被
        // 计为前驱"这类 bug。
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut keys: Vec<u64> = (0..2_000).collect();
        for i in (1..keys.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            keys.swap(i, (seed % (i as u64 + 1)) as usize);
        }
        for i in &keys {
            put(&list, &format!("k{i:05}"), *i, b"v");
        }

        let fwd: Vec<Vec<u8>> = list.iter().map(|e| e.user_key().to_vec()).collect();
        let mut rev: Vec<Vec<u8>> = list.iter_rev().map(|e| e.user_key().to_vec()).collect();
        rev.reverse();
        assert_eq!(fwd, rev, "iter_rev 必须是 iter 的逆序");

        // seek_lt：严格小于 target 的最后一条。
        assert!(list.seek_lt(&ikey("k00000", 0)).is_none());
        let probe = encode_ikey(b"k01000x", 0, ValueKind::Value);
        assert_eq!(list.seek_lt(&probe).unwrap().user_key(), b"k01000");
        // 精确命中 target 本身 ⇒ 取它前面一条，而不是它。
        assert_eq!(
            list.seek_lt(&ikey("k01000", 1000)).unwrap().user_key(),
            b"k00999"
        );
        // 大于全表 ⇒ 最后一条。
        assert_eq!(list.seek_lt(&ikey("z", 0)).unwrap().user_key(), b"k01999");

        // iter_before 与 seek_lt 一致。
        let tail: Vec<Vec<u8>> = list
            .iter_before(&probe)
            .map(|e| e.user_key().to_vec())
            .collect();
        assert_eq!(tail.len(), 1_001, "k00000..=k01000 共 1001 条");
        assert_eq!(tail[0], b"k01000".to_vec());
        assert_eq!(tail[1_000], b"k00000".to_vec());
    }

    #[test]
    fn optimistic_insert_at_matches_serial_insert_and_retries_on_stale_pos() {
        let list = SkipList::new();
        for i in 0..500u64 {
            put(&list, &format!("k{i:04}"), i, b"v");
        }
        // 1) 位置有效：insert_at 成功且与 insert 等价（同 user_key 返回旧版本 ref）。
        let key = ikey("k0250", 999);
        let pos = list.search_insert_pos(&key);
        let old = match list.insert_at(&pos, &key, MemPayload::Inline(b"new")).unwrap() {
            InsertAtOutcome::Done(old) => old,
            InsertAtOutcome::Retry => panic!("位置未被改动，不应 Retry"),
        };
        assert!(old.is_some(), "同 user_key 应返回旧版本 ref");
        assert_eq!(list.get_exact(&key).unwrap().inline, Some(&b"new"[..]));
        assert_eq!(list.seek_user_key_ge(b"k0250").unwrap().seqno(), 999);

        // 2) 位置失效：在 prev 与 succ 之间插入新 key 后，旧位置必须 Retry。
        let k2 = ikey("k2000", 1);
        let pos2 = list.search_insert_pos(&k2);
        put(&list, "k1500", 1500, b"x");
        match list.insert_at(&pos2, &k2, MemPayload::Inline(b"y")).unwrap() {
            InsertAtOutcome::Retry => {}
            InsertAtOutcome::Done(_) => panic!("间隙被插入后应 Retry"),
        }

        // 3) 表高增长：搜索后插入大量节点抬高表高，旧位置必须 Retry。
        let list2 = SkipList::new();
        let k = ikey("zzz", 1);
        let pos3 = list2.search_insert_pos(&k);
        for i in 0..10_000u64 {
            put(&list2, &format!("a{i:05}"), i, b"v");
        }
        assert!(list2.height() > 1);
        match list2.insert_at(&pos3, &k, MemPayload::Inline(b"v")).unwrap() {
            InsertAtOutcome::Retry => {}
            InsertAtOutcome::Done(_) => panic!("表高增长后应 Retry"),
        }
    }

    #[test]
    fn deletions_have_no_payload() {
        let list = SkipList::new();
        list.insert(&ikey("d", 1), MemPayload::Tombstone).unwrap();
        let e = list.iter().next().unwrap();
        assert!(e.is_deletion());
        assert_eq!(e.value_ref, ValueRef::TOMBSTONE);
        assert!(e.inline.is_none());
    }

    #[test]
    fn inline_value_roundtrip() {
        let list = SkipList::new();
        let v = b"hello world".to_vec();
        list.insert(&ikey("k", 1), MemPayload::Inline(&v)).unwrap();
        let e = list.iter().next().unwrap();
        assert_eq!(e.inline, Some(&v[..]));
        assert_eq!(e.value_ref.kind(), crate::types::value_ref::RefKind::Inline);
        assert_eq!(e.value_ref.len(), v.len() as u32);
    }

    #[test]
    fn vlog_ref_roundtrip() {
        let list = SkipList::new();
        let r = ValueRef::vlog(7, 1 << 20, 4096);
        list.insert(&ikey("k", 1), MemPayload::Ref(r)).unwrap();
        let e = list.iter().next().unwrap();
        assert_eq!(e.value_ref, r);
        assert!(e.inline.is_none());
    }

    #[test]
    fn height_distribution_is_geometric() {
        // p=1/4：期望约 1/4 的节点有 2 层，1/16 有 3 层。
        let list = SkipList::new();
        let n = 20_000u64;
        for i in 0..n {
            put(&list, &format!("k{i:06}"), i, b"v");
        }
        let h = list.height();
        assert!(
            (5..=MAX_HEIGHT).contains(&h),
            "20k 条应达到 5~12 层，实际 {h}"
        );
    }

    #[test]
    fn arena_accounting_tracks_capacity() {
        let list = SkipList::new();
        let before = list.arena_allocated();
        for i in 0..1000u64 {
            put(&list, &format!("k{i:06}"), i, b"value");
        }
        assert!(list.arena_allocated() > before, "容量应随插入增长");
        assert!(
            list.arena_used() <= list.arena_allocated(),
            "已用不得超过容量"
        );
    }

    #[test]
    fn iter_from_starts_at_target() {
        let list = SkipList::new();
        for i in 0..10u64 {
            put(&list, &format!("k{i}"), i, b"v");
        }
        let keys: Vec<String> = list
            .iter_from(&crate::types::internal_key::lookup_key(b"k5"))
            .map(|e| String::from_utf8_lossy(e.user_key()).to_string())
            .collect();
        assert_eq!(keys.len(), 5);
        assert_eq!(keys[0], "k5");
    }

    #[test]
    fn prefix_keys_order_correctly() {
        // DD-024 回归：前缀 key 必须按 user_key 排序，而不是按裸字节。
        let list = SkipList::new();
        for k in ["a", "ab", "a\u{0}", "b"] {
            list.insert(
                &encode_ikey(k.as_bytes(), 1, ValueKind::Value),
                MemPayload::Inline(b"v"),
            )
            .unwrap();
        }
        let keys: Vec<Vec<u8>> = list.iter().map(|e| e.user_key().to_vec()).collect();
        let mut expect: Vec<Vec<u8>> = ["a", "ab", "a\u{0}", "b"]
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
        expect.sort();
        assert_eq!(keys, expect);
    }

    #[test]
    fn concurrent_reads_with_single_writer() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        use std::thread;

        let list = Arc::new(SkipList::new());
        let wlock = Arc::new(Mutex::new(()));
        let stop = Arc::new(AtomicBool::new(false));

        let writer = {
            let list = Arc::clone(&list);
            let wlock = Arc::clone(&wlock);
            thread::spawn(move || {
                for i in 0..2000u64 {
                    // LOCK-ORDER: L10 test-sink
                    let _g = wlock.lock().unwrap();
                    put(&list, &format!("k{i:06}"), i, b"v");
                }
            })
        };

        let mut readers = Vec::new();
        for _ in 0..3 {
            let list = Arc::clone(&list);
            let stop = Arc::clone(&stop);
            readers.push(thread::spawn(move || {
                let mut observed = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let mut prev: Option<Vec<u8>> = None;
                    for e in list.iter() {
                        // 读到节点后其字段必须完整：user_key 非空、seqno 可解析
                        assert!(!e.user_key().is_empty());
                        if let Some(p) = &prev {
                            assert!(
                                compare(
                                    &encode_ikey(p, 0, ValueKind::Value),
                                    &encode_ikey(e.user_key(), 0, ValueKind::Value)
                                ) != std::cmp::Ordering::Greater
                                    || p == e.user_key(),
                                "迭代顺序必须非降"
                            );
                        }
                        prev = Some(e.user_key().to_vec());
                        observed += 1;
                    }
                }
                observed
            }));
        }

        writer.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
        assert_eq!(list.len(), 2000);
    }

    #[test]
    fn sixteen_byte_inline_is_not_confused_with_ref() {
        // flags bit0 的存在意义：16B inline 与 16B ValueRef 必须能区分。
        let list = SkipList::new();
        let v = [0x11u8; 16];
        list.insert(&ikey("k", 1), MemPayload::Inline(&v)).unwrap();
        let e = list.iter().next().unwrap();
        assert_eq!(e.inline, Some(&v[..]), "16B inline 不应被当成 ref");
        assert_eq!(e.value_ref.len(), 16);

        let list2 = SkipList::new();
        let r = ValueRef::vlog(9, 42, 4096);
        list2.insert(&ikey("k", 1), MemPayload::Ref(r)).unwrap();
        let e2 = list2.iter().next().unwrap();
        assert_eq!(e2.value_ref, r);
        assert!(e2.inline.is_none());
    }
}
