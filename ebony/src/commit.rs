//! 组提交（G1，DD-132）：`write_async` / `CommitHandle` / `durable_seqno`。
//!
//! # 为什么需要它
//!
//! `sync_writes=true` 时每次写都要 `fdatasync` 一次 WAL。.93 实测 fsync p50
//! 353µs、p99 可以到几毫秒 —— 同步写的吞吐上限基本由它决定。组提交把
//! "多个写者排队等同一次 fsync" 合并成一次系统调用：写者 A 落盘时，B、C
//! 只要已经追加进 WAL，就一起被这次 fsync 覆盖。
//!
//! # 锁序（见 `docs/ops/lock-order.md`）
//!
//! ```text
//! db-write-mu(L1) → db-core(L3) → wal-sync-mu(L11) → wal-sync-mark(L12)
//! ```
//!
//! 正常写路径**先释放 `db-core` 再取 `wal-sync-mu`**，因此 fsync 期间
//! 不持有 `db-write-mu` / `db-core` 任何一把锁（计划 §6 约束 2、3）：
//! 追加不会等 fsync，等待只在 `wal-sync-mu` 上。
//!
//! WAL 轮转 / checkpoint / close 需要"排空"：它们会先拿 `wal-sync-mu`，
//! 等在飞的 leader 结束，再把水位整体推进到当前 `seqno`（此时所有 ≤ seqno
//! 的数据已经在 fsync 过的 SST 里），最后换上新 WAL 的 mark。
//!
//! # 语义
//!
//! - [`CommitHandle::wait`]：等到本批的 `seqno` 进入 `durable_seqno`。
//! - 超时（[`CommitHandle::wait_timeout`]）返回 `Ok(false)`，不是错误。
//! - 关闭后等待返回 `CLOSED`（错误码 15）；leader fsync 失败则**同一错误广播
//!   给整组**，并让写路径 fail-stop（转只读）。

use crate::db::Error;
use crate::io::{IoError, SyncKind, UnifiedFile};
use crate::lsm::wal::WalError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// WAL 的"已追加到这里"标记：`seqno <= seqno` 的记录都在 `file` 的前 `offset` 字节里。
///
/// 每个写批次都会更新它（在 `db-core` 写锁内，代价是一次短 `Mutex`），leader
/// fsync 时取最新值 —— 这就是"顺便把别人也刷了"的来源。
#[derive(Clone)]
pub(crate) struct SyncTarget {
    pub seqno: u64,
    /// 追加结束位置（保留给区间 `fdatasync` 与诊断；当前整文件 fsync）。
    #[allow(dead_code)]
    pub offset: u64,
    #[allow(dead_code)]
    pub log_number: u64,
    pub file: Option<Arc<dyn UnifiedFile>>,
}

struct Gate {
    /// 是否有 leader 正在 fsync（同一时刻只允许一个）。
    leader: bool,
    /// 正在轮转 / checkpoint：新 leader 要等这一轮排空（计划 §6.3-5）。
    draining: bool,
    /// 已关闭：新的等待直接返回 `CLOSED`。
    closed: bool,
    /// leader 失败后广播的同一个错误（`IoError` 可克隆）。
    error: Option<IoError>,
}

/// 组提交共享状态。`Core` 与每个 [`CommitHandle`] 各持一份 `Arc`，
/// 因此句柄可以比 `DB` 活得久（关闭后等待得到 `CLOSED` 而不是悬垂）。
pub struct CommitState {
    durable: AtomicU64,
    group_commit: bool,
    in_memory: bool,
    /// LOCK-ORDER: L12 wal-sync-mark
    mark: Mutex<SyncTarget>,
    /// LOCK-ORDER: L11 wal-sync-mu
    gate: Mutex<Gate>,
    cv: Condvar,
}

impl std::fmt::Debug for CommitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitState")
            .field("durable", &self.durable.load(Ordering::Acquire))
            .field("group_commit", &self.group_commit)
            .field("in_memory", &self.in_memory)
            .finish()
    }
}

fn lock_mark(m: &Mutex<SyncTarget>) -> std::sync::MutexGuard<'_, SyncTarget> {
    // LOCK-ORDER: L12 wal-sync-mark
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_gate(g: &Mutex<Gate>) -> std::sync::MutexGuard<'_, Gate> {
    // LOCK-ORDER: L11 wal-sync-mu
    g.lock().unwrap_or_else(|e| e.into_inner())
}

fn closed_error() -> Error {
    Error::Closed("数据库已关闭，不能再等待提交".into())
}

fn broadcast_error(e: &IoError) -> Error {
    Error::Wal(WalError::Io(e.clone()))
}

impl CommitState {
    pub(crate) fn new(
        durable_seqno: u64,
        group_commit: bool,
        in_memory: bool,
        mark: SyncTarget,
    ) -> Self {
        CommitState {
            durable: AtomicU64::new(durable_seqno),
            group_commit,
            in_memory,
            mark: Mutex::new(mark),
            gate: Mutex::new(Gate {
                leader: false,
                draining: false,
                closed: false,
                error: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// 当前已持久化的最大 seqno。
    pub fn durable(&self) -> u64 {
        self.durable.load(Ordering::Acquire)
    }

    /// 记录"已追加到 WAL 的边界"（写路径在 `db-core` 写锁内调用）。
    ///
    /// 内存模式没有 WAL：追加即持久，直接把水位推到 `note.seqno`。
    pub(crate) fn note_appended(&self, note: &SyncTarget) {
        *lock_mark(&self.mark) = note.clone();
        if self.in_memory {
            self.durable.fetch_max(note.seqno, Ordering::AcqRel);
        }
    }

    /// 直接推进水位（仅用于"数据已经通过别的路径持久化"的场景：
    /// WAL 轮转、checkpoint、close、GC 回写后的显式 fsync）。
    pub(crate) fn advance_durable(&self, seqno: u64) {
        self.durable.fetch_max(seqno, Ordering::AcqRel);
        // 唤醒等待者：它们要么已经满足，要么继续等下一次追加。
        let _g = lock_gate(&self.gate);
        self.cv.notify_all();
    }

    /// WAL 轮转 / checkpoint 的排空点：等在飞 leader 结束，换新标记并推进水位。
    ///
    /// 此刻所有 `seqno <= current` 的数据都已在 fsync 过的 SST 里（`flush_sync=true`
    /// 时），所以可以无条件推进 —— 这也是"轮转前必须先 drain"（计划 §6.3-5）的实现。
    /// `advance_to = None`（如 `flush_sync=false`）时只换标记、不动水位：
    /// SST 没落盘就声称持久化会说谎。
    pub(crate) fn rebind(&self, mark: SyncTarget, advance_to: Option<u64>) {
        let mut gate = lock_gate(&self.gate);
        gate.draining = true;
        while gate.leader {
            gate = self.cv.wait(gate).unwrap_or_else(|e| e.into_inner());
        }
        *lock_mark(&self.mark) = mark;
        if let Some(s) = advance_to {
            self.durable.fetch_max(s, Ordering::AcqRel);
        }
        gate.draining = false;
        // 保持 gate 到 notify 之后：避免等待者看到旧 mark 又去 fsync 旧文件。
        self.cv.notify_all();
    }

    /// 关闭：唤醒所有等待者并让它们拿到 `CLOSED`。
    ///
    /// 这里**不**推进水位：契约要求关闭后未完成的 `CommitHandle::wait()` 返回
    /// `CLOSED(15)`（调用方据此判断"库没了，别再等了"），而不是悄悄返回成功。
    /// 关闭本身已 fsync 过 WAL，数据安全性不依赖这个水位。
    pub(crate) fn shutdown(&self) {
        let mut gate = lock_gate(&self.gate);
        gate.closed = true;
        self.cv.notify_all();
    }

    /// 同步写路径：确保 `target.seqno` 已持久化。
    ///
    /// `group_commit=true`（默认）时用**最新**追加标记去 fsync（合并同组写者），
    /// 否则只刷本次的 `target`（对照口径）。
    pub(crate) fn commit(&self, target: &SyncTarget) -> Result<(), Error> {
        if self.in_memory {
            return Ok(());
        }
        loop {
            // 阶段 1（持 gate）：判定是否需要 fsync；需要则当 leader 并取走目标。
            let chosen = {
                let mut gate = lock_gate(&self.gate);
                loop {
                    if self.durable.load(Ordering::Acquire) >= target.seqno {
                        return Ok(());
                    }
                    if gate.closed {
                        return Err(closed_error());
                    }
                    if let Some(e) = &gate.error {
                        return Err(broadcast_error(e));
                    }
                    if gate.leader || gate.draining {
                        // 别的写者正在 fsync / 正在轮转：等它结束后再看水位是否覆盖本批。
                        gate = self.cv.wait(gate).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    gate.leader = true;
                    break;
                }
                if self.group_commit {
                    lock_mark(&self.mark).clone()
                } else {
                    target.clone()
                }
            };
            // 阶段 2（**不持任何锁**）：fsync。这是组提交的全部收益来源。
            let res = match &chosen.file {
                Some(f) => f.fsync(SyncKind::Data),
                // 内存模式已在前面返回；没有 WAL 文件说明无需 fsync。
                None => Ok(()),
            };
            self.finish_leader(&chosen, res)?;
        }
    }

    /// leader 收尾：清标志、推进水位 / 广播错误并唤醒整组。
    fn finish_leader(&self, chosen: &SyncTarget, res: Result<(), IoError>) -> Result<(), Error> {
        let mut gate = lock_gate(&self.gate);
        gate.leader = false;
        match res {
            Ok(()) => {
                self.durable.fetch_max(chosen.seqno, Ordering::AcqRel);
                self.cv.notify_all();
                Ok(())
            }
            Err(e) => {
                // 计划 §6.3-6：leader 失败 → 整组拿同一个错误，写路径 fail-stop。
                gate.error = Some(e);
                self.cv.notify_all();
                let e = gate.error.clone().expect("刚刚写入的错误");
                Err(broadcast_error(&e))
            }
        }
    }

    /// 等待 `seqno` 持久化。超时返回 `Ok(false)`；关闭返回 `CLOSED`。
    ///
    /// 如果此刻没有 leader，等待者**自己**做一次 fsync（G0 兜底）——
    /// 否则"只调 `write_async` 不调同步写"的进程永远等不到水位前进。
    pub fn wait_durable(&self, seqno: u64, timeout: Option<Duration>) -> Result<bool, Error> {
        // 关闭**优先于**水位判断：契约要求"`close` 之后 `wait()` 返回 CLOSED"，
        // 即使关闭时已经把数据刷干净（否则调用方无法区分"库没了"与"等到了"）。
        {
            let gate = lock_gate(&self.gate);
            if gate.closed {
                return Err(closed_error());
            }
        }
        if self.in_memory {
            return Ok(true);
        }
        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            // 阶段 1（持 gate）：已满足 / 关闭 / 失败 / 当 leader / 等一轮。
            let chosen = {
                let mut gate = lock_gate(&self.gate);
                loop {
                    if gate.closed {
                        return Err(closed_error());
                    }
                    if self.durable.load(Ordering::Acquire) >= seqno {
                        return Ok(true);
                    }
                    if let Some(e) = &gate.error {
                        return Err(broadcast_error(e));
                    }
                    if !gate.leader && !gate.draining {
                        gate.leader = true;
                        // 取最新标记：可能已覆盖 `seqno`，也可能领先于它 —— 都只刷一次。
                        break lock_mark(&self.mark).clone();
                    }
                    // 有 leader 在刷 / 正在轮转：带超时地等一轮结果。
                    match deadline {
                        Some(dl) => {
                            let now = Instant::now();
                            if now >= dl {
                                return Ok(self.durable.load(Ordering::Acquire) >= seqno);
                            }
                            let (g, _) = self
                                .cv
                                .wait_timeout(gate, dl - now)
                                .unwrap_or_else(|e| e.into_inner());
                            gate = g;
                        }
                        None => {
                            gate = self.cv.wait(gate).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                }
            };
            // 阶段 2（不持锁）：自己当 leader 刷一次（G0 兜底）。
            let res = match &chosen.file {
                Some(f) => f.fsync(SyncKind::Data),
                None => Ok(()),
            };
            self.finish_leader(&chosen, res)?;
        }
    }
}

/// 异步提交句柄：`write_async` 的返回值（DD-132）。
///
/// 只持有 [`CommitState`] 的 `Arc`，不借用 `DB` —— 因此可以在 `DB` 关闭后
/// 继续调用 [`CommitHandle::wait`]（得到 `CLOSED`），不会悬垂。
#[derive(Debug, Clone)]
pub struct CommitHandle {
    state: Arc<CommitState>,
    seqno: u64,
}

impl CommitHandle {
    pub(crate) fn new(state: Arc<CommitState>, seqno: u64) -> Self {
        CommitHandle { state, seqno }
    }

    /// 本批的提交 seqno（`wait()` 成功后 `durable_seqno >= seqno`）。
    pub fn seqno(&self) -> u64 {
        self.seqno
    }

    /// 等到本批持久化。关闭后返回 [`ErrorCode::Closed`]。
    pub fn wait(self) -> Result<(), Error> {
        self.state.wait_durable(self.seqno, None).map(|_| ())
    }

    /// 带超时的等待：超时返回 `Ok(false)`（数据可能仍在页缓存里）。
    pub fn wait_timeout(self, timeout: Duration) -> Result<bool, Error> {
        self.state.wait_durable(self.seqno, Some(timeout))
    }
}
