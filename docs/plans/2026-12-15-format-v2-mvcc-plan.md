# 格式 v2 立项：seqno / MVCC（快照读、异步提交、流式迭代器）

> 版本：v1.0（2026-12-15）
> 起因：三方对比（[能力与性能报告](../bench/2026-12-15-ebony-vs-bbolt-badger.md)）里，
> 快照读、异步提交、流式迭代器这三项**不是缺接口，是格式取舍**：v1 的 SST entry 没有
> seqno（DD-015），因此"某时刻的可见版本"根本无法在磁盘上表达。补接口只会造出一个
> 语义不可靠的 API。
> 结论：单独立项，一次格式断代解决三项；不与
> [能力对齐立项](2026-12-15-capability-alignment-plan.md) 混做。
> 本文档只到"设计 + 分期 + 验收"深度，**不含排期**。

## 0. 一句话结论

v1 的 WAL 每条记录**已经带 seqno**，SST 文件的 meta block **已经记了 `seqno_range`**，
但**逐条 entry 没有 seqno** —— 于是 flush 那一刻，逐 key 的版本信息被永久丢弃。
v2 只做一件事：**在 data block 里把 seqno 按"块基准 + 逐条 varint delta"写回去**，
代价约 +1~2 字节/条；然后快照读、异步提交、owner 化流式迭代器都是它的下游收益。

## 1. 为什么要合成一个格式版本

三项诉求的**前置条件完全相同**：每个 key 在磁盘上要能区分"哪个版本更晚"。

| 诉求 | 没有 seqno 时的真实障碍 | 有了 seqno 之后 |
|---|---|---|
| 快照读 / `NewTransactionAt` | 无法回答"该 key 在 ts 时刻的值"；`seqno_range` 只是文件级范围，块内无法定位 | 读路径加一个谓词 `entry.seqno <= read_seq`，同 key 取最大者 |
| 异步提交 | "已写 WAL 但未 fsync"与"已持久"必须用**同一个全序**区分，否则 `wait()` 返回后读者没法判断可见性边界 | 提交点 = `commit_seqno`；`wait()` = 等到 `durable_seqno >= commit_seqno` |
| 流式迭代器 | v1 的 `ScanCursor` 已按批返回（峰值内存 ∝ 批大小），但它必须"每批重新定位"，因为它只冻结了 `Version`、没冻结 memtable 身份（DD-083 的坑） | `Arc<Version>` + `read_seq` 之后，各数据源迭代器**都可被 owned**，归并器可一路持有，无需重定位 |

反过来，如果三项分别立项，就会把 `entry 布局 + block 布局 + manifest 版本 + compaction
去重 + GC 水位 + 迁移工具` 这一套改五遍。**一次断代是最小总成本。**

## 2. v1 的既有事实（必须先钉住）

| 位置 | 现状 | 影响 |
|---|---|---|
| WAL record（01 篇 §5，`[0..8] seq`） | **有** seqno，批内 `seq + i` | 崩溃恢复能重建全序；但只在 `WAL` 里 |
| SST footer（§6.7） | `format_version: u16 = 1`（偏移 4），`flags`（偏移 6）全 0，`reserved[12]` 全 0 | 有版本位与保留位可用，**不需要移动任何既有字段** |
| SST meta block（§6.6） | tag 3 `seqno_range = [min,max]`（**文件级**） | 只能做"文件整体是否可能含目标版本"的粗筛，块内不可定位 |
| SST data block entry（§6.3） | `[shared u16][unshared u16][key_delta][ref 16B][inline]` | **无 seqno、无 flags**；52B/条是 DD-005 的定标值 |
| `ValueRef`（16B） | `kind(1) + seg_id(4) + offset(6) + len(4) + pad(1)` | 只剩 1B pad，**塞不进 8B 时间戳**（TTL 因此走 kind 扩展，见能力对齐立项 §M1b） |
| manifest header（§7） | `magic + version u16 + flags + seq u64 + counts` | 已持久化 `seq`；`version` 是**能力序号**（见 §4.3），v2 用 3 |
| DD-015 | "SST entry 不带 seqno，P2 再加回" | **本文档正式推翻它** |
| DD-046 / DD-047 / DD-056 | 明确"不实现 snapshot/get_at"、"不实现 write_async"、"scan 物化" | v2 重新打开这三项，但**只打开到能力边界**（见 §3.2） |
| DD-083 | `ScanSnapshot` 只冻结版本，不冻结 memtable 身份 → 跨 flush 会丢键 | v2 用 `read_seq` + `Arc<MemTable>` 消除该约束；这条 DD 的教训保留 |

一个容易被忽略的推论：`seqno_range` 是**文件级**的，purge/折叠时"某文件内最老版本是否
仍被快照需要"只能整文件判断。所以 v2 必须把 `seqno_range` 的语义从"诊断信息"升级为
**正确性信息**（compaction 与水位的判据），并加校验。

## 3. 目标与非目标

### 3.1 目标

1. data block 携带逐条 seqno（不改 `ValueRef`、不改 key 编码、不改 bloom）。
2. `Snapshot` 与 `snapshot_at(seqno)`：读路径按 `read_seq` 过滤。
3. compaction / vLog GC 按**最老活跃快照**保留版本，不误删也不必多留。
4. `write_async` + `CommitHandle`：显式弱持久化接口，`wait()` 语义明确。
5. owned 流式迭代器：一个 entry 一个 entry 地取，不重定位。
6. v1 库可直接读（不迁移也能用）；v1 引擎打开 v2 库**明确拒绝**（不是报损坏）。

### 3.2 非目标（写死，防止范围蔓延）

| 项 | 理由 |
|---|---|
| SSI / 写写冲突检测 | 单写者（DD-032/DD-058）没有写写冲突；引入 SSI 等于引入"多写者 + 回滚"，是另一个引擎 |
| 跨库 / 分布式事务 | 与格式无关，属服务层 |
| SQL 式隔离级别 | 只提供"快照读 + 单批原子写"，不承诺可串行化 |
| 借用式（borrowed）迭代器逃逸 | 生命周期无法安全跨 FFI；只提供 owned 迭代器 + 每批 `next()` |
| 历史版本无限保留 | `Options::num_versions_to_keep` 默认 1；只有被快照钉住的版本才保留 |
| 格式降级（v2 → v1） | 只提供"v1 → v2"单向迁移 |

## 4. 格式设计

### 4.1 block 容器：加 9 字节头（仅 data / index）

```
v2 data block:
[base_seqno: u64][block_flags: u8][entries ...][restart_offsets][统一 trailer]
                    └─ 位于压缩区内，block_flags bit0 = "entry 带 seqno delta"
```

- 9 字节头放在**压缩前的 entries 区最前面**（`compression` 仍作用于 `头 + entries + restart`），
  因此解压后第一件事就是取值，不需要二次解析。
- `block_type ∈ {0 data, 1 index}` 才带头；`bloom`(2)/`meta`(3) 不带头（它们没有 entries 区，
  且 trailer 已能自描述）。读侧顺序：`BlockHandle` → 读整块 → 从尾部解 trailer
  （`n_restarts/block_type/compression/ulen/crc` 共 14B）→ 按 `block_type` 决定是否跳头。
- index block 也带头，但 `base_seqno=0`、`flags=0`、delta 全 0（统一容器，避免两套解析器）。

### 4.2 entry：在 `unshared` 之后、`key_delta` 之前插入 varint delta

```
v2 entry:
[0..2]  shared: u16
[2..4]  unshared: u16
[4..]   seqno_delta: varint      entry.seqno = base_seqno + delta
[..]    key_delta: unshared 字节
[..]    ref: 16B
[..]    inline_value（ref.kind == Inline 时）
```

三个关键性质：

1. **绝对基准、非前向差分**：delta 相对 block 的 `base_seqno`，所以**任意 restart 点
   都能独立解码**，restart 二分查找与区间内线性扫描的算法完全不用改。
2. **大小**：block 16KB、52B/条 ⇒ 每块约 300 条；一次 flush 的 seqno 跨度在同一块内
   通常 < 128 ⇒ **delta 占 1 字节**；极端情况（一次批量写 10 万条再 flush）落在单块的
   跨度也 < 2^14 ⇒ 2 字节。平均 **+1.2B/条 ≈ +2.3%**（52B → 53.2B）。
3. **没有 flags 字节**：v2 data block 里"每条都有 delta"是格式保证，不靠逐条标志位判定，
   少一次分支、少 1B/条。

`base_seqno` 取该块**首条 entry 的 seqno**（不是文件最小值），使 delta 非负且最小。

### 4.3 footer / manifest / ValueRef / vLog

| 结构 | v2 变更 | 兼容性 |
|---|---|---|
| SST footer | `format_version = 2`；`flags` bit0 = `entries_have_seqno` | v1 读 v2：`format_version ≤ 支持版本` 的检查直接拒绝（既有逻辑，无需新增判断） |
| `ValueRef` | **不变**（16B） | 关键约束：只加 seqno 不改 ref，否则每条 +8B |
| vLog 段 / entry | **不变** | 多版本 = 多条 ref 指向不同 vLog entry，天然支持 |
| manifest header | `version = 3` | v1 引擎看到 ≥2 即报 `EBONY_ERR_FORMAT_UNSUPPORTED`（新增错误码 13）；v2 引擎接受 1/2/3 |
| manifest edit | 新增 tag `SetMinRetainedSeqno`（**可选**，仅用于"快照水位持久化"的调试与校验；正确性不依赖它，因为快照是运行时状态） | 只增 tag |

**为什么 manifest 是 3 而不是 2**：manifest `version` 是**能力序号、只增不复用**，必须
现在就把编号一次分配到底，否则两项立项的落地顺序会决定编号含义。分配如下（两份立项
共用这张表）：

| manifest `version` | 含义 | 归属 |
|---|---|---|
| 1 | v1 基线（`RefKind` 0..3，SST entry 无 seqno） | 现状 |
| 2 | 可能出现 `RefKind` 4/5（逐条 TTL） | 能力对齐立项 M1b |
| 3 | SST entry 逐条携带 seqno（含 2 的全部能力） | 本文档 F1 |

规则：写盘时取"本库实际用到的最高能力"；引擎**接受** ≤ 自身支持的最高版本，**拒绝**更高
版本并报 13。SST footer 的 `format_version` 是**独立**的编号空间（`2` = entry 带 seqno），
不要和 manifest 的 `version` 混读。

**为什么快照水位不持久化**：进程重启后快照句柄不存在，最老水位回到 `last_seqno`。
把它写进 manifest 只会制造"重启后仍禁止回收"的假象。

### 4.4 兼容矩阵

| 引擎 \ 目录 | v1 目录 | v2 目录 |
|---|---|---|
| v1 引擎 | 读写 | **拒绝打开**（`FORMAT_UNSUPPORTED`，message 指向迁移工具） |
| v2 引擎 | 读写（按文件 footer 版本逐文件判定，**混合目录也支持**） | 读写 |

混合目录（v2 引擎写了新文件到 v1 目录）**允许但建议迁移**：一旦产生 v2 文件，目录就
只能由 v2 引擎打开。`Options::allow_v1_files_in_v2_dir` 默认 true，设为 false 可在
测试里强制"目录纯净"。

**读 v1 文件时的虚拟 seqno**：v1 文件的 entry 没有逐条 seqno，读路径统一取该文件
`meta.seqno_range.max` 作为**文件级虚拟 seqno**。这条规则不是权宜之计，而是与 §4.5 的
迁移分配规则**完全同构**（同一文件共享一个 seqno），因此"混读"与"迁移后读"结果一致 ——
这是混合目录能安全存在的唯一理由。若两者不一致，就必须禁止混合目录。

### 4.5 迁移（v1 → v2）

`ebony-migrate --to-v2 <dir>`：独占打开 → 逐层全量重写 → 原子切换。

**迁移的核心难点是给历史数据补 seqno**，因为 v1 的"新"由**层序**定义而不是 seqno。
必须保持 v1 的查找优先级完全不变，否则迁移会静默改变读结果。

规则：把所有文件按 **v1 查找优先级**排序（L0 内按文件 id 降序 = 新者在前，随后 L1、L2…），
按此顺序**分配递减的 seqno**，同一文件内所有 entry 共享该 seqno：

```
seq(file_k) = BASE - k        (k = 0,1,2,... 为优先级序号，BASE = 当前 manifest last_seqno)
新写入的 seqno 从 BASE + 1 起
```

同一文件内 entry 共享 seqno 是安全的：v1 里同一文件内 key 唯一（compaction 保证），
不存在"同文件内同 key 两版本"，所以不需要文件内定序。

**验收门槛（硬）**：迁移前后对 10 万键全量 `scan` 逐 key/逐 value 比对必须**完全一致**；
再跑 1000 组随机 `get` 对比 v1 引擎的结果。

## 5. 读路径改造

### 5.1 可见性判定

```rust
// 每个数据源（memtable / L0 文件 / Ln 文件）内部的 entry 迭代
fn visible(entry_seqno: u64, read_seq: u64) -> bool { entry_seqno <= read_seq }
```

- 同一 key 在多个文件出现：按 `seqno` 取**最大且 ≤ read_seq** 者；`read_seq` 相同时
  按 v1 既有层序裁决（迁移数据会出现同 seqno，见 §4.5）。
- 层内提前返回（early-return）优化**保留**，但判据从"层序"升级为
  `file.seqno_range.max <= read_seq` 才允许早退 —— 这是 v2 最容易被写错的地方，
  必须有针对性单测（见 §9）。
- **每文件 `seqno_range` 从诊断信息变为正确性信息**：加载时校验
  `meta.seqno_range == [min(entry.seqno), max(entry.seqno)]`，不一致 = 损坏（`verify` 报出）。

### 5.2 `Snapshot`

```rust
pub struct Snapshot { /* Arc<Version>, read_seq, Arc<MemTable> 冻结集 */ }

impl DB {
    pub fn snapshot(&self) -> Snapshot;                        // 当前 read_seq
    pub fn snapshot_at(&self, seqno: u64) -> Result<Snapshot, Error>; // 历史时间点
}
impl Snapshot {
    pub fn seqno(&self) -> u64;
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    pub fn scan(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error>;
    pub fn cursor(&self, lo: &[u8], hi: &[u8]) -> SnapshotCursor;
}
```

- `snapshot_at(seqno)` 只允许 `seqno >= min_retained_seqno`，否则 `EBONY_ERR_SNAPSHOT_TOO_OLD = 14`。
  这个错误**必须显式**：静默返回"更新的值"是最坏的失败模式。
- **与 M0 的分工**：当前视图快照（`DB::snapshot()` / `ebony_snapshot_new`）已在
  [能力对齐立项](2026-12-15-capability-alignment-plan.md) §M0.4 落地，v1 就能用。
  v2 的增量只有三件事：`snapshot_at` 能取历史时点、读路径按 `read_seq` 过滤而不是
  靠层序、compaction/vLog GC 按水位保留版本。快照这个概念本身不是 v2 引入的。
- `Snapshot` 持有 `Arc<DbInner>` 与 `Arc<Version>`/`Arc<MemTable>`，因此**可以比
  `ebony_db_t` 活得久**（与游标的生命周期规则不同，需在 `ebony.h` 里写明差异）。
- 活跃快照数与最老水位进入 `stats()`：`snapshot_count`、`min_retained_seqno`、
  `retained_versions`。

C ABI（只增符号，不改既有签名；`ebony_snapshot_t` 是 M0 就引入的新不透明类型，v2 **在
同一类型上加** `_new_at`/`_seqno`，不造第二个快照类型。快照生命周期长于 `ebony_db_t`，
须在 `ebony.h` 顶部与游标的规则并列写清）：

```c
/* M0 已提供（当前视图）：new / free / get / multi_get / cursor_new */
int32_t  ebony_snapshot_new(ebony_db_t *db, ebony_snapshot_t **out, ebony_error_t *err);

/* v2 新增 */
int32_t  ebony_snapshot_new_at(ebony_db_t *db, uint64_t seqno,
                               ebony_snapshot_t **out, ebony_error_t *err); /* 过旧 -> 14 */
uint64_t ebony_snapshot_seqno(const ebony_snapshot_t *snap);
```

M0 已有的 `ebony_snapshot_get/_multi_get/_cursor_new/_free`（与 `ebony_get`/游标同契约、
返回值由 `ebony_bytes_free` 归还）在 v2 里**签名与语义都不变**，只是快照内部多了 `read_seq`。
`ebony_snapshot_free` 之后该快照创建的所有游标失效 —— 与 `ebony_db_free` 的既有措辞一致。

### 5.3 compaction 与 vLog GC 的水位

| 机制 | v1 | v2 |
|---|---|---|
| compaction 折叠同 key 版本 | 总是只留最新（无版本概念） | 保留 `seqno >= min_retained_seqno` 的所有版本，再按 `num_versions_to_keep` 截断 |
| 文件是否可整文件丢弃 | 被更新层完全覆盖即可删 | 还要满足 `seqno_range.max < min_retained_seqno` 或没有任何快照可见版本 |
| vLog 判活 | 按"当前版本的 ref 集合" | 按"**所有被保留版本**的 ref 集合"—— 漏掉会让老快照读到已回收的段（`EBONY_ERR_CORRUPT`） |
| 快照持有过久 | — | 水位不前移 ⇒ 保留版本变多 ⇒ 空间放大。`stats()` 暴露 `retained_versions`，由调用方负责及时 `drop` 快照 |

**这是 v2 最大的运维风险**：一个忘记释放的快照会让磁盘无限增长。对策：
`Options::max_snapshot_age`（默认 `None`）+ `stats()` 显式指标 + 文档醒目标注。

## 6. 写路径改造（异步提交）

```rust
pub struct CommitHandle { /* commit_seqno, 共享状态 */ }
impl CommitHandle {
    pub fn seqno(&self) -> u64;
    pub fn wait(self) -> Result<(), Error>;      // 返回时 durable_seqno >= commit_seqno
    pub fn wait_timeout(self, d: Duration) -> Result<bool, Error>;
}
impl Db {
    pub fn write_async(&self, batch: WriteBatch) -> Result<CommitHandle, Error>;
}
```

语义（必须逐条写进公开文档）：

1. `write_async` 返回时：记录**已写入 WAL 缓冲区并 flush 到 OS**（因此崩溃后仍可由
   OS 缓存落盘，但**掉电会丢**），已进 memtable（因此**读己之写**成立）。
2. `wait()` 返回时：`WAL` 已 `fsync`（`sync_writes=true` 时等价于 `write` 的保证）。
3. `write` 的老语义（DD-008：返回即 fsync）**不变**。两个接口并存，调用方显式选择。
4. 进程内可见性：memtable 写入即对后续读可见；快照按 `seqno` 判定，因此
   "已可见未持久"的状态在语义上是自洽的（`snapshot().seqno()` 可能大于 `durable_seqno`）。
5. 关闭时：`close()` 会 `fsync` 全部未完成的提交；`CommitHandle` 在 `close` 之后
   `wait()` 返回 `EBONY_ERR_CLOSED`（新增错误码 15）。

C ABI **不新增句柄类型**：用"返回 commit seqno + 按 seqno 等持久化"表达 `CommitHandle`，
这样即使句柄已被 Go 侧 GC 掉，等待仍然可用（seqno 是纯值）：

```c
int32_t ebony_write_async(ebony_db_t *db, const ebony_op_t *ops, size_t n_ops,
                          uint64_t *out_commit_seqno, ebony_error_t *err);
int32_t ebony_wait_durable(ebony_db_t *db, uint64_t commit_seqno, uint64_t timeout_ms,
                           int32_t *out_done, ebony_error_t *err);
                          /* timeout_ms = UINT64_MAX 表示永久等待；out_done=0 表示超时未持久 */
uint64_t ebony_durable_seqno(const ebony_db_t *db);   /* 供 metrics 与自检使用 */
```

Go 绑定对 `CommitHandle` 用 `Handle{seqno, db}` + `Wait()/WaitTimeout()` 糖化，
`db` 已关闭时 `Wait()` 映射到 `EBONY_ERR_CLOSED`。

**组提交与"无后台线程"的冲突（决策门）**：v1 没有后台线程（DD-058）。朴素的异步提交
（每个写者自己 fsync）在并发下没有收益，因为 fsync 无法合并。要真正拿到吞吐，需要
**fsync leader**：某个调用方线程在自己 fsync 前把已写 WAL 的其他提交一起带走，其余线程
在条件变量上等。这不需要"后台线程常驻"，但确实引入了**跨线程协调**。

因此 F3 之前必须做一个二选一：

| 方案 | 收益 | 代价 | 结论 |
|---|---|---|---|
| A. 只做"单线程异步"：`write_async` + `wait()`，fsync 由 `wait()` 的调用线程做 | 延迟隐藏（写者可以先干别的再等） | 并发吞吐无提升 | 可接受的最小实现 |
| B. fsync leader + 等待队列 | 并发写吞吐可接近 bbolt/badger 的组提交水平 | 引入跨线程状态机、关闭时序、锁顺序风险 | 需在 F3 评审上单独批准 |

**默认按 A 落地**；B 作为 F3 的可选增量，未批准则不做。这条写进文档是为了防止
"异步提交"变成"悄悄改了并发模型"。

## 7. 流式迭代器

v1 的 `scan()` 物化 `Vec`（DD-056），`ScanCursor` 按批返回但每批重定位。v2 的增量：

```rust
pub struct StreamIter { /* holds Arc<Version>, Arc<MemTable>, read_seq, 各源迭代器, 小顶堆 */ }
impl Snapshot { pub fn iter(&self, lo: &[u8], hi: &[u8]) -> StreamIter; }
impl StreamIter { pub fn next(&mut self) -> Result<Option<EntryRef<'_>>, Error>; }
```

- **owned 归并器**：每个源（memtable skiplist 迭代器持 `Arc<MemTable>`；SST 迭代器持
  `Arc<SstReader>`/mmap 句柄）都是 owned，因此不需要自引用或 unsafe。
- 内存 = 每源一个已解压 block（16KB）× 源数（默认最多 7 层 + 1 memtable ≈ 128KB），
  与区间大小无关。
- 收益量化后才做：批大小 ≥4096 时重定位成本 <0.1%，**只有小批高频迭代才有明显收益**。
  所以 F4 的准入条件是"先给出 F2 之后 `ScanCursor` 每批重定位的实测开销"。
- `EntryRef<'_>` 仍然是**借用**，只在 `next()` 的调用栈内有效 —— 这一点不妥协
  （跨 FFI 一律走"填到调用方缓冲"或"拷出"）。

## 8. 分期与 DoD

| 阶段 | 内容 | DoD |
|---|---|---|
| **F0 设计冻结** | 格式 v2 文档、兼容矩阵、迁移 seqno 分配规则、水位规则、异步提交 A/B 决策 | 三份 DD 落库（DD-099~101）；`ebony-inspect` 能识别 `format_version=2` 并打印头信息（纯读，不需要写路径） |
| **F1 格式与读写路径** | block 头 + entry delta、footer/manifest 版本、迁移工具、`verify` 扩展 | v1 目录可读写且全量回归通过；迁移后逐 key 一致；新库 v1 引擎报 `FORMAT_UNSUPPORTED`；100B/4KB 各 workload 回退 ≤3% |
| **F2 快照** | `Snapshot`/`snapshot_at`、快照游标、compaction 与 vLog GC 水位、`stats` 指标 | 快照隔离矩阵全绿（§9）；快照钉住时 vLog 段不被误删；`SNAPSHOT_TOO_OLD` 正确触发；C ABI `ebony_snapshot_*` 全通 |
| **F3 异步提交** | `write_async`/`CommitHandle`（方案 A） | 掉电测试：`wait()` 返回后的数据 100% 可恢复；未 `wait()` 的数据允许丢且**不得损坏库**；`close` 时序用例；C ABI `ebony_write_async`/`ebony_wait_durable` 超时与关闭后返回码正确 |
| **F4 流式迭代器** | `Snapshot::iter()` owned 归并器 | 与 `Snapshot::scan` 逐条一致；峰值内存与区间无关（1GB 区间 RSS 增量 <2MB）；小批迭代吞吐 ≥ `ScanCursor` 的 1.5×（否则砍掉） |

依赖：`F0 → F1 → F2 → {F3, F4}`。F3 与 F4 无相互依赖。

## 9. 验收矩阵（正确性优先）

| 类别 | 用例 | 判据 |
|---|---|---|
| 可见性 | 写 k=v1 → 取快照 S → 写 k=v2 → S.get(k)=v1，DB.get(k)=v2 | 断言精确值 |
| 快照 + compaction | 取快照后强制全层 compaction，S 仍读到 v1 | 不丢、不复活 |
| 快照 + flush | 快照期间 flush + 新增 L0 文件，快照读结果不变 | 覆盖 DD-083 的坑 |
| 快照 + vLog GC | 快照可见的老版本在 vLog 中，跑 `VlogGC()` 后仍可读 | 无 `CORRUPT` |
| 水位 | 释放全部快照后 compaction，`retained_versions` 回落到 1 | 空间不残留 |
| 过期快照 | `snapshot_at(已回收的 seqno)` | 返回 `SNAPSHOT_TOO_OLD`，不返回错值 |
| 迁移 | v1 库 10 万键 → 迁移 → 全量比对 + 1000 组随机 get | 逐字节一致 |
| 混合目录 | v1 文件 + v2 文件共存 | 读结果与纯 v2 一致 |
| 降级拒绝 | v1 引擎（`git tag` 版二进制）打开 v2 目录 | `FORMAT_UNSUPPORTED`，库未被修改 |
| 崩溃 | 各阶段 `kill -9`（flush 中 / manifest 提交中 / fsync 前） | 恢复后 `seqno` 单调、无撕裂、`verify` 通过 |
| 并发 | 4 线程读快照 + 1 线程写 10 万条 | 快照侧结果与开始时一致；无死锁 |

## 10. 性能预算（不达标即回退设计）

| 项 | 预算 | 依据 |
|---|---|---|
| 键侧开销 | +1.2B/条（52 → 53.2B，+2.3%） | varint 均值 1.2B（§4.2） |
| `write`（100B，1,075,387 ops/s 基线） | 回退 ≤3% | 只多写 1B/条，CRC 与 IO 不变 |
| `get_hit`（402,706 ops/s / p50 2µs） | 回退 ≤3% | 每条多一次 varint 解码（~1ns） |
| `scan_copy`（2,603,068 ops/s） | 回退 ≤5% | 顺序解码，分支可预测 |
| `seek_copy256`（3,629,891 ops/s） | 回退 ≤5% | restart 点可独立解码，算法不变 |
| 空间放大 | ≤1.03× | 与键侧开销一致 |
| 快照存在时 | 空间放大 ∝ 活跃快照数 × 修改量 | 由 `retained_versions` 观测 |

4KB（inline 95,033 / vlog 251,156 ops/s）与 `mixed`（440,560 / 39,529 / 198,810）同样
按 ≤3~5% 卡。测法沿用 [三方报告](../bench/2026-12-15-ebony-vs-bbolt-badger.md) 的口径
（独立进程、绑核、`drop_caches`、3 轮中位数与 CV）。

## 11. 风险

| 风险 | 影响 | 对策 |
|---|---|---|
| 层内 early-return 判据写错（用层序而不是 `seqno_range`） | 历史快照读到新值 = 静默错数据 | 该分支单独单测 + `verify` 校验 `seqno_range` 与 entry 一致；review 必须点名这一处 |
| 忘记释放快照 | 磁盘无限增长，最终写停顿 | `stats()` 暴露 `retained_versions`/`min_retained_seqno`；`max_snapshot_age` 可选硬上限 |
| compaction 保留版本 × vLog 判活 | 误删老版本仍在引用的 vLog 段 → `CORRUPT` | 判活集合从"当前版本"扩到"保留版本"；用 §9 的快照+GC 用例钉住 |
| 迁移 seqno 分配破坏优先级 | 迁移后读结果变化 | 按 v1 查找优先级递减分配（§4.5）+ 逐 key 比对硬门槛 |
| 异步提交悄悄引入跨线程协调 | 并发模型与 DD-058 冲突，关闭时序复杂 | 默认方案 A（单线程异步）；方案 B 必须单独评审批准 |
| 格式断代吓退现有用户 | 升级顾虑 | v1 目录**不迁移也能用**（v2 引擎逐文件读 v1）；只需迁移一次以获得新能力；提供 `--to-v2` 与 `verify` |
| block 头破坏既有 block 解析器 | 读路径全面回归 | 头只在 `block_type ∈ {0,1}` 存在，解析顺序固定（trailer 先行）；`sst_block.rs` 现有 18 个用例全部保留并新增 v2 用例 |

## 12. DD 变更（待写入 `docs/design/detailed/README.md`）

| 编号 | 内容 |
|---|---|
| **DD-015（推翻）** | 原文"SST entry 不带 seqno，P2 再加回" → 由 DD-099 取代 |
| **DD-046（重开）** | 从"不实现 snapshot/get_at"改为"v2 实现 `Snapshot`/`snapshot_at`，边界见 §5.2" |
| **DD-047（重开）** | 从"不实现 write_async/CommitHandle"改为"v2 实现方案 A，`wait()` = fsync" |
| **DD-056（部分重开）** | `scan()` 的物化语义保留；新增 owned 流式迭代器 `StreamIter`（不提供借用逃逸） |
| **DD-083（吸收）** | `ScanSnapshot` 的"冻结 memtable 身份"教训保留，实现由 `read_seq` + `Arc<MemTable>` 取代 |
| DD-099 | v2 block 头 + entry seqno varint delta：绝对基准使 restart 可独立解码，+1.2B/条 |
| DD-100 | 迁移的 seqno 分配遵循 v1 查找优先级（递减分配，同文件共享 seqno） |
| DD-101 | compaction / vLog 判活以 `min_retained_seqno` 为水位；快照水位不持久化 |

manifest `version` 的编号（1/2/3）与"只增不复用"规则已登记为 **DD-102**，写在
[能力对齐立项](2026-12-15-capability-alignment-plan.md) §9（两文档共用，避免重复登记撞号）。

## 13. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-15 | v1.0 | 首版：确认三项（快照读/异步提交/流式迭代器）共用同一格式前置；给出 block 头 + varint delta 方案（+1.2B/条）、v1 可读兼容矩阵、迁移 seqno 分配规则、快照水位与 vLog 判活的运维风险，并把异步提交的组提交做成显式决策门 |