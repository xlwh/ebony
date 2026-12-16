# ebony vs bbolt vs badger：能力差集与三方压测

> 2026-12-15。回答两个问题：
> ① 对照 bbolt / badger，ebony 还缺哪些**接口与能力**；
> ② 在同一台 Linux 机器上，三方**可对照**的性能差距是多少。
>
> 基准代码：`bench/three-way/`（可复现）；原始数据：`2026-12-15-three-way-raw.tsv`。

## 1. 结论

**能力面：ebony 目前是"单写者 + 无事务"的最小 KV 内核，缺的是一整层"数据库语义"。**
最关键的六项：**事务/快照读、TTL、前缀/范围删除、备份恢复、只读打开、统计指标导出**
（Rust 侧 `stats()` 已有，C ABI / Go 绑定没暴露）。另外反向遍历、桶/命名空间、
自增序列、变更订阅、Merge、加密、内存模式也都没有。

其中 **快照读 / 异步提交 / 流式迭代器**已作为格式级取舍记录在案（DD-046 / DD-047 /
DD-056），补齐需要动 SST 格式（给 entry 加回 seqno），不是"漏做"，要单独立项。

**性能面：ebony 不是全面落后，而是"形态差异"非常清晰。**

| 维度 | 结论 |
|---|---|
| 100B 写入 | **ebony 最快**：1.08M ops/s，bbolt 0.87×、badger 0.74× |
| 100B 磁盘 | **ebony 最省**：13.8MB，bbolt 2.3×、badger 2.0× |
| 负查询 | **ebony 最快**：1.16M ops/s，bbolt 0.71×、badger 0.57× |
| 100B 混合读写 | **ebony 最快**：441k ops/s，两家约 0.6× |
| 顺序扫描 / seek | bbolt 的 mmap 零拷贝形态快 2–5×（正拷出时仍有 3.8×），badger 最慢 |
| 4KB 值 | **inline 是陷阱**：混合读写掉到 39.5k ops/s（vlog 模式 199k，bbolt 176k） |
| 4KB 点查 | ebony(vlog) 289k，bbolt 318k（1.10×）、badger 260k（0.90×） |
| 持久化写 | 三家同一量级（1.4k–2.5k/s）；vlog + sync 最差（980/s，两次 fsync） |

一句话：**默认配置下，ebony 在"小值 + 写多"场景赢，在"大值 + 更新"场景输给 bbolt；
4KB 必须开 vLog，否则混合负载会塌 5 倍。**

## 2. 测法与环境

| 项 | 取值 |
|---|---|
| 机器 | 192.168.1.226，Linux 6.x / 12 vCPU / 31GB，**共享机器**（同时跑 memodb、ollama，load ≈ 5） |
| 绑核 | `taskset 0,1,3,5` + `GOMAXPROCS=4`，`nice -n -5`；每轮前 `drop_caches` |
| 数据规模 | 10 万键；value 100B（10MB）与 4KB（409MB） |
| 写入 | 各引擎批量接口，批大小 256，`sync=false` |
| 读取 | 各引擎单点 `Get`；bbolt 按实际用法把值拷出事务 |
| 批量读 | ebony `MultiGet`；bbolt/badger 用"一个事务里循环 Get"（它们没有 multi-get） |
| 扫描 | `scan` = 事务内零拷贝消费（bbolt 独有形态）；`scan_copy` = 值拷出（三家同口径） |
| 混合 | 90% 读 / 10% 更新，固定 5s，单线程 |
| 并发读 | 4 goroutine，共 10 万次 |
| 重复 | 每格 3 轮取中位数，表内 CV 为轮间变异系数 |
| 磁盘 | `Close()` 之后统计目录字节数 |
| 配置 | ebony：`write_buffer=64MB, inline_max=512, sync=false`，默认关闭 vLog（另测 vlog 模式）；badger：`MemTableSize=64MB, ValueThreshold=512, ValueLogFileSize=512MB, NumVersionsToKeep=1, Compression=None, DetectConflicts=false`；bbolt：`NoSync=true` |

口径说明：
- badger 关压缩是为了对齐"ebony 数据仍停在 L0/L1、zstd 未生效"的实际情况；
- ebony 的 `sync_writes` 默认是 true，本次非持久化项显式设为 false，持久化项单列；
- 机器是共享的，点查/扫描这类短测试受干扰最大，表里 CV 10%–30% 的格子请按量级看。

## 3. 接口与能力差集

### 3.1 相对 bbolt 缺什么

| bbolt 能力 | ebony 现状 | 影响 |
|---|---|---|
| `DB.View / Update / Batch` + `Tx` 提交/回滚/`OnCommit` | 只有单次 `WriteBatch`（一批原子），无跨操作事务、无读事务、无回滚 | 读-改-写必须靠调用方加锁；多 key 业务逻辑无法原子 |
| `Bucket / CreateBucket / DeleteBucket / ForEachBucket`（嵌套桶） | 无（只能用 key 前缀模拟） | 无命名空间隔离、无桶级统计、删除整桶要逐 key |
| `Cursor.First/Last/Next/Prev/Seek/Delete` | 只有前向 `NextBatch`（lo/hi 区间） | **不能反向遍历**，不能在遍历中删除，不能定位后回退 |
| `NextSequence / SetSequence` | 无 | 自增 ID 要外部维护 |
| `DB.Batch`（并发写自动合并） | `WriteBatch` 需调用方自己攒 | 高并发小写场景需要额外聚合层 |
| `Tx.Copy / CopyFile`（一致性备份） | 无（只能停机后拷目录） | 在线备份缺失，运维成本高 |
| `Options.ReadOnly / Timeout / Mlock / InitialMmapSize` | 无只读打开（仅内部 OOM 降级为只读，DD-052）、无打开超时语义 | 无法安全地"只读挂载"做分析/校验 |
| `DB.Sync()`（运行时刷盘） | 有 `flush()`，但无独立的 fsync 语义 | 与 bbolt 的持久化控制不完全对等 |
| `DB.Stats / Info`、`Tx.Check`、`Bucket.Stats` | Rust `DB::stats()` 有；**C ABI / Go 绑定未导出** | Go 用户看不到层级/写放大/缓存命中 |
| CLI `bbolt check / compact / surgery` | 有 `ebony-inspect verify`，无 compact/surgery 在线工具 | 故障后的人工修复手段少 |

### 3.2 相对 badger 缺什么

| badger 能力 | ebony 现状 | 影响 |
|---|---|---|
| `Txn.SetEntry(...WithTTL)`、`Item.ExpiresAt` | 无 TTL | 缓存/会话/临时数据必须自己扫表清理 |
| SSI 事务（`NewTransaction`、`DetectConflicts`）、`NewTransactionAt(readTs)` | 无（DD-046：SST entry 无 seqno，格式级不支持） | 无快照隔离；多写者冲突检测缺失 |
| MVCC（`NumVersionsToKeep`、`Item.Version`、`SetDiscardTs`） | 无 | 无历史版本读 |
| 迭代器 `Seek/Rewind/Reverse/ValidForPrefix` | 仅 lo/hi 前向批量 | 无前缀扫描惯例、无反向 |
| `DropPrefix / DropAll` | 无 | 删一片数据只能逐 key，或整库重来 |
| `Backup / Load / StreamDB` | 无 | 无在线备份，无跨实例搬迁 |
| `Subscribe`（变更流） | 无 | 做不了 CDC / 缓存失效通知 |
| `GetMergeOperator` | 无 | 计数器/集合类更新要读-改-写 |
| 加密（`EncryptionKey`、轮换） | 无 | 落盘不加密 |
| `InMemory` 模式 | 无 | 测试/临时场景必须落盘 |
| `ReadOnly` | 无 | 同 3.1 |
| `GetSequence` | 无 | 同 3.1 |
| `RunValueLogGC(discardRatio)` 手动触发 | 只有自动 GC 阈值（`vlog_gc_threshold`），C ABI 未暴露手动触发 | 运维无法按需回收 |
| 压缩算法可选（None/Snappy/ZSTD） | Rust 有按层 zstd 级别，**C ABI 未暴露** | Go 侧无法调 |
| `Levels / Size / EstimateSize / Tables` | Rust `stats()` 有，C ABI 未导出 | 同 3.1 |
| `WriteBatch`（跨 goroutine、可 Flush） | 有 `WriteBatch` 但无跨 goroutine 语义 | 批量导入要自己并发控制 |
| `StreamWriter / KVLoader` 导入器 | 无 | 大批量导入没有专用通道 |

### 3.3 明确"不做"而不是"没做"的项（已记录设计取舍）

| 项 | 依据 | 补齐代价 |
|---|---|---|
| `snapshot()` / `get_at()` 快照读 | DD-046 | 要给 SST entry 加回 seqno，连带 compaction 去重、GC 判活、manifest 格式 |
| `write_async` / `CommitHandle` 异步提交 | DD-047 | 需要后台提交线程；当前"无后台线程、同步 compaction"（DD-032/DD-058） |
| 流式迭代器（迭代器存活期旧文件不删） | DD-056 | 需要引用计数延迟删除（DD-034）+ 迭代器逃逸 API |
| 并发写者 | DD-032 / DD-058 | 需要 range 锁 + 多 compactor，与"无后台线程、写路径同步 compaction"的单线程模型冲突 |

这四项是"要不要变成另一个引擎"的决策，不是补个接口。

### 3.4 ebony 独有

- **C ABI 多语言绑定**（bbolt/badger 是纯 Go，跨语言只能走进程边界）
- WAL + MANIFEST + 崩溃点注入（C1–C10）、`ebony-inspect verify`
- 按层 zstd、块缓存、vLog 自动 GC、成本模型（WA/SA）、stall 可观测（Prometheus 指标）
- 原生 `MultiGet`、Bloom 负查询、磁盘占用（100B 场景 1.4× vs bbolt 3.2×）

## 4. 性能结果

### 4.1 100B value / 10 万键

| workload | ebony | bbolt | badger | 相对 ebony |
|---|---|---|---|---|
| 写（batch=256） | **1,075,387** | 930,802 | 793,854 | 0.87× / 0.74× |
| 持久化写（逐条 fsync） | 1,973 | 1,766 | **2,529** | 0.90× / 1.28× |
| 命中点查 | 402,706（p50 2µs / p99 4µs） | **605,083**（1/5µs） | 388,359（2/7µs） | 1.50× / 0.96× |
| 未命中点查 | **1,155,662** | 824,145 | 653,142 | 0.71× / 0.57× |
| 批量读（每批 256） | 700,525 | **1,255,505** | 508,086 | 1.79× / 0.73× |
| 全量扫描（零拷贝口径） | 2,636,411 | 45,923,613 | 1,593,835 | 17.4× / 0.60× |
| 全量扫描（值拷出） | 2,603,068 | **14,217,911** | 1,668,380 | 5.46× / 0.64× |
| 随机 seek+256（拷出） | 3,629,891 | **13,869,943** | 999,337 | 3.82× / 0.28× |
| 混合 90r/10w（5s） | **440,560** | 269,602 | 259,924 | 0.61× / 0.59× |
| 并发读 ×4 | 832,006 | **913,747** | 573,463 | 1.10× / 0.69× |
| 磁盘 | **13.8 MB** | 32.1 MB | 28.1 MB | 2.33× / 2.04× |
| 进程 RSS | 57 MB | 48 MB | 181 MB | — |

### 4.2 4KB value / 10 万键（409MB 逻辑）

| workload | ebony(inline) | ebony(vlog) | bbolt | badger |
|---|---|---|---|---|
| 写（batch=256） | 95,033 | **251,156** | 132,922 | 206,452 |
| 持久化写（逐条 fsync） | 1,659 | 980 | 1,431 | **1,694** |
| 命中点查 | 149,485（p50 4µs / p99 20µs） | 289,221（2/9µs） | **317,687**（2/10µs） | 259,764（3/10µs） |
| 未命中点查 | 1,257,512 | **1,418,375** | 814,534 | 609,650 |
| 批量读（每批 256） | 289,800 | 295,353 | **466,247** | 336,909 |
| 全量扫描（零拷贝口径） | 439,298 | 407,544 | 16,491,383 | 807,468 |
| 全量扫描（值拷出） | 424,940 | 487,632 | **861,732** | 774,458 |
| 随机 seek+256（拷出） | 399,965 | 473,887 | **780,239** | 543,957 |
| 混合 90r/10w（5s） | **39,529** | **198,810** | 176,415 | 165,055 |
| 并发读 ×4 | 422,998 | 426,361 | **592,686** | 459,723 |
| 磁盘 | 650.3 MB | 785.1 MB | **596.3 MB** | 725.3 MB |
| 进程 RSS | 927 MB | **77 MB** | 47 MB | 507 MB |

加粗规则：每行最快的那个（inline 与 vlog 是同一引擎的两种配置，分开比）。

### 4.3 关键观察

1. **写吞吐的胜负由"值放哪"决定。** 100B 内联进 SST，ebony 的顺序写 + WAL 直接赢；
   4KB 内联时，值随 memtable flush 进 L0，随后的同步 compaction（DD-032，无后台线程）
   要反复重写这 400MB —— 写吞吐从 400MB/s 掉到 95k ops/s，混合负载更惨（39.5k）。
   **开 vLog 后 memtable 里只剩 key+引用，混合负载回到 199k（5.0×）。**
2. **bbolt 的扫描/seek 优势一半来自 API 形态。** mmap 零拷贝时 45.9M ops/s 看着像 17×；
   一旦按"值要带出事务"统一口径拷贝，降到 14.2M（仍是 ebony 的 5.5×，但已是同一数量级的
   内存带宽问题，而不是"引擎慢 17 倍"）。这是 DD-045（get 返回 owned `Vec`）的代价。
3. **负查询 ebony 最快**（1.16M–1.42M ops/s）：Bloom 负判定后零 IO，bbolt 仍要进 B+tree 页，
   badger 要做 bloom + 索引两跳。
4. **点查 bbolt 仍最快**，因为值就在 mmap 里，拷出即用；ebony 多一次 block 解析 + CRC。
   4KB 下 ebony(vlog) 已追到 0.91×。
5. **并发读线性度**：4 线程下 ebony 4KB 从 149k→423k（2.8×，最好），badger 1.8×，
   bbolt 1.9×。读路径的锁粒度是 ebony 的相对强项。
6. **磁盘**：100B ebony 最省（1.4× 逻辑大小）；4KB 时 bbolt 最省（1.46×），
   ebony(vlog) 785MB 里约 490MB 是 vLog 段（512MB 段内 400MB 有效），属预分配而非垃圾。
7. **RSS**：inline 4KB 时 ebony 927MB（块缓存预算 2GB + memtable 64MB 全部吃满数据），
   vlog 模式只要 77MB。**内存敏感场景必须开 vLog。**
8. **持久化写**三家都在 1.4k–2.5k/s，差异主要来自 fsync 次数：ebony(vlog)+sync 每批要
   fsync vLog 和 WAL 两份（`vlog_writer.sync()` + `wal.sync()`，DD-074 只约束了
   "何时该 fsync vLog"），所以 980/s 垫底。

## 5. 补齐优先级建议

| 优先级 | 项 | 理由 |
|---|---|---|
| P0 | 只读快照 / 读事务（至少"打开后固定视图"）；`ReadOnly` 打开 | 备份、校验、离线分析都要；也是 TTL/订阅的前置 |
| P0 | 备份 / 恢复（在线快照到文件/流） | 生产接入的硬门槛，bbolt/badger 都有 |
| P0 | 前缀/范围删除、TTL | 缓存类场景的两大刚需；不补就要在上层写扫描清理 |
| P0 | C ABI 导出 `stats()` / 手动 `vlog_gc`、压缩与缓存参数 | 目前 Go 用户拿不到任何可观测数据，也无法调优 |
| P1 | 反向遍历 + Seek 语义的游标（`Last/Prev/Seek`） | 分页倒序、时间线场景必需；不涉及格式变更 |
| P1 | 桶/命名空间、自增序列 | 多业务共库时避免 key 前缀管理爆炸 |
| P1 | `Check / verify` 暴露到 C ABI | 已有 Rust 实现，纯导出 |
| P2 | SSI 事务、MVCC 快照读（需要加回 seqno） | 格式级改动，应作为 v2 格式一次性设计 |
| P2 | 订阅/CDC、Merge、加密、内存模式、Managed 模式 | 场景性强，按客户需求排 |

一个反向建议：**不要为了"对齐 bbolt"去补桶和嵌套事务**——那会把 LSM 拉回 B+tree
的语义复杂度；前缀 + 范围删除可以覆盖 80% 的用法。

## 6. 复现

```bash
# 远端（Linux）
cd bench/three-way && go build -o threeway .
OUT=/root/bench/results N=100000 REPS=3 ./run.sh
```

单跑一格：

```bash
./threeway -engine ebony -vsize 4096 -n 100000 -reps 3 -mixedsec 5 -dir /tmp/db
./threeway -engine ebony-vlog -vsize 4096 ...
./threeway -engine bbolt ...
./threeway -engine badger ...
```

## 7. 局限

- 机器是共享的（memodb + ollama 常驻，load ≈ 5/12 核），短测试的 CV 到 20%–30%；
  结论按量级读，不要抠 5% 以内的差。
- 每格只有 3 轮；写 4KB 时 ebony 的同步 compaction 会让轮间差异变大（CV 25%）。
- badger 关压缩、ebony 默认 L2+ 才压缩，两者压缩口径已尽量拉平，但 LSM 布局不同，
  磁盘数字只能作量级参考。
- `scan` / `seek` 的"零拷贝"行只对 bbolt 有意义，横向比较请用 `scan_copy` / `seek_copy`。