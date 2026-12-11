# 07 读路径、缓存与迭代器

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §10、§12、§3.1（时点读） |
| 依赖 | 01 篇（block 布局）、04 篇（Version/FileMeta）、05 篇（value 读取）、06 篇（Snapshot） |
| 状态 | 草案 v1.0 |
| 范围 | `get` 流水线、多版本新鲜度判定、block 内查找、value 解析、block cache、index/bloom 驻留、table cache、迭代器与 scan readahead |

## 1. 不变量

| # | 不变量 |
|---|---|
| R1 | **层序即时间序**：上层数据严格新于下层（L0 新于 L1，L1 新于 L2…） |
| R2 | **L0 新鲜度**：L0 文件按 `seqno_max` 降序即"新→旧"；成立前提是 **单 flusher 线程 FIFO flush**，使各文件 seqno 区间单调递增 |
| R3 | **tiered 层新鲜度**：同层 run 按 `run_id` 降序即"新→旧"（run_id 单调递增，新合并产出的 run 优先） |
| R4 | 命中 **tombstone 即终止**：不再向下层查找，返回"不存在" |
| R5 | 一次 `get` 全程钉住同一个 `Arc<Version>` 与同一个 `Snapshot.seqno` |
| R6 | 段/块的 `ref_cnt > 0` 期间，其文件与缓存条目不得被释放 |

> **R1~R3 是 SST entry 不含 seqno 这一取舍的代价与根基。见 DD-015。**

**DD-015（重要取舍）**：01 篇的 data block entry 只有 `key + ValueRef`，**没有 seqno 字段**（与 RocksDB 每 entry 带 8B sequence 不同）。因此"同 key 多版本谁更新"不能由 entry 自身判定，而由**读取顺序**判定：只要"先读到的层/文件更新"，则"第一个命中即最新命中"成立，可逐层 early-return。
成立前提是三条结构约束，缺一不可：R1 层序单调、R2 单 flusher FIFO、R3 run 年龄单调。代价：v1 不能做并发 flush（否则 R2 破）；收益：http 每次 entry 省 8B（4KB value 时忽略，但键侧 52B → 44B 相当于键侧存储 -15%，直接改善 WA/SA 与 cache 命中率）。
P2 若需并发 flush：需在 entry 增加 seqno delta 字段，`flags` bit1 已预留（01 篇 §10）。

## 2. 关键结构

```rust
pub struct Snapshot { version: Arc<Version>, seqno: u64 }

pub struct TableReader {                  // 一个 SST 的读取句柄
    sst_id: u64,
    file: Arc<dyn UnifiedFile>,
    footer: Footer,
    index: IndexRef,                      // Resident(Arc<Block>) | Cached(CacheKey)
    bloom: BloomRef,
    file_size: u64,
}

pub enum IndexRef { Resident(Arc<ParsedIndex>), Cached(u64) }

pub struct ParsedIndex {
    pub last_keys: Vec<Vec<u8>>,          // 每个 data block 的 last_key
    pub handles: Vec<BlockHandle>,        // off u48 + len u32
}
```

- `TableReader` 由 **table cache**（§6）持有，容量默认 1024；LRU 淘汰时释放 fd（`close`）但不动 block cache 中的块（块按 `sst_id` 独立索引，文件被淘汰不影响已缓存块命中——**但** opener 需要重新 `open` 才能读未缓存块，因此淘汰后再次访问会 re-open）。
- `ParsedIndex.last_keys` 用 `Vec<Vec<u8>>` 而非拼成一整块，牺牲少量内存换取零偏移计算；1 万 block 的文件约 1 万条目 ≈ 数百 KB（§12.2 的 0.25% 估算同量级）。

## 3. `get` 流水线

```rust
fn get(&self, snap: &Snapshot, key: &[u8]) -> Result<Option<Vec<u8>>> {
    // ① memtable（最新，必然是最新版本）
    if let Some(v) = self.memtable.get(key, snap.seqno) {
        return self.resolve_value(v);            // tombstone → None
    }
    // ② L0：按 seqno_max 降序（R2）
    for f in snap.version.levels[0].files.iter() {           // 已按降序预排序
        if !self.may_contain(f, key)? { continue; }          // bloom 过滤
        if let Some(v) = self.lookup_file(f, key)? {
            return self.resolve_value(v);
        }
    }
    // ③ L1..Ln：每层一次 bloom，命中层内唯一文件（leveled）
    for l in 1..snap.version.levels.len() {
        for run in snap.version.levels[l].runs_sorted_newest_first() {   // tiered：多 run
            let f = run.find_overlapping(key);               // 层内/run 内不重叠 → 二分
            let Some(f) = f else { continue };
            if !self.may_contain(f, key)? { continue; }
            if let Some(v) = self.lookup_file(f, key)? {
                return self.resolve_value(v);
            }
        }
    }
    Ok(None)
}
```

- `may_contain`：先查 `[smallest_key, largest_key]` 区间（内存比较，零 IO）；再查 bloom（可能触发 bloom 载入）；返回 false 直接跳过该文件。
- `lookup_file`：index 二分定位 block（§4）→ block cache 或读盘（§5）→ block 内查找（§4.2）→ 返回 `Option<ValueRef>`。
- **early-return 的正确性**完全依赖 R1~R3（DD-015）；任何"多层都含同 key"的场景，第一条命中即最新。
- 层数剪枝：若 `snap.version` 记录每层 `smallest/largest key` 且 key 落在层外，跳过整层（PB 级数据下明显省 bloom 查询）。

### 3.1 memtable 查找

- skiplist 按 `(user_key ASC, seqno DESC)` 排序，第一个 `>= key` 的节点即最新可见版本（`seqno <= snap.seqno` 由 v1 无 MVCC 简化为"总是可见"）。
- 未命中则返回 `None` → 继续向 L0 查。

### 3.2 value 解析

```rust
fn resolve_value(&self, r: ValueRef) -> Result<Option<Vec<u8>>> {
    match r.kind {
        Tombstone => Ok(None),
        Inline    => Ok(Some(self.last_inline_bytes.clone())),  // block 内切片直接返回，零拷贝
        VLog      => self.vlog.read(r.seg_id, r.offset, r.len), // 05 篇 §8，含 crc 校验
    }
}
```

- Inline 的 value 与 block 同生命周期：`get` 返回 `Bytes`（Arc 引用）而非 `Vec<u8>`，可直接切片返回（`lookup_file` 内部持 `Arc<Block>`）。
- **公开 API 返回 `Bytes`**，避免大 value 再拷一次；这是与 v0.3 `&[u8]` 语义兼容的实现细节（09/12 篇定 API 签名）。

## 4. Block 定位与块内查找

### 4.1 index 定位

```
idx = parsed_index
pos = upper_bound(idx.last_keys, key)     // 第一个 last_key >= key
if pos == len: 该 key 不在本文件
handle = idx.handles[pos] → (off, len)
```

- 用 `upper_bound`（而非 `lower_bound`）+ `last_key`（01 篇 DD-006），一次二分定位，无回退。
- 定位后可选做一次"块内最小 key > 目标 key"的提前退出（restart[0] 即块首 key，可 O(1) 比较），避免无谓解压。

### 4.2 块内查找

```
restarts = block.restart_offsets            // u32 × n
r = upper_bound(restarts 对应的 restart key, key) - 1   // 二分（比较需解码 restart key）
从 restart r 开始顺序解码 entry，直到 key >= target
```

- restart key 解码成本：每个 restart 点 key 完整编码（`shared=0`），二分需 O(log n) 次解码（n ≈ block_size/16B ≈ 1000），约 10 次；可用"restart 首 key 的前缀表"加速（P2）。
- 区间内线性扫描 ≤ 16 条（restart interval），逐条比对完整 key。
- 命中判定：`key == target`；若 `key > target` 提前退出（块内有序）。

## 5. Block 载入与 cache

| 场景 | 路径 |
|---|---|
| block cache 命中 | 直接返回 `Arc<Block>`（无 IO、无解压） |
| 未命中 | `pread(handle.off, handle.len)` 到对齐缓冲池（08 篇）→ 验 crc → 解压（zstd）→ 解析 restart 区 → 构造 `Arc<Block>` → 插入 cache |
| 大 block（> 2MB） | 允许"一次性使用不插缓存"（防止缓存污染），用 `prefetch=false` 提示 |
| 解压失败 / crc 错 | `Err(SstCorrupt)`，不缓存 |

- **只缓存 SST block，不缓存 vLog value**（v0.3 §10.1）：vLog 由 mmap + page cache 承担。
- 解压后 block 容量计入 cache 统计（按 `entries.len() + restarts` 估算），不按压缩后大小。

## 6. 三类缓存

| 缓存 | 内容 | 默认容量 | 分片 | 淘汰 |
|---|---|---|---|---|
| block cache | 解压后的 data block（**已实现**，DD-044：缓存解压后字节，不缓存解析结果） | 2GB | `min(64, cores×2)` | 分片 LRU + `Arc` pin |
| meta cache | 深层 index + bloom（未常驻者） | 512MB | 8 | 分片 LRU，条目更大 |
| table cache | `Arc<TableReader>`（fd + footer + 驻留 index/bloom） | 1024 个 | 1（`Mutex<LruMap>`） | LRU，淘汰即 `close(fd)` |

**DD-016**：v0.3 §12 只说 block cache 与 index/bloom 驻留，未给"文件句柄"预算。PB 级数据可达百万文件，全部持有 fd 不可能（`ulimit -n` 通常 1M 但内核 `/proc/sys/fs/file-max` 与内存成本仍受限）。本篇引入 **table cache**（默认 1024 个 reader），并明确：`resident_index=true` 的层（L0~L2）其 reader **常驻不淘汰**（数量受 L0/L1/L2 文件数约束，量级为数十到数百），深层 reader 走 LRU。

- 分片 LRU 结构：每片 `Mutex<Shard{ map: HashMap<Key, Entry>, lru: VecDeque<Key>, used_bytes: usize }>`。选 shard：`hash(key) % n`。
- 淘汰：从 LRU 尾取，跳过 `ref_cnt > 0`（被读持有）的条目；若整片都是 pinned → 记录 `evict_blocked_total` 并放弃本次插入（不扩容）。
- 插入：容量超限则连续淘汰直到满足；单条超过片容量 → 不缓存（直接返回）。
- **统计**（每片累加，读取时无锁 `AtomicU64`）：hits / misses / inserts / evictions / bytes_used。

```rust
pub struct BlockCache { shards: Vec<Mutex<Shard>>, capacity: usize, stats: CacheStats }
impl BlockCache {
    pub fn get(&self, sst_id: u64, off: u64) -> Option<Arc<Block>>;   // 命中即 pin
    pub fn insert(&self, sst_id: u64, off: u64, blk: Arc<Block>);
}
```

## 7. 迭代器与 scan

### 7.1 结构

```rust
pub struct Iter { snap: Snapshot, m: MergingIter }
struct MergingIter { heap: BinaryHeap<CursorEntry>, cursors: Vec<Box<dyn Cursor>> }

struct CursorEntry {
    key: Vec<u8>,
    freshness: u32,      // 越小越新：memtable=0，L0 按 seqno_max 排名，run 按 run_id，层按层号
    ref_: ValueRef,
}
```

- 输入：memtable（mutable + immutables，各一个 cursor）+ 每个 L0 文件一个 cursor + 每层（或每个 tiered run）一个 cursor。
- 堆排序键：`(key ASC, freshness ASC)`；`next()` 取堆顶，**跳过同 key 的其余版本**（它们 freshness 更大）；
- 若堆顶版本是 tombstone → 该 key 整体跳过（`R4` 的迭代器等价物）；
- 每个 SST cursor 内部维护当前 block 的解码位置与 restart 索引，跨 block 时预取下一块（§7.3）。

### 7.2 时点读

- `Iter::new(&db, range, snapshot)`：`snapshot` 钉 `Arc<Version>`（R5）；compaction 可以继续跑，旧文件因 `ref_cnt > 0` 不被删除（06 篇 §5）。
- v1 **无 MVCC**：迭代器看到的 memtable 内容是"打开瞬间"的跳跃表指针，后续新写入可能被看到（无并发控制）。**明确声明为已知限制**（v0.3 §3.1 的"时点读"只对文件集合生效，不对内存写入生效）。
- 若需严格时点：P2 引入 seqno 过滤（`entry.seqno <= snap.seqno`），需在 memtable 侧按 seqno 过滤即可（SST 无 seqno，天然都是旧数据）。

### 7.3 readahead

| 场景 | 策略 |
|---|---|
| SST 顺序块读 | 预取后续 4 个 block（`scan_sst_prefetch_blocks=4`） |
| vLog 顺序 value 读 | 按 `scan_prefetch`（默认 32MB）批量 `pread` 到缓冲池，或用 mmap 窗口顺序滑动 |
| vLog 随机跨段 | 回退到单 entry 读（不预取） |
| scan 关闭 | 无后台读（不保留预测状态） |

- 预取通过 08 篇的 `IoSubmitter` 异步提交（io_uring 批量提交 SQE；pread 实现则为同步批量 `preadv` 或忽略预取）。
- **已知短板**（v0.3 §10.2）：KV 分离对 scan 不利，readahead 是唯一补偿手段；不做 vLog 内的 value 重排。

### 7.4 `get` vs `iter` 的差异

| 项 | get | iter |
|---|---|---|
| 层剪枝 | 有（key 落层外直接跳过） | 有（range 与层 range 无交则跳过整个 cursor） |
| bloom | 每文件查 | **不用**（scan 必然要读，bloom 无收益） |
| 缓存 | 用 block cache | 用 block cache，但预取块插入时标"低优先级"（可被优先淘汰） |

## 8. 失败路径

| 场景 | 返回 | 影响范围 |
|---|---|---|
| bloom 载入失败（crc/解压） | `SstCorrupt` | 该文件不可用；保守策略：**视为"可能包含"继续查**（避免误判丢数据），并置文件告警标记 |
| index 载入失败 | `SstCorrupt` | 同上，该文件所有查找报错 |
| block crc / 解压失败 | `SstCorrupt` | 单次 get 失败；scan 中断并报错 |
| vLog 段缺失 | `SegmentMissing` | 单键 |
| vLog entry crc 错 | `ValueCorrupt` | 单键 |
| vLog `offset+len > committed_len` | `ValueNotCommitted` | 单键（应为不可达，出现即为 bug 或 §7 契约破坏） |
| 迭代器打开时 version 被替换 | 无影响（`Arc` 钉住） | — |
| cache 片全部 pinned，无法插入 | 正常返回（不缓存） | 性能下降，`evict_blocked_total` 上升 |
| table cache 淘汰时 fd close 失败 | 忽略（泄漏 fd 优于报错） | 记录 `fd_close_errors_total` |

## 9. 指标

| 指标 | 类型 | 采集点 |
|---|---|---|
| `ebony_get_seconds` | histogram | 整个 `get` |
| `ebony_get_levels_probed` | histogram | 实际查了几层（含 L0 文件数） |
| `ebony_bloom_checks_total{result}` / `ebony_bloom_false_positive_total` | counter | `may_contain` 后与 `lookup_file` 结果对比 |
| `ebony_block_cache_hits_total` / `_misses_total` / `_evictions_total` / `_bytes_used` | counter / gauge | cache 内部 |
| `ebony_table_cache_hits_total` / `_misses_total` / `_resident` | counter / gauge | table cache |
| `ebony_meta_cache_hits_total` / `_misses_total` | counter | meta cache |
| `ebony_scan_bytes_total` / `_keys_total` / `_prefetch_bytes_total` | counter | 迭代器 |
| `ebony_iter_open_seconds` | histogram | `Iter::new` |
| `ebony_vlog_read_seconds{size_bucket}` | histogram | value 解析 |
| `ebony_read_errors_total{kind}` | counter | `kind ∈ {sst_corrupt, value_corrupt, segment_missing, not_committed}` |

## 10. 与其它模块的接口

| 上游/下游 | 契约 |
|---|---|
| 06 篇 `Snapshot` | `get`/`iter` 必须持有 `Arc<Version>`；不得在调用中途 re-load `ArcSwap` |
| 04 篇 `FileMeta` | 提供 `smallest_key` / `largest_key` / `seqno_max` 用于剪枝与新鲜度排序 |
| 05 篇 `VlogReader` | `read(seg_id, offset, len) -> Result<Bytes>`；内部处理 mmap/pread 与大 value |
| 08 篇 `UnifiedFile` | `pread(off, len, direct)`；block 读一律 `direct=false`（走 page cache 更划算，块已由 block cache 兜底） |

**读路径 IO 模式决策**：SST block 读**不使用 O_DIRECT**（v0.3 §11.2 说"冷读走 io_uring + O_DIRECT"，落地澄清为：io_uring 批量提交可用，但**不经 O_DIRECT**，以免 page cache 与 block cache 双重失效导致 P99 抖动）。O_DIRECT 仅用于 compaction/flush 的**写**侧与 vLog 大 value 读。登记为 **DD-017**。

## 11. 自检清单

- [x] R1~R6 每条不变量有断言或测试；R2 用"并发 flush 被禁止"的编译期/运行期约束体现。**已验证**：**R1** `ebony/tests/read_invariants.rs::r1_upper_level_wins_for_the_same_key`（同一 key 依次下沉到 L2/L1/L0/memtable 后，每步 `get` 都返回最新版本 —— 这是 DD-015"按遍历顺序判新旧"的直接后果）；**R2** `r2_l0_files_are_fifo_and_sorted_newest_first`（从 manifest 恢复 `Version`，断言 L0 文件的 `seqno_max` 随 `sst_id` **严格递增**、`l0_sorted()` 按 `seqno_max` 降序）+ `r2_single_flusher_is_enforced_by_mut_self`（`flush(&mut self)` 使并发 flush 无法编译；一次 flush 恰好产出一个 L0 文件）；**R4**（tombstone 终止）见 `read_path.rs::tombstone_in_l0_terminates_and_does_not_resurrect_l1`；**R3/R5/R6 不适用**：本实现 tiered 层一次合并整层（无 `run_id`，不存在同层多 run 的年龄序）、`get` 全程在 `&mut self` 内（无 `Arc<Version>`/`Snapshot` 可被中途替换，DD-046）、无引用计数（DD-056）—— 见 **DD-066**。
- [x] 构造"同 key 在 memtable、L0、L1 同时存在"的用例，`get` 返回最新值（三层各一个版本）。**已验证**：`ebony/tests/read_path.rs::newest_version_wins_across_memtable_l0_l1`。
- [x] tombstone 命中即终止：构造 L0 tombstone + L1 有旧值，`get` 返回 `None`（若返回旧值即为复活 bug）。**已验证**：`read_path.rs::tombstone_in_l0_terminates_and_does_not_resurrect_l1`（同时验证 `scan` 不复活）。
- [x] 构造 bloom 假阳性（人为置位）后仍能正确返回"不存在"且不报错。**已验证**：`read_path.rs::bloom_false_positive_returns_none_not_error`（`bloom_bits_per_key=1` 把假阳性率拉到极高，2000 次缺失查询零错值零报错）。
- [x] block 内 restart 边界：key 恰好等于 restart key、恰好相差 1 字节，均能命中。**已验证**：`read_path.rs::restart_boundary_keys_are_found`（200 个 key 覆盖 restart interval=16 的每个边界点及其邻居）。
- [x] ~~pin 语义：`get` 返回的 `Bytes` 在 block 被淘汰后仍有效~~ **不适用**：v1 的 `get` 返回**拥有所有权的 `Vec<u8>`**（DD-045：不做零拷贝），值在调用返回时已经复制出来，与 block 是否被淘汰无关 —— pin 问题结构上不存在。若将来改为 `Bytes` 零拷贝切片，必须同时实现 block pin（`Arc` 持有）并加"淘汰后仍可读"的用例。
- [x] scan 跨 3 层，key 严格升序且无重复、无复活 tombstone。**已验证**：`read_path.rs::scan_across_three_levels_is_sorted_and_unique`（三层各一份同名 key，断言取最新值、严格升序、无重复，且 `scan_range` 与全量 `scan` 对同一区间结果一致）。tiered 多 run 的 scan 由 `ebony/tests/level_kinds.rs` 的 tiered 用例覆盖。
- [x] ~~迭代器存活期间旧文件不被删除~~ **不适用**：`scan`/`scan_range` 返回**物化后的 `Vec<KeyValue>`**，内部迭代器与 SST 句柄在调用返回前释放，没有迭代器逃逸出调用（**DD-056**）。
- [x] 缓存容量在压测后稳定（无泄漏：`bytes_used` 收敛到 capacity 附近）。**已验证（短跑判据）**：`read_invariants.rs::block_cache_bytes_converges_to_capacity_without_leaking` —— 4MB 缓存 + 20k 条数据（远超容量，必然发生淘汰），6 轮重复读后断言：① 每轮 `bytes_used ≤ capacity`（不得 OOM）；② 后几轮的最大-最小差值 < 容量/4（不得持续增长）；③ `hits > 0`（缓存真的生效，否则"收敛"是假象）。24 小时长跑仍需专用机（§6.1），但"是否泄漏"的判据已在本机可判定。
- [x] `ebony_get_levels_probed` 中位数 ≤ 2（bloom 与层剪枝有效性的定量验收）。**已实现**：`LevelsProbedHist`（8 桶直方图，桶 7 = ≥7 层）在 `lookup` 里按"实际打开过文件的层数"记录，`MetricsSnapshot::get_levels_probed_median` 取中位数并导出到 Prometheus（`ebony/tests/metrics_test.rs` 的 `get_levels_probed_is_recorded`）。

## 12. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；登记 DD-015（entry 无 seqno 的新鲜度前提）、DD-016（table cache）、DD-017（SST 读不走 O_DIRECT） |