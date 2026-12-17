//! 变更订阅（M5，DD-110）。
//!
//! # 语义（写进文档，不能事后发现）
//!
//! - **只从订阅时刻起**：不追溯历史。`since_seqno` 需要 entry 带 seqno，属格式
//!   v2；本版本只能收到订阅**之后**发生的写。
//! - **写路径同步投递、永不阻塞**：写锁内把一批变更推进每个订阅的队列；队列满
//!   则丢**最旧**的一条并累加 [`Subscription::dropped_events`]。任何阻塞式背压
//!   都会让写停顿 —— 订阅就会变成写路径的故障放大器。
//! - **凡是走 `write` 的路径都会产生事件**：`put` / `delete` / `write_batch` /
//!   `put_ttl`，以及序列自增、命名空间写入（后两者的 key 带保留前缀
//!   `0x00`/`0x01`，订阅方自行过滤）。
//! - **不产生事件**：`drop_range` / `drop_prefix`（物理删除、不写墓碑）、
//!   compaction、TTL 到期、vLog GC 回写 —— 这些路径没有"一条写对应一条变更"
//!   的语义，伪造事件会误导订阅方。
//! - **`seqno` 不是落盘序号**：它是本进程内的投递批次号（从 1 开始），重启归零。
//!
//! # 为什么在写锁内投递却不调用回调
//!
//! 队列投递只碰 `Mutex<VecDeque>`（纳秒级），而用户回调由调用方在自己的线程上
//! 拉取（C ABI 用一条投递线程）。若在写锁内直接调用用户代码，回调里的任何耗时
//! 或重入都会把写路径拖死 —— 那正是"故障放大器"。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::db::WriteOp;

/// 一条变更的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Put,
    Delete,
}

/// 一条变更。
#[derive(Debug, Clone)]
pub struct Change {
    pub key: Vec<u8>,
    pub kind: ChangeKind,
    /// 仅当订阅时 `include_values = true` 才带值（delete 恒为 `None`）。
    pub value: Option<Vec<u8>>,
}

/// 一批变更（= 一次写调用产生的全部 op，顺序与调用方给的一致）。
#[derive(Debug)]
pub struct ChangeBatch {
    /// 本进程内的投递批次号（从 1 开始；**不是**落盘 seqno）。
    pub seqno: u64,
    pub changes: Vec<Change>,
}

struct State {
    queue: VecDeque<Arc<ChangeBatch>>,
    closed: bool,
}

struct Inner {
    buffer: usize,
    include_values: bool,
    /// 只投递 key 以该前缀开头的变更（DD-124）；`None` = 不过滤。
    prefix: Option<Vec<u8>>,
    state: Mutex<State>,
    cv: Condvar,
    dropped: AtomicU64,
    active: AtomicBool,
}

impl Inner {
    /// 写路径调用：非阻塞入队，满则丢最旧。
    fn push(&self, batch: Arc<ChangeBatch>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        // LOCK-ORDER: L9b state
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return;
        }
        while st.queue.len() >= self.buffer {
            st.queue.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        st.queue.push_back(batch);
        drop(st);
        self.cv.notify_one();
    }
}

/// 订阅的过滤条件：`(是否带 value, key 前缀)`。同条件的订阅共享一次批次构造。
type SubFilter = (bool, Option<Vec<u8>>);

/// 订阅者注册表。
///
/// `Core` 与每个 [`Subscription`] 各持一份 `Arc`：`Subscription` 因此不必反向
/// 引用 `DB`（`Core` 在 `RwLock` 里，拿不到稳定地址），`Drop` 时也能把自己摘掉。
#[derive(Clone, Default)]
pub(crate) struct Registry {
    subs: Arc<Mutex<Vec<Arc<Inner>>>>,
}

impl Registry {
    pub(crate) fn subscribe(
        &self,
        buffer: usize,
        include_values: bool,
        prefix: Option<&[u8]>,
    ) -> Subscription {
        let inner = Arc::new(Inner {
            // 0 会让"满则丢最旧"退化成"每条都丢"，至少留一条。
            buffer: buffer.max(1),
            include_values,
            prefix: prefix.map(|p| p.to_vec()),
            state: Mutex::new(State {
                queue: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
            dropped: AtomicU64::new(0),
            active: AtomicBool::new(true),
        });
        // LOCK-ORDER: L9a registry
        self.lock().push(Arc::clone(&inner));
        Subscription {
            inner,
            registry: Arc::clone(&self.subs),
        }
    }

    /// 写路径调用：把一批变更推进每个订阅的队列。**不回调、不阻塞**。
    pub(crate) fn publish(&self, seqno: u64, ops: &[WriteOp]) {
        // LOCK-ORDER: L9a registry
        let subs = self.lock();
        if subs.is_empty() {
            return;
        }
        // 同一 `(include_values, prefix)` 的订阅共享一个批次；带前缀的订阅
        // 只构造命中该前缀的子集（DD-124）。订阅数很少，线性查重足够。
        let mut cache: Vec<(SubFilter, Arc<ChangeBatch>)> = Vec::new();
        for s in subs.iter() {
            let key = (s.include_values, s.prefix.clone());
            let batch = match cache.iter().find(|(k, _)| *k == key) {
                Some((_, b)) => Arc::clone(b),
                None => {
                    let Some(built) = build_batch(seqno, ops, key.0, key.1.as_deref()) else {
                        continue; // 本批没有命中该前缀的变更：不投递、不占队列
                    };
                    let b = Arc::new(built);
                    cache.push((key, Arc::clone(&b)));
                    b
                }
            };
            s.push(batch);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Inner>>> {
        // LOCK-ORDER: L9a registry
        self.subs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 按订阅需求构建变更批次；`with_values = false` 时不克隆 value。
/// `prefix` 非空时只保留命中前缀的 op；一个都没有则返回 `None`（不投递空批次）。
fn build_batch(
    seqno: u64,
    ops: &[WriteOp],
    with_values: bool,
    prefix: Option<&[u8]>,
) -> Option<ChangeBatch> {
    let changes: Vec<Change> = ops
        .iter()
        .filter(|(k, _)| prefix.map_or(true, |p| k.starts_with(p)))
        .map(|(k, v)| Change {
            key: k.clone(),
            kind: if v.is_some() {
                ChangeKind::Put
            } else {
                ChangeKind::Delete
            },
            value: if with_values { v.clone() } else { None },
        })
        .collect();
    if changes.is_empty() {
        return None;
    }
    Some(ChangeBatch { seqno, changes })
}

/// 变更订阅句柄。`Drop` 时自动注销（写路径不再为它构造批次）。
///
/// 消费方式二选一：`try_recv` 轮询，或 `recv_timeout` 阻塞等待（推荐后者，
/// 单线程也能用）。**同一订阅可以被多线程共享**（`Send + Sync`），但每条批次
/// 只会被其中一个消费者取走。
pub struct Subscription {
    inner: Arc<Inner>,
    registry: Arc<Mutex<Vec<Arc<Inner>>>>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("buffer", &self.inner.buffer)
            .field("include_values", &self.inner.include_values)
            .field("dropped", &self.dropped_events())
            .field("active", &self.is_active())
            .finish()
    }
}

impl Subscription {
    /// 取一批变更（非阻塞）。
    pub fn try_recv(&self) -> Option<Arc<ChangeBatch>> {
        // LOCK-ORDER: L9 watch
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.queue.pop_front()
    }

    /// 最多等 `timeout` 取一批变更。
    ///
    /// 返回 `None` 有两种含义：超时，或订阅已 `close`。用 [`Self::is_active`]
    /// 区分。
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Arc<ChangeBatch>> {
        // LOCK-ORDER: L9 watch
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = st.queue.pop_front() {
            return Some(b);
        }
        if st.closed {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (guard, res) = self
                .inner
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if let Some(b) = st.queue.pop_front() {
                return Some(b);
            }
            if st.closed || res.timed_out() {
                return None;
            }
        }
    }

    /// 因队列满而丢弃的**批次数**（不是条目数）。
    pub fn dropped_events(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// 订阅时是否要求携带 value。
    pub fn include_values(&self) -> bool {
        self.inner.include_values
    }

    /// 队列容量（最小 1）。
    pub fn buffer(&self) -> usize {
        self.inner.buffer
    }

    /// 是否还在接收变更（`close` / `drop` 之后为 false）。
    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::Relaxed)
    }

    /// 主动停止接收：清空积压、唤醒等待者，但不注销（仍可在 `Drop` 时自动摘除）。
    ///
    /// 用途：C ABI 的投递线程退出前先 `close`，保证 `recv_timeout` 不再挂住。
    pub fn close(&self) {
        self.inner.active.store(false, Ordering::Relaxed);
        // LOCK-ORDER: L9b state
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        st.queue.clear();
        drop(st);
        self.inner.cv.notify_all();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // 顺序与 `Registry::subscribe` / `publish` 一致（**registry → state**）：
        // 先把 `Inner` 摘出注册表（此后写路径不会再为它构建批次），再关状态。
        // 反序（先 state 再 registry）会和上面两处形成 ABBA 环。
        {
            // LOCK-ORDER: L9a registry
            let mut subs = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            subs.retain(|s| !Arc::ptr_eq(s, &self.inner));
        }
        // 即便已经不在表里也要关：唤醒可能正阻塞在 `recv_timeout` 的消费者。
        self.close();
    }
}
