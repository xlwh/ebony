# 02 写路径、WAL 与 group commit

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §4.1 §6 §7.5 |
| 依赖 | 01 篇（record / entry 编码）、05 篇（vLog 段与 offset 分配） |
| 状态 | 草案 v1.0 |
| 范围 | `set` / `delete` 从 API 调用到"数据持久 + ack"的完整路径，含批次调度、失败语义、stall 交互、memtable/WAL 切换 |

## 1. 目标与非目标

**目标**：给定任一时刻崩溃，能唯一回答三件事——(a) 哪些写入已 ack 且必不丢；(b) 哪些写入可能已 ack 但语义上允许丢（仅 P2 模式）；(c) 恢复后 vLog / WAL / memtable 的收敛结果。

**非目标**：事务与多 key 原子可见性（v1 无 MVCC，`WriteBatch` 只保证"批内 seqno 连续"，不保证对其他线程的原子可见——见 §4.3）。

## 2. 线程与临界区

| 角色 | 线程数 | 持什么锁 | 允许做 IO |
|---|---|---|---|
| writer 临界区 | 逻辑单线程（多调用线程用 `write_mutex` 串行） | `write_mutex` | **禁止**任何磁盘 IO |
| committer | 1 | 无（通过 channel 收活） | 仅它做 WAL/vLog 的 pwrite + fdatasync |
| flusher / compactor / gc | 见 04、05 篇 | 各自结构锁 | 是 |

选型理由：写路径的正确性难点在"内存状态与两个持久化流的顺序"，用**单临界区 + 单 committer** 把并发降为零，代价是一次全局互斥。实测目标：临界区内 ≤ 2μs（无 IO、无分配以外开销），单核可支撑 > 400k ops/s 的内存侧吞吐，远高于 NVMe fsync 上限，故不构成瓶颈。**v1 不做写路径分片**；若后续 profiling 证伪，再按 key range 分片（P2，接口已隔离在 `Writer` 结构内）。

```
调用线程                writer 临界区                committer
  |  --- acquire(mutex) --->  |
  |     分配 seqno / ref       |
  |     vLog buffer append     |
  |     WAL buffer append      |
  |     memtable insert        |
  |  <-- release(mutex) ---    |
  |     入 commit queue ------> |  攒批 → vLog fsync → WAL fsync
  |  <---- wait(ack) --------- |  逐批完成令牌
```

## 3. seqno 语义

- 类型 `u64`，进程内单调递增，`AtomicU64` 持有；每次进入 writer 临界区**按批**取一段连续区间：`WriteBatch` 含 n 条操作则消耗 `n` 个 seqno。
- 分配即"逻辑可见"：memtable 插入后，新 seqno 立刻对读可见（不等待持久化）。
- **持久化水位 `persisted_seqno`**：committer 每批成功后推进，作为"已 ack 且必不丢"的边界。
- `persisted_seqno` 周期性写入 manifest（`SetSeqno`，默认每 1s 或每 64 批），恢复时作为 WAL 重放起点（06 篇）。
- 崩溃恢复后 seqno 从 manifest 的最大值继续，**允许跳号**（跳号不影响正确性，只影响重放起点判断）。

## 4. WriteBatch

### 4.1 校验（进入临界区之前完成）

| 校验 | 失败返回 |
|---|---|
| 批为空 | `Ok(())` 快速返回（不分配 seqno） |
| 单 key 长度 > `max_key_len`（4096） | `InvalidKey` |
| 单 value 长度 > `max_value_len`（4GB-1） | `ValueTooLarge` |
| 批总字节 > `max_batch_bytes`（默认 64MB） | `BatchTooLarge` |
| DB 处于 `WriteError` 状态 | `BackgroundError`（见 §9） |

### 4.2 执行顺序（批内）

严格按调用顺序逐条执行；同一批内 `set(k,a); set(k,b)` 产生两个 seqno 与两个版本，后者覆盖前者（compaction 时只留后者）。

### 4.3 批内原子性边界

v1 **不做**批级可见性原子：批内前面的条目在 memtable 插入后即可被其他线程读到。这是"无 MVCC + 无事务"的必然结果（§3.1）。文档与 API 注释必须显式声明，避免用户误用为事务。

## 5. vLog offset 预分配（与 GC 共用分配器）

写大 value 时，writer 在锁内**只做预留与内存拷贝**，不落盘：

```
reserve(len) -> (seg_id, offset)
  if active.remaining < len + MAX_ENTRY_OVERHEAD:
      seal active（state → Sealed，入 manifest 待提交队列）
      open new segment（seg_id 由 allocator 分配，允许复用 Dead 段）
  off = active.reserved_len        // 已预留长度，含未提交部分
  active.reserved_len += entry_phys_len(len)
  return (active.seg_id, off)
```

- `active.reserved_len` 与 `active.committed_len` 分离：前者是分配水位，后者是 fsync 成功水位。**写入 void 区**（`committed_len..reserved_len`）的数据对读不可见，因为对应 memtable 条目尚未 ack；但读路径可能通过旧 ref 读到旧 value，不受影响。
- GC 的拷贝写走**同一**分配器（`VlogAllocator`），保证不会出现两个写入者算出同一 offset。GC 与用户写的交错顺序由该分配器的 mutex 决定（05 篇 §5）。
- 单 entry 物理长度上限 = `seg_size - 4KB`；超过 → `ValueTooLarge`（在 §4.1 已提前拒绝，此处为兜底断言）。

## 6. WAL append

- WAL buffer 是 per-log-file 的 `BytesMut`（容量 1MB 起步，按需翻倍）。
- 追加按 01 篇 §4.2 编码；若当前 32KB block 剩余空间不足 → 写 `Fragment` 记录补零后跳 block（逻辑写，物理仍是顺序 buffer 追加）。
- buffer 达到 `wal_buffer_flush_bytes`（默认 256KB）或本批结束才交给 committer；committer 取走时用 `std::mem::take` 换取空 buffer，避免持锁拷贝。
- `log_number` 与 memtable 绑定：一次 memtable switch 换一次 `log_number`（§10）。

## 7. commit pipeline 状态机

```mermaid
stateDiagram-v2
  [*] --> Collecting: writer 释放锁，批入队
  Collecting --> Collecting: 攒批（≤ max_batch_bytes 且 ≤ window）
  Collecting --> VlogSync: 窗口到期或队列空且到达 fsync 时机
  VlogSync --> WalSync: vLog fdatasync 成功（本批涉及的段 + GC 段）
  VlogSync --> Failed: fdatasync 失败
  WalSync --> Publish: WAL fdatasync 成功
  WalSync --> Failed: fdatasync 失败
  Publish --> Collecting: 推进 persisted_seqno、唤醒全部等待者、刷 metrics
  Failed --> Poisoned: 置 BackgroundError，唤醒全部等待者为 Err
  Poisoned --> [*]
```

- 状态机唯一实例（committer 线程内），无并发迁移。
- `Collecting` 阶段不做任何 IO：这是"批越大吞吐越高"的唯一来源。
- **顺序不可交换**：`VlogSync` 必须在 `WalSync` 之前（vLog 里的 value 已被 WAL 中的 `ValueRef` 引用，§6.2）。实现上用一个显式的 `CommitStage` 枚举 + `debug_assert` 防止后续重构打乱。

## 8. 攒批策略

| 模式 | fsync 触发条件 | ack 时机 |
|---|---|---|
| `SyncMode::Always`（默认） | 队列非空即进入 `VlogSync`；drain 队列中现有项，总量 ≤ `max_batch_bytes` | fsync 成功后 |
| `SyncMode::Group { window_ms }` | 强制等待至首项入队后经过 `window_ms`（默认 8ms）或累计 ≥ 256KB | fsync 成功后 |

**DD-008（与总设冲突，已修正）**：v0.3 §6.2 表述"`sync = Group`：写入立即返回、落盘异步；崩溃时最近窗口内未 fsync 的批次作废，但所有拿到过确认的批次永不丢"——"立即返回"与"确认的批次永不丢"在同一句子里互斥。本篇落地为：**任何模式（Always / Group）下 ack 都必须发生在 fsync 之后**，Group 只改变"攒批窗口"，用延迟换吞吐，不换持久性。理由：一旦允许 ack 早于 fsync，"永不丢"必须靠额外的 ack 序号传播机制才能成立，而这正是 v1 要避免的复杂度。若要"牺牲持久性换吞吐"，P2 引入独立的 `SyncMode::None` 并在 API 上以 `unsafe`/显式命名警示。

- 每批上限 `max_batch_bytes = 256KB`（同时约束 WAL 与 vLog 的 fsync 提交量）；单批不跨 4KB 对齐边界写出。
- 队列容量上限（默认 1024 批）：满时 writer 在**释放 `write_mutex` 之后**阻塞等待队列空位，避免"队列满 → writer 持锁等待 → committer 无法推进"的死锁。

## 9. 失败语义（本篇最硬的部分）

### 9.1 分类与后果

| 失败点 | 后果 | DB 状态 |
|---|---|---|
| vLog `pwrite` / `fdatasync` 失败 | 本批及队列中其后所有批返回 `Err`；vLog 中已写入的 value 成为**无引用垃圾**（memtable 里有 ref，但 memtable 数据也可能被后续 flush 写进 LSM —— 见下方注意） | `WriteError`，读写降级为只读 |
| WAL `pwrite` / `fdatasync` 失败 | 本批及其后所有批返回 `Err`；本批 vLog 数据已持久 → 成为垃圾 | `WriteError` |
| memtable 插入失败（OOM） | 该批返回 `Err`；**WAL 已写入的 record 必须能被恢复流程安全跳过**（对应 seqno 无 LSM 数据时重放会重建它 —— 因此 OOM 必须在 WAL append **之前**判定） | 视严重度 |
| 队列关闭（shutdown 中） | `Err(ShuttingDown)` | 正常停机 |

**关键注意（本设计已知的语义妥协，必须写进 API 文档）**：writer 在锁内已把数据插入 memtable，因此**失败的批次中的数据对读可见**（`get` 能读到），但它不保证持久，"崩溃后可能消失"。这不是 bug 而是"无事务 + 内存优先可见"的必然结果。规避方式（P2）：写失败后立即 switch memtable 并丢弃该 immutable（活锁风险高，v1 不做）。

### 9.2 不可回滚点的纪律

写路径上顺序固定为：**校验 → vLog 预留+拷贝 → WAL append → memtable insert → 发布 commit 项**。除第一项外，全部落在"已产生副作用"区。因此：

- 所有**校验类**错误必须在前三步之前判定（否则 OOM/超大 value 会在 vLog 里留垃圾）。
- OOM 检测点：`memtable.arena` 预分配失败要在 WAL append 前用 `try_reserve` 试算。
- 垃圾代价可接受：失败批的 vLog 残留由 GC 的"无引用 entry 计入 garbage"自然回收（05 篇 §4），不需要专门清理代码。

### 9.3 进入 `WriteError` 后的行为

- 所有写 API 立即返回 `BackgroundError{ cause }`。
- 读 API 正常工作（内存 + 已落盘数据可读）。
- 提供 `DB::health()` 暴露原因；**不自动尝试恢复**（v1 不做自愈），由进程重启走恢复流程。
- `Drop` 时仍然 flush WAL buffer（best-effort）但不再 fsync 失败重试超过 3 次。

## 10. memtable switch 与 WAL 轮转

触发条件（任一）：mutable memtable 超过 `write_buffer`（默认 256MB）；或收到 `DB::flush()` / 即将 `close()`；或 stall 控制器要求（P2）。

锁内原子步骤（顺序固定）：

1. 当前 mutable → immutable 队列尾；
2. 分配新 `log_number`，打开新 WAL 文件（`create_new`，失败则回滚步骤 1 并返回错误）；
3. 申请新 mutable memtable（arena 预分配；失败回滚步骤 1-2，删除新空 WAL 文件）；
4. 发布新 mutable 供 writer 使用；
5. 检查 stall 水位（§11）；
6. 唤醒 flusher。

- **旧 WAL 文件的生命周期**：必须等对应 immutable memtable 被 flush 且 manifest 提交后才可删除（06 篇 §5 的延迟删除表）。
- 轮转期间不阻塞提交：旧 immutable 的 WAL 仍在 committer 的 fsync 集合里（committer 按 `log_number` 归组，直到该文件被标记 `obsolete`）。

## 11. write stall 集成

| 水位 | 条件 | 行为 |
|---|---|---|
| soft | `immutable_count >= 3` | writer 在**释放锁之外**的等待点做指数退避：1ms → 2 → 4 → 8 → 10ms 上限；每轮重查水位 |
| hard | `immutable_count >= 4` | 阻塞在 `flush_cv` 上，直到 ≤ 2 才唤醒（滞回，避免抖动） |
| 队列满 | commit 队列 ≥ 1024 | 阻塞在 `commit_cv`（§8） |
| GC 背压（P2） | vLog 垃圾总量 > `gc_force_ratio × total` | 写入限速（每批 sleep 1ms） |

- stall 一律**不发生在 `write_mutex` 内**（否则 flusher/committer 无法获得锁推进，直接死锁）。这是本篇的硬约束，实现代码里用"锁作用域 + `drop(guard)` 后再退避"保证，代码评审必查项。
- 每次 stall 事件记录：等级、持续时间、当时 `immutable_count` / `commit_queue_len` / `l0_files` / `vlog_garbage_bytes`（10 篇指标 `ebony_stall_events_total`）。

## 12. 对外接口（写入侧）

```rust
pub trait WriteApi {
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()>;
    fn delete(&self, key: &[u8]) -> Result<()>;
    fn write(&self, batch: WriteBatch) -> Result<()>;   // 批内顺序语义，非原子
    fn put_batch_async(&self, batch: WriteBatch) -> CommitHandle; // 不阻塞调用线程
}

pub struct CommitHandle { /* Condvar + 结果槽 */ }
impl CommitHandle {
    pub fn wait(self) -> Result<()>;
    pub fn is_done(&self) -> bool;
}
```

- `put_batch_async` 的 `wait()` 语义与 `write()` 完全一致（都在 fsync 后返回）。它存在的意义：调用方可以在等待前做别的准备工作（如构建下一批），把"等待 fsync"与"准备数据"重叠。**它绝不改变持久性保证**（呼应 DD-008）。

## 13. 指标挂点

| 指标 | 类型 | 采集点 |
|---|---|---|
| `ebony_write_batches_total` | counter | 临界区入口 |
| `ebony_write_bytes_total` | counter | 临界区内按 key+value 长度累加 |
| `ebony_write_lock_wait_seconds` | histogram | 取 `write_mutex` 前后 |
| `ebony_commit_batch_size` | histogram | committer `Collecting → VlogSync` |
| `ebony_commit_latency_seconds` | histogram | 入队 → ack 唤醒（分 Always/Group） |
| `ebony_vlog_sync_seconds` / `ebony_wal_sync_seconds` | histogram | 两次 fdatasync 前后 |
| `ebony_write_errors_total{stage}` | counter | `stage ∈ {vlog, wal, memtable, queue}` |
| `ebony_wal_buffer_bytes` / `ebony_commit_queue_len` | gauge | 临界区出口 / committer 循环 |

## 14. 与其他模块的接口

| 下游 | 传什么 | 约束 |
|---|---|---|
| memtable（03 篇） | `(seq, op, key, ref/inline value)` | 必须在 `write_mutex` 内调用；memtable 不得做 IO |
| vLog allocator（05 篇） | `reserve(len) -> (seg_id, offset, phys_len)` | 可能触发 seal/open；失败需在 WAL append 前 |
| WAL writer（本篇） | `append(record)` | 纯内存 |
| committer | `CommitItem { seq_range, wal: WalSlice, vlog: Vec<(seg_id, end_off)> }` | 只读数据，不再访问 memtable |
| manifest（06 篇） | `SetSeqno` / `AddSegment` / `UpdateSegment` | 异步定期，不阻塞 ack |

## 15. 自检清单

- [x] 任意时刻崩溃，"已 ack"集合 ⊆ "已过 WAL fsync 且对应 vLog fsync 完成"集合。**已验证**：`ebony/tests/durability.rs::acked_writes_never_lost_when_crash_before_fsync` —— 混合写 60 条（内联 + vLog 两条路径，`sync_writes=true`），随后在 `CrashPoint::BeforeVlogSync` 注入崩溃：那次写返回 `Err`（不算 ack），`simulate_crash` 后重启，断言**每一条 ack 过的 key 值都正确存在**、未 ack 的那条不可见。配套 `batch_is_one_ack_unit`（一个 `WriteBatch` 是一个 ack 单位：未 ack 的批整批不可见，不许"一半可见"）与 `relaxed_mode_loses_only_unsynced_tail`（`sync_writes=false` 允许丢尾部未同步的写，但**显式 flush 过的必须还在**——把两种模式的差别钉住）。
- [x] 构造 1 条 100KB 的 batch，WAL 出现 `First/Middle/Last`，重放结果与原始 batch 一致。**已验证**：`ebony/tests/wal_boundary.rs::one_hundred_kb_record_fragments_as_first_middle_last`。
- [x] 构造 32KB block 边界（剩余 8B）的用例，出现 `Fragment` 填充且解析器正确跳过。**已验证**：`wal_boundary.rs` 覆盖剩余 8B（首片只带 1B）、剩余 7B（补零换块）、恰好装满（单条 `Full`）三种边界；其中"剩余恰好 7B"暴露并修复了"发出 0 字节 payload 分片"的缺陷（**DD-051**）。
- [x] vLog fsync 失败后：所有在途写返回 Err、DB 只读、重启后可正常打开。**已验证**：`durability.rs::vlog_fsync_failure_is_fail_stop` —— 为此给 `FaultyFs` 新增 **`fsync_eio`** 注入（原故障矩阵只有 `drop_fsync`＝"假装成功"，无法验证"真实失败"路径）。断言四件事：① 在途写返回 `Err`（错误信息指明 fsync/IO）；② **后续写被快速拒绝为 `ReadOnly`**（不再走 IO）；③ 读仍可用；④ 干净后端重启后能正常打开、已写数据正确、写入恢复正常。为什么必须 fail-stop：vLog fsync 失败意味着"WAL 里的 ref 可能指向未落盘的 vLog 位置"，继续写只会制造更多悬挂引用（DD-008 要求 vLog 严格先于 WAL 落盘）。
- [x] stall 软/硬水位切换有滞回（3 进、≤2 出），且不持有 `write_mutex`。**已实现**：`StallController` 持 `last_level: AtomicU8`，升级立即生效、降级必须跌破当前等级的进入水位（`ebony/src/lsm/stall.rs` 的 `stall_level_has_hysteresis` / `hysteresis_state_survives_clone`）。
- [x] ~~commit 队列满时无死锁（压力测试：1 写线程 + 慢盘注入）~~ **不适用**：G1 组提交（**DD-132**）没有 commit 队列——`write_async` 直接在当前线程追加 WAL 并登记同步标记，只有一个 leader 做 fsync（`ebony/src/commit.rs`），不存在"队列满"这一状态。带队列的 **G2（常驻 committer 线程）未批准**，若将来实现，本项需按"队列满 ⇒ 阻塞或返回 WouldBlock，不得死锁"补测。
- [x] memtable switch 的 3 个回滚点各有测试。**已验证**：① 新 WAL 创建失败 → `ebony/tests/flush_rollback.rs::wal_rotation_failure_marks_read_only_and_keeps_data`（在目标路径放同名目录让 `open` 返回 EISDIR，精确命中轮转这一步；期望 **fail-stop 转只读**，否则后续写会落到旧 WAL、重启后按 `new_log` 重放就丢了 —— 见 **DD-055**）；② arena 分配失败 → `readonly_on_alloc.rs`（DD-052）；③ 目录不可写/写失败 → `flush_rollback.rs::flush_io_failure_keeps_memtable_and_wal_intact`（`pwrite_eio` 注入；SST 落盘失败早于 manifest 提交 ⇒ memtable 与旧 WAL 原样保留、可重试成功）。
- [x] `SyncMode::Always` 在注入"崩溃于 fsync 前"时，已 ack 数据零丢失。**已验证**：`Always` 在本实现里就是 `sync_writes=true`（`put` 返回 `Ok` 之前 WAL 已 fsync，且 vLog fsync 严格更早），由 `durability.rs::acked_writes_never_lost_when_crash_before_fsync` 覆盖（崩溃点正是"vLog 数据已写、未 fsync"）。**`SyncMode::Group` 已落地为 G1**（**DD-132**，`Options::group_commit` 默认 true）：组内已 ack 的成员零丢失由 `ebony/tests/group_commit.rs::wait_then_crash_keeps_acked_batches` 覆盖（`wait()` 返回后在 `AfterWalSync` 之后调 `simulate_crash`，重启后该值必须可见）；leader fsync 失败向全组广播同一错误并 fail-stop（同文件 `wait_durable_times_out_while_leader_busy` 覆盖 follower 侧的超时与唤醒）。

## 16. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；登记 DD-008（Group 模式持久性表述修正） |
| 2026-12-19 | v1.1 | F3 落地：§15 的两条"不适用"改判——`SyncMode::Group` 实现为 G1 组提交（DD-132，`ebony/src/commit.rs`，`Options::group_commit` 默认 true），commit 队列仍不存在（G2 未批准）；补 `ebony/tests/group_commit.rs` 作为"组内已 ack 零丢失"与"fsync 移出锁内"的证据 |