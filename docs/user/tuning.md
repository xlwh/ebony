# 调优指南

**先说结论：默认值就是生产值。** `Options::new(path)` 在"半读半写、value 4KB"
的目标负载下已经落在 KPI 区间（见 [`performance.md`](performance.md)）。

这份文档是**当你的负载偏离目标负载时**该动哪些旋钮、以及为什么。
调参前请先读 [`performance.md`](performance.md) §1——不知道口径，调参就是猜。

---

## 1. 决策树：先判断你属于哪类负载

```
value 通常多大？
├─ < 1KB        → 关 vLog（默认），关注点查延迟
├─ 1KB ~ 64KB   → 开 vLog，关注写放大
└─ > 64KB       → 必开 vLog，关注段大小与 GC

读多还是写多？
├─ 写 >> 读     → 考虑 Tiered 层、加大 write_buffer、降低压缩级别
├─ 读 >> 写     → 加大 block_cache、提高 bloom 位数、保持 Leveled
└─ 半读半写     → 默认配置

能接受丢数据吗？
├─ 不能         → 保持 sync_writes = true（默认），并用 write_async 合并 fsync（§2.11）
└─ 能（日志/缓存）→ sync_writes = false，吞吐可提升一个数量级
```

---

## 2. 影响最大的五个参数

按影响从大到小排。**一次只改一个**，改完用 [`performance.md`](performance.md) §2
的命令量一遍。

### 2.1 `vlog_enabled` + `inline_max_bytes`（默认开，按值大小自动分离）

决定 value 放哪儿，是**结构性**选择，影响写放大、磁盘占用、读延迟三件事。

默认 `vlog_enabled=true`：`≤ inline_max_bytes`（512B）的值内联，超过的进 vLog。

| 配置 | 写放大 | 磁盘 | 命中读 | 适用 |
|---|---|---|---|---|
| `vlog_enabled=false` | 高（value 跟着 LSM 搬） | 大 | 快（值就在节点里） | value < 1KB |
| `vlog_enabled=true`，`inline_max_bytes=512` | **低** | **小** | 慢一次随机读 | value ≥ 1KB |

实测（本地 4KB value、10 万键，同一引擎同口径，3 轮中位数）：写 / 点读两者在噪声内
持平（写 151k vs 146–153k，读 255k vs 251k），收益在占用与写放大：**磁盘省 12%、
常驻内存 904MB → 64MB**（远端口径）；代价是 `sync_writes=true` 时批写 44k → 27k ops/s
—— vLog 要先 fsync 段、再 fsync WAL。

```rust
let mut o = Options::new("/data/mydb");
o.inline_max_bytes = 512;   // ≤ block_bytes / 4，否则启动校验失败
// 写入密集且开 sync_writes 时，如果值只有几百字节，可以关掉整个分离：
// o.vlog_enabled = false;
```

**约束**：`inline_max_bytes ≤ block_bytes / 4`。默认 512 对应 block 16KB；
如果你把 block 调小，这里也要跟着调小。

### 2.2 `write_buffer_bytes`（默认 64MB）

memtable 上限。**直接决定写吞吐和 L0 文件数**：

- 太小 → 频繁 flush、L0 文件多、compaction 压力大、写放大上升；
- 太大 → 内存占用高、崩溃恢复要重放更多 WAL、单次 stall 更久。

默认 64MB（对齐 RocksDB）：实测 1M×100B 内联写从旧默认 256MB 降到 64MB，
常驻内存 177MB → 80MB、写吞吐 698k → 954k ops/s；继续降到 32MB 吞吐增益
趋缓（1.16M ops/s）但 L0 更碎。多 writer 分片（`write_memtables > 1`）时
该值是**总量预算**，由各分片共享。

经验值：**给它的内存 ≥ 单次写入峰值 × 4**，且不超过进程可用内存的 1/4。

**与 WAL 的硬约束**（DD-085）：WAL 文件上限必须 ≥ 2 × `write_buffer_bytes`，
否则写满 write_buffer 时 WAL 会先被写爆。引擎默认按 `write_buffer_bytes`
自动推导 `wal_file_bytes`（`Options::wal_file_bytes = 0` 表示自动）。
**手动设置时务必满足这个不等式**，启动会校验。

### 2.3 `block_bytes`（默认 16KB）

SST 数据块大小，必须是 4KB 的倍数。

| 取值 | 效果 |
|---|---|
| 4KB | 点查读放大低（只读需要的块），但每块 key 少、扫描慢 |
| 16KB（默认） | 均衡 |
| 64KB | 扫描快、压缩率高，点查要多读几倍数据 |

**范围扫描为主就调大，点查为主就调小。**

### 2.4 `bloom_bits_per_key`（默认 10）

约 1% 假阳率。每 key 多 1 bit 约多 0.12 字节内存。

| 位数 | 假阳率 | 场景 |
|---|---|---|
| 10（默认） | ~1% | 通用 |
| 16 | ~0.05% | 大量"查不存在"的负载（如缓存穿透防护） |
| 0 | 关闭 | 几乎全是命中查询，省内存 |

**"未命中读"占比高时，这是最划算的参数**——ebony 未命中读已经比 RocksDB 快
1.5~2.3×，主要靠 bloom 早退。

### 2.5 `level_multiplier`（默认 10）与 `base_level_bytes`（默认 256MB）

决定每层容量与层数，直接影响**读放大**（每层一次查找）和**空间放大**。

- 调大 `level_multiplier`（如 20）→ 层数少、读放大低，但单次 compaction 更大、
  空间放大上升；
- 调小（如 4）→ 空间放大低，但层数多、读放大高。

容量估算：`总容量 ≈ base_level_bytes × (1 + T + T² + ... + T^(max_level-1))`。
默认 T=10、7 层，量级在 TB 以上；**小库请调小 `base_level_bytes`**，
否则数据永远堆在 L0，永远在 compaction。

### 2.6 `flush_sync`（默认 true）：持久化等级

`flush_sync=false` 时 flush **不 fsync** SST/manifest、也不轮转 WAL：变更攒在内存，
等 checkpoint（`DB::sync()` / `close()` / WAL 用满 90%）一次性落盘。掉电后靠保留的
WAL 重放恢复，**不会读到错值，也不会打不开**，但恢复要重放更长的 WAL。

| `sync_writes` | `flush_sync` | 已 ack 写 | 已 flush 数据 | 崩溃后 |
|---|---|---|---|---|
| true | true（默认） | 不丢 | 不丢 | 重放 WAL 尾部 |
| false | true（默认） | 可能丢尾部 | 不丢 | 同上 |
| true | false | 不丢 | **可能丢未 checkpoint 部分** | 重放保留的 WAL，结果一致 |
| false | false | 可能丢 | 可能丢 | 重放保留的 WAL（尾部也可能丢） |

适合：批量导入、离线建库、可重跑的数据管道。不适合：把 `flush()` 当"已持久化"
用的场景 —— 那种场景要么保持默认 `true`，要么显式调 `DB::sync()`。

```rust
let mut o = Options::new("/data/bulk");
o.sync_writes = false;   // 批量导入不需要逐条持久
o.flush_sync = false;    // flush 也不同步，攒到 checkpoint
// …写完…
db.sync()?;              // 一次性落盘（补 SST fsync + manifest + 轮转 WAL）
```

### 2.7 `mmap_advice`（默认 `WillNeed`）：冷读的预读策略

SST 与 vLog 都用只读 mmap，Open 时给内核一条预读建议：

| 取值 | 内核建议 | 冷读 20k 随机读（4 KB 值，NVMe） |
|---|---|---|
| `WillNeed`（默认） | `MADV_WILLNEED`，打开即异步预读整文件 | 11,790 op/s，p50 4.8 µs，盘读 37.3 KB/读 |
| `Random` | `MADV_RANDOM`，关预读 | 3,917 op/s，p50 300 µs，盘读 7.7 KB/读 |
| `None` | 不加建议，走内核默认（≈`Random`，但不显式关） | 同上量级 |

**默认不要在普通机器上改成 `Random`**：它把盘读降到 1/5，但每次缺页都要同步等盘
（QD1 往返 ~300 µs），吞吐掉 2/3；4 进程并发也一样（4,954 → 1,971 聚合 op/s）。
预读在这里买的是并发深度，不是浪费带宽。

只有在这些前提下才考虑 `Random`：读带宽是硬约束（网络盘、限速盘、与写共享带宽）、
且库远大于内存、单次只碰极少量 key，可以接受 p50 上升两个数量级。

```rust
let mut o = Options::new("/data/archive");
o.mmap_advice = ebony::options::MapAdvice::Random;  // 仅上述场景
```

完整 A/B 数据见 [`docs/bench/2026-12-19-s3-mmap-advice.md`](../bench/2026-12-19-s3-mmap-advice.md)。

**vLog 独立建议**：`vlog_mmap_advice` 默认 `None`（跟随 `mmap_advice`）。若 SST 以
随机点查为主想设 `Random`、而 vLog 仍以顺序扫描/批量回放为主，可以只把 SST 调成
`Random` 并给 vLog 显式保留 `WillNeed`：

```rust
let mut o = Options::new("/data/mixed");
o.mmap_advice = ebony::options::MapAdvice::Random;       // SST 随机点查
o.vlog_mmap_advice = Some(ebony::options::MapAdvice::WillNeed); // vLog 仍预读
```

**段句柄/mmap 缓存上限**：`vlog_open_segments_max` 默认 `256`（`0` = 不限）。
reader 缓存每个段一个 fd + 一个只读映射，段数很多的库会线性占用 fd 与虚拟地址空间；
超过上限时按近似 LRU 淘汰最久未打开的段（级联释放 fd 与 mmap），下次读该段自动重开。
调小可用于 fd 受限场景（如 `ulimit -n` 较小），调大减少段数远大于 256 时的重开抖动。

### 2.8 `background_flush`（默认 false）：flush 交给 worker

打开后写路径只把 memtable 转成 immutable 并投递给 flush worker，自己立刻返回写下一个
memtable；worker 失败时按 DD-127 的回滚路径把库恢复到可重开状态，数据不会悄悄丢。

```rust
let mut o = Options::new("/data/ingest");
o.background_flush = true;
```

**默认不开**：2026-12-19 在 NVMe 上做了 2 GB（500k × 4 KB）与 400 MB 两套 A/B，
P99、`max`、总墙面都与关闭时无系统差异（见
[后台 flush A/B](../bench/2026-12-19-s5-background-flush.md)）。原因是写线程等的不是
"flush 的 CPU"，而是内核脏页限流；把 flush 挪到别的线程不减少要落盘的字节数。

它真正有用的场景是**单次 flush 很贵**：压缩级别高（flush 时要压 64~256 MB）、
memtable 很小导致 flush 抖动、或读延迟对 flush 期间的 CPU 抢占敏感。这些场景值得打开试；
确认生效的办法是看写 SST 的 `pwrite64` 是否不再发生在 put 所在线程
（`strace -f -e trace=pwrite64` 的 tid 变了即为生效）。

### 2.9 `compaction_threads`（默认 1）：compaction 分片并行

compaction 按本层输入文件的 key 边界把区间切成互不相交的若干片，多个分片同时归并，
产物按 `smallest_key` 排序后再一次提交编辑；崩溃点只在整轮结束时触发一次，语义与单线程
逐 key 等价（`ebony/tests/compaction.rs::parallel_subcompaction_matches_single_thread` 锁定）。

```rust
let mut o = Options::new("/data/bulk-merge");
o.compaction_threads = 4;
```

代价与边界：

- 峰值内存 ≈ `compaction_threads × 单个分片的读缓冲`（分片各自持有块缓存引用，不是整份拷贝）；
- 分片数受"本层输入文件个数"限制：L0 只有 2 个文件时最多切 2 片，调 8 没有意义；
- 带过滤钩子的 compaction（`drop_range`/TTL）也走这条路，钩子必须 `Sync`。

**默认仍是 1**：2026-12-19 的 A/B（vLog 分离 2 GB `fillrandom`、内联值 200 MB 覆盖写）
在 tmpfs 上两侧墙面 0.243 s vs 0.245 s、用户态 CPU 0.20 s 完全相同；真实盘上出现的
0.4 s / 1.6 s 双峰与线程数无关（详见
[GC 与并行 compaction A/B](../bench/2026-12-19-s5-gc-and-compaction.md)）。
本代 compaction 的工作量（CPU 0.2 s 量级）还没大到需要并行。

### 2.10 `vlog_gc_auto`（默认 false）/ `vlog_gc_idle_ms`（默认 3000）

自动 GC 由后台 worker **常驻**执行，省掉应用侧定时调 `DB::gc_once()`。触发不再要求
静默空闲，条件（全部满足）：

1. `vlog_gc_auto = true` 且库可写（只读库不跑）；
2. 当前没有打开的读快照（`vlog_readers == 0`，否则搬移会与读竞争）；
3. 满足任一空间信号：
   - 全局垃圾量 ≥ `vlog_gc_min_bytes`；
   - vLog 总量自上次自动 GC 以来增长 ≥ `vlog_gc_min_bytes`（覆盖写计量保守时的兜底）；
   - 全局垃圾率 ≥ `vlog_gc_threshold` 且总量 ≥ `min(vlog_gc_min_bytes, vlog_segment_bytes)`。

空闲与否只决定后台一轮搬几段：距最后一次写 ≥ `vlog_gc_idle_ms` 时走快路径连搬到
不达阈值；写入活跃时每轮只搬一段就让出写锁，回等待点，避免长临界区连续卡写。
后台轮询周期取 `min(vlog_gc_idle_ms, 1000)`（下限 100ms），把空闲判据调大也不会让
活跃写期间的垃圾迟迟不回收。

**活跃段早封**：覆盖写时活跃段垃圾率 ≥ `max(vlog_gc_threshold, 0.5)` 且段总字节 ≥
`max(min(seg/16, vlog_gc_min_bytes), max(seg/64, 4KB))` 时，写路径慢路径会提前封掉
该段（等于不等写满整段），并把最新 `committed_len` 立刻写进 manifest——GC 才能及时
选它为候选，空间放大锯齿更小。`vlog_segment_bytes` 因此不再被限制为 ≥ 16×
`target_file_bytes`（只要求 ≥ 2 个 block），16/32MB 小段也可用。

```rust
let mut o = Options::new("/data/blob");
o.vlog_gc_auto = true;
o.vlog_gc_idle_ms = 10_000;   // 空闲 10s 就连续搬；忙时每轮仍只搬一段
o.vlog_gc_min_bytes = 1 << 30;
```

观测：`ebony_gc_auto_total`（跑了几轮）、`ebony_gc_auto_errors_total`（失败轮数，
自动 GC 的失败不会报给写者，只能看这个）、`ebony_vlog_gc_moved_bytes_total`。

### 2.11 `group_commit`（默认 true）：同步写的 fsync 合并

`sync_writes = true` 时每条写都要 fsync，但**同一时刻只有一次 fsync 真正在跑**：
并发的 `write_async` 合并成一个提交组，先到的当 leader 落盘，其余等同一个 `SyncTarget`。

```rust
let h = db.write_async(&batch)?;   // 返回时不保证已持久
h.wait()?;                          // 需要持久时再等，语义等价 write() 返回
```

`.93` 实测（100B 内联值、20k 条、`sync=1`，K = 每次 `wait` 前攒的写数）：

| 配置 | ops/s | 相对 K=1 |
|---|---|---|
| K=1（逐条 fsync） | 2,633 | 1.0× |
| K=8 | 19,526 | 7.4× |
| K=32 | 64,544 | 24.5× |
| K=128 | 177,702 | 67× |
| RocksDB `--sync=1` 对照 | 2,645 | 1.0× |

两条边界：

- **只合并 WAL 的 fsync**。vLog 段的 fsync 仍然就地执行、不参与组提交，所以走 vLog 的值
  （`> inline_max_bytes`，默认 512B）拿不到这个收益：4KB 值下 K=32 只有 2.4k ops/s，与 K=1 持平。
- **K 不是配置项**，是调用侧的攒批（`write_async` × K 次 + 一次 `wait`）。
  `group_commit=false` 是回退开关，退回"每条写自己 fsync"。

实测数据与口径见 [2026-12-19 KPI 回归与 F3/F4 专项](../bench/2026-12-19-kpi-regression-f3-f4.md) §5。

### 2.12 `write_memtables`（默认 1，`0` = 自动）：多写者分片

活跃 memtable 按 key 哈希拆成 N 个分片（N 必须是 2 的幂且 ≤ 16），单 key 写入在
分片锁内完成（seqno 分配 + vLog/WAL 追加 + 插 memtable），不同分片并行；batch/
维护操作仍走全局 `write_mu`。`write_buffer_bytes` 是各分片共享的**总量**预算，调大
N 不会放大常驻内存上限。

- 单线程写：保持默认 `1`（无分片路由/锁开销，最快）；
- 多线程并发写（多连接/多 worker）：设 `min(写线程数, 8)`，或 `0` 自动按可用核数
  取 ≤ 8 的最大 2 的幂；
- `.93` 多线程实测（4KB value fillrandom，同一二进制）：T1 约 57 万、T4 约 96 万、
  T8 约 110 万 ops/s（提升主要来自分片并行 + 组提交）。

```rust
let mut o = Options::new("/data/multi-writer");
o.write_memtables = 4;      // 或 0（自动）
```

### 2.13 内容感知编码（`vlog_dedup` / `vlog_cdc` / `vlog_delta`，默认全关）

这三项都是**空间换写 CPU**，收益完全取决于数据分布，所以默认全关：

| 参数 | 适用负载 | 实测要点 |
|---|---|---|
| `vlog_dedup=1` | 同值重复率高（模板/镜像/重复快照） | 重复值 mixed 414MB → 7.1MB（58×），吞吐 −19%；**唯一值**时 `0` 收益且吞吐 −42% |
| `vlog_cdc=1` | 值局部相似（前缀时间戳、追加、嵌字段） | 按内容切块复用，代价是一次切块+指纹 |
| `vlog_delta=1` | 同 key 版本化值只改尾部少量字节 | 版本化数据仅约 1% 命中（省 4MB/414MB），吞吐 −36% |

**建议做法**：先抽样（例如把 1 万条样本值的重复字节占比 / 同 key 上一版值公共前缀
算出来）再决定开哪一项；不确定就保持关闭。冷段压缩
（`vlog_cold_compression`）在带 `zstd` 的构建里**默认开启**：只在 GC 搬迁冷段时以
`vlog_compression_level` 压缩，热写路径零成本；代价是读到冷值要解压（比裸读慢约 66%）。
基准测试若要"全无压缩"口径，请显式把 `vlog_compression = 0` 且
`vlog_cold_compression = 0`。

---

## 3. 按场景给的具体配置

### 3.1 写密集（日志、埋点、消息）

```rust
let mut o = Options::new("/data/wal-like");
o.write_buffer_bytes = 512 << 20;   // 512MB，减少 flush 次数
o.levels.level_kinds = vec![LevelKind::Tiered];  // 层内合并，写放大更低
o.level_compression = vec![0, 0, 1, 1, 1, 1, 1, 1];  // 降压缩级别，省 CPU
o.sync_writes = false;              // 仅在能接受丢最近若干秒数据时
```

代价：读放大升高（Tiered 层内要查多个 run）。

### 3.2 读密集（配置中心、维表）

```rust
let mut o = Options::new("/data/read-mostly");
o.block_cache_bytes = 4 << 30;      // 4GB，尽量把热数据放块缓存
o.bloom_bits_per_key = 16;
o.levels.level_multiplier = 20;     // 层数少，读放大低
o.level_compression = vec![0, 0, 3, 3, 3, 3, 3, 3];  // 保持压缩，省 IO
```

### 3.3 大 value（图片、文档、序列化对象）

```rust
let mut o = Options::new("/data/blob");
o.vlog_enabled = true;
o.inline_max_bytes = 512;
o.vlog_segment_bytes = 1 << 30;     // 1GB 段，减少段数
o.vlog_gc_threshold = 0.30;         // 垃圾率更高才 GC，减少 GC 频率
o.vlog_gc_min_bytes = 2 << 30;      // 全局垃圾到 2GB 才启动
```

**为什么调大 GC 阈值**：大 value 的 GC 要搬大量数据，频繁 GC 会抢写带宽。
代价是磁盘占用上升。

### 3.4 日志 / TTL 型（只关心最近的数据）

```rust
let mut o = Options::new("/data/ttl");
o.levels.level_kinds = vec![LevelKind::Fifo];
o.levels.fifo_max_bytes = 8 << 30;  // 8GB 上限，超了淘汰最老文件
```

**Fifo 会丢数据，这是语义不是 bug。** 只能配在 L0（DD-037），配在更深的层
启动即报错——因为深层文件按 key 区间切分，按时间淘汰会整段删掉某个 key 区间。

### 3.5 内存受限（边缘设备、sidecar）

```rust
let mut o = Options::new("/data/small");
o.write_buffer_bytes = 16 << 20;    // 16MB
o.block_cache_bytes = 32 << 20;     // 32MB
o.table_cache_open_files = 64;      // 少开 fd
o.levels.base_level_bytes = 64 << 20;
o.vlog_enabled = false;             // 小内存下别开，省一次随机读和段缓存
```

**注意**：`write_buffer_bytes` 要 ≥ 4 × `block_bytes`，否则启动校验失败。

---

## 4. 压缩怎么配

`level_compression` 是**每层**的 zstd 级别，0 = 不压缩。

默认 `[0,0,3,3,3,3,3,3]`：L0/L1 不压（延迟敏感、数据新、很快会被 compaction 掉），
深层压（数据冷、留存久、压了省 IO）。

向量**可以比层数短**：没写到的深层**继承最后一项**，不是回落到 0。
比如 `[0,0,3]` 在 7 层库上等价于 `[0,0,3,3,3,3,3]`；想让最深层也保持同一个
级别时不用把数组补满。每项取值必须在 0..=22（zstd 范围），否则 `open` 报
`InvalidOptions`。

| 层 | 建议 | 理由 |
|---|---|---|
| L0 / L1 | 0 | 马上要重写，压缩是白费 CPU |
| L2+ | 3（默认） | 通用均衡 |
| 冷数据层 | 6~9 | 读少，CPU 换空间 |

**基准测试时要显式关掉压缩**（两侧都关），否则测的是压缩算法而不是引擎
（见 [`performance.md`](performance.md) §5 第 3 条）。

---

## 5. 缓存与 fd

| 参数 | 默认 | 说明 |
|---|---|---|
| `block_cache_bytes` | 2GB | SST 块缓存。**热数据集能装下就装下**，这是读性能最直接的旋钮 |
| `table_cache_open_files` | 1024 | 同时打开的 SST fd 上限。文件多时要调大，否则频繁 open/close |
| `resident_max_level` | 2 | 该层及更浅层的 reader 常驻不淘汰，减少重复 open |
| `vlog_open_segments_max` | 256 | vLog reader 缓存的段句柄/mmap 上限（0 = 不限），LRU 淘汰 |

**块缓存命中率**用 `db.block_cache_hit_ratio()` 看。低于 80% 说明缓存不够或
访问模式太随机。

---

## 6. 并发模型（调参前必须理解）

`DB` 内部是"一把读者共享读锁 + 一把写者串行锁"（DD-125）：

| 操作 | 锁 | 并发度 |
|---|---|---|
| `get` / `multi_get` / `scan` / `scan_cursor` / `stats` / `metrics` | `core` 读锁 | **多读者并发** |
| `put` / `delete` / `write` / `write_batch` / `flush` / `compact_range` / `gc_once` | `write_mu` → 短持 `core` 写锁 | **单写者** |

关键变化：**写者内部再分两段**。追加 WAL、写 memtable、提交 manifest 这些
毫秒级以下的操作持 `core` 写锁；flush 的 SST 落盘与 compaction 的重写在
`core` 写锁**之外**执行（`write_mu` 仍持有，所以写者之间依旧串行）。

compaction 本身由引擎的后台 worker 执行（DD-127）：

- worker **不取** `write_mu`，所以写者可以在持写锁时等它做完（`db.flush()` 就是这么做的）；
- worker 每轮持 `compact_mu`（与手动维护操作互斥），只在 prepare / commit 的
  短临界区取 `core` 写锁，重写期间不持任何 `DB` 锁；
- 写者只在 L0 触及 **Stop** 水位时才等 compaction 收尾 —— soft 水位以上的积压
  全在后台消化，不会摊到某一次 `put` 上；
- 需要确定性（故障注入、层次断言）时把 `background_compaction` 设为 `false`，
  退回"只在 Stop 水位由写者同步压"。

所以：

- **多线程读没问题**，把 `DB` 放进 `Arc` 即可；
- **写必须串行**。多线程写会在 `write_mu` 上排队，不需要调用方再加锁；
- **长扫描不阻塞点查**（都是读锁），但**会阻塞写**（写锁要等所有读者退出）；
- **flush / compaction 不再阻塞读**：读者只在"提交 bookkeeping"的短临界区等待。
  全量重建索引那种大批次写入，不会再让点查延迟跳到秒级。

长扫描 + 高写入的场景，用 `ScanCursor` 分批取，而不是 `scan()` 一次拿全量：

```rust
let mut cur = db.scan_cursor(b"user:", b"user;");
loop {
    let batch = cur.next_batch(1000)?;
    if batch.is_empty() { break; }
    for (k, v) in batch { /* ... */ }
    // 每批之间会释放读锁，写线程能插进来
}
```

`scan_cursor` 拿的是**快照**（冻结文件集合 + `mem` + `imm`），所以扫描期间即使有
写入和 flush，结果也是一致的、不会重复或漏 key。峰值内存与批大小成正比，与区间
大小无关。

**避免每行堆分配**：大范围扫描/统计优先用 `StreamIter`（`db.stream_iter(lo, hi)`，
逐行零拷贝借出 `EntryRef`）或回调式 `db.scan_range_each(lo, hi, |k, v| { ... })`
（引擎按批把行序列化进复用帧缓冲，再借切片给回调，不构造 `Vec<KeyValue>`）。只有
确实需要把全量结果留在内存里时才用 `scan`/`scan_range`。

**写者要避开的唯一反模式**：在持有 `DB` 引用时做长事务式逻辑（先在读线程里
攒几秒数据再一把 `write_batch`）。此时那一次提交本身是短的，但 memtable 会在
一次提交里变大，随后的一次 flush 也更长 —— 换来的是写线程更长的停顿，而不是
读延迟（读已经不受影响）。需要时用固定大小的批次循环提交。

---

## 7. 不要动的参数

| 参数 | 为什么别动 |
|---|---|
| `max_batch_bytes`（64MB） | 超过会拒绝写入；调大容易在单批里耗尽内存 |
| `l0_stop_files`（36） | 写阻塞水位，调大只是把 stall 推迟到更糟的时刻 |
| `io_rate_limit_bytes_per_sec`（256MB/s） | 限速是为了让前台读不被后台 compaction 饿死；除非磁盘很强，别关 |
| `wal_file_bytes` | 让引擎自动推导；手改必须满足 ≥ 2 × write_buffer |

---

## 8. 调参后的验证清单

改完参数**必须**做这几件事，否则可能"快了但坏了"：

1. **跑正确性测试**：`cargo test -p ebony`（或你的集成测试）。
   参数改错往往不报错，只是行为变差；
2. **跑 `ebony-inspect verify`**：10 项一致性检查，确认库结构完好；
3. **量三个数**：写吞吐、命中读 p99、磁盘占用。只快一个不算成功；
4. **看 `db.metrics()`**：`compaction_write_amp()` 有没有变差、stall 次数有没有上升；
5. **跑长时间压测**：至少让 compaction 完整走完一轮，短测试看不到稳态。

---

## 9. 相关文档

- [`performance.md`](performance.md)：性能口径与实测数据（调参前必读）
- [2026-12-19 KPI 回归与 F3/F4 专项](../bench/2026-12-19-kpi-regression-f3-f4.md)：组提交 K 扫描、`StreamIter` 对比、与 RocksDB 的最新比值
- [`README.md`](README.md) §2：全部默认值表
- [`troubleshooting.md`](troubleshooting.md)：调参后出问题怎么查
- `../design/detailed/README.md`：DD 编号可查每个默认值的来龙去脉
