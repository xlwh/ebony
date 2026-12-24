# Ebony 多线程 / 多核支持专项（立项方案）

> 状态：P0/P1/P2 全部完成并验收（2026-12-23）：`write_memtables=4/8` 下写吞吐
> T4 ≥2×T1、T8 ≥3×T1 达成，对 RocksDB 同线程归一化比值 ≥0.8 达成，
> `write_memtables=1` 无回退；全量门禁（`cargo test -p ebony --features fault-inject`
> 与 clippy）通过。实测数据与口径见 `docs/bench/2026-12-23-multithread-baseline.md` §6/§7。
> 目标：把 ebony 从"读可并发、写单写者、后台单 worker"推进到
> "多写者可扩展、后台可并行、读扩展性可量化"，并与 RocksDB 在
> `--threads=1/4/8/16` 同口径下对比。

## 1. 背景：当前并发现状与差距

### 1.1 对 RocksDB 的架构差距

- **RocksDB**：多写者引擎。每个写者写自己的 memtable / write group，WAL 组提交
  （跨线程合并 fsync）、后台 flush 多线程、compaction 多线程、`db_bench --threads=N`
  写吞吐随核数增长；生态、运维工具、社区成熟度远超 ebony。
- **Ebony 现状**（代码事实）：
  - 写入口统一走 `DB::write_staged_mode`（`ebony/src/db.rs:5957/5988`），
    先取 `write_mu`（`db.rs:5866`）再取 `core` 写锁（`db.rs:5993`），
    `Core::write_inner`（`db.rs:1928`）在同一临界区内完成：vLog append（`db.rs:2009`）、
    **vLog flush + fsync（`db.rs:2060/2072`，大值同步写时在锁内做 fsync）**、
    WAL append/flush（`db.rs:2086/2096`）、memtable 插入（`db.rs:2120`）、seqno 推进（`db.rs:2143`）。
  - 组提交（F3，`ebony/src/commit.rs:187-309`）只把 WAL fsync 移到锁外合并；
    **vLog 段 fsync 不参与组提交**，4 KB 值 `sync=1` 下 K=32 仅 2,401 op/s。
  - memtable 是单写多读 SkipList：`insert` 用 `&self + UnsafeCell`（`lsm/memtable/skiplist.rs:13-32`），
    约定由上层 `write_mu` 串行化写者；没有分片、没有内部锁。
  - 后台 flush（`background_flush`，默认 `false`，`options.rs:656`）与自动 GC
    （`vlog_gc_auto`，默认 `false`，`options.rs:687`）默认关闭，flush 在写者线程里做；
    compaction 只有一个 worker、`compaction_threads` 默认 1（`options.rs:692`），
    S5 实测 tmpfs 上 ct=4 无收益（`docs/bench/2026-12-19-s5-gc-and-compaction.md`）。
  - 读路径已有并发基础：`Arc<RwLock<Core>>` 读锁共享（`db.rs:5544-5559`）、
    block cache 按 `available_parallelism()*2` 分片（上限 64，`db.rs:1520-1525`）、
    线程局部压缩器；但 TableCache（`lsm/cache.rs:356` 单 `Mutex`）与
    vLog reader fd 缓存（`vlog/reader.rs:46` `Mutex<HashMap>`）仍有全局锁热点。
  - 所有与 RocksDB 的对比基准固定 `THREADS=1`（`scripts/compare/run_compare.sh:26`），
    `dbcmp` 没有 `--threads`，多线程扩展性**没有实测数据**。

### 1.2 格式与不变量约束（调研结论）

| 约束 | 事实 | 对多写者的含义 |
|---|---|---|
| 同 key 版本顺序 | memtable 要求同 user_key 下 seqno 降序且 `(key,seqno)` 唯一（`memtable/mod.rs:7-9`）；SST writer 断言同 key seqno 严格递减（`lsm/sst/writer.rs:151`） | 同一 key 的 `分配 seqno → 追加 WAL → 插入 memtable` 必须串行 |
| 块内 seqno delta | 格式 v2 用 `zigzag varint(seqno - base_seqno)`，允许负值（`types/sst_block.rs:32-46`） | **不要求**同一 block/memtable 内 seqno 单调；跨 key 可以并行 |
| 读水位 / 快照 | `WatermarkRegistry` 是独立 `Mutex`（`watermark.rs:15-56`），只用于旧版本回收/flush/compaction 的 `retention_floor`（`db.rs:3070/3907`） | 不需要"有快照就锁写"，多写者可保留快照可见性 |
| WAL 恢复 | 单 WAL 顺序回放；批次带连续 seqno 区间（`db.rs:1966/2351`） | 需要保证"同 key 的 WAL 出现顺序 = seqno 递增顺序" |
| vLog GC/compaction | GC 与 compaction 持 `compact_mu`（`db.rs:5873`），prepare/commit 短暂持 core 写锁，IO 在锁外 | 多写者下仍需保持锁序（`docs/ops/lock-order.md`） |

## 2. 目标与非目标

### 2.1 目标（可量化）

1. **可测量**：`dbcmp --threads N` 与 `run_compare.sh THREADS=N` 支持多线程
   `fillrandom/fillseq/readrandom/readmissing/seekrandom`，语义对齐 db_bench
   （每线程执行 `num`/`reads` 次，总计 `threads×` 次；db_bench 已实测验证）。
2. **读扩展性**：4/8 线程随机读接近线性；给出 ebony/RocksDB 同线程数吞吐比值，
   消除 TableCache / vLog reader 等锁热点。
3. **写并发**：多线程 `fillrandom` 吞吐随线程数增长（目标：4 线程 ≥ 2× 单线程、
   8 线程 ≥ 3× 单线程，最终以 P0 基线后再锁定；对 RocksDB 同线程数比值不低于
   单线程口径的 80%）。
4. **同步写与大值**：`sync=1` 且值走 vLog 时，vLog fsync 进入组提交或移出写锁，
   多线程同步写不再被逐写 fsync 锁死。
5. **后台并行**：`background_flush` 压测后决定默认策略；压缩口径下
   `compaction_threads>1` 重测并给出适用阈值。
6. **正确性与门禁**：所有并发改动必须通过 `cargo test -p ebony --features fault-inject`、
   `cargo clippy --workspace --all-targets --features fault-inject`、故障注入与崩溃矩阵；
   新并发选项默认关闭或保持语义兼容，可一键回退。

### 2.2 非目标

- 不解决生态/社区/运维工具代差（另立专项）。
- 不改变格式默认行为；多写者若需新选项，必须同步 validate / capi / ebony.h /
  dbcmp / run_compare.sh / 方案文档。
- 不追求"打满所有核"的口号；以实测扩展曲线和与 RocksDB 同口径比值为准。

## 3. 技术路线（备选与推荐）

| 路线 | 做法 | 优点 | 代价 | 结论 |
|---|---|---|---|---|
| A. 缩短临界区（低风险） | 写锁内只保留 WAL/memtable；vLog fsync 外移并纳入组提交；合并批量写 | 改动小、风险低 | 写吞吐仍单核上限，仅提升同步写与延迟 | **P1 先做** |
| B. 分片 memtable（按 key 哈希） | N 个 skiplist 各带写锁；读按哈希只查 1 片；scan 需 k 路归并；flush 产生全范围重叠 SST | 真正多写者、读不放大 | 改动面大（scan/compaction/恢复/Manifest） | 备选 |
| C. 多 active memtable + 按 key 分片写组（推荐） | 全局 `seqno` 原子分配；按 key 哈希分片的写互斥保证同 key 顺序；WAL 追加短锁（或组提交）；插入各自 memtable；读查所有 active memtable 取最高可见 seqno；flush 独立写 SST（重叠由 L0 覆盖） | 写者并行、读放大可控（active 数小，如 2~4）、与现有单 memtable 兼容（N=1 退化为现状） | 需改 WAL 恢复、flush/imm 队列、读路径多 memtable 探测、L0 重叠处理 | **P2 主路线** |
| D. 并发数据结构改写 | 把 SkipList 改成并发/无锁结构，共享单 memtable | 读放大最小 | 正确性风险最高、与现单写约定冲突 | 不推荐 |

**C 路线关键设计约束**：
- 同 key 写入在分片写锁内持有 `seqno 分配 + WAL 追加`，保证 WAL 中同 key 顺序 = seqno
  递增；不同 key 可乱序追加（块内 delta 允许负值，恢复按 WAL 顺序回放即可）。
- 读：按快照 seqno 依次/并行探测 `active memtables + immutables + SST`，取最高
  `seqno <= read_seq` 版本；单 active（默认）时路径与现状一致。
- flush：每个 memtable 独立冻结/落 SST；`imm` 队列与 WAL 轮转水位改为"所有覆盖该
  WAL 的 memtable 均已 flush 才能删旧 WAL"。
- 选项建议：`write_memtables`（默认 1，可设 2/4/8，2 的幂且 ≤16）+ `background_flush`
  默认策略复评；同步写组提交扩展到 vLog（先确保 vLog durable 再让 WAL durable）。

**P2 落地简化（与上表设计的差异）**：
- **互斥方式**：`core` 锁改为自定义 big-reader 读写锁 `CoreLock`（`ebony/src/core_lock.rs`）；
  快路径持 `core` **读守卫** + 分片锁，慢路径（`&mut Core`）持 `core` **写守卫**，
  两者天然互斥，因此**取消**了原设计的 `fast_paused` 暂停协议。
- **快路径范围**：仅 `write_memtables > 1` 启用，且只覆盖单条 `put` / `put_with_ttl` /
  `delete`；`write_memtables == 1` 时 `fast_write = false`，全部走原 `write_staged`
  （零额外开销、语义不变）。`write` / `write_batch` / `write_async` / `expire_at` 仍走慢路径。
- **分片锁与 WAL/vLog**：快路径在分片锁内完成「seqno 原子分配 → vLog 原地追加+flush →
  WAL 追加 → memtable 插入」；不同分片并行，同 key 由分片锁串行。vLog/WAL 写入仍各由
  短锁（L15/L17）保护；`sync_writes=true` 的 fsync 在锁外走组提交（vLog 先于 WAL）。
- **内存预算**：`write_buffer_bytes` 是**全部分片合计**预算；任一检查（预算到、imm 队列满、
  停顿水位非 None、WAL 逼近上限、vLog 不能原地追加、存在变更订阅者）不满足即回退慢路径。
- **订阅语义**：`DB::subscribe` / `watch` / `subscribe_prefix` 持 `core` 写守卫注册订阅；
  存在订阅者时快路径回退慢路径，由写锁串行化 `publish`，保证事件按 seqno 有序投递
  （快路径不投递事件）。
- **读路径**：活跃分片按 key 哈希只查对应分片；imm 队列里的冻结 memtable 与 SST 全查，
  合并取 `seqno <= read_seq` 的最高版本；`scan` 对所有分片 + imm + SST 做 k 路归并。
- **校验**：`Options::write_memtables` 仅允许 2 的幂且 `<= 16`（默认 1）；已同步
  `options::validate`、`OptionsBuilder`、C ABI（`EBONY_OPT_WRITE_MEMTABLES = 44`）、
  `dbcmp --write_memtables`、`run_compare.sh WRITE_MEMTABLES`。
- **快路径辅助优化（保留）**：写入侧 vLog 按线程条带分片（`VlogStats` 16 分片
  `ShardedVlogStats` + 线程局部编码缓冲）、`fast_now_ms` 每 16 次采样、`note_written`
  两处 `max_seqno` CAS 改 Relaxed、`refresh_size_hint` 步长 8 KB、单条写 `SingleOp`
  移出 WAL 临界区；memtable 乐观插入 `search_insert_pos`/`insert_encoded_at` 与
  `prefetch_node`/`prefetch_lower` 并发预取，缩短分片写锁内的检索临界区。

## 4. 分阶段路线图与验收门

### P0 · 测量能力与基线（当前）
任务：
- `dbcmp --threads N`：多线程 `fillrandom/fillseq/readrandom/readmissing/seekrandom`，
  输出总 ops、合并分位数、线程数留痕；`cluster` 单线程路径不变。
- `run_compare.sh`：`THREADS=${THREADS:-1}` 透传 `--threads` 给两侧；env.txt 记录。
- 远端 `192.168.1.93` 跑 `threads=1/4/8/16`（`REPEAT=3` 中位数、逐轮 rm -rf + drop_caches、
  不绑核为主）对比 RocksDB；结果写入 `docs/bench/` 新章节（基线表 + 扩展曲线）。
验收门：两侧命令同参数只差引擎；`threads>1` 时 dbcmp 总 ops = `threads×`；数据落档。

### P1 · 读扩展性与低风险写优化
任务：
- 读热点：TableCache 分片（按 file id hash）、vLog reader fd 缓存改 `RwLock` 或分片、
  core 读锁争用评估（如必要拆成多把读写锁）。
- `background_flush` 压测（单/多线程），给出默认值建议；压缩口径下复测 `compaction_threads`。
- vLog fsync 移出 core 写锁并接入组提交（保持 vLog durable 先于 WAL durable 的次序）。
- 同步写多线程 `fillasync` 压测，验证大值 `sync=1` 可随线程数扩展。
验收门：多线程读吞吐单调上升并接近 RocksDB 同线程比值；`sync=1` 大值 K 组提交吞吐
显著提升；全量门禁 + `tests/group_commit.rs`/`concurrency.rs` 全绿。

### P2 · 多写者核心（路线 C）
任务：
- 新增 `Options::write_memtables`（默认 1）；多 active memtable + 分片写锁 + 组提交；
- WAL 恢复、flush 提交、Manifest/版本、读路径多 memtable 可见性、快照/水位对齐；
- 故障注入：并发写 + 崩溃恢复（`crash_matrix/crash_prefix`）、同 key 并发顺序、
  快照一致性、并发 scan；锁序文档更新 `docs/ops/lock-order.md`。
验收门：`threads=4/8` 写吞吐达到 §2.1 目标；`write_memtables=1` 时性能与现状无回退；
全量测试 + clippy + 远端 REPEAT=3 基准；输出文档（含限定）。

### P3 · 工程化与生态配套（后续）
- 多线程回归基准脚本、指标（写锁等待/组提交批大小/活跃 memtable 数）；
- C ABI / 多语言绑定同步、运维文档、与 RocksDB 同口径报告模板。

## 5. 风险与回退

- **正确性风险最高**：并发写涉及 WAL 恢复、快照可见性、同 key 版本顺序 → 每个阶段
  先用单测/压力测试/故障注入闭环，再由基准验证；新选项默认关，可一键回退 N=1。
- **性能回退风险**：读路径多 memtable 探测会增加常数开销 → 要求 N=1 路径零变化、
  N>1 用 benchmark 验证净收益。
- **基准口径风险**：多线程下负载共享 keyspace、跨线程组提交效应明显，必须标明
  `threads`、`sync`、`value_pattern`、是否绑核、REPEAT 中位数；不得外推。
- **锁序**：新增锁必须写入 `docs/ops/lock-order.md` 并做死锁压力测试。

## 6. 任务清单（滚动更新）

- [x] 现状调研（写路径/memtable/水位/格式/选项/测试/脚本）
- [x] P0-1 `dbcmp --threads` 多线程基准确认（语义对齐 db_bench）
- [x] P0-2 `run_compare.sh THREADS` 透传 + env 留痕
- [x] P0-3 远端 `threads=1/4/8/16` 基线落档（`docs/bench/2026-12-23-multithread-baseline.md`）
- [x] P1-1 读热点排查与优化（TableCache 分片实验无收益已回退；读热点计数器按线程分片落地，readmissing 8/16 线程 +24%/+17%，见基线文档 §5）
- [x] P1-1b `RwLock<Core>` 读锁争用专项：以自定义 big-reader `CoreLock`（`ebony/src/core_lock.rs`）
  替换 `RwLock<Core>`，每 op 读锁降为无写者时单次共享计数读；vLog reader fd 缓存锁复测并入文档
- [x] P1-2 `background_flush` 默认策略复评；压缩口径 `compaction_threads` 复测
  （wm=4 下 `background_flush=1` 吞吐 +4~7% 但 wm=1 尾延迟 P99 恶化约 18~33%，保持默认
  `false`；`compaction_threads=4` 在压缩口径 T1/T8 均略慢 6~10%，保持默认 1；
  见基线文档 §7）
- [x] P1-3 vLog fsync 外移 + 组提交扩展（`VlogSyncTarget` 接入组提交，vLog 先于 WAL durable；
  快/慢路径锁内都不再 fsync）
- [x] P2-1 设计评审：多 active memtable + 分片写锁 + WAL 恢复细节（落地简化见 §3 末尾）
- [x] P2-2 实现与测试矩阵（`write_memtables` 选项/接口同步；`tests/concurrency.rs` 新增
  `write_memtables=4/8` 并发模型、快照隔离、vLog 大值、watcher 有序、`sync_writes` 崩溃恢复、
  同 key 并发重开一致性 6 个用例）
- [x] P2-3 远端对比验收与文档（wm=4：fillrandom T4 2.36×、T8 3.17×；wm=8：T4 2.25×、
  T8 3.04×；对 RocksDB 同线程归一化比值 fillrandom 1.60~2.65×；`write_memtables=1`
  无回退；读扩展 wm=1 readrandom T8 3.32×；锁序/基线文档已回填，见基线文档 §6）
- [x] P1-4 读命中专项：wm=1 readrandom T1/T4/T8/T16 全部反超 RocksDB
  （1.53×/1.35×/1.41×/1.82×；TableCache 快照两级结构、FastHashMap、缓存块 `BlockIndex`、
  单读线程 pread 快路径、RDTSC 时间戳、CRC32C 4 路并行；`MAP_POPULATE` 与分片 TableCache
  实验已回退；见基线文档 §8）
- [x] P1-5 fillrandom 写路径专项：wm=1 下单条写也启用既有快路径（去掉全局 `write_mu` +
  `core` 写锁串行化与逐条 `WalBatch`/`relieve` 开销，单 memtable 分片用 L14 分片锁）；
  fillrandom T1/T4/T8/T16 1.71×/1.73×/1.33×/1.37× 全部反超 RocksDB，readrandom 保持全胜；
  见基线文档 §8.5
