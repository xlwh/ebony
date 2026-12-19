# 2026-12-19 迭代：性能剩余项 + 运维面 + 地基

> 基线：[`../bench/2026-12-18-local-nvme-vs-rocksdb.md`](../bench/2026-12-18-local-nvme-vs-rocksdb.md)
> （本机 NVMe / Ryzen AI 9 HX 370 / `taskset -c 18` / REPEAT=3 中位数）。
> 所有验收数字必须来自真实运行，禁止估算；每项都要报 CV 与两侧二进制 sha256。

## 0. 起点：三条已验证的差距

| 差距 | 当前实测 | 根因（已定位到代码） |
|---|---|---|
| 真实盘写慢 | `fillseq` 中位 0.13×（最好轮 0.36×） | ebony 每 flush 即 `fdatasync` SST + manifest、关库同步 vLog；RocksDB 8.11.4 默认不 fsync flush 输出 |
| 命中点查慢 | tmpfs 0.63×（P99 1.16×） | 每次 get 4~6 次堆分配（M1 剖析：分配占 22.7%，CRC 仅 2.3%） |
| 冷读读放大 | 每次命中读 36.8 KB vs 8.2 KB | 16 KB data block 整块读 + 4.2 KB vLog entry + 首访 `to_vec` 再拷 16 KB + mmap `MADV_WILLNEED` 全文件预读 |

其余结论不变：写放大 0.58×、空间放大 0.995×、未命中读 1.80×、扫描热口径 1.02×、
冷读扫描 5.16×。**本迭代不碰这些已领先项。**

> **S1 实测后的修正（2026-12-19）**：上表第一行的"根因"是错的 —— 默认参数下全库只有
> 1 个 SST、13 次 fdatasync、同步开销 96 ms / 8.75 s = 1.1%，关掉 flush fsync 后
> `fillseq` 中位 18,792 → 18,666 op/s（−0.7%）。真实差距是"RocksDB 的写回不算在测量
> 窗口内 + 本机持续写带宽会掉到 ~100 MB/s"。详见
> [`../bench/2026-12-19-flush-sync-ab.md`](../bench/2026-12-19-flush-sync-ab.md) 与 §2.6。

## 1. 范围

| 片 | 条目 | 类型 |
|---|---|---|
| S1 | `Options::flush_sync` 持久化开关（含 WAL 保留与 checkpoint 语义） | 性能（最大单项） |
| S2 | 命中读去分配：restarts 借用、memtable probe 栈缓冲、inline `to_vec`、vLog 读取 | 性能（低风险） |
| S3 | 冷读读放大：`MADV_WILLNEED` 策略 A/B、首访拷贝延后 | 性能（需 A/B） |
| S4 | 运维/健壮性：zstd 缺 feature 不再 panic、C ABI `compact_range` / `recount_vlog`、Go 同步 | 功能（低成本） |
| S5 | 规模化：flush 移出写线程、并行 compaction、vLog GC bitmap + 自动触发 | 性能（大库才显现） |
| S6 | 地基：格式 v2（逐条 seqno）/时间点快照 + group commit 设计定稿 | 功能（设计先行） |

**非目标**：lz4/snappy 实现（只把 panic 改错误）、repair 工具、Java/Python 绑定补全、
复制/加密/Merge operator、多写者。它们记录在
[`2026-12-15-capability-alignment-plan.md`](2026-12-15-capability-alignment-plan.md)，
不占本迭代。

## 2. S1：`flush_sync` 持久化开关

### 2.1 为什么不能只跳过 SST 的 fsync

当前 flush 的提交顺序是：`vlog_writer.sync()`（[db.rs:2880](../ebony/src/db.rs)）→
SST 写完 `fsync` + 目录 `fsync`（[sst/writer.rs:214](../ebony/src/lsm/sst/writer.rs)）→
manifest 整组 `fsync`（[db.rs:2957](../ebony/src/db.rs)）→ 轮转并删除旧 WAL。

只跳过 SST 的 `fsync` 会破坏这个顺序：manifest 已持久化指向 SST，而 SST 数据仍在
页缓存。掉电后可能读到空洞/半写块 —— 违反 11 篇 §4「契约内可丢，但绝不出现错值或
无法启动」。所以**必须连 manifest 与 WAL 一起去掉同步**，并保留 WAL 作为恢复来源。

### 2.2 方案选择

| 方案 | 做法 | 判定 |
|---|---|---|
| A（采用） | `flush_sync=false`：跳过 vLog/SST/manifest 的 fsync，**WAL 不轮转不删除**；`close()`/`DB::sync()` 做一次 checkpoint（补齐所有 SST fsync + manifest fsync + 推进 log_number + 删旧 WAL） | 崩溃后从 WAL 全量重放，正确性保持；代价是磁盘多一份 WAL、恢复变慢 |
| B（否决） | 只跳过 SST data fsync，manifest 仍 fsync | 崩溃可能引用未落盘 SST，读出错值 |
| C（否决） | 用 `sync_file_range` 代替 `fdatasync` | 不保证盘缓存落盘，语义接近 RocksDB，但「已 ack 的 flush 丢失」无法用 WAL 兜底（ebony 已在 flush 后删 WAL） |

### 2.3 行为矩阵

| `sync_writes` | `flush_sync` | 已 ack 写 | 已 flush 数据 | 崩溃后恢复 |
|---|---|---|---|---|
| true | true（默认） | 不丢 | 不丢 | 重放 WAL 尾部 |
| false | true（默认） | 可能丢尾部 | 不丢 | 同上 |
| true | false | 不丢（WAL 逐写 fsync） | **可能丢未 checkpoint 部分** | 重放保留的 WAL，结果一致 |
| false | false | 可能丢 | 可能丢 | 重放保留的 WAL（可能也丢尾部） |

关键：`flush_sync=false` 时 **WAL 必须保留到 checkpoint**，否则第三种组合会出错值。

### 2.4 改动清单（已实现，2026-12-19）

> 与初稿的偏差：原计划让 flush 直接写一条不 fsync 的 manifest edit（`append_many_unsynced`），
> 实现时改成了更安全的**延迟 manifest**：`flush_sync=false` 时 edit 只进内存
> `pending_edits`，manifest 一个字节都不写，直到 checkpoint 才一次性提交。这样 manifest
> 永远不会引用未落盘的 SST，也不必在 open 时处理"半提交 manifest"。相应地
> `DB::flush_durable()` 改名为 `DB::sync()`，`DB::flush()` 语义不变。

1. `ebony/src/options.rs`：`pub flush_sync: bool`（默认 `true`）+ builder `flush_sync(bool)`；
   文档列出四种 `sync_writes` × `flush_sync` 组合的掉电语义。
2. `ebony/src/lsm/sst/mod.rs`：`SstWriteOptions` 加 `sync: bool`；`sst/writer.rs`
   的 `fsync` 与目录 `fsync` 受它控制（rename 仍原子）。
3. `ebony/src/db.rs`：
   - `flush_prepare`：`vlog_writer.sync()` 与 SST `sync` 都跟随 `opts.flush_sync`。
   - `flush_commit`：`flush_sync=false` 时把 edit 压入 `pending_edits`、把 `sst_id` 压入
     `pending_sst_sync`，不推进 `SetLogNumber`、不轮转不删 WAL；WAL 用到 90% 时主动
     `checkpoint()`（`in_checkpoint` 防递归）。
   - 新增 `Core::checkpoint()`：flush 掉全部 memtable → `vlog_writer.sync()` → 逐个
     `fsync` `pending_sst_sync` 里的 SST（已不在 version 的跳过）→ `fsync_dir` →
     按当前 version 过滤 `pending_edits`（compaction 已提交/文件已删的 edit 丢弃）→
     一次 `manifest.append_many`（AddFile… + `SetSeqno` + `SetLogNumber`）→ 建新 WAL
     删旧 WAL → 按需 `manifest.roll`。
   - 新增 `sync_vlog_before_manifest()`：compaction / drop_range 仍立即提交 manifest，
     在 `flush_sync=false` 下提交前先 `vlog_writer.sync()`，避免 manifest 指向未落盘 vLog。
   - `DB::close()` 调 `flush()?; checkpoint()?; wal.sync()?;`；新增公开 `DB::sync()`
     （flush 全部 memtable + checkpoint）供批量导入显式落盘。
4. `bench-compare/src/bin/dbcmp.rs`：新增 `--flush_sync 0|1`（默认 1）。
5. `docs/user/tuning.md` §2.6：新增"持久化等级"四种组合表与用法示例。
6. `ebony/tests/flush_sync.rs`：5 个用例 —— 跳 fsync 计数、flush 后不 checkpoint 崩溃
   重放、`sync()` 后 manifest 生效、`AfterSstRename` 崩溃点恢复、WAL 90% 自动 checkpoint。

### 2.5 验收（已跑，2026-12-19）

- 本地：`cargo test -p ebony --features fault-inject` 全绿（359 + 各集成套件），
  其中新增 `ebony/tests/flush_sync.rs` 5 个用例（跳过 fsync 计数、flush 后不 checkpoint
  崩溃重放、`sync()` 后 manifest 生效、`AfterSstRename` 崩溃点恢复、WAL 90% 自动 checkpoint）；
  `doc_audit`、`check-module-deps.sh`、`cargo fmt --check`、`clippy` 全干净。
- `.93` 真实盘实测见 [`../bench/2026-12-19-flush-sync-ab.md`](../bench/2026-12-19-flush-sync-ab.md)：

| 口径 | 结果 |
|---|---|
| 默认参数（vLog 分离 + 64 MB memtable）fillseq | 18,792 → 18,666 op/s（−0.7%），**无收益** |
| 同口径全库 fsync 开销 | 26 次调用 / 96 ms / 8.75 s = **1.1%** |
| flush 频繁（全内联 + 8 MB memtable）fillseq | 183,248 → **210,385 op/s（+14.8%）**，P99 27 µs → 4.6 µs，同步调用 278 → 137 |

**结论**：`flush_sync` 开关本身有效且默认安全，但**原定的 `fillseq` ≥0.8× RocksDB 未达到**
（仍是 0.12×），且原假设"0.13× 的根因是 flush fsync"被推翻 —— 默认参数下全库只有 1 个
SST、fsync 占 1.1%，瓶颈是 vLog 顺序追加被内核按设备速率限流。按计划不放宽语义，
目标记为未达成并保留开放项（见 §2.6）。

### 2.6 遗留项：真实盘写吞吐（不在 S1 范围）

实测证据：进程 CPU 0.28 s user + 0.39 s sys，墙面 7.63 s；主动换出 4,262 次
（≈ 830 MB / 195 KB），即写多少字节等多少字节；设备实写 811 MB、库目录 830 MB（只写一份）。

- 与 RocksDB 的差是"是否把写回算进测量窗"，不是数据通路；
- 若要把这条也拿下，属于"让写路径具备 page-cache 语义 / 控制脏页产生速率"的独立课题
  （候选：vLog 追加攒批到 1 MB 再 pwrite、`fadvise` 提示、SLC 缓存状态的基线归一化），
  需要单独一轮设计，不塞进本迭代。

## 3. S2：命中读去分配

| # | 位置 | 改法 | 预估 |
|---|---|---|---|
| 1 | [`internal_key.rs:183`](../ebony/src/types/internal_key.rs) | probe key 用 `SmallVec`/栈缓冲，避免每次 `encode` 成 `Vec` | 每次 get 省 1~N 次分配 |
| 2 | [`sst_block.rs:375`](../ebony/src/types/sst_block.rs) | `restarts` 不再每次重建，按 payload 借用/缓存到 `CachedBlock` | 缓存命中省 1 次分配 + O(n) push |
| 3 | [`db.rs:2091`](../ebony/src/db.rs) | inline 值 `to_vec` 改为按需拷贝（`resolve_found` 直接借用） | 小 value 省 1 次 |
| 4 | [`vlog/reader.rs:402`](../ebony/src/vlog/reader.rs) | `maps` 的 `Mutex` 换 `RwLock` 或段表快照 | 多读线程才显现 |

**不动**：P4 零拷贝已否决（M1 结论），不改 value 放置结构。

验收：`.93` tmpfs `readrandom` 332,837 → **≥380,000**（0.63× → ≥0.72×）、
`readmissing` 不退化、P99 不恶化；CV<5%；同二进制 A/B（`--bg_compaction` 不参与）。

## 4. S3：冷读读放大

1. `io/sync_io.rs:152` 的整文件 `MADV_WILLNEED` 改为按层/按文件大小分级：
   L0/小文件保持 WILLNEED，L1+ 改 `MADV_RANDOM`；或改成首次访问后限定区间预读。
2. [`sst/reader.rs:222`](../ebony/src/lsm/sst/reader.rs) 首访 `bytes.to_vec()` 延后
   到第二次访问再入缓存（需给 `CachedBlock` 加"借用一次"路径）。
3. 可选：`block_bytes` 按层配置（L0 4 KB、L1+ 16 KB），但 **seekrandom 5.16× 依赖
   16 KB 顺序块**，必须同轮验证不回退。

验收：冷读每次命中盘读 **≤20 KB**、`readrandom` ≥14,000 op/s、`seekrandom` 不退化；
任一项回退则只保留第 2 条（首访拷贝延后）。

## 5. S4：运维/健壮性（低成本）

- `types/sst_block.rs:258`：zstd 未开 feature 时 `panic!` → `Err(Decode/Unsupported)`，
  并在 `Options::validate` 里提前拒绝（避免运行到深层读才失败）。
- C ABI 新增 `ebony_compact_range`、`ebony_recount_vlog`、`ebony_metrics_prometheus`；
  `capi/ebony.h` 与 Go 绑定同步；`capi` 测试补齐。
- 验收：`doc_audit`（C ABI 符号与头文件一致）、`cargo test -p ebony --features capi`、
  Go 绑定冒烟。

## 6. S5：规模化（大库才显现）

1. flush 移出写线程（immutable memtable + 后台 flush 队列）；风险在错误处理与
   `Drop` 语义，需复用 DD-127 worker 的失败回滚路径。
2. compaction 并行（每层单线程 → 多 worker，按 key range 分片）；`compact_mu`
   需改为按层/按区间粒度。
3. vLog GC：逐条探测 → per-segment live bitmap（05 篇 §143），并加自动触发
   （垃圾率 + 空闲 IO 双阈值）。

验收：≥2 GB 数据集、写压测 P99 停顿下降 ≥30%；GC 后空间放大 ≤1.05×；
`du` 与 `/proc/io` 计量口径不变。

## 7. S6：地基（本迭代只到设计定稿）

- 格式 v2：逐条 seqno + 时间点快照读（`snapshot_at(seqno)`）、`watch(since_seqno)`。
  产出：格式变更、迁移与回滚方案、对现有 `Version`/manifest 的影响面。
- group commit：`write_async` + `wait_durable`，与 S1 的 `flush_sync` 语义对齐；
  方案 A（合并 fsync）优先，方案 B（异步 ack）需评审。
- 交付物是设计文档 + 决策记录 + 失败回滚方案，**不在本迭代写实现**（两者都动
  WAL/恢复主路径，必须一次评审过）。

## 8. 依赖与顺序

```
S1（持久化）──┬─→ S2（读去分配）──→ S3（冷读）
              ├─→ S4（运维面）
              └─→ S5（规模化，需 S1 的 checkpoint 语义）
S6（设计）与 S1~S5 并行，评审通过后另开迭代实现。
```

## 9. 度量纪律

- 只用 `.93`（支持 `drop_caches`），`taskset -c 18`，loadavg 记录进 `env.txt`。
- 每项改动的 A/B 必须**同一二进制 + 运行时开关**，不跨轮比绝对值。
- CV >10% 的结果一律作废重跑；中位数 + 最慢/最快轮一起报。
- 不修改任何历史轮次数字；新结论写新章节/新报告。

## 10. 风险与回滚

| 风险 | 回滚 |
|---|---|
| S1 checkpoint 漏同步导致 reopen 校验失败 | `flush_sync` 默认 true；出问题只改默认值即可回到当前行为 |
| S2 借用生命周期改动引入 UB/编译失败 | 逐点提交，单点回滚；每点独立 A/B |
| S3 fadvise 策略伤热读 | 保留开关 `Options::readahead`，默认回到当前行为 |
| S5 后台 flush 改错崩溃边界 | 用 fault-inject 全崩点回归，未全绿不合入 |

## 11. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-19 | 初版：按 12-18 三口径结论排定 S1~S6，S1 采用"WAL 保留 + checkpoint"方案 |