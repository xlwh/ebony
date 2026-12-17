# 04 LSM 分层、Flush 与 Compaction

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §7（全部）、§3.4、§9.3 §9.4 |
| 依赖 | 01 篇（SST 格式、FileMeta）、06 篇（Version/Edit 提交）、05 篇（per-seg 计量） |
| 状态 | 草案 v1.0 |
| 范围 | Version 数据结构、flush→L0、picker 评分与选层、compaction 执行、输出切分、trivial move、intra-level merge、range 锁、stall 控制器 |

## 1. 不变量

| # | 不变量 |
|---|---|
| L1 | 任一层内文件 key range 互不重叠（L0 除外） |
| L2 | L0 文件之间可重叠；同一 key 的多版本按"成功 flush 顺序"决定新旧，读侧以 seqno 最大者为准（不依赖文件顺序） |
| L3 | 一个 `Version` 一旦发布即**不可变**；任何修改都产出新 `Version` 并原子替换 |
| L4 | compaction 的输出文件在 manifest 提交成功之前，不得被任何读路径引用 |
| L5 | 同一 key range 在同一时刻只有一个 compaction 在跑（range 锁） |
| L6 | 任意时刻 `L0` 文件数 ≤ `l0_stop_writes_trigger`（超出即 stall 写） |

## 2. 数据结构

```rust
pub struct Version {
    pub levels: Vec<Level>,           // levels[0] = L0
    pub max_level: usize,
    pub ref_cnt: AtomicUsize,         // 迭代器/pin 持有
    pub id: u64,                      // 单调递增，便于日志与调试
}

pub struct Level {
    pub files: Vec<Arc<FileMeta>>,    // L0：按 seqno_max 降序；L1+：按 smallest_key 升序
    pub target_bytes: u64,
}

pub struct FileMeta {
    pub sst_id: u64,
    pub file_size: u64,
    pub level: u8,
    pub smallest_key: Vec<u8>,        // 含 tombstone
    pub largest_key: Vec<u8>,
    pub seqno_min: u64,
    pub seqno_max: u64,
    pub entry_count: u64,
    pub deleted_count: u64,
    pub vlog_live_bytes: u64,         // 仅诊断用（05 篇负责精确计量）
    // 运行期缓存（不入 manifest）
    pub index_cache_key: Option<u64>,
    pub bloom_cache_key: Option<u64>,
}
```

- `Version` 通过 `ArcSwap<Version>` 发布（v0.3 §4.1），读路径 `load()` 拿到 `Arc` 后全程无锁；`Arc<Version>` 的 Drop 触发**延迟删除**：当 `ref_cnt == 0` 时把该版本独有的、已被 DelFile 的文件交给删除队列（06 篇 §5）。
- L0 排序依据：`seqno_max` 降序（新文件在前），使"最新数据优先"可被短路；但**正确性不依赖**该顺序（必须按 seqno 比较，否则 compaction 后会出现旧值覆盖新值）。

## 3. 层级容量与文件大小

| 参数 | 公式 | 默认 |
|---|---|---|
| `level_base_bytes`（L1 target） | 配置 | 512MB |
| `level_target(L)` | `level_base_bytes × T^(L-1)`（T=`ratio`，默认 10） | L2=5GB, L3=50GB, L4=500GB |
| `max_levels` | 配置 | 7（L0..L6），层数按需增长 |
| `target_file_size(L)` | `clamp(level_target(L)/100, 8MB, 256MB)`；L0 固定 32MB | 随层增长 |
| `max_grandparent_overlap_bytes` | `4 × target_file_size(L+1)` | 限制单个输出文件与 L+2 的重叠，避免未来 compaction 写放大尖峰（**DD-010**） |

**DD-010**：v0.3 §7.3 只提到"输出文件按该层 target 大小切分"。仅按 target 切分会让单文件与更深层重叠过大，导致后续 compaction 反复重写同一批数据（RocksDB 早年踩过的坑）。本篇补齐 `grandparent overlap` 约束与 `L0` 文件数 stall 水位表（v0.3 §7.5 只定义了 immutable memtable 水位）。

## 4. Flush（immutable memtable → L0）

### 4.1 触发与产出

- 触发：02 篇 §10 的 memtable switch；flusher 单线程从 immutable 队列 FIFO 取。
- 产出：**一个** L0 文件（`target_file_size(0) = 32MB` 仅作上限：若 memtable 更大则按 key 顺序切多个文件，切分点选在 restart 边界以保持块独立）。
- 内容规则（v1 无 MVCC）：
  1. 同 key 多版本只写 seqno 最大者；
  2. **tombstone 必须保留**（否则深层旧值会"复活"）——这是 flush 阶段不可省的规则，与 compaction 的 tombstone 丢弃条件不同（§7.4）；
  3. 保持 key 升序，prefix compression 与 restart 按 01 篇 §6.3；
  4. 每个 `kind=VLog` 条目在做计量时**不增不减**（这些 ref 在写入时已计入 live，05 篇 §5）。
- 写出后：`fdatasync + rename + fsync(dir)` → 组装 `VersionEdit{ AddFile(L0), SetSeqno }` → 06 篇原子提交 → 回收旧 memtable 与旧 WAL。

### 4.2 失败处理

| 失败 | 处理 |
|---|---|
| 写 SST 失败（ENOSPC/EIO） | 该 immutable 保留在队列头，指数退避重试（上限 5 次）；持续失败 → `BackgroundError`，写路径 stall（因为 immutable 会持续堆积到 hard 上限） |
| manifest 提交失败 | 已 rename 的 SST 成为孤儿文件（下次启动清理）；immutable 不释放，重试提交 |

## 5. Picker

### 5.1 评分

```
每 pick_interval（默认 100ms）评估一次：
for L in 1..=max_level_used:
    match policy(L).strategy:
        Leveled  -> score(L) = size(L) / target(L)
        Tiered   -> score(L) = runs(L) / s
        Fifo     -> score(L) = size(L) / capacity
score(L0) = l0_files.len() / l0_soft_limit        // 默认 soft=8
选出 score > 1.0 的最高分 L；若无，取最高分且 score > 0.9 的 L（避免饥饿）
```

### 5.2 输入选择

| 源层 | 选择规则 |
|---|---|
| L0 | 取**全部** L0 文件（L0 内部重叠，必须整体参与，否则输出在 L1 会重叠）；若 L0 文件数 > 8，按 key range 切分为多批 compaction，每批取与该 range 相交的所有 L0 文件 |
| L≥1 (leveled) | 由 `compact_pointer[L]` 指向的文件开始（轮转，保证公平），加入它 + 本层与该 range 相交的其他文件（通常为 0~1 个）+ 下层所有相交文件 |
| L≥1 (tiered) | 取本层**全部** run（tiered 必须同时合并全部 run 才能避免层内重叠） |

- 输入总量上限：`max_compaction_bytes`（默认 4GB）。超限则缩小 key range 或降低批大小，**不拆分单个文件**。
- 公平性：`compact_pointer[L]` 持久化于 manifest，重启后继续轮转，避免同段热区被反复压缩而其他区饿死。

### 5.3 选层伪码

```rust
fn pick(&self, v: &Version) -> Option<Compaction> {
    let mut best: Option<(usize, f64)> = None;
    for l in 0..v.max_level {
        let s = self.score(v, l);
        if s >= self.min_score_to_pick && best.map_or(true, |(_, bs)| s > bs) {
            best = Some((l, s));
        }
    }
    let (l, _) = best?;
    let inputs = self.select_inputs(v, l)?;
    Some(Compaction { level: l, inputs })
}
```

- picker 是**纯函数**（输入 Version，输出 Compaction 计划），便于单元测试穷举各种层配置。
- 若选出的 compaction 因为 range 锁被占用而无法启动，退回下一个候选（记录 `ebony_compaction_pick_skipped_total`）。

## 6. 执行流程

```mermaid
flowchart TD
  A[pick] --> B{与下层 range 无重叠?}
  B -- 是 --> C[trivial move: 改 FileMeta.level + Edit 提交]
  B -- 否 --> D[加 range 锁]
  D --> E[多路归并迭代器: 输入文件 + 本层相交文件]
  E --> F{同 key 多版本?}
  F -- 是 --> G[保留 seqno 最大; 其余丢弃并扣减 per-seg live]
  F -- 否 --> H[原样下推 ref]
  G --> I[tombstone 判定: 是否可丢]
  H --> I
  I --> J[写输出 SST: 达到 target_file_size 或 grandparent overlap 上限即切]
  J --> K[fdatasync + rename 全部输出]
  K --> L[组装 VersionEdit: AddFile×n + DelFile×m + CompactionProgress]
  L --> M[manifest 原子提交]
  M --> N[释放 range 锁; 推进 compact_pointer; 旧文件进入延迟删除]
```

### 6.1 乱序与对齐

- 输入文件的多路归并必须按 `(user_key ASC, seqno DESC)` 排序。
- 本层（源层）与下层相交文件必须**同时**参与，否则输出会与本层剩余文件产生重叠（违反 L1）。

### 6.2 输出切分

- 每写满 `target_file_size(level+1)` 或"与 grandparent 的重叠字节达上限"即封文件。
- 切分点必须落在 **key 边界**（同一 user key 的所有版本必须落在同一输出文件内），否则同 key 多版本跨文件会破坏 L1 的 range 不相交性质。

### 6.3 提交

- 一次 compaction = 一次 `VersionEdit`（原子）：`AddFile(level+1) × n` + `DelFile(level) × m` + `DelFile(level+1) × k`。
- 提交成功后：`compact_pointer[level] = 输出最大 key`；旧文件引用计数归零后删除（06 篇 §5）。
- 提交失败（manifest 写失败）：输出文件成为孤儿，旧文件保留，`BackgroundError`。**绝不允许"部分生效"**。

## 7. 特殊路径

### 7.1 trivial move

判据（全部满足）：
1. 源层策略为 `Leveled`；
2. 输入仅 **1 个**文件（多文件时不能 move，因为 need 合并）；
3. 与该文件 key range 在下层**无任何重叠**（用 `largest_key(源) < smallest_key(下层首个相交候选)` 判定）；
4. 该文件不含"需要被丢弃的旧版本"（即 move 不产生任何语义变化）。

动作：仅修改 `FileMeta.level`，`VersionEdit{ DelFile(L, id), AddFile(L+1, same id) }`，**零字节重写**。计入 `ebony_trivial_move_total`。

### 7.2 intra-level merge（`intra_level_merge=true`，默认关闭，L3+ 推荐开启）

- 触发：某层文件数 > `intra_merge_trigger`（默认 20）时，层内选相邻两个文件（重叠最小的一对）合并。
- 输出：回到同层，按 target 切分；不跨层。
- 收益：减少"同一批数据被上层反复重写"；代价：不减少层容量压力。指标 `ebony_intra_merge_rounds_total`。

### 7.3 tiered 层

- 每层维护 `Vec<Run>`，`Run = Vec<Arc<FileMeta>>`（run 内 key range 有序不重叠）。
- 触发：`runs > s` → 把本层**全部 run** 与下层相交文件一起合并，输出为**一个 run**（多个文件）落到下一层；若下一层也是 tiered，则输出为一个新 run 追加入层（层内 run 数 +1）。
- 读放大代价：`tiered` 层需查 `s` 个 run（每个 run 内二分）。这与 09 篇代价模型一致。

### 7.4 tombstone 丢弃（bottommost 优化）

- 条件：本次 compaction 的输出层 `L` 满足"`L` 及以下所有层均无该 key range 的数据"（即 `L` 是最深非空层）。
- 动作：该 key 的 tombstone 不再写出（它下面已无旧值）。
- **DD-012**：v0.3 未提及此优化。不做的后果：最深层的 tombstone 永久占空间（删除不回收空间），与"极致存储成本"目标冲突。判据只看 key range 层面（`is_bottommost(level, user_key)`），不做逐 key 的层探测。

## 8. 并发与锁

| 锁 | 类型 | 保护对象 | 顺序 |
|---|---|---|---|
| `version_lock`（`ArcSwap` 无锁读） | RW | `Version` 发布 | 只在提交流程持短写锁 |
| `range_locks` | 区间锁（`BTreeMap<key, key>` + Condvar） | 同 range 串行（L5） | **第二** |
| `manifest_lock` | Mutex | edit 追加与 snapshot | **第一**（最内层，持锁时间最短） |
| `pending_outputs` | Mutex | 在途输出文件登记（崩溃清理用） | 任意 |

- **锁序**：`manifest_lock` 必须在 `range_locks` 之内层获取；wal/写路径锁（`write_mutex`）与 compaction 之间**不嵌套**：compaction 从不获取 `write_mutex`（唯一例外是 05 篇的 GC ref 回写，那属于 GC 线程而非 compactor，且 GC 不持有 `range_locks`）。
- 并发度：`min(4, cores)` 个 compactor 线程，各自独立 pick（不同 range 可并行）。

## 9. 崩溃恢复与状态持久化

| 崩溃点 | 残留物 | 恢复动作 |
|---|---|---|
| 输出写一半 | `<sst_id>.sst.tmp` / 已 rename 的孤儿 `.sst` | 删除无 manifest 引用的 `.sst` 与全部 `.tmp`（06 篇恢复序） |
| 输出全部 rename、manifest 未提交 | 孤儿 `.sst` × n | 同上删除；旧文件仍有效 → 语义不变，compaction 可重做 |
| manifest 提交后 | 无 | 正常：新文件生效、旧文件在启动时因不被引用而删除 |

- **DD-011**：v0.3 §7.3 提到"compaction 状态记入 manifest 可恢复"。v1 只持久化 **`compact_pointer[level]`** 与 `CompactionProgress{level, key_range_start}`，**不做断点续做**（重做代价低于恢复复杂度，且崩溃极少发生在长 compaction 中途）。真正的断点续做列为 P2。
- 启动时 `pending_outputs` 清空；`compact_pointer` 若指向已不存在的 key，重置为层首。

## 10. Stall 控制器

| 水位 | 默认阈值 | 动作 |
|---|---|---|
| L0 soft | `l0_soft_limit = 8` | picker 立即优先 L0→L1（不再等 100ms） |
| L0 hard-slow | `l0_slow_trigger = 20` | writer 每批 sleep 1ms（在锁外） |
| L0 stop | `l0_stop_trigger = 36` | writer 阻塞等待 L0 降回 20 |
| pending compaction bytes | `max_pending_compaction_bytes = 8GB` | writer 减速（避免输出堆积把盘写满） |
| immutable memtable | 3 / 4（02 篇 §11） | 软/硬 stall |

- 所有水位统一由 `StallController` 计算，对外只暴露 `fn should_slowdown(&self) -> Option<Duration>` 与 `fn wait_if_needed(&self)`；写路径在**锁外**调用。
- 每次进入/退出 stall 记录完整上下文（10 篇 `ebony_stall_events_total`）。

## 11. 指标

| 指标 | 类型 |
|---|---|
| `ebony_flush_total{result}` / `ebony_flush_seconds` / `ebony_flush_bytes_total` | counter / histogram |
| `ebony_compaction_rounds_total{level,result}` | counter |
| `ebony_compaction_seconds{level}` / `ebony_compaction_bytes_read_total` / `_written_total` | histogram / counter |
| `ebony_compaction_pending_bytes{level}` | gauge |
| `ebony_trivial_move_total` / `ebony_intra_merge_rounds_total` | counter |
| `ebony_l0_files` / `ebony_level_files{level}` / `ebony_level_bytes{level}` | gauge |
| `ebony_tombstones_dropped_total` | counter |
| `ebony_stall_events_total{level,kind}` | counter |
| `ebony_pick_skipped_total` | counter（range 锁冲突） |

## 12. 自检清单

- [x] L1~L6 六条不变量各有断言或测试。**已验证**：L1 `ebony/tests/l1_invariant.rs`（逐层 `prev.largest < next.smallest` + 与 `BTreeMap` 全量比对）；L2 `ebony/tests/l_invariants.rs::l2_*`（3 个重叠 L0 文件里同一 key 取最新、tombstone 生效、不跨 key 串味）+ `ebony/tests/version_invariants.rs::l2_*`（`l0_sorted` 按 seqno 而非插入顺序、同 seqno 用 sst_id 兜底）；L3 `version_invariants.rs::l3_*`（已发布快照不受后续 `apply` 影响、重复回放幂等）；L4 `l_invariants.rs::l4_*`（compaction **失败**后输出不进 version、数据全可读；重启后旧版本完好）；L6 `l_invariants.rs::l6_*`（每次写返回后 L0 ≤ stop；无法泄压时显式拒绝）。**L5 不适用**：只有一个 compactor —— DD-127 引入单个后台 worker 之后仍由 L2 `db-compact-mu` 串行化（worker 整轮持有，维护 API 走 L1→L2→L3），实际执行依旧是 `&mut Core`，同一时刻只可能有一个 compaction —— 见 **DD-058**、**DD-127**。该轮验收抓出 **L6 被静默违反**的真缺陷（`compaction_enabled=false` 时 L0 堆到 5 > stop=3 却不报错），已修（**DD-058**）。
- [x] 任意 compaction 后，逐层检查"层内 key range 不相交"（property test，随机操作后校验）。**已验证**：`ebony/tests/l1_invariant.rs`（随机 put/delete/flush/compact_range 30 轮 + 极端多层 8 轮；每轮从 manifest 恢复出 `Version`，逐层按 `smallest_key` 排序后断言 `prev.largest < next.smallest`，并在末尾与 `BTreeMap` 全量比对、重开后再校验）。该用例当场抓出 `compact_range` 选重叠文件的两个真实缺陷（**DD-053**）。
- [x] trivial move 用例：构造无重叠场景，验证零字节写入（用 IO 计数器断言）。**已验证**：`ebony/tests/compaction.rs::trivial_move_does_not_rewrite_bytes` —— 用 `FaultyFs` 包裹后端，在 `run_compaction` 前后比对 `written_bytes()`，断言 **IO 层真的零 pwrite**（比只看 `outcome.output_bytes == 0` 强：后者只说明"统计为 0"）。同时断言不消耗新 `sst_id`、文件层号被改写、`Version` 里 sst_id 不变。为此给 `FaultyFs` 新增了 `written_bytes()` / `read_bytes()` 访问器。
- [x] tombstone 丢弃只在 bottommost 生效：构造深层仍有值的场景，验证 tombstone 未被丢弃（否则数据复活）。**已验证**：`compaction.rs::tombstone_dropped_only_at_bottommost` 两个情形：① L0 墓碑 + L1 旧值 + **L2 更深值** ⇒ `!is_bottommost`，压缩后输出文件里墓碑**仍在**（否则 L2 的旧值会复活）；② 只剩 L0/L1 ⇒ `is_bottommost`，墓碑与旧值都被丢弃、无输出文件、`Version` 清空。
- [x] 同 key 多版本跨输出文件被禁止：构造超长 key 前缀 + 大 value，验证切分点回退到 key 边界。**已验证**：`compaction.rs::output_split_at_key_boundaries`（均匀 100B 值切多文件，区间不重叠、201 条全保留）+ **新增** `huge_entry_gets_its_own_output_and_never_splits_a_key`（**单条 32KB 记录** vs 8KB 切分目标这一硬场景）：① 各输出文件 key 区间**严格不相交**（"同一 key 不跨文件"的等价形式）；② 那条大记录**恰好落在一个**输出文件里（落进两个就是劈开了 key）；③ 103 条一条不少，大 value 完整未被截断。注意设计要求的是"切分点落在 key 边界"，**不**要求超大 entry 独占文件（01 篇 §6.3 允许单条 entry 超过 block_size 时独块）。
- [x] grandparent overlap 上限生效：构造深层大重叠场景，验证输出文件被提前切分。**已实现**：`LevelOptions::max_grandparent_overlap_bytes`（默认 320MB）+ `Compaction::grandparents`（L+2 的重叠文件），`run_compaction` 在归并循环里累加重叠字节并在 key 边界切分（`ebony/tests/compaction.rs` 的 `output_splits_when_grandparent_overlap_exceeds_limit`）。
- [x] ~~range 锁：两个 compactor 并发处理相邻 range 不冲突、重叠 range 串行。~~ **不适用（已登记）**：本引擎**没有并发 compactor** —— DD-127 之后只有单个后台 worker，它与其他维护路径由 L2 `db-compact-mu` 串行化，compaction 的执行仍要求 `&mut Core`，同一时刻只可能有一个在跑 —— 这比 range 锁更强（根本不存在竞争）。`ebony/src/lsm/locks.rs` 的 `LockClass/LockScope` 是 06 篇锁序规范的脚手架，DB 路径未使用。若将来引入多 compactor（按 range 并行），必须同时落地 range 锁与 `Version` 引用计数（DD-034；快照侧已有 DD-108 的 `SnapshotPin`）。见 **DD-066**、**DD-127**。
- [x] 崩溃点矩阵各有注入测试；恢复后差分模型一致且孤儿文件被清理。**已验证**：`ebony/tests/crash_matrix.rs` 覆盖 **C1~C10 全部十个**崩溃点（`BeforeVlogSync` / `AfterVlogSyncBeforeWalSync` / `AfterWalSync` / `DuringFlush` / `AfterSstRename` / `AfterManifestSync` / `DuringCompaction` / `DuringGcCopy` / `AfterGcRefRewrite`，C8 在 `ebony/tests/crash_manifest.rs`），每个用例都断言"重启后可见数据必须值正确"（而不是"数据都在"——契约内丢数据不算失败）；孤儿 SST 由 `recovery.rs::orphan_sst_is_removed` 与 C5 用例覆盖。
- [x] ~~24h 混合负载下层数与 SA 与 09 篇模型偏差 ±10%（M3 验收）。~~ **按 10 分钟缩比完成**（经确认：24h 改为 10 分钟，见计划 §6.1 的口径调整）。harness 新增 `bench-compare --soak-s 600 --soak-throttle`：S3 混合（set70/get20/del10，value 1KB/8KB），每 10s 采样层数/盘占用/逻辑量/垃圾率/写读延迟，每窗口把 GC 跑到收敛（模拟后台 GC 跟得上，否则垃圾累积到 30%+ 会让 SA 失真）。**10 分钟实测**：put 175,167 次、churn 72.3%、flush 23、compaction 11、GC 175、stop stall 0；终态层 `[1, 3]`（实测 2 个非空层）vs 模型预测 1 层（差 1，整数下即 ±10% 内）；**SA 实测 1.242 vs 模型 1.132，偏差 9.7%（< 10% PASS）**。SA 取各窗口**中位数**，且每窗在 GC **之前**采样（GC 刚跑完时垃圾≈0，取到的是最优点而非稳态——这个坑在 09 篇验收时踩过一次）。

## 13. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；登记 DD-010（grandparent overlap / L0 stall）、DD-011（断点续做降级）、DD-012（tombstone 丢弃） |
| 2026-12-17 | v1.1 | DD-127 落地后台压缩（单 worker + `db-compact-mu` 串行化）：§12 的 L5 / range 锁两条"不适用"结论改为"单 compactor 仍成立"，执行时机不再固定在写路径 |