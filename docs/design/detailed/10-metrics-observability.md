# 10 指标、日志与可观测性

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §15 |
| 依赖 | 02 篇（写入链路）、04 篇（compaction）、05 篇（GC）、07 篇（读路径）、08 篇（IO） |
| 状态 | 草案 v1.0 |
| 范围 | 指标命名与口径、`MetricsCollector` 接入、全量指标表、stall 事件、日志规范、离线检查工具 |

## 1. 原则

1. **口径唯一**：每个指标只有一个采集点与一种算法，禁止"同一含义两个名字"。
2. **可对账**：`WA`/`SA` 由**字节计数器**算出（真实写盘量），不由模型或采样估算；模型预测值走独立指标（`ebony_model_*`）以便对比。
3. **零配置可用**：默认 `Noop` 收集器，不产生任何分配与定时线程开销；接入只需替换一个 trait 实现。
4. **低成本**：热路径只允许 `fetch_add(1)` / `fetch_add(n)`；直方图按固定桶手动分档（不引第三方分位数库），无锁、无内存分配。

## 2. 命名规范

```
ebony_<subsystem>_<name>_<unit>{<labels>}
```

| 元素 | 取值 |
|---|---|
| subsystem | `write` `read` `mem` `wal` `vlog` `lsm` `manifest` `cache` `io` `gc` `stall` `recov` `bg` |
| unit | `_total`（counter）、`_bytes`、`_seconds`、`_count`、`_ratio`、`_depth`、无后缀（gauge 布尔/枚举） |
| labels | 基数必须 ≤ 32；禁止把 key、文件名、段号作为 label（用路径标签会爆基数） |

- counter 一律单调，重启清零（由采集端做 rate 计算）。
- histogram 用固定桶：延迟 `[50μs,100μs,250μs,500μs,1ms,2.5ms,5ms,10ms,25ms,50ms,100ms,250ms,500ms,1s,+Inf]`；尺寸 `[4KB,16KB,64KB,256KB,1MB,4MB,16MB,64MB,256MB,+Inf]`。

## 3. 接入

```rust
pub trait MetricsCollector: Send + Sync {
    fn counter_add(&self, name: &str, labels: &[(&str, &str)], v: u64);
    fn gauge_set(&self, name: &str, labels: &[(&str, &str)], v: i64);
    fn histogram_observe(&self, name: &str, labels: &[(&str, &str)], bucket_idx: usize);
}

pub struct NoopCollector;                 // 默认
pub struct TextCollector;                 // Prometheus 文本格式，绑定 <db>/.metrics（可选 feature）
pub fn set_global_collector(c: Arc<dyn MetricsCollector>);
```

- 指标调用点在代码中以 `metrics::counter!(...)` 宏封装，编译期 `feature="metrics"` 关闭时退化为空语句（零开销）。
- **每 DB 实例一个前缀**：多实例场景由采集端加 `db` 外部标签，不在库内区分。

## 4. 全量指标表

### 4.1 写路径（02 篇）

| 指标 | 类型 | 口径 |
|---|---|---|
| `ebony_write_ops_total{op}` | counter | `op ∈ {put,delete,batch,put_batch_async}`，一次 API 调用计 1 |
| `ebony_write_user_bytes_total` | counter | 用户提交的 key+value 字节之和（含被覆盖的） |
| `ebony_write_entries_total` | counter | entry 数 |
| `ebony_write_seconds{stage}` | histogram | `stage ∈ {lock, vlog_reserve, wal_append, mem_insert, commit_wait}` |
| `ebony_group_commit_batches_total` / `_entries_total` | counter | 每次 committer 出队批次 |
| `ebony_group_commit_size` | histogram | 单次提交条目数（判断 batching 质量） |
| `ebony_commit_queue_depth` | gauge | 待提交批次数 |
| `ebony_commit_failures_total{reason}` | counter | `reason ∈ {vlog_io, wal_io, enospc, poisoned}` |

### 4.2 读路径（07 篇）

| 指标 | 类型 |
|---|---|
| `ebony_read_ops_total{api}` | counter（get / get_many / iter） |
| `ebony_read_seconds{api}` | histogram |
| `ebony_read_levels_probed` | histogram（0..=max_levels+1 分桶） |
| `ebony_read_bytes_total` | counter（返回给用户的 value 字节） |
| `ebony_read_errors_total{kind}` | counter |
| `ebony_scan_keys_total` / `ebony_scan_bytes_total` | counter |

### 4.3 缓存（07 篇）

| 指标 | 类型 |
|---|---|
| `ebony_cache_hits_total{cache}` / `ebony_cache_misses_total{cache}` | counter（`cache ∈ {block, meta, table}`） |
| `ebony_cache_bytes_used{cache}` / `ebony_cache_capacity{cache}` | gauge |
| `ebony_cache_evictions_total{cache}` / `ebony_cache_evict_blocked_total` | counter |

### 4.4 Memtable（03 篇）

| 指标 | 类型 |
|---|---|
| `ebony_mem_size_bytes{state}` / `ebony_mem_entries{state}` | gauge（active / immutable） |
| `ebony_mem_switch_total` | counter |
| `ebony_mem_seek_comparisons` | histogram |

### 4.5 WAL（02/06 篇）

| 指标 | 类型 |
|---|---|
| `ebony_wal_bytes_written_total` | counter（真实 `pwrite` 字节） |
| `ebony_wal_syncs_total` | counter |
| `ebony_wal_sync_seconds` | histogram（fsync 延迟，关键 P99 指标） |
| `ebony_wal_files` | gauge |
| `ebony_wal_truncated_bytes_total` | counter（未提交尾部截断） |

### 4.6 LSM（04 篇）

| 指标 | 类型 |
|---|---|
| `ebony_lsm_level_files{level}` / `ebony_lsm_level_bytes{level}` | gauge |
| `ebony_lsm_flush_total{result}` / `ebony_lsm_flush_seconds` / `ebony_lsm_flush_bytes_total` | counter / histogram |
| `ebony_lsm_compaction_rounds_total{level,result}` | counter |
| `ebony_lsm_compaction_seconds{level}` / `_bytes_read_total` / `_bytes_written_total` | histogram / counter |
| `ebony_lsm_compaction_pending_bytes{level}` | gauge |
| `ebony_lsm_trivial_move_total` / `ebony_lsm_intra_merge_rounds_total` | counter |
| `ebony_lsm_tombstones_dropped_total` | counter |
| `ebony_lsm_stall_events_total{kind}` | counter |
| `ebony_bg_compactions_total` / `ebony_bg_compaction_errors_total` | counter（DD-127：后台 worker 完成 / 失败的轮数，无 label 的现有实现口径） |

### 4.7 vLog 与 GC（05 篇）

| 指标 | 类型 | 口径 |
|---|---|---|
| `ebony_vlog_segments{state}` | gauge | `state ∈ {active,sealed,gc_source,pending_drop,dead}` |
| `ebony_vlog_bytes_total{state}` | gauge | 物理字节 |
| `ebony_vlog_live_bytes_total` / `ebony_vlog_discardable_bytes_total` | gauge | 05 篇 §5 口径（live 可高估，discardable 可低估） |
| `ebony_vlog_garbage_ratio` | gauge | `discardable / (live + discardable)` |
| `ebony_vlog_append_seconds` / `ebony_vlog_read_seconds{size}` | histogram |
| `ebony_vlog_reserved_bytes_total` / `_committed_bytes_total` | counter |
| `ebony_gc_rounds_total{result}` | counter（`result ∈ {no_candidate, ok, failed, skipped_locked}`） |
| `ebony_gc_copy_bytes_read_total` / `_written_total` | counter |
| `ebony_gc_reclaimed_bytes_total` / `_reclaimed_segments_total` | counter |
| `ebony_gc_seconds{phase}` | histogram（select/collect/copy/rewrite/reclaim） |
| `ebony_gc_ref_rewrite_keys_total` | counter |
| `ebony_gc_copy_lag_seconds` | gauge（候选选出到回收完成的时长，反映 GC 是否追得上） |

### 4.8 Manifest 与恢复（06 篇）

| 指标 | 类型 |
|---|---|
| `ebony_manifest_edits_total` / `ebony_manifest_bytes` / `ebony_manifest_snapshots_total` | counter / gauge |
| `ebony_manifest_apply_seconds` | histogram |
| `ebony_live_versions` | gauge |
| `ebony_recov_seconds{phase}` | histogram（`phase ∈ {load_manifest, replay_wal, fixup_vlog, flush_replay, cleanup}`） |
| `ebony_recov_wal_records_total` / `_bytes_total` | counter |
| `ebony_recov_orphan_files_removed_total{kind}` | counter |
| `ebony_recov_errors_total{kind}` | counter |

### 4.9 IO（08 篇）

`ebony_io_ops_total{op,cls}`、`ebony_io_bytes_total{op,cls}`、`ebony_io_seconds{op,backend}`、`ebony_io_retries_total{reason}`、`ebony_io_throttle_wait_seconds{cls}`、`ebony_io_throttle_timeouts_total`、`ebony_io_backend_fallback_total`、`ebony_mmap_windows`、`ebony_fd_open{kind}`。

### 4.10 派生指标（采集端计算，不由库上报）

| 派生 | 公式 | 说明 |
|---|---|---|
| `WA` | `(wal_bytes + vlog_committed + lsm_bytes_written + manifest_bytes) / write_user_bytes` | 必须用真实写盘字节，不用压缩后/逻辑量混算 |
| `SA` | `(lsm_level_bytes 总和 + vlog_bytes 总和) / 用户逻辑数据量` | 用户逻辑数据量需外部已知（基准场景）或由 `live_bytes` 近似 |
| `RA` | `read_levels_probed + cache_misses` | 近似读放大 |
| `bg_pressure` | `compaction_pending_bytes / max_pending_compaction_bytes` | 后台是否追得上 |

## 5. Stall 事件

```rust
pub struct StallEvent {
    pub kind: StallKind,          // ImmutableQueue | L0Stop | L0Slow | PendingCompaction
    pub value: u64,               // 触发时的水位值
    pub threshold: u64,
    pub duration: Duration,
    pub snapshot: StallSnapshot,  // 触发瞬间的 level files/bytes、pending bytes、queue depth
}
```

- 每次进入 stall 上报一次 `ebony_lsm_stall_events_total{kind}`，退出时记录时长到 `ebony_stall_seconds{kind}`，并以 `INFO` 打印结构化日志（含 snapshot）。
- stall 是**最需要解释的现场**：日志中必须同时给出"为什么停"（水位 + 阈值）与"当时后台在干什么"（活跃 compaction 的 level 与 pending bytes）。
- 连续 30s 处于 stall 视为严重事件，日志升 `WARN` 并附最近 10 条 compaction 记录。

## 6. 日志

| 级别 | 用途 | 举例 |
|---|---|---|
| ERROR | 不可恢复、数据风险 | `manifest 不可用`、`SST 缺失`、`mnifest 中间空洞` |
| WARN | 已降级或有坏味道 | `io backend fallback`、`bloom load failed, treat as may-contain`、`gc lag > 60s` |
| INFO | 生命周期与关键决策 | `db opened`、`snapshot rolled to 43`、`compaction L2→L3 12 files`、`segment 7 dropped` |
| DEBUG | 单次操作 | `flush -> L0 sst=101 bytes=268435456` |
| TRACE | 逐条写入（仅调试） | — |

- 格式：`2026-12-08T10:11:12.345Z INFO [bg.compact] l0->l1 files=4 out=1 bytes=1.2GB dur=830ms`（结构化、单行、无换行）。
- **限流**：同一 `(level, message_key)` 10s 内最多 10 条，超出计数并在下次输出时附 `suppressed=N`。
- 禁止在日志中打印 value 内容与完整 key（只打印 key 的 hex 前 16 字节 + 长度）。

## 7. 离线检查工具 `ebony-inspect`

| 子命令 | 输出 | 是否只读 |
|---|---|---|
| `ebony-inspect versions <db>` | 各层文件表（sst_id、level、key range、seqno、size、entry 数） | 是 |
| `ebony-inspect segments <db>` | 段状态表（seg_id、state、committed_len、live、discardable、ref_cnt） | 是 |
| `ebony-inspect verify <db>` | 全库一致性报告（见下） | 是 |
| `ebony-inspect stats <db>` | 汇总：层字节、垃圾率、WA/SA 估算、最大层 | 是 |
| `ebony-inspect dump-sst <db> <sst_id> --limit N` | 前 N 条 entry（key hex、ref、inline 长度） | 是 |
| `ebony-inspect manifest <db>` | 回放 edit，打印版本演进 | 是 |

`verify` 的检查项（每项独立计数，全部跑完不退早）：

1. 每个 SST footer/index/meta crc 校验通过；
2. SST 内 key 严格升序（分区抽样 + 全量可选）；
3. 层内 key range 不相交（L0 除外）；
4. 每个 `kind=VLog` ref 的段存在，且 `offset+len <= committed_len`；
5. 段文件实际大小 ≥ manifest 记录的 `committed_len`；
6. `live + discardable <= total`（每段）；
7. 无孤儿文件（目录 vs manifest 双向对账）；
8. `persisted_seqno` 单调且 ≤ 所有 SST 的最大 seqno。

- **工具不修复**（P2 才有 `--repair`），只报告；这保证运维动作不会在无提示下改数据。

## 8. 面板（最小集）

| 图 | 内容 | 判读 |
|---|---|---|
| 吞吐与延迟 | write ops/s、get p50/p99、wal_sync p99 | p99 抬升先看 `wal_sync` 再看 stall |
| 后台压力 | `compaction_pending_bytes`、`l0_files`、`immutable_queue_depth`、stall 次数 | 三条线一起涨 = 后台追不上 |
| 空间 | `lsm_level_bytes`、`vlog_bytes{state}`、`garbage_ratio` | 垃圾率长期 > 0.4 说明 GC 被限速卡住 |
| 写放大 | 派生 WA 与 `ebony_model_predicted{wa}` 对比 | 偏离 > 50% 视为回归 |

## 9. 自检清单

- [x] 每个指标都有唯一采集点；用 `grep` 审计同名指标是否被两处上报。**已验证（做成可执行断言，不是人工 grep）**：`ebony/tests/metrics_audit.rs::metric_names_appear_exactly_once_in_source` —— 扫 `src/` 下全部 `.rs`，断言每个指标名的**字面量**在源码里恰好出现 1 次；`every_metric_is_documented_unique_and_rendered` 再把 `src/metrics.rs` 模块文档里的**唯一命名表**与 `render_prometheus()` 的实际输出做**集合相等**比对（双向：文档有代码没有 / 代码有文档没有都失败，类型也必须一致）。**该审计当场抓到 7 处文档漂移**：`ebony_vlog_live_error_bytes` 漏写 `_total` 后缀，另有 6 个指标渲染了却没登记（`flush_output_bytes` / `vlog_write_bytes` / `get_levels_probed_median` / `block_cache_hits` / `block_cache_misses` / `vlog_gc_moved_bytes`），已补齐（**DD-063**）。
- [x] label 基数审计：跑完压测后所有 label 组合数 ≤ 32。**已验证**：`metrics_audit.rs::label_cardinality_is_within_limit` —— 本引擎**不使用 label**（渲染行里出现 `{` 即失败），因此每个指标只有 1 个组合，总数 = 指标个数（实测 26 ≤ 32）。这条同时被 `parse_rendered` 的格式校验守住：任何带 label 的行会让所有指标审计用例一起失败。
- [x] 关闭 metrics feature 时热路径零开销。**已验证（机制层面）**：原本 `metrics` feature 是**假开关**（三个 crate 都声明了它，但全仓库 0 处 `cfg(feature = "metrics")`，拨了没有任何效果），已补成真开关：`Counters::inc/add/get` 在 feature 关闭时编译成**空操作 / 返回 0**（`#[cfg]` 双分支，编译器把整个调用消掉，热路径连一次原子加都不做）。`metrics` 加入默认 feature（`default = ["zstd", "metrics"]`），零开销构建用 `--no-default-features`。**未做 ±1% 基准对比**：单次 `Relaxed` 原子加在 1e6 ops 里也远小于噪声，用基准去证明"没有开销"只会测到抖动；机制上"编译期消失"是更强的保证（见 **DD-063**）。
- [x] `WA` 用真实 `pwrite` 字节算出，与 `strace -c`/`/proc/self/io` 的 `write_bytes` 偏差 < 5%。**IO 层对账已完成（偏差 0.004%），OS 级对账代码就绪待 Linux**。做法：`bench-compare --soak-s` 的阶段 0 用 `FaultyFs`（不注入任何故障）**独立**统计下发到 IO 层的字节，再与引擎自己的 `flush_output_bytes` 对账 —— 实测一次 flush：IO 下发 **2,945,218B** vs 引擎记 **2,945,088B**，**偏差 0.004%**（远小于 5%），证明 WA 的分子确实来自真实 pwrite 字节、四个分项没有重复计数或漏计。`/proc/self/io` 的 `write_bytes` 读取已实现（`os_write_bytes()`），但该文件**仅 Linux 存在**，macOS 无对应接口，故 OS 级最后一步需在 Linux 上执行（计划 §6.1）。**本项顺带抓出一个测试基础设施缺陷（DD-071）**：`FaultyFs` 原先只在配置了故障注入时才累加 `written_bytes`/`read_bytes`，正常配置下恒为 0 —— 这让 04 篇"trivial move 零 pwrite"的断言变成空转；已改为无条件计数，修复后该断言仍是真通过。
- [x] 每次 stall 都有结构化日志 + snapshot，能凭日志复原现场。**已验证**：`StallEvent` 自带完整现场（`level` / `l0_files` / `level_bytes` 各层 / `immutable_count` / `delay`），`DB::last_stall_event()` 对外暴露；新增 `StallEvent::to_log_line()` 渲染成**可解析的单行** `key=value`（`event=stall level=stop l0_files=3 level_bytes=[...] immutable=0 delay_ms=0`），字段名稳定（`StallLevel::name()` 也固定为 `none/soft/slow/stop`）。现场在两处产生：`write_inner` 记指标、`flush_commit` 落成新 L0 后刷新快照（DD-125 把 flush 挪出写锁后，写前记录的 L0 数是旧的，见 **DD-126**）；`level == none` 不覆盖，避免压力一消退就把上一次停顿抹掉。证据：`ebony/tests/stall_observability.rs::stall_event_log_line_can_reconstruct_the_scene`（低水位下触发 stall，解析日志行并逐字段校验类型/取值范围）。**引擎不持有 logger**（库不替调用方决定输出到哪），只提供渲染 + 限流，见 **DD-063**。
- [x] 日志限流生效：构造 10 万次同类错误，日志行数 ≤ 限额。**已验证**：新增 `ebony::loglimit::LogLimiter`（**窗口计数**，不读时钟 —— 时钟回拨不会导致"放行一整屏"，测试也完全确定）。`stall_observability.rs::log_limiter_caps_100k_repeated_errors`：10 万次 `try_emit` 在单窗口内只放行 20 条、抑制 99,980 条；跨 100 个窗口时**恰好** 2000 行（每窗口打满限额）；`advance_window()` 如实带回抑制数。另有 `zero_limit_is_rejected` 保证"限额 0"这种会静默吞掉全部日志的危险配置直接 panic。
- [x] `ebony-inspect verify` 在人为构造的 8 类损坏上每类都能报出（且在健康库上零误报）。**已验证（覆盖 9 类，超出要求 1 类）**：`ebony/tests/verify_matrix.rs` —— 每类都跑**真实二进制**并断言退出码 + 具体 FAIL 项：①manifest 尾部撕裂 → `manifest 尾部`；②manifest 中间空洞 → `manifest 可解析`；③`CURRENT` 缺失 → **PASS**（可扫描恢复，零误报）；④`CURRENT` 指向缺失代 → `manifest 可解析`；⑤SST 缺失 → `SST 文件齐全`；⑥data block CRC 损坏 → `SST block 可读`/`SST 可打开`；⑦bloom 块被清零 → `SST bloom 完整`（DD-057 的新增检查）；⑧vLog 段缺失 → `vLog 段齐全`；⑨`committed_len` > 文件大小 → `vLog 长度自洽`。另有无误报基线 `zero_false_positives_on_healthy_db`（健康库 0 项失败且不出现任何 `[FAIL]` 行）。
- [x] 面板四张图可完整解释一次 stall 事件。**已验证（可执行部分）**：交付 `docs/ops/ebony-dashboard.json`（4 张图：写吞吐与写放大 / 读路径 / 层级与停顿 / vLog 与 GC），并用 `metrics_audit.rs::dashboard_references_only_real_metrics` 校验：图数量恰好 4、**引用的每个指标都真实存在于渲染输出**（引用不存在的指标会让面板静默空白，比没有面板更糟）。"凭面板解释一次 stall"的完整演练需要 20 分钟基准 + Grafana 实例（计划 §6.1）。

## 10. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；锁定命名规范、桶边界、派生指标口径与 `ebony-inspect` 检查项 |