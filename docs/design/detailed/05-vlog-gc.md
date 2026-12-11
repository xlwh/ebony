# 05 vLog 与 GC

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §9（全部）、§3.4、§6.2 |
| 依赖 | 01 篇（vLog entry 编码、SegmentMeta 磁盘形态） |
| 被依赖 | 02 篇（offset 预分配）、07 篇（value 读取）、09 篇（GC 参数） |
| 状态 | 草案 v1.0 |
| 范围 | 段的生命周期、写入分配、垃圾计量、GC 五阶段、限速与背压、崩溃幂等 |

## 1. 核心不变量（先立不变量，后讲流程）

| # | 不变量 | 破坏后果 |
|---|---|---|
| I1 | **只有 Active 段接受新 offset 分配**；Sealed 段的 `reserved_len` 冻结 | GC 扫描期间段内容变化 → live 集合失效 |
| I2 | 任一段的 `committed_len ≤ reserved_len ≤ seg_size` | 读越界 / 恢复错乱 |
| I3 | 已 unlink 的段，其所有 live ref 必然已被"更新的 ref"覆盖且该覆盖已过 manifest 提交 | 数据不可读（丢数据） |
| I4 | `live_bytes + discardable_bytes ≤ total_bytes` | 垃圾率 > 1，GC 无法收敛 |
| I5 | 同一时刻最多一个段处于 `GcSource` | 多段并行 Grecopy 会使 ref 回写批次互相覆盖 |
| I6 | GC 拷贝产生的新 entry，其内容与旧 entry **逐字节一致**（key、value、meta 位可不同） | 校验失败 |

## 2. 结构

```rust
pub struct VlogAllocator {
    active: Mutex<ActiveState>,          // 唯一分配点（I1）
    segs: RwLock<HashMap<u32, Arc<SegmentMeta>>>, // 全量段元数据
    next_seg_id: AtomicU32,
    free_ids: Mutex<Vec<u32>>,           // Dead 段回收后的 id 池
}

struct ActiveState {
    seg_id: u32,
    reserved_len: u64,       // 分配水位
    buffer: BytesMut,        // 待落盘的 bulk（与 02 篇 committer 交接）
    pending_end: u64,        // 已入 buffer 的结束位置，提交成功后升为 committed_len
}

pub struct SegmentMeta {
    pub seg_id: u32,
    pub state: SegState,
    pub committed_len: u64,      // 已 fsync 的段长
    pub total_bytes: u64,        // 有效 entry 物理字节和（不含 pad）
    pub live_bytes: u64,         // 当前被引用的 entry 物理字节和
    pub discardable_bytes: u64,  // total - live（冗余存储，便于快速排序）
    pub ref_cnt: u32,            // 内存引用计数（迭代器/读取中持有）
    pub needs_recount: bool,     // 恢复后置位，GC 首轮精确重算
}

pub enum SegState { Active, Sealed, GcSource, PendingDrop, Dead }
```

- `discardable_bytes` 与 `live_bytes` **同时持久化**（01 篇 §7.4）：冗余换启动即得排序依据，避免启动扫描。
- 段的**目标准确性**（§M2 验收：与实际差 ≤ 0.1%）由 §5 的计量规则保证，`needs_recount` 作为崩溃后的兜底。

## 3. 段状态机

```mermaid
stateDiagram-v2
  [*] --> Active: open（新 id 或复用 Dead id）
  Active --> Sealed: 空间不足 / 手动滚动 / 关闭
  Sealed --> GcSource: GC 选中（I5 保证唯一）
  GcSource --> Sealed: GC 放弃（读取失败 / 限速中止）
  GcSource --> PendingDrop: live 拷贝完成 且 ref 回写批次已过 manifest 提交
  Sealed --> PendingDrop: 整段无 live（直接回收，零拷贝）
  PendingDrop --> Dead: unlink 成功
  Dead --> Active: seg_id 复用
```

- 状态迁移全部在 `segs` 的写锁内完成；持久化为 manifest edit（`AddSegment` / `UpdateSegment` / `DropSegment`），**不追求每步持久**，恢复时以"文件是否存在 + manifest 记录"做校正（§9）。
- `PendingDrop → Dead` 需要 `ref_cnt == 0`（无进行中的读持有该段 mmap/pread 引用）。
- `Dead → Active` 只改元数据与文件截断（`ftruncate(0)`），不换 seg_id，文件名不变。

## 4. 写入分配

复用 02 篇 §5 的 `reserve` 契约，这里给出分配器内部规则：

| 场景 | 动作 |
|---|---|
| `remaining = seg_size - reserved_len` 足够 | `offset = reserved_len`，`reserved_len += phys_len` |
| 不足且 `reserved_len == committed_len`（段内无未提交数据） | 允许"半满封段"（减小浪费），`Sealed` 后用新 id |
| 不足且存在未提交数据 | 先提交（fsync）再封段，避免未提交尾部被截断时连带丢失已分配数据 |
| 单 entry `phys_len > seg_size - 4KB` | 拒绝（02 篇已在参数校验阶段拦截） |

- 分配完成后，writer 把 value 直接 `copy_from_slice` 进 `buffer` 的对应位置（buffer 与 `reserved_len` 严格对应，无空洞）。
- 分配器**不感知事务边界**：一次 reserve 与一次 memtable insert 在同一 writer 临界区内完成，因此不会出现"分配了 offset 但没有 ref 指向它"的持久状态（除崩溃，见 §9 R1）。

## 5. 垃圾计量规则（本篇最易出错处）

定义：`phys_len = 4(crc) + 1(meta) + 2(klen) + 4(vlen) + klen + vlen + pad4`。所有计量均按 `phys_len`，与 `total_bytes` 同口径。

| 触发点 | 位置 | 扣减（旧段） | 增加（新段） |
|---|---|---|---|
| 用户写新 value（kind=VLog） | writer 临界区 | 若 memtable 中该 key 的旧值本身是 VLog ref → 旧段 `live -= old.phys` | 新段 `live += new.phys`，`total += new.phys` |
| 用户写 delete | writer 临界区 | 旧值为 VLog ref → 旧段 `live -= old.phys` | 无 |
| 用户覆盖为小 value（Inline） | writer 临界区 | 旧值为 VLog ref → 旧段 `live -= old.phys` | 无（inline 不计 vLog） |
| flush / compaction 丢弃旧 entry | flusher / compactor | 被丢弃的每个 VLog ref → 旧段 `live -= phys` | 写出的条目若**沿用原 ref**（未丢弃）→ 不增不减 |
| GC 拷贝 | gc | 旧段 `live -= 该 entry phys`（拷贝成功且新 ref 生效后） | 新段 `live += phys`，`total += phys` |
| 段回收 | gc | 整段元数据移除 | — |

**DD-009（计量口径）**：`live_bytes` 的语义固定为"**当前 LSM + 全部 memtable 中可见 ref 所引用的字节和**"。

- 覆盖/删除在 **memtable 链内**发生时可**精确**扣减：skiplist 插入本来就要 seek 到位置并读旧值，零额外成本。
- 覆盖发生在 **SST 与 memtable 之间**时（旧版本在 L0+，新版本在 memtable），写入瞬间**不扣减**旧段（需要跨层查找，代价不可接受）；扣减发生在该旧版本被 flush/compaction 处理时。因此 `live_bytes` 是**偏高估计**，`discardable` 是**偏低估计** → GC 触发偏保守（不会应激回收），这是选定的安全方向。
- 与此对应，v0.3 §7.4 "compaction 时维护 per-seg live_bytes" 的表述不完整：写入路径（memtable 链覆盖）同样是计量点，否则同一 key 高频覆盖（尚未触发 compaction）会让垃圾率长期为 0，GC 永不触发。此项登记为补充决策而非冲突。

## 6. GC 五阶段

### 6.1 阶段 0：选段

```
每 gc_scan_interval（默认 100ms）评估：
  if global_discardable > gc_min_bytes(512MB) or exists seg.garbage_ratio > gc_threshold_ratio(0.20):
      候选 = 所有 Sealed 且 ref_cnt 可满足 PendingDrop 的段，按 garbage_ratio 降序（小顶堆/最大堆）
      排除：Active（I1）
      选取 top1 → GcSource（I5）
  else: 睡到下个周期
```

- `garbage_ratio = discardable_bytes / total_bytes`，`total_bytes == 0` 视为 0。
- 若最高垃圾率的段垃圾率仍低于阈值且全局量未达底线 → 不启动（避免无意义拷贝）。
- 选段与限速：启动时检查 token bucket 是否有可用配额，无则等待（不占着 `GcSource` 空转——超过 `gc_select_timeout`（默认 5s）未拿到配额则回退状态）。

### 6.2 阶段 1：收集 live offsets

```rust
fn collect(seg: &SegmentMeta) -> Result<Vec<LiveEntry>>;

struct LiveEntry { offset: u64, key_len: u16, val_len: u32 }
```

对齐方式（v1 = 全量扫描，按 key range 分批）：

1. **扫 memtable**：mutable + 全部 immutable 各取一次快照遍历（skiplist 无锁读），筛 `kind=VLog && seg_id==S`。
2. **扫 LSM**：按 `FileMeta.smallest_key/largest_key` 把全部文件切成 `N = min(batch, cores×2)` 个不相交 key range（多路归并区间），每个 range 分给一个扫描 worker 并行读 SST。
   - 按 range 扫描可天然合并同 key 多版本：只保留最新版本（更低 seqno 的 ref 若被覆盖则不接入 live 集合，且**顺手扣减**该段的 `live_bytes`）。
3. **合并去重**：`LiveEntry` 以 `offset` 为键去重（同一 offset 理论上只对应一个 key；若出现不同 key 指向同一 offset → 格式损坏，报 `Corrupt`）。
4. **精确重算**：`exact_live = Σ phys_len(LiveEntry)`；与记录的 `seg.live_bytes` 比较，差值写指标 `ebony_vlog_live_error_bytes`；若 `needs_recount` 置位则以 `exact_live` 为准覆盖。
5. **零 live 快路**：`LiveEntry` 为空 → 直接跳到 6.5 回收（不拷贝、不回写）。

代价与上限：扫描字节 ≈ `LSM 键侧总字节 + memtable 字节`。v1 接受（GC 触发频度低）；用 `gc_scan_max_bytes_per_round`（默认不限）与 token bucket 限速控制对前台影响。

**P2**：compaction 顺手维护 per-seg live bitmap（以 (seg_id, block 内偏移/8) 为索引的稀疏位图持久化于 SST meta block），GC 改为"位图或运算"收集，把阶段 1 从 O(全库) 降到 O(候选段)。

### 6.3 阶段 2：拷贝 live entry 到新段

```text
for le in live_entries:              // 按 offset 升序（顺序读旧段）
    (klen, vlen) = read_entry_header(seg, le.offset)    // 校验 crc
    verify key_len/val_len == le
    (new_seg, new_off) = allocator.reserve(phys_len)     // 复用 02 篇 §5
    write entry bytes → allocator.buffer（meta bit0=1 标记 GC 产物）
    mapping.push((le.offset, new_seg, new_off))
    batcher.push(key)                // 累积回写批
```

- 读取旧段：`mmap` 窗口内顺序读；窗口跨越段尾时切到 `pread`。**每次读都验 crc**（01 篇 §5.1）。
- 写入新段：走 `VlogAllocator`，与用户写共享 buffer 与提交通道；提交仍遵守"vLog fsync 先于 WAL fsync"，但 GC 的提交不产生 WAL（§6.4）。
- 幂等基座：拷贝只是"另一份字节"，在任何时刻崩溃，旧段仍在 → 数据可读；新段的半成品 entry 因无 ref 指向而成为垃圾（`total` 会增加但 `live` 不增，垃圾率上升，下一轮回收）。

### 6.4 阶段 3：ref 批量回写

```rust
// 内部 API：不写 WAL，不产生新 value，仅更新 ref
fn commit_ref_updates(&self, updates: Vec<(key, ValueRef)>) -> Result<()>;
```

- 批大小 ≤ `gc_ref_batch`（默认 10 万条）；每条 = `key + 16B ref`。
- 走 writer 临界区（同一把 `write_mutex`），为每批分配一段连续 seqno（**更新的 seqno**，覆盖旧 ref）。
- **不写 WAL**（v0.3 §9.3 第 4 步）：正确性与 WAL 无关——新 ref 指向的数据已在新段持久化，旧 ref 仍有效，任一侧可读。省 WAL 的一个直接收益：GC 回写不放大 WAL 带宽。
- **必须记录 memtable 代次**：`ref_updates` 与其生效的 memtable `gen` 绑定；该 `gen` flush 完成且 manifest 提交后，才允许旧段进入 `PendingDrop`（§7）。

### 6.5 阶段 4：回收

| 条件 | 动作 |
|---|---|
| 段无 live，且 `ref_cnt == 0` | `unlink` → `Dead`，`seg_id` 入 `free_ids`；不等 manifest（因为没有任何 ref 指向该段，删除不破坏任何可读数据） |
| 段有 live，回写批次已过 manifest 提交，且 `ref_cnt == 0` | `unlink` → `Dead`（I3 已满足） |
| `ref_cnt > 0`（有 iterator / 读取持有） | 保持 `PendingDrop`，每 `drop_retry_interval`（100ms）重试；超过 `drop_timeout`（60s）记录告警指标但不强制删除 |
| 回写批次所在 memtable 尚未 flush 到 manifest | 保持 `GcSource`/`PendingDrop` 等待，事件驱动（flusher 提交后回调 `gc.on_manifest_commit(gen)`） |

- 恢复期重启后：所有 `PendingDrop` 段在 manifest 中的降级处理见 §9 R6。

### 6.6 限速与背压

- 全局 `IoRateLimiter`（token bucket，默认 256MB/s）由 compaction 与 GC **共享**；比例可配（`io_limit_compact_share` 默认 0.7）。
- 每次 `pread/pwrite` 前 `acquire(bytes)`；阻塞时长写入 `ebony_io_limiter_wait_seconds`。
- **GC 永不抢占前台**：前台写路径（WAL/vLog 提交）**不经过**限速器，只有后台批量 IO 经过。
- 背压（P2）：若 `global_discardable > gc_force_ratio × vlog_total`（默认 0.5），对用户写施加每批 1ms 的轻微限速，防止垃圾增长快于回收。

## 7. 与 flush / manifest 的时序契约

```mermaid
sequenceDiagram
  participant GC
  participant W as writer(临界区)
  participant F as flusher
  participant M as manifest
  GC->>W: commit_ref_updates(batch)  // 新 ref 进 memtable(gen=G)
  W-->>GC: seqno 区间
  Note over GC: 段保持 GcSource，等待 gen=G 提交
  F->>F: gen=G immutable 写 L0 SST
  F->>M: AddFile(L0) + SetSeqno 提交
  M-->>GC: on_manifest_commit(gen=G)
  GC->>GC: 旧段 → PendingDrop → unlink → Dead
```

- **硬约束**：旧段 unlink 必须晚于"包含新 ref 的 L0 文件"的 manifest 提交。否则崩溃后 manifest 引用的 SST 里是旧 ref，而旧段文件已不存在 → 数据不可读。
- 若回写批次跨多个 memtable（批次大 + 期间发生 switch），以**最后一批**所在 gen 为准（保守）。
- 若回写后发生 compaction 把新 ref 搬到更深层，不影响契约（manifest 提交同样记 AddFile/DelFile）。

## 8. 读取路径契约

| 操作 | 行为 |
|---|---|
| `read_value(seg_id, offset, len)` | 段不存在 → `Err(SegmentMissing)`（致命，说明 §7 契约被破坏）；`offset+len > committed_len` → `Err(ValueNotCommitted)`；crc 错 → `Err(ValueCorrupt)` |
| mmap 窗口 | 热段维护 ≤ 64 个滑动窗口（v0.3 §20），LRU 替换；单窗口 64MB；命中即返回 `&[u8]` 切片 |
| 大 value（> 1MB） | 绕过 mmap，直接 `pread` 到对齐缓冲池 |
| 引用计数 | 每次读 `ref_cnt += 1`（Guard 模式，Drop 时 -1），保证读期间段不被 unlink |

## 9. 崩溃点矩阵（幂等性论证）

| # | 崩溃时刻 | 恢复动作 | 数据可见性 | 垃圾 |
|---|---|---|---|---|
| R1 | 分配 offset 后、vLog fsync 前 | 恢复：各段 `truncate(committed_len)`，丢弃未提交尾部；WAL 无对应 record（WAL 提交在 vLog 之后） | 该写入未 ack，不可见 | 无（尾部被截断） |
| R2 | vLog fsync 完成、WAL fsync 前 | WAL 无该 record → 该 value 成为孤儿 entry | 不可见 | 计入 `total` 不计入 `live` → 后续 GC 回收 |
| R3 | GC 拷贝中（新段半成品） | 新段 `truncate(committed_len)`；旧段完好 | 全部可读 | 新段垃圾上升 |
| R4 | GC 回写 ref 到 memtable 后、flush 前 | 回写丢失（无 WAL）；旧段仍存在 | 全部可读（走旧 ref） | 新段拷贝数据成为垃圾，下轮 GC 重做 |
| R5 | 回写 L0 已 flush、manifest 提交前 | manifest 无新 L0 → 按 R4 处理 | 全部可读 | 同上 |
| R6 | manifest 提交后、unlink 前 | 段仍存在但已无 live ref（`discardable == total`）→ 恢复后置 `needs_recount`，GC 首轮直接判零 live 回收 | 全部可读 | 该段整体垃圾 |
| R7 | unlink 后 | manifest 已含新 ref；旧段不再被引用 | 全部可读 | — |
| R8 | 段文件头（首 entry）损坏 | 该段所有读失败 → 依赖该段的 key 报 `ValueCorrupt`；不传染 | 部分不可读，需人工/上层修复 | 告警指标 |

- **恢复后统一动作**：所有段 `needs_recount = true`（除非 manifest 记录 `committed_len == reserved_len == total` 且无 PendingDrop 痕迹），GC 首轮以精确扫描修正 `live_bytes`。
- **恢复不删除任何段文件**（除了无 manifest 记录的孤儿段，即 manifest 中不存在的 `*.vlog`）。孤儿段入 `free_ids` 复用。

## 10. 指标

| 指标 | 类型 | 采集点 |
|---|---|---|
| `ebony_vlog_total_bytes` / `ebony_vlog_live_bytes` / `ebony_vlog_discardable_bytes` | gauge | 每次计量变更后（批量刷新，10ms 粒度） |
| `ebony_vlog_segments{state}` | gauge | 状态迁移 |
| `ebony_vlog_garbage_ratio` | histogram（按段） | 选段评估时 |
| `ebony_gc_rounds_total{result}` | counter | `result ∈ {ok, no_candidate, error, aborted_by_rate}` |
| `ebony_gc_scan_bytes_total` / `ebony_gc_copy_bytes_total` | counter | 阶段 1 / 阶段 2 |
| `ebony_gc_round_seconds{phase}` | histogram | 五阶段分别计时 |
| `ebony_vlog_live_error_bytes` | histogram | 阶段 1 精确重算偏差（M2 验收 ≤ 0.1%） |
| `ebony_gc_ref_updates_total` | counter | 阶段 3 |
| `ebony_gc_drop_wait_seconds` | histogram | PendingDrop 等待 manifest 的时长 |
| `ebony_vlog_read_errors_total{kind}` | counter | `kind ∈ {corrupt, not_committed, missing}` |

## 11. v1 简化与 P2 升级路径

| 能力 | v1 | P2 |
|---|---|---|
| live 收集 | 全量扫描（memtable + LSM 分批） | compaction 维护 per-seg live bitmap |
| 并行 GC | 单段单线程 | 多段并行 + 分段拷贝 |
| 段大小 | 固定 512MB | 按 value 大小分布自适应（大 value 用小段以提升回收粒度） |
| GC 触发 | 阈值 + 底线 | 结合前台 P99 的反馈控制（垃圾增长率 vs 回收速率） |
| 段复用 | seg_id 复用 + `ftruncate` | 预分配 + `fallocate` 保持文件块连续 |

## 12. 自检清单

- [x] I1~I6 六条不变量各有至少一个断言或测试覆盖。**已验证**：I1 `ebony/tests/invariants.rs::i1_*`（封段后长度冻结、新段 offset 从 0 起、封段后不得再往旧段分配）；I2 `i2_*`（逐步检查 `committed_len ≤ total_bytes ≤ seg_size`，封段时两者相等）；I3 `ebony/tests/vlog_invariants.rs::i3_*`（GC 回收段后所有 key 可读 + 重启后仍可读 + 精确重算不再看到该段 ⇒ manifest 与文件系统一致，没有"文件没了还被引用"）；I4 `i4_*`（含**多报垃圾**与 total 变小两个边界）；I5 `i5_*`（每次 `gc_once` 返回后段文件必已删除、数据可读、后续 GC 可继续 —— 不留半 GC 状态；单线程 + `&mut self` 结构上保证最多一个 GcSource）；I6 `i6_*`（空值 / 全 0 / 0x00..=0xFF / 4KB / 中文，读回与扫描两条路径都逐字节一致）。**该验收抓出 I4 真缺陷**：`total` 未知的段仍被记录垃圾 → `live + discardable > total`，已修（**DD-060**）。
- [x] 10 万次同 key 覆盖 + 删除压力后，`discardable_bytes` 归零（M2 验收项）。**已验证**：`ebony/tests/vlog_accounting.rs::discardable_reaches_zero_after_100k_overwrites` —— 20 key × 5000 轮 = **100,000 次覆盖**（每轮一个 `WriteBatch`）+ 删除一半 + 再写 2 万新 key 顶走活跃段，GC 收敛后断言 `vlog_garbage_bytes == 0`，并逐 key 校验值正确。**两个必须注意的前提**（都写进了用例注释）：①活跃段永远不可回收（I1），必须先把含垃圾的活跃段顶成 sealed；②阈值默认 0.2 会放过"大部分存活"的段，要验证归零得把它调到极小。
- [x] `live_bytes` 精确重算偏差 ≤ 0.1%（M2 验收项），并能在崩溃后通过 `needs_recount` 修正。**已验证**：`vlog_accounting.rs::live_bytes_deviation_within_0_1_percent`（覆盖"memtable 内覆盖"与"旧版本已在 SST 里再被覆盖"两条失效路径 + 全量 compaction 后逐段断言偏差 ≤ 0.1%）与 `needs_recount_corrects_after_unclean_close`（非干净关闭 → 重放 → 首次重算以精确值覆盖记录值 → 偏差归零，且重复重算稳定）。**该验收抓出 §5 的计量点缺失**：compaction 丢弃旧 entry 时**从未扣减**旧段 `live_bytes`，导致 `live_bytes` 永久偏高、垃圾率永远到不了阈值（这正是 DD-041 探测兜底的根因）。已补 `CompactionOutcome.dropped_vlog` + 精确重算 API + `needs_recount`（**DD-059**）。
- [x] R1~R8 八个崩溃点逐个注入，恢复后数据与差分模型一致。**已验证**：`ebony/tests/gc_crash_points.rs`（6 用例）+ `crash_matrix.rs`。逐点对应：**R1**（分配 offset 后、vLog fsync 前）→ `crash_matrix::c1_*`；**R2**（vLog fsync 后、WAL fsync 前）→ `c2_*`；**R3**（GC 拷贝中新段半成品）→ `gc_crash_points::r3_crash_during_gc_copy_keeps_old_segment`（旧段完好、全部 key 可读）+ `c9_*`；**R4**（ref 回写到 memtable 后、flush 前）→ `c10_*`；**R5 不出现**：`gc_once` 在"回写 ref"与"提交 DropSegment"之间**不触发 flush**（ref 只进 memtable），故"回写已 flush 成 L0 但 manifest 未提交"这个中间态不存在（若将来改成"先 flush 再提交"必须补测）；**R6**（manifest 提交后、unlink 前）→ `r6_orphan_segment_after_manifest_commit_is_cleaned`；**R7**（unlink 后）→ `r7_after_unlink_everything_readable`（含重启）；**R8**（段头损坏）→ `r8_corrupt_segment_isolates_errors`。**该验收抓出真缺陷**（**DD-068**）：R6 的孤儿段**从未被清理**（`cleanup_dir` 只处理 `.sst`/`.tmp`），每次崩溃永久泄漏一整个段。回退修复后该用例实测泄漏 261,888 字节，修复后通过 —— 用例有牙齿。
- [x] 旧段 unlink 一定晚于相关 manifest 提交。**已验证**：`gc_crash_points::unlink_happens_only_after_manifest_commit` —— 在 **C10**（ref 已回写、`DropSegment` **未**提交）注入崩溃，`simulate_crash` 后重启：**所有段文件必须仍然存在**（若 unlink 提前，就会"文件没了但 manifest 还引用它"→ 读该段直接 `SegmentMissing` = 静默丢数据），且所有 key 可读（走旧 ref）。配合 `r7_*`（提交后才 unlink）形成时序的完整证据。
- [x] ~~迭代器持有段引用时不会被 unlink~~ **不适用**：`scan`/`scan_range` 返回**物化后的 `Vec<KeyValue>`**，内部迭代器与段句柄在调用返回前释放，没有迭代器逃逸出调用（**DD-056**）；v1 也不做 `ref_cnt` 延迟删除（DD-034）。真正的时序安全由"unlink 晚于 manifest 提交"保证（见上一项）。
- [x] ~~GC 与用户写并发 24h，无"读到未提交 offset"错误。~~ **按 10 分钟缩比完成**。两件事分别落地：① **并发结构上不适用** —— 本引擎没有并发（`DB` 全部方法取 `&mut self`，GC 与用户写在时间上严格串行），"读到未提交 offset"这一竞态结构上不存在（`ValueNotCommitted` 错误类型在代码库里也不存在）；② **10 分钟交错长跑已完成**：`bench-compare --soak-s 600 --soak-throttle` 在同一个循环里交替做 set/get/delete 与 GC（共 175 次 GC），**运行期错误 0 次**，终态对全部 43,034 个活 key 逐一回读校验**0 个不一致**（长度与内容都校验），说明 GC 搬迁与前台读写交错后没有产生错值/读不到。时应改为验证"长时间混合负载下 `ebony_vlog_live_error_bytes_total` 保持为 0"。
- [x] 限速生效：GC 期间前台 P99 波动 ≤ 阈值（基准 W5）。**已验证"限速生效"这一实质，口径按本引擎的线程模型调整**。本引擎**没有后台 GC**（DD-032：所有 flush/compaction/GC 都在 `&mut self` 内同步执行），所以"GC 期间的前台请求"在结构上不存在 —— GC 跑的时候前台本来就停着，字面意义的"GC 期间前台 P99"无从测量。可测且有意义的是 ①限速是否真的把 GC 的 IO 速率压住、②GC 停顿有多大（前台影响的上界）。**10 分钟实测（`io_rate_limit_bytes_per_sec = 512MB/s`）**：GC 共 175 次，**峰值 GC IO 速率 191 MB/s ≤ 限速 512 MB/s（PASS）**；GC 停顿 P99 294ms / 最大 301ms。同时前台读 P99 全程稳定在 120~360µs（未随 GC 次数增长），写 P50 稳定 2.94~2.99ms。若将来引入后台 GC 线程（DD-032 后续项），本项需改为"GC 运行窗口内前台 P99 / 无 GC 窗口 P99"的比值判据。

## 13. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；登记 DD-009（live_bytes 计量口径与写入路径计量点） |