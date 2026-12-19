# 与 RocksDB 的整体对比：可借鉴项与三批落地（2026-12-19）

## 1. 结论

拿 `2026-12-18` 的引擎口径数据（tmpfs、单线程、同一套参数）当基线，逐层拆 RocksDB
的做法，挑出**能落到 ebony 且不破坏现有格式/语义**的部分，分三批实现、实测、提交：

| 批次 | 主题 | 落地项 | 实测结论 |
|---|---|---|---|
| A | 读路径 CPU 热点 | block cache 存归一化无压缩块、restart 校验惰性化、L1+ 二分 + 提前 break、memtable 探针免分配 | 命中点查 4 KB **+3.0%**、100 B **+10.0%**；强制走 zstd 块时 **5.5× / 4.2×** |
| B | 写与稳态 | 限速器按流逝时间补桶、`max_compaction_bytes` 真正生效（input expansion）、Slow 真实背压、compaction SST fsync 开关 | 写吞吐在噪声内（±3%）；小文件写放大中性；为稳态与正确性兜底 |
| C | 能力型功能 | 逐操作 PerfContext、运行时 `set_options` 安全子集 | 埋点关闭时读路径无退化（4 KB +6.0%、100 B 持平），写路径持平 |

**一句话**：`2026-12-18` 报里唯一的结构性短板是"命中点查 0.63×"，本轮把它定位到
**每次命中重解压 + 每块 25 次 restart 校验**这两个纯 CPU 动作上，A 批直接消掉了它们
（zstd 口径 5.5×）；剩下 3 项（B/C）不追单项吞吐，补的是 RocksDB 早就有的**稳态与
可运维性**能力。

三批落地后的整体 KPI 复测见 `2026-12-19-kpi-round.md`（四口径 × 五 workload）。

## 2. 基线：差距到底在哪

引擎口径（`docs/bench/2026-12-18-local-nvme-vs-rocksdb.md` §4.1，ours / rocks）：

| 指标 | 比值 | 判断 |
|---|---|---|
| fillseq / fillrandom | 1.82× / 1.68× | 已领先，无需动 |
| readmissing（未命中） | 1.80× | 已领先，无需动 |
| readrandom（命中） | **0.63×** | **唯一短板** |
| seekrandom | 1.02× | 持平 |
| 命中点查 P50 / P99 | 1.23× / 1.16× | 延迟只差 20%，吞吐差 37% ⇒ 瓶颈在每操作固定开销 |

命中路径的固定开销，按代码逐层拆开是四处，全部是 RocksDB 已经做掉而我们没做的：

1. **block cache 存的是压缩块**：每次命中都要 zstd 解压 + 重算 CRC，再把解压结果丢掉。
   RocksDB 的 `BlockContents` 在 `ReadOptions`/cache 里存的是"可直接解析"的形态。
2. **每块解析都付 O(n_restarts)**：16 KB 块 ≈ 25 个 restart，校验在热路径上反复做。
   RocksDB `Block::Iter` 只在 `Seek` 时通过 restart 二分定位，正常 `Next` 不碰 restart 表。
3. **L1+ 找文件是线性扫**：RocksDB 用 `Version::Get` 的二分（`FindFile`）。
4. **memtable 探针分配临时 `Vec`**：RocksDB 的 `Arena`/`SkipList::Key` 直接借用入参。

## 3. 对比矩阵

| 域 | RocksDB 的做法 | ebony 原状 | 本轮动作 |
|---|---|---|---|
| block cache | 存归一化块，压缩只发生一次（未命中时） | 存原始压缩块，命中即解压 | **A1** 缓存归一化块 + 入缓存前 verify |
| 块解析 | restart 表仅在 seek 时二分用 | 每次 parse 校验全部 restart | **A2** verify → parse_assuming_valid → 惰性 restart 校验 |
| 层内找文件 | `FindFile` 二分 + `key > largest` 提前退出 | 线性扫全部文件 | **A3** `partition_point` 二分 + 向前兜底 + 提前 break |
| memtable 探针 | 借用入参，无分配 | 每层构造 probe `Vec` | **A4** `iter_user_key_from` 免分配 |
| 限速器 | `GenericRateLimiter` 按时间片补桶 | 只有阻塞式取额度时才补桶，`try_acquire` 吃空即不恢复 | **B1** 按流逝时间补桶 + 每秒重置 compactor 份额 |
| compaction 输入规模 | `max_compaction_bytes` 限制单次输入总量 | 配置项存在但没生效 | **B2** 按 key 顺序并入相邻文件，总量 ≤ cap |
| 写停顿 | `WriteDelay`/`Stop` 真拖慢写者 | Slow 只记账不拖慢 | **B3** Slow 在取写锁前 sleep（水位可热调） |
| compaction 输出持久化 | `bytes_per_sync` / 关闭 flush fsync | 恒 fsync | **B4** `compaction_sync` 开关（默认 true，语义不变） |
| 观测 | `PerfContext`（逐操作计数） | 只有全局 `stats()` | **C1** 线程局部 PerfContext |
| 运行时改参 | `DB::SetOptions` | 只能重开库 | **C2** `set_options` 安全子集 |
| 索引 | partitioned index（大文件 + 内存受限场景） | 每文件索引整块常驻 | **不做**（§7.1） |
| prefix bloom / prefix seek | 支持 | 无 | **不做**（§7.2） |

## 4. A 批：读路径 CPU 热点

### 4.1 改了什么

- **A1 block cache 存归一化块**（`types/sst_block.rs::normalize_uncompressed` +
  `sst/reader.rs`）：未命中时解压一次、重算 CRC、重建无压缩 trailer 再入缓存；
  命中路径直接 `Arc::clone`。压缩块只可能出现在首次读，命中永远不解压。
- **A2 restart 校验惰性化**：`Block::parse` 拆成 `verify` + `parse_assuming_valid` +
  `validate_restarts`；热路径不再对 25 个 restart 逐个校验，校验挪到"首次入缓存"。
- **A3 L1+ 二分**：`lookup_inner_via` 用 `partition_point` 定位候选文件，向前兜底一个，
  `key > largest_key` 立刻 break（RocksDB `FindFile` 同款）。
- **A4 memtable 免分配探针**：`SkipList::iter_user_key_from` 直接借用入参，不再每层 new 一个 `Vec`。

正确性用例：`tests/read_path.rs::compressed_blocks_read_back_after_cache_normalization`
（`level_compression=[3;8]`、600 条 300 B、3 轮 get + 全量 scan 逐条比对）。

### 4.2 实测（192.168.1.93，tmpfs，交替，不绑核）

同库口径（库由旧二进制建，两侧读同一份拷贝，4 轮交替，`abC2.sh`）：

| 用例 | old（A 批前） | new（A+B+C） | 变化 | p50 | p99 |
|---|---|---|---|---|---|
| readrandom 4 KB（不压缩，默认） | 625,666 op/s | **644,434** | **+3.0%** | 1.27→1.30 µs | 4.53→**4.10 µs** |
| readrandom 100 B（全 memtable） | 1,696,076 op/s | **1,865,726** | **+10.0%** | 0.43→**0.40 µs** | 1.65→**1.45 µs** |

强制走 zstd 块（`--compression 1 --write_buffer 32MB`，让 point lookup 命中压缩块，`abA2.sh`）：

| 用例 | old | new | 倍数 | p50 | p99 |
|---|---|---|---|---|---|
| readrandom 4 KB | 116,021 op/s | **634,468** | **5.5×** | 12.30→**1.20 µs** | 16.87→**3.97 µs** |
| readrandom 100 B | 402,365 op/s | **1,682,820** | **4.2×** | 3.50→**0.43 µs** | 4.80→**1.73 µs** |

**读法**：默认参数下 L0/L1 不压缩，所以 A 批只在 100 B（全内存路径）兑现；
一旦库里有压缩块（`level_compression` 默认 L2+ 就是 3），命中点查就从"每次重解压"
变成"只解压一次"，这是 5.5× / 4.2× 的来源。可以推断 12-18 的"命中点查 0.63×"
主要不是访存墙，而是**每个命中都重解压**；这条要在下一轮引擎对比里用 RocksDB
同参数（压缩开）复核。

## 5. B 批：写与稳态

### 5.1 改了什么

- **B1 限速器补桶**（`io/rate_limit.rs`）：`Bucket` 记 `last_refill`，`try_acquire`
  按 `now - last_refill` 补桶；compactor 份额每 1 秒重置。旧实现只有阻塞取额度才补桶，
  后台 compaction 只调 `try_acquire`，桶吃空后**永久不恢复**（等于静默关掉限速）。
- **B2 `max_compaction_bytes` 生效**（`lsm/picker.rs`）：L1+ 选出种子文件后，按 key
  顺序并入相邻文件，累计 `<= max_compaction_bytes`；种子本身不受限、trivial move 不扩张。
  对齐 RocksDB `PickCompaction` 的 `input expansion`。
- **B3 Slow 真实背压**（`lsm/stall.rs` + `db.rs`）：`slow_delay` 只读一次 core（短读锁、
  不分配），在**取写锁之前** sleep；滞回逻辑（3 进、跌破水位才出）保持不变。
- **B4 `compaction_sync`**（`Options`，默认 true）：compaction 输出现场是否 fsync。
  默认值与既有行为一致；关掉可对齐 RocksDB `bytes_per_sync=0` 的口径做对比实验。

### 5.2 实测

写吞吐（`fillrandom`，`--sync 0`，交替）：

| 用例 | old | new | 结论 |
|---|---|---|---|
| 400k × 100 B | 843,299 op/s | 848,545 op/s | +0.6%，噪声内 |
| 200k × 4 KB（`abB3.sh`，4 轮） | 403,118（380.6k~414.7k） | 414,648（407.4k~421.3k） | 区间重叠，噪声内 |

写放大专项（`--write_buffer 2MB --target_file_size 1MB`，压出多文件层，`abB2.sh`）：

| 用例 | old | new |
|---|---|---|
| 300k × 100 B | 24,542,865 B / 23 SST | 24,542,865 B / 23 SST |
| 200k × 1 KB | 214,592,600 B / 4 SST | 214,592,600 B / 4 SST |

落盘字节与文件数**逐字节一致** ⇒ B2 在这个规模不改变 compaction 结果（种子文件本来
就超过 cap 时不会扩张）。它的价值在**稳态**：层内文件多、单个种子很小时，避免一次
compaction 把整层几十个文件全并进来（RocksDB 的 write stall 主因之一）。

B1 无法做 A/B：旧二进制没有 `--io_rate_limit` 参数（`rc=2`），改为单测 + 代码推理作证
（`try_acquire_refills_by_elapsed_time`、`compaction_share_resets_every_second`）。

## 6. C 批：能力型功能

### 6.1 PerfContext（`ebony/src/perf.rs`，对齐 `set_perf_context_level`）

```rust
db.perf_enable();                 // 打开（自动清零），线程局部
// ... 一段可疑的读写 ...
let p = db.perf_context();        // 取快照并清零
// p.gets / p.get_total_ns / p.memtable_hits / p.imm_hits
// p.l0_files_probed / p.level_files_probed / p.bloom_checks / p.bloom_rejects
// p.block_cache_hits / p.block_cache_misses / p.blocks_decompressed / p.decompress_ns
```

关闭时埋点只做一次线程局部布尔读（`enabled()`），不计数、不计时。
实测（`abC.sh`，我方新旧二进制交替 3 轮）：读 4 KB **631k → 669k（+6.0%）**、
100 B 持平（波动区间重叠）、写 4 KB +0.8%、写 100 B 持平 ⇒ **关闭态没有可测退化**。

### 6.2 set_options（`ebony/src/runtime.rs`，对齐 `DB::SetOptions`）

| 键 | 含义 | 约束 |
|---|---|---|
| `l0_soft_files` | 触发 compaction 的 L0 文件数 | 1..=4096，且 `<= slow` |
| `l0_slow_files` | 开始拖慢写入 | 1..=4096，且 `< stop` |
| `l0_stop_files` | 写入等到泄压 | 1..=4096 |
| `slow_delay_us` | Slow 每多 1 个文件的延迟 | `<= 1s` |
| `io_rate_limit_bytes_per_sec` | 后台 IO 限速 | 0（关闭）或 `>= 8MB/s` |

三条设计约束：

1. **只开放不用重写数据的子集**。`block_bytes`/`bloom_bits_per_key`/`level_compression`
   已经写进 SST，`block_cache_bytes` 的分片在打开时定死，改了会读到旧格式 ⇒ 一律拒绝重开。
2. **先全量校验，再整批写入**。水位交叉校验失败时**整批不改**：现网一个笔误
   （比如 `stop < slow`）就能让写入永久卡在 Stop，宁可让调用方拿到错误。
3. **未知键不静默忽略**，报错信息带可用键清单。

`StallController` 与 `IoRateLimiter` 与 DB 共享同一份 `RuntimeTunables`（原子量），
热调对下一次写入/下一次取额度立即生效；`is_enabled` 与打开时同口径校验避免
"1 MB/s 把后台饿死"这类配置。

## 7. 评估后不做的两项

### 7.1 partitioned index（不做）

- ebony 每个 SST 的索引是"块数 ×（末键 + BlockHandle）"，默认 `block_bytes=16KB`、
  `target_file_bytes=32MB` ⇒ 单文件最多 ~2048 条、约 **80~100 KB**（估算，键长 16~24 B）。
- `target_file_bytes` 默认只有 32 MB（RocksDB 常见 64~256 MB），**索引总量占比 < 0.3%**，
  且 `resident_max_level=2` 只让 L0~L2 常驻、L2+ 受 `max_open_files=1024` 的 LRU 约束。
- 分区索引换来的是"大文件 + 内存紧张"场景的收益，而当前默认参数下它只会多一层索引查找、
  多一次二级缓存访问。**除非把 `target_file_bytes` 调到 256 MB 以上，否则不该做**。

### 7.2 prefix bloom / prefix seek（不做）

- ebony 的公开读接口是"整键 `get`"与"范围 `scan`"：前者用整键 bloom 已经足够
  （`readmissing` 1.80× 领先），后者本来就要顺序读块，bloom 帮不上。
- prefix seek 的收益前提是"同一前缀反复 seek + 迭代"，我们没有这种 API（`ScanCursor`
  是单向游标），加了也没有调用方能吃到。
- 更硬的约束：prefix bloom 需要**额外的 filter block + `whole_key_filtering` 标志**，
  属于 SST 格式变更，与"只做不破坏格式的优化"这一轮的原则冲突。留给以后做格式版本升级时一起考虑。

## 8. 回归与已知问题

本轮全量跑过的 target（`--features fault-inject` 一并开启）：

```
read_path  block_cache  sst_roundtrip  bloom_scale  properties  verify_matrix
scan_cursor  options_defaults  db_levels  l1_invariant  level_kinds  invariants
differential  io_throttle  background_compaction  drop_range  kv_separation
perf_context  runtime_options   + lib 单测（picker / stall / rate_limit / runtime）
```

**已知既有问题（非本轮引入，已用 `git stash` 在 HEAD 上对照验证）**：

1. `cargo test --lib` 的 `lsm::locks` 3 个锁序测试在 HEAD 上同样失败
   （`left: [] right: ["write_mutex"]`，线程局部锁序栈在测试并行下互相污染）。
2. `background_flush_error_reaches_writer_without_data_loss` 间歇失败：HEAD 上连跑
   6 次仍有 1 次失败（后台上抛错误的竞态）。

两条都记进待办，不在本轮修（会和 A/B/C 三批的正确性证据混在一起无法归因）。

## 9. 复现

```bash
# 远端代码：/root/bench/ebony-a（本轮） vs /root/bench/ebony（A 批之前的 HEAD）
bash /root/bench/abA.sh    # A 批读：默认压缩
bash /root/bench/abA2.sh   # A 批读：强制 zstd 块 + 32MB memtable
bash /root/bench/abB.sh    # B 批写
bash /root/bench/abB2.sh   # B 批写放大（小文件）
bash /root/bench/abB3.sh   # B 批写：4KB 4 轮复测
bash /root/bench/abC.sh    # C 批：读 + 写（库由新二进制建）
bash /root/bench/abC2.sh   # C 批：同库口径 4 轮（隔离库布局差异）
# 结果：/root/bench/results/{abA,abA2,abB,abB2,abB3,abC,abC2}
```

口径纪律：`REPEAT=3`（`abB3`/`abC2` 为 4）、不绑核、每轮前 `rm -rf` 库 +
`sync` + `echo 3 > /proc/sys/vm/drop_caches`、两侧逐轮交替、报中位数与区间。

## 10. 下一步（按预期收益排序）

1. ~~**用压缩开的同参数重跑 RocksDB 对比**~~ **已做**（`2026-12-19-kpi-round.md`）：
   等压缩口径下命中点查翻正到 `1.03×~1.19×`，写吞吐 `3.06×~5.17×`、范围扫描
   `2.14×~2.50×`；但翻正主要来自 RocksDB 变慢（写掉 2.9~3.4×），不能单算成我们的提速。
   同一轮暴露出的新短板是**空间放大 1.85×**（值在 vLog 且不压缩）。
2. **B2 的稳态验证**：需要在"层内文件数 ≥ 20、单文件 ~1 MB"的库上量 write stall 次数
   与 L0 峰值，否则 `max_compaction_bytes` 只是逻辑正确。
3. **C2 的运维闭环**：把 `set_options` 接到配置中心/HTTP 管理口，并把
   `runtime_options()` 暴露到指标里（现在只能代码调用）。
4. **既有 flake 清理**：`lsm::locks` 3 个测试 + `background_flush` 竞态。