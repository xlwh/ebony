# 格式 v2 立项：seqno / MVCC（快照读、异步提交、流式迭代器）

> 版本：v2.0（2026-12-19，**设计定稿**；v1.0 为 2026-12-15 立项稿）
> 状态：定稿待评审。本版是迭代计划 [S6](2026-12-19-perf-func-iteration.md) §7 的交付物，
> **不含实现**；评审通过后另开迭代实现。
> 起因：三方对比（[能力与性能报告](../bench/2026-12-15-ebony-vs-bbolt-badger.md)）里，
> 快照读、异步提交、流式迭代器这三项**不是缺接口，是格式取舍**：v1 的 SST entry 没有
> seqno（DD-015），因此"某时刻的可见版本"根本无法在磁盘上表达。补接口只会造出一个
> 语义不可靠的 API。
> 结论：单独立项，一次格式断代解决三项；不与
> [能力对齐立项](2026-12-15-capability-alignment-plan.md) 混做。
> 本文档只到"设计 + 分期 + 验收"深度，**不含排期**。
>
> **v2.0 相对 v1.0 的差异（评审请重点看这四条）**
> 1. DD 编号从草案里的 `DD-099~101` 改为 **`DD-128~130`**，并新增 `DD-131`（`watch`）、
>    `DD-132`（group commit）；原因见 §13 开头：`099~101` 是 DD 台账里的空号，
>    插入历史序列会让"按编号读台账"的顺序与实际决策顺序错位。
> 2. 组提交方案编号统一为 **G0 / G1 / G2**，**取代** v1.0 §6 的"方案 A/B"（两处编号含义相反，
>    见 §6.1 的对照表）。
> 3. 新增 §5.4 `watch(since_seqno)`：订阅从"只收订阅之后"升级为"可从 seqno 补齐"。
> 4. 新增 §12 失败与回滚方案；§6.1 补入 .93 上实测的 fsync 成本（决定 G1 的收益上限）。

## 0. 一句话结论

v1 的 WAL 每条记录**已经带 seqno**，SST 文件的 meta block **已经记了 `seqno_range`**，
但**逐条 entry 没有 seqno** —— 于是 flush 那一刻，逐 key 的版本信息被永久丢弃。
v2 只做一件事：**在 data block 里把 seqno 按"块基准 + 逐条 varint delta"写回去**，
代价约 +1~2 字节/条；然后快照读、`watch(since_seqno)` 补齐、异步提交、owner 化流式迭代器
都是它的下游收益。

## 1. 为什么要合成一个格式版本

四项诉求的**前置条件完全相同**：每个 key 在磁盘上要能区分"哪个版本更晚"。

| 诉求 | 没有 seqno 时的真实障碍 | 有了 seqno 之后 |
|---|---|---|
| 快照读 / `NewTransactionAt` | 无法回答"该 key 在 ts 时刻的值"；`seqno_range` 只是文件级范围，块内无法定位 | 读路径加一个谓词 `entry.seqno <= read_seq`，同 key 取最大者 |
| `watch(since_seqno)` 补齐 | 订阅只能"从此刻起"收（DD-098）；订阅时刻之前的变更不可取回 | 在 SST 上按 `seqno > since` 做窗口扫描，得到净变更（§5.4） |
| 异步提交 | "已写 WAL 但未 fsync"与"已持久"必须用**同一个全序**区分，否则 `wait()` 返回后读者没法判断可见性边界 | 提交点 = `commit_seqno`；`wait()` = 等到 `durable_seqno >= commit_seqno` |
| 流式迭代器 | v1 的 `ScanCursor` 已按批返回（峰值内存 ∝ 批大小），但它必须"每批重新定位"，因为它只冻结了 `Version`、没冻结 memtable 身份（DD-083 的坑） | `Arc<Version>` + `read_seq` 之后，各数据源迭代器**都可被 owned**，归并器可一路持有，无需重定位 |

反过来，如果分别立项，就会把 `entry 布局 + block 布局 + manifest 版本 + compaction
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
3. `watch(since_seqno)`：可从历史 seqno 补齐净变更（§5.4）。
4. compaction / vLog GC 按**最老活跃快照**保留版本，不误删也不必多留。
5. `write_async` + `CommitHandle`：显式弱持久化接口，`wait()` 语义明确。
6. owned 流式迭代器：一个 entry 一个 entry 地取，不重定位。
7. v1 库可直接读（不迁移也能用）；v1 引擎打开 v2 库**明确拒绝**（不是报损坏）。

### 3.2 非目标（写死，防止范围蔓延）

| 项 | 理由 |
|---|---|
| SSI / 写写冲突检测 | 单写者（DD-032/DD-058）没有写写冲突；引入 SSI 等于引入"多写者 + 回滚"，是另一个引擎 |
| 跨库 / 分布式事务 | 与格式无关，属服务层 |
| SQL 式隔离级别 | 只提供"快照读 + 单批原子写"，不承诺可串行化 |
| 借用式（borrowed）迭代器逃逸 | 生命周期无法安全跨 FFI；只提供 owned 迭代器 + 每批 `next()` |
| 历史版本无限保留 | `Options::num_versions_to_keep` 默认 1；只有被快照钉住的版本才保留 |
| CDC / 操作日志（可重放每一条写） | `watch` 补的是**窗口净变更**，不是操作序列；真正的 CDC 需要永不回收的 WAL 归档，属另一个子系统 |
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

`base_seqno` 取该块**首条 entry 的 seqno**（不是文件最小值）。

> **F1 落地修正（DD-128）**：首版写的"delta 非负"不成立 —— seqno 与 key 顺序无关，
> 同一块里 key 递增、seqno 可能忽大忽小，以首条 entry 为基准会遇到更小的 seqno
> 而下溢。实现改为 **zigzag varint**：|偏差| < 64 仍只占 1 字节，块内 seqno 单调时
> 与无符号写法逐字节相同，上面的 +1.2B/条预算不变。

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
| compaction 折叠同 key 版本 | 总是只留最新（无版本概念） | 保留最新 + `seqno >= retention_floor` 的全部版本 + **一条锚点**（`seqno <= floor` 的最大者，保证 `snapshot_at(floor)` 读得到）；保多少条由水位决定，不设 `num_versions_to_keep` 旋钮 |
| 文件是否可整文件丢弃 | 被更新层完全覆盖即可删 | 还要满足 `seqno_range.max < retention_floor` 或没有任何快照可见版本 |
| vLog 判活 | 按"当前版本的 ref 集合" | 按"**所有被保留版本**的 ref 集合"，且用 `RefRole::{Dead,Movable,Pinned}` 区分：只有 key **全局最新**版本的 ref 可搬移（搬移 = 新 seqno 回写 put，搬老版本会复活老值），`Pinned` 段整段跳过；漏掉会让老快照读到已回收的段（`EBONY_ERR_CORRUPT`） |
| 两个下界 | — | `reclaim_floor`（只增）管"`snapshot_at` 太旧报 14 / `watch` 太旧报 16"；`retention_floor`（无读者时 = `seqno+1`）管"留哪些版本"。混用会让无读者时每个版本都被当成锚点，GC 整轮空转 |
| 快照持有过久 | — | 水位不前移 ⇒ 保留版本变多 ⇒ 空间放大。`stats()` 暴露 `retained_versions`，由调用方负责及时 `drop` 快照 |

**这是 v2 最大的运维风险**：一个忘记释放的快照会让磁盘无限增长。对策：
`Options::max_snapshot_age`（默认 `None`）+ `stats()` 显式指标 + 文档醒目标注。

### 5.4 `watch(since_seqno)`：从"只收订阅之后"到"可从 seqno 补齐"

现状（DD-110 / DD-124，[watch.rs](../../ebony/src/watch.rs)）：写锁内把批次推进每个订阅的
`Mutex<VecDeque>`，满则丢最旧并累加 `dropped`；`ChangeBatch.seqno` 是**进程内投递批次号**
（从 1 开始、重启归零），并且 DD-098 明确"不追溯历史"——因为 v1 没有落盘 seqno，
"订阅时刻之前的变更"根本无从取回。

v2 之后这条限制可以去掉，但要**明确它不能去掉到什么程度**：

| 项 | 设计 | 理由 |
|---|---|---|
| 批次序号 | `ChangeBatch.seqno` 改为**该批最后一 op 的落盘 seqno**；新增 `Change.seqno`（批内单调） | 与 WAL/快照共用同一个全序，跨进程可比 |
| 补齐（catch-up） | `since_seqno < last_seqno` 时先做一次**窗口扫描**：在 memtable + 各层 SST 上取 `entry.seqno ∈ (since, now]`，同 key 取最大 seqno，墓碑 ⇒ `Delete` | 复用 §5.1 的可见性谓词；不引入第二种日志格式 |
| 补给的语义 | **净变更（state patch），不是操作重放**：窗口内同 key 多次写只报最后一次，写后删净则可能报 `Delete` 也可能不报（取决于窗口边界） | 承诺"操作序列"需要保留所有中间版本，等于让水位永不前移；净变更足以让消费者收敛到库状态 |
| 切换点 | 扫描结束时的 `up_to_seqno` 作为分界，实时队列只投 `> up_to_seqno` 的批次 | 两侧都按 seqno 单调去重，不需要额外的"切换屏障" |
| 保留水位 | Watcher 注册即把 `min_retained_seqno` 钉在 `since`（同 `SnapshotPin` 的 `Arc<AtomicU64>` 计数 + `Drop` 释放），compaction / vLog GC 按 §5.3 的规则保留 | 与快照同一套机制，不新增第二套水位 |
| 太旧 | `since_seqno < min_retained_seqno` ⇒ **`EBONY_ERR_SEQNO_TOO_OLD = 16`**（新增码） | 静默返回不完整结果是最坏失败模式 |
| 窗口成本 | 扫描量与"窗口内数据量"成正比，**不是 O(1) 增量**；超过 `Options::watch_max_catchup_bytes`（默认 256MiB）直接报 16 | 诚实：做不到就在入口报错，不返回半份结果 |

```rust
pub struct Watcher { /* Arc<DbInner>, since_seqno, Subscription, 水位 pin */ }
pub struct WatchBatch { pub up_to_seqno: u64, pub entries: Vec<Change> }

impl DB {
    /// since_seqno == u64::MAX 表示"只看新写"（等价于现在的 subscribe）。
    pub fn watch(&self, since_seqno: u64) -> Result<Watcher, Error>;
}
impl Watcher {
    pub fn since_seqno(&self) -> u64;
    pub fn min_retained_seqno(&self) -> u64;
    pub fn poll(&self, timeout: Duration) -> Result<Option<WatchBatch>, Error>;
}
```

C ABI（只增符号，不改 `ebony_subscribe*`）：`ebony_watch_new(db, since_seqno, ...)`、
`ebony_watch_poll(...)`、`ebony_watch_free(...)`；`since_seqno = UINT64_MAX` 时行为与
`ebony_subscribe_v2` 一致（含 `dropped` 计数语义：慢消费者丢批次、不拖慢写）。
**不做**的事：不提供"恰好一次"、不提供跨库全序、不把 `drop_range` / compaction / vLog GC
变成事件（沿用 DD-110 的边界）。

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

### 6.1 组提交的三种形态（G0 / G1 / G2）

v1 的写路径里 `fsync` 持在 `write_mu` + `core` 写锁**双重锁内**（[db.rs](../../ebony/src/db.rs)
的 `write_staged` → `Core::write_inner`），每批最多 2 次 fsync，**批与批之间不可能合并**。
所以"异步提交"要真正拿到吞吐，问题不是 API 形状，而是**fsync 归谁做、能不能合并**。

| 编号 | 形态 | 收益 | 代价 | 结论 |
|---|---|---|---|---|
| **G0** | 只做单线程异步：`write_async` 追加 WAL 后返回，fsync 由 `wait()` 的调用线程做 | 延迟隐藏（写者可以先干别的再等） | 并发吞吐**零提升**（fsync 仍按批发生） | 允许作为退化实现，不单独交付 |
| **G1** | **合并 fsync**：fsync 移出 `write_mu`；抢到 `wal-sync-mu` 的线程成为 leader，把"已追加到哪"的 target 一次带走，其余线程在 condvar 上等 | 并发写吞吐 ≈ N 倍（N = 同组写者数），且顺带摊薄 4KB 对齐写 | 引入一个跨线程状态机（leader/跟随者、target 单调、失败广播），但**不需要常驻后台线程** | **默认落地**（本迭代评审通过的方案） |
| **G2** | **异步 ack**：常驻 committer 线程负责"追加 + fsync"，`write_async` 只入队即返回 | 写调用线程几乎零阻塞，吞吐上限最高 | 队列无界会 OOM、有界要新增背压语义（`STALLED` vs 阻塞）、关闭时序与 bg worker 叠加、崩溃窗口从"未 fsync"扩大到"未追加" | **本迭代不批准**，留在 F3 评审门后 |

**术语统一**：v1.0 §6 的"方案 A / 方案 B"作废。v1.0 的 A（fsync 由 `wait()` 调用线程做）
= 本文的 **G0**；v1.0 的 B（fsync leader + 等待队列）= 本文的 **G1**。迭代计划 §7 写的
"方案 A（合并 fsync）优先 / 方案 B（异步 ack）需评审"对应本文的 **G1 / G2**。
两处历史编号含义相反，读旧文档时以本表为准。

### 6.2 为什么 G1 而不是 G2：.93 上的 fsync 成本

测量（2026-12-19，`.93`：Ryzen AI 9 HX 370 / 27GB / WD SN540 NVMe / ext4；
`taskset -c 18`，`fillseq --num 20000 --value_size 100 --inline_max 512 --flush_sync 1`，
`sync=1/0` 逐轮交替，每轮前 `sync` + `drop_caches`，同一二进制）：

| 轮 | `--sync 1`（每批 1 次 fsync） | `--sync 0`（不 fsync） |
|---|---|---|
| r1 | 10.715s / 1,866 ops/s / p50 354.3µs / p99 2140.4µs / max 33.4ms | 0.026s / 778,367 ops/s / p50 0.4µs / p99 0.6µs |
| r2 | 7.628s / 2,622 ops/s / p50 352.6µs / p99 603.6µs / max 23.9ms | 0.027s / 744,069 ops/s / p50 0.4µs / p99 0.6µs |
| r3 | 7.579s / 2,639 ops/s / p50 352.6µs / p99 535.7µs / max 8.5ms | 0.028s / 712,095 ops/s / p50 0.4µs / p99 0.6µs |

（r1 的 `sync=1` 是首轮冷盘，明显偏离；按中位轮 r3 取结论。）

四条结论：

1. **单次 fsync ≈ 353µs（p50）**，而引擎侧一条 put 只要 0.4µs —— 差距约 900 倍。
   耐久性成本几乎全部是 fsync，不是编码/写盘。
2. **每批一次 fsync 把单线程写吞吐压掉约 282×**（2,639 → 744,069 ops/s）。
   这就是 G1 的收益空间：只要同组有 N 个写者，等于把这 282× 折掉 N 份。
3. **`sync=1` 的物理写放大 = 88,203,264B / 20,000 条 ≈ 4.4KB/条**，而数据本身只有
   ~2.5MB ⇒ 约 35×：每条 100B 的记录都要带出一个 4KB 块。合并 fsync 会让 N 条记录
   共享同一个块，顺带把这项写放大摊掉。
4. `sync=0` 的 p99 只有 0.6µs，说明**当前写路径的非耐久部分没有隐藏成本**——
   优化空间全在 fsync 的合并方式上（不是 WAL 编码、不是 memtable）。

据此：**G1 优先**。G2 的额外收益（写调用线程不阻塞）在 fsync 已被合并后可忽略，
却要新增常驻线程 + 背压 + 关闭时序，收益/风险不成立。

### 6.3 G1 的实现约束（评审必须逐条确认）

1. **fsync 必须在 `write_mu` 之外**。放在里面就等于没有并发写者能挤进同一组，
   G1 退化为 G0。写锁内只做：分配 seqno → 追加 WAL → 写 memtable → 记 target。
2. **追加顺序 = seqno 顺序**，由 `write_mu` 保证。leader 只需把 WAL 的写入游标快照
   当作 target：多带上的批只是多一份耐久性，不破坏正确性。
3. **新增锁 `wal-sync-mu`**（只在 leader 之间互斥，不阻塞 append）。锁序固定为
   `db-write-mu → wal-sync-mu`，且**两者都不与 `core` 写锁嵌套**（fsync 期间一个锁都不持）。
   这与 [lock-order.md](../ops/lock-order.md) 的既有层级一致，需在其中登记。
4. **`durable_seqno` 单调推进**（原子），`wait_durable` 等 condvar；`wait` 只等"≥ target"，
   不关心是哪一轮 leader 完成的。
5. **WAL 轮转 / `flush` / `close` 必须先 drain**：置"禁止新 sync"标志 → 等当前 leader 退出 →
   自己 fsync 再 rename。否则 leader 可能对着已被 rename 的 fd 做 fsync（返回成功但
   新文件没落盘）。
6. **失败广播**：leader 的 fsync 失败要唤醒**同组全部** waiter 并让它们拿到同一个错误
   （它们等的是同一次 fsync），同时库转 fail-stop 只读（与 DD-084 的 IO 错误口径一致）。
7. **`write`（同步写）不改语义**：返回仍然等于"已 fsync"。实现改为"追加后作为
   leader，或作为跟随者等这一轮完成" ⇒ DD-008 的保证不变，只是同一时刻的多个写者
   共享一次 fsync。

### 6.4 与 S1 `flush_sync` 的关系（两条正交的开关）

| 开关 | 管什么 | 失败/失误的后果 |
|---|---|---|
| `Options::sync_writes`（默认 true） | 写返回前是否 fsync WAL | 关掉 = 掉电丢已 ack 的写 |
| `Options::flush_sync`（S1，默认 true） | flush 出的 SST 是否 `fsync` 后才提交 manifest | 关掉 = 掉电后 SST 可能不完整，但 **WAL 仍在**，恢复靠重放 |
| group commit（G1） | 多个写者**共享**一次 WAL fsync，不改任何单批语义 | 只是吞吐手段；`flush_sync=false` + G1 仍然保证"write 返回即可恢复" |

这条必须写进公开文档，否则容易被读成"开了 group commit 就可以关 `sync_writes`"。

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

> **F4 落地修正**（三条，均不改变上面的语义）：
> 1. 自引用确实没有出现：`MemCursorOwned` 不在自己身上缓冲借用 arena 的 `Entry`，
>    而是每行把 user key 拷进复用缓冲，值字节只在 `take_into` 时从 arena **直接**
>    拷进 `RowBuf`（不经中转）。但"持 `Arc` 且不借用 `&SkipList`"这一点仍然需要
>    `OwnedSkipIter` 保存**已发布节点的裸指针**并沿第 0 层前进 —— 与既有 `SkipIter`
>    完全同一套 unsafe 依据（节点只增不删、`Acquire` 可见性），不是新的自引用技巧。
>    `MemTable.list` 随之改为 `Arc<SkipList>`（`insert` 本就吃 `&self`、走内部可变性，
>    写路径零改动）。
> 2. `Snapshot::iter` 在本实现的落地名字是 `DB::stream_iter` / `ReadHandle::stream_iter`：
>    快照类型是 `ScanSnapshot`，它不带 vLog 句柄，解值仍需 `ReadHandle`。
> 3. 每行一次**极短读锁**（只为读 vLog 与判 TTL，持锁时长与单行同量级），批间不持锁；
>    因此 `StreamIter` 可独立于 `DB` 存活，且长区间迭代不阻塞写。

## 8. 分期与 DoD

| 阶段 | 内容 | DoD |
|---|---|---|
| **F0 设计冻结** | 格式 v2 文档、兼容矩阵、迁移 seqno 分配规则、水位规则、组提交 G0/G1/G2 决策 | 四份 DD 落库（DD-128~132）；`ebony-inspect` 能识别 `format_version=2` 并打印头信息（纯读，不需要写路径） |
| **F1 格式与读写路径** | block 头 + entry delta、footer/manifest 版本、迁移工具、`verify` 扩展 | v1 目录可读写且全量回归通过；迁移后逐 key 一致；新库 v1 引擎报 `FORMAT_UNSUPPORTED`；100B/4KB 各 workload 回退 ≤3% |
| **F2 快照与 `watch`** | `Snapshot`/`snapshot_at`、快照游标、compaction 与 vLog GC 水位、`watch(since_seqno)` 补齐、`stats` 指标 | 快照隔离矩阵全绿（§9）；快照钉住时 vLog 段不被误删；`SNAPSHOT_TOO_OLD` / `SEQNO_TOO_OLD` 正确触发；C ABI `ebony_snapshot_*` / `ebony_watch_*` 全通 |
| **F3 组提交** | `write_async`/`CommitHandle` + **G1 合并 fsync**（`wal-sync-mu`） | 掉电测试：`wait()` 返回后的数据 100% 可恢复；未 `wait()` 的数据允许丢且**不得损坏库**；8 线程并发时 fsync 次数 < 写批次数；`close` 时序用例；C ABI `ebony_write_async`/`ebony_wait_durable` 超时与关闭后返回码正确 |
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
| `watch` 补齐 | 写 1000 条 → 记 `seqno` → 再写 100 条 → `watch(seqno)` | 恰好拿到那 100 条净变更，`up_to_seqno` = 本次 `last_seqno` |
| `watch` 与实时切换 | 补齐进行中继续写 | 补齐与实时不重不漏（按 seqno 去重） |
| `watch` 太旧 | compaction 回收后 `watch(旧 seqno)` | `SEQNO_TOO_OLD`，不返回不完整结果 |
| 组提交合并 | 8 线程各写 1000 批（`sync_writes=true`） | 注入钩子统计的 fsync 次数 < 8000，且 `wait()` 全部成功 |
| 组提交掉电 | `wait()` 返回后 `kill -9` | 该批 100% 可恢复；未 `wait()` 的批允许丢，但库可打开且 `verify` 通过 |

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
| 异步提交悄悄引入跨线程协调 | 并发模型与 DD-058 冲突，关闭时序复杂 | 默认 G1（无后台线程，只有 condvar + 单调 target）；G2 必须单独评审批准（§6.1） |
| 组提交的 fsync 对着已轮转的旧 fd | 返回成功但新 WAL 文件没落盘 = 静默丢已 ack 的写 | 轮转/flush/close 一律先 drain（§6.3-5）；崩溃注入覆盖"轮转与 fsync 交错" |
| 组提交 leader 失败只打醒自己 | 同组跟随者永久等待 | 失败广播 + 全组同一错误码（§6.3-6）；`wait_durable` 必须有超时用例 |
| `watch` 的补齐窗口被误当操作日志 | 消费者做出错误的顺序假设 | §5.4 写死"净变更（state patch）"语义；补齐批次带 `up_to_seqno`，不承诺中间版本 |
| `watch` 持有水位不释放 | 与"忘记释放快照"同源，磁盘增长 | 复用 `SnapshotPin` 的计数 + `Drop`；`stats()` 暴露 `watcher_count` |
| 格式断代吓退现有用户 | 升级顾虑 | v1 目录**不迁移也能用**（v2 引擎逐文件读 v1）；只需迁移一次以获得新能力；提供 `--to-v2` 与 `verify` |
| block 头破坏既有 block 解析器 | 读路径全面回归 | 头只在 `block_type ∈ {0,1}` 存在，解析顺序固定（trailer 先行）；`sst_block.rs` 现有 18 个用例全部保留并新增 v2 用例 |

## 12. 失败与回滚方案

本节是 S6 交付物的第三项。原则：**每一阶段都能单独回退，且回退不需要"降级写盘"**。

| 阶段 | 失败形态 | 回滚动作 | 数据风险 |
|---|---|---|---|
| **F0 设计** | 评审否决 F1 的 entry 布局 | 只改文档，无代码可回 | 无 |
| **F1 格式（未开写 v2 文件）** | 单测/回归/性能不达标 | 删除 F1 代码，目录仍是纯 v1；v1 引擎照常打开 | 无 |
| **F1 格式（已写出 v2 文件）** | 实现有 bug，但目录里已有 v2 文件 | **不可回退到 v1 引擎**。用 `ebony-inspect verify` 定位坏文件，用"v1 备份 + WAL 重放"恢复；发布前必须保留 `--to-v2` 之前的目录快照 | 需人工介入，**不接受静默降级** |
| **F2 快照** | 隔离性或水位判据错误 | `Options::snapshot_enabled=false`（新增）关掉 `snapshot_at`，只保留当前视图快照（M0 行为） | 误删版本 ⇒ 老快照报 `SNAPSHOT_TOO_OLD` 而不是返回错值（宁可报错） |
| **F2 `watch`** | 补齐结果错误/性能不可接受 | 关掉 `since_seqno < last_seqno` 的补齐路径，退回"只收订阅之后"（DD-098 现状） | 消费者拿到 `SEQNO_TOO_OLD`，不会拿到半份结果 |
| **F3 组提交** | 并发死锁 / 丢已 ack 写 | `Options::group_commit=false`（新增，默认 **true** 但可关）⇒ 退回 v1 的"锁内 fsync"，语义与现在完全一致 | 无（只是吞吐回退） |

三条硬约束：

1. **格式断代不可逆**：v2 文件一旦写出，只能由 v2 引擎打开。所以 `--to-v2` 必须在
   **独占打开 + 全量校验通过后**才写第一个 v2 文件，且工具自带"失败即不动目录"。
2. **回滚开关必须能在打开时决定**，不能中途切换（否则同一进程内出现两套语义）。
3. **每个开关都要在 `docs/user/tuning.md` 有对应条目**，写清"关掉会失去什么"。

## 13. DD 变更（待写入 `docs/design/detailed/README.md`）

**编号说明**：v1.0 草案里的 `DD-099~101` 是 DD 台账里的**空号**（DD-098 之后直接跳到
DD-102）。空号不复用：本定稿从台账当前最大值 **DD-127** 之后起编（DD-128 起），
按决策时间排序，避免"编号顺序 ≠ 决策顺序"。

| 编号 | 内容 |
|---|---|
| **DD-015（推翻）** | 原文"SST entry 不带 seqno，P2 再加回" → 由 DD-128 取代 |
| **DD-046（重开）** | 从"不实现 snapshot/get_at"改为"v2 实现 `Snapshot`/`snapshot_at`，边界见 §5.2" |
| **DD-047（重开）** | 从"不实现 write_async/CommitHandle"改为"v2 实现 G1 合并 fsync，`wait()` = 该 seqno 已 durable" |
| **DD-056（部分重开）** | `scan()` 的物化语义保留；新增 owned 流式迭代器 `StreamIter`（不提供借用逃逸） |
| **DD-083（吸收）** | `ScanSnapshot` 的"冻结 memtable 身份"教训保留，实现由 `read_seq` + `Arc<MemTable>` 取代 |
| **DD-128** | v2 block 头 + entry seqno varint delta：绝对基准使 restart 可独立解码，+1.2B/条 |
| **DD-129** | 迁移的 seqno 分配遵循 v1 查找优先级（递减分配，同文件共享 seqno） |
| **DD-130** | compaction / vLog 判活以 `min_retained_seqno` 为水位；快照水位不持久化 |
| **DD-131** | `watch(since_seqno)`：补齐 = 窗口净变更（state patch），不是操作重放；`since < min_retained_seqno` 报 `SEQNO_TOO_OLD=16`；Watcher 注册即钉水位 |
| **DD-132** | 组提交统一为 G0/G1/G2；**G1（合并 fsync）为落地方案**，G2（异步 ack）需单独评审；术语取代 v1.0 §6 的"方案 A/B" |

manifest `version` 的编号（1/2/3）与"只增不复用"规则已登记为 **DD-102**，写在
[能力对齐立项](2026-12-15-capability-alignment-plan.md) §9（两文档共用，避免重复登记撞号）。

## 14. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-15 | v1.0 | 首版：确认三项（快照读/异步提交/流式迭代器）共用同一格式前置；给出 block 头 + varint delta 方案（+1.2B/条）、v1 可读兼容矩阵、迁移 seqno 分配规则、快照水位与 vLog 判活的运维风险，并把异步提交的组提交做成显式决策门 |
| 2026-12-19 | v2.0 | 设计定稿（迭代 S6 交付）：①新增 §5.4 `watch(since_seqno)`（补齐语义、`SEQNO_TOO_OLD=16`、水位 pin、窗口成本上限）；②§6 重写为 G0/G1/G2 并给出 .93 实测 fsync 成本（p50 353µs、每批 fsync 压掉 282× 吞吐、物理写放大 35×），决策 **G1 落地、G2 不批准**；③§6.3 给出 7 条 G1 实现约束（含锁序 `db-write-mu → wal-sync-mu`、轮转 drain、失败广播）；④§6.4 澄清与 S1 `flush_sync` 正交；⑤§8/§9 补 `watch` 与组提交的 DoD 与验收行；⑥§11 新增 4 条风险；⑦新增 §12 失败与回滚方案（每个阶段一个开关，格式断代不可逆）；⑧DD 编号从空号 `099~101` 改为 `DD-128~132`（含 2 条新增） |
| 2026-12-19 | v2.1 | F1 落地：①§4.2 delta 改 **zigzag varint**（seqno 与 key 顺序无关，非负 delta 会下溢）；②块头存在性由 trailer `block_type` bit7 自描述，一个解析器吃 v1/v2；③v1 文件读侧虚拟 seqno = `meta.seqno_range.max`；④`verify` 增 "SST seqno 区间自洽" 检查；⑤`ebony-migrate --to-v2` + `Options::allow_v1_files_in_v2_dir`（默认 true，关掉则在打开阶段拒绝 v1 文件）；⑥DD-128/129 落库，DD-130~132 待 F2/F3 |
| 2026-12-19 | v2.2 | F2 落地：①§5.3 定稿为**两个下界**（`reclaim_floor` 只增管报错 / `retention_floor` 管留版本，无读者时后者 = `seqno+1`）与 **compaction 锚点规则**（最新 + `seqno>=floor` + 一条锚点，删除 `num_versions_to_keep`）；②vLog GC 拆 `RefRole::{Dead,Movable,Pinned}`，只有全局最新版本的 ref 可搬移、`Pinned` 段整段跳过（搬老版本 = 复活老值）；③`watch` 补齐先订阅再扫、批 value=None、按 `up_to_seqno` 去重，`since` 太旧报 `SEQNO_TOO_OLD=16`（14 给 `SNAPSHOT_TOO_OLD`，15 留给 F3 `CLOSED`）；④C ABI 只增：`ebony_snapshot_new_at/_seqno`、`ebony_watch_new/poll/free`；⑤DD-130/131 落库，DD-132 待 F3 |
| 2026-12-19 | v2.3 | F3 落地（G1）：①新增 `ebony/src/commit.rs`（`CommitState` / `SyncTarget{seqno,offset,log_number,file}` / `CommitHandle`），锁序新增 **L11 `wal-sync-mu`**（只做 leader 选举与 drain，fsync **不持它**）与 **L12 `wal-sync-mark`**；②同步写的 fsync 从 `write_inner` 挪到 `DB::write_staged_mode` 的第 3 步（`db-write-mu` 与 `db-core` 都已释放），vLog 段 fsync 保持就地（**范围说明：只有 WAL fsync 参与组提交**）；③轮转/checkpoint 经 `Core::rebind_wal_sync` 排空（等 leader 结束 → 换新标记 → 推进水位；`flush_sync=false` 只换标记不推进，避免"未落盘却说持久"）；④关闭时 `wait()` 返回 `CLOSED=15` 且**优先于**水位判断；⑤C 侧 `ebony_write_async` / `ebony_wait_durable` / `ebony_durable_seqno`，量测：8 线程 × 1000 批 → 2063 次 fsync（< 8000 门槛） |
| 2026-12-19 | v2.4 | F4 落地（流式迭代器）：①`MemTable.list` 改 `Arc<SkipList>` + 新增 `OwnedSkipIter`（持 `Arc`、保存已发布节点裸指针，与 `SkipIter` 同一套 unsafe 依据），`MergingIter` 加 `Cursor::MemOwned` 与 `add_owned_mem`；②`MemCursorOwned` 每行只拷 user key，值字节在 `take_into` 时直接从 arena 拷进 `RowBuf` —— **没有自引用**（§7 落地修正）；③API 为 `DB::stream_iter` / `ReadHandle::stream_iter` + `StreamIter::next() -> Result<Option<EntryRef<'_>>, Error>`，每行一次极短读锁（vLog/TTL），批间不持锁，语义与 `scan_range` 同口径（快照隔离、TTL 过期丢弃、墓碑不返回）；④**准入量测**（200k 行、100B、6 个 L7 文件）：`ScanCursor` 每批重定位 ≈14.7µs（batch=1）/27µs（batch≥64），每行成本 batch=1 14.9µs、batch=16 1.15µs vs 大批 0.22µs；`StreamIter` **170.6ns/行**，相对 batch=16 **6.7×**、batch=1 **87×**（门槛 1.5×，达标）；⑤内存与区间无关：整库 200k 行与 1/10 子区间迭代的 RSS 增量均为 **0KB**；⑥证据：`ebony/tests/stream_iter.rs`（3 个用例，含 TTL/墓碑/子区间/快照隔离对比 `scan_range`）、`ebony/examples/measure_stream_iter.rs` |
| 2026-12-19 | v2.5 | F1~F4 全量回归（`192.168.1.93`）：①**无回退**——同库双拷贝 5 轮交替 A/B（pre-F1 vs HEAD）fillseq −0.35%、readrandom +0.48%、seekrandom +0.9%，P99 差 ≤1%；对 RocksDB 的 5 项比值与 2026-12-18 基线全部落在 ±6%；②F3 组提交实测（100B 内联、`sync=1`）：K=1 2,633 ops/s（RocksDB `--sync=1` 为 2,645），K=32 **64,544（24.5×）**、K=128 **177,702（67×）**，物理写 4.38 → 0.41 KB/op；**边界确认**：vLog 段 fsync 不参与组提交，4KB 值下 K=32 无收益；③F4 复测：175.2 ns/行，vs batch=1 46×、batch=16 3.96×、batch=64 1.94×，batch≥256 仅 1.25~1.41×；④口径教训：该机核间不同频（`cpu0` 5.16GHz / `cpu18` 3.29GHz），跨轮横比必须同绑核；ebony mmap 使 `drop_caches` 后仍是热读。数据见 [KPI 回归与 F3/F4 专项](../bench/2026-12-19-kpi-regression-f3-f4.md) |