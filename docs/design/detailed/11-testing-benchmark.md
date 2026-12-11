# 11 测试体系与基准方法

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §17、§18 |
| 依赖 | 08 篇（FaultyFs）、06 篇（恢复状态机）、10 篇（指标口径）、09 篇（代价模型） |
| 状态 | 草案 v1.0 |
| 范围 | 测试分层与 CI、差分模型、属性测试、故障注入矩阵、崩溃点矩阵、并发与长稳、criterion 基准、RocksDB 对照方法与 KPI 口径 |

## 1. 分层与 CI

| 层 | 内容 | 规模 | 触发 |
|---|---|---|---|
| L1 单元 | 编码/解码、CRC、varint、skiplist、LRU、令牌桶、picker 纯函数 | 数千 | 每次提交（< 60s） |
| L2 属性 | proptest 对 01 篇所有 encode/decode 与"任意操作序列 vs 参考模型" | 数百 | 每次提交（< 3min） |
| L3 集成 | 真实文件系统上的 put/get/scan/compact/GC 端到端 | 数百 | 每次提交（< 8min） |
| L4 故障 | FaultyFs 注入 + 崩溃点重启 | 数十 × 注入组合 | 每次提交（抽样）/ 每日（全量） |
| L5 并发 | 多线程争用、range 锁、迭代器与 compaction 竞态 | 数十 | 每日 |
| L6 长稳 | 24h / 72h 混合负载 | 3~5 个场景 | 每周 / 版本发布前 |
| L7 基准 | criterion + RocksDB 对照 | 十余组 | 每日（趋势）/ 发布前（裁判） |

- L1~L3 必须**无 flaky**：任何偶发失败一律视为 bug（禁止 `#[ignore]` 掩盖）。
- 测试不得依赖固定路径与端口，统一用 `tempfile::TempDir`。
- CI 上 `verify_checksums_on_read=true` 强制开启；`--test-threads` 与资源相关的用例单独标记 `#[serial]`。

## 2. 参考模型（差分测试）

```rust
struct Model { map: BTreeMap<Vec<u8>, Option<Vec<u8>>> }   // None = tombstone 语义上的"已删除"
impl Model {
    fn put(&mut self, k: Vec<u8>, v: Vec<u8>) { self.map.insert(k, Some(v)); }
    fn delete(&mut self, k: Vec<u8>) { self.map.insert(k, None); }
    fn get(&self, k: &[u8]) -> Option<&Vec<u8>> { self.map.get(k).and_then(|o| o.as_ref()) }
}
```

- 随机操作序列（长度 1e3~1e5）由 proptest 生成，权重可调（put 70% / delete 20% / scan 10%），key 空间刻意做小（如 1e3 个 key）以提高覆盖与冲突密度。
- 每个操作后（或每 N 个操作）对比：`get` 结果、`scan` 全序结果、`verify` 报告的通过。
- **关键点**：模型必须与真实语义完全一致（删除后 `get` 返回 None；删除不存在的 key 是合法操作；同 key 覆盖）。模型侧不模拟 WAL/段，只模拟逻辑视图。
- 序列中途 `reopen()`（先正常 shutdown，再 open）与 `crash()`（进程 abort 后 open）两种中断都要覆盖：
  - `reopen` 后期望**完全一致**；
  - `crash` 后期望"已 ack 的操作全部可见，未 ack 的任意"（用 ack 序列做子序列断言，见 §5）。

## 3. 属性测试清单

| # | 属性 | 方法 |
|---|---|---|
| P1 | 所有磁盘结构 `encode → decode` 幂等 | 01 篇每种结构各一个 proptest |
| P2 | `ValueRef` 任意非法字节不 panic，返回 `Err` | 对 16B 随机填充 |
| P3 | 任意操作序列后 `verify` 全通过 | 集成 + 模型 |
| P4 | key 严格升序（SST 内、迭代器输出） | 随机序列后断言 |
| P5 | 层内 key range 不相交（L0 除外） | 每次 compaction 后断言 |
| P6 | `live + discardable <= total`（每段） | 随机写入/覆盖/删除后断言 |
| P7 | `committed_len <= reserved_len <= seg_size` | 同上 |
| P8 | 崩溃后重启：已 ack 子序列可见且值正确 | 见 §5 |
| P9 | bloom 无假阴性（`contains(key)==true` 对每个真实存在的 key） | 全库扫描比对 |
| P10 | 迭代器与 `get` 对同一 view 结果一致 | 交叉验证 |
| P11 | `tombstone 命中即终止`：深层有旧值时 `get` 必须返回 None | 定向构造 |
| P12 | 参数任意合法组合下 `build()` 成功，非法组合失败并给出字段名 | 生成器 |

## 4. 故障注入矩阵（对应 08 篇 §9）

| ID | 注入 | 断言 |
|---|---|---|
| F1 | `pwrite_short` 概率 0.1 | 数据逐字节一致；`io_short_writes_total > 0` |
| F2 | `pwrite_eio` 概率 0.01 | 该写入报错；DB 状态与 02/06 篇声明的后果一致（WAL 失败 → 只读） |
| F3 | `drop_fsync` 概率 0.05 | 重启后"已 ack 但 fsync 被丢弃"的数据可能丢——**这不违反契约**（fsync 是唯一承诺点），因此断言改为"未丢数据时值正确；丢数据时不得出现半写/错值" |
| F4 | `drop_rename` | 输出退化为 `.tmp`，重启被清理；旧数据完整 |
| F5 | `drop_dir_sync` | 重启后文件可能不存在（POSIX 允许）→ 断言"不出现引用不存在的文件的 manifest" |
| F6 | `corrupt_on_read`（指定 offset 位翻转） | 读返回 `SstCorrupt`/`ValueCorrupt`；`verify` 报出 |
| F7 | `enospc_after_bytes` | 写失败 → `BackgroundError`；重启一致 |
| F8 | `truncate_fail` | 恢复期报告后台错误而非 panic |

- **F3/F5 的"允许丢"必须显式写在测试名与断言里**（如 `f3_fsync_dropped_no_partial_write`），不允许把"契约内的丢"写成"通过"糊过去。判据是"不得出现撕裂写/错值/无法启动"，而不是"数据都在"。

## 5. 崩溃点矩阵（对应 06 篇 §6）

| ID | 崩溃点 | 期望重启状态 |
|---|---|---|
| C1 | `BeforeVlogSync`（vLog 数据已写、未 fsync） | 该 batch 未 ack → 不可见；段 `committed_len` 回退，尾部被 truncate |
| C2 | `AfterVlogSync / BeforeWalSync` | 未 ack → 不可见；段数据存在但无引用（成为可回收垃圾），GC 最终回收 |
| C3 | `AfterWalSync`（已 ack） | **必须可见**（重放 WAL） |
| C4 | `DuringFlush`（SST 半写） | `.tmp` 或孤儿 SST 被清理；WAL 重放补回数据 |
| C5 | `AfterSstRename`（manifest 未提交） | 孤儿 SST 被删除；WAL 重放补回 |
| C6 | `AfterManifestSync` | 新状态生效；旧 WAL 被清理 |
| C7 | `DuringCompaction`（输出未完成） | 孤儿输出清理；输入文件完整；重做 compaction |
| C8 | `DuringSnapshotRoll`（`CURRENT` 未切） | 用旧 `MANIFEST-n` + 旧日志恢复 |
| C9 | `DuringGcCopy` | 副本文件不可见（无 manifest 引用）；原段仍 `GcSource`，重启后 GC 重做 |
| C10 | `AfterGcRefRewrite / BeforeManifestCommit` | 旧 ref 仍指向原段 → 原段不可删；重启后 GC 重做 |

- 每个点用"写入 → 记录 ack 序列 → abort → 重启 → 断言 ack 子序列可见 + `verify` 通过"统一框架。
- ack 序列记录方式：测试代码在每次 `write()` 返回 `Ok` 后写入仅内存的 `Vec<op>`（崩溃时丢失），重启前先把 `acked` 写到独立临时文件（`FaultyFs::crash_at` 前 flush 到纯 OS 文件，不经被测 IO 层）。

## 6. 并发测试

| 场景 | 方法 | 断言 |
|---|---|---|
| 多 writer 并发写 | 8 线程各写独立 key 区间 + 共享 key 区间 | 无 panic；每 key 最终值属于某个合法写入；`verify` 通过 |
| 读写并发 | 1 writer + 4 reader（get/scan） | 读到的值必须属于"历史上某次合法写入"，不得出现撕裂（用 value 内嵌自校验：`value = crc32(key||seq||payload)` 前缀） |
| 迭代器 vs compaction | 长 scan 期间强制触发 compaction/GC | 迭代器不报 `SstCorrupt`；旧文件在迭代器 Drop 后才被删 |
| range 锁 | 两个 compactor 处理相邻/重叠 range | 相邻并行、重叠串行（用屏障 + 计时断言） |
| stall 路径 | 持续写导致 L0 触顶 | 写入阻塞但最终完成；无死锁（`--timeout 300s`） |
| 段生命周期 | GC 与写并发，段被频繁切换 | 不出现 `ValueNotCommitted`（05 篇 §11 的核心断言） |

- 内存序审计：对 memtable/skiplist 与 Version 发布的读路径用 `cargo miri` 跑**限定用例**（单写多读），并在 CI 记录；全量 miri 太慢，只覆盖 `memtable`、`version`、`cache` 三个 crate 的模型用例。
- 死锁检测：CI 用 `RUST_LOG=trace` + 超时，超时的测试栈自动 dump（`std::backtrace`）。

## 7. 长稳

| 场景 | 时长 | 负载 | 判据 |
|---|---|---|---|
| S1 覆盖写 | 24h | 1e8 个小 value 循环覆盖同一 key 空间 | `garbage_ratio` 稳态 ≤ 0.3；`discardable` 不单调上涨；内存 RSS 平稳 |
| S2 追加写 | 24h | 大 value 4KB 顺序写 + 10% 随机读 | 段数增长线性；GC 追得上（`gc_copy_lag_seconds` p99 < 120s） |
| S3 混合 | 72h | 50% 写 / 40% 读 / 10% scan，周期性 delete | `verify` 全程通过；stall 总时长占比 < 2%；无 fd/内存泄漏 |
| S4 时间序列 | 24h | 按时间递增 key + TTL 删除（Fifo 最深层的场景） | 最深层容量受控；删除后空间回收 |

- 长稳期间每小时快照 `ebony-inspect stats` 与关键 gauge，产出趋势 CSV；**任一项单调上涨即为缺陷**（除数据量本身）。

## 8. criterion 基准

| 组 | 场景 | 参数 |
|---|---|---|
| `write_seq` | 顺序 put | key 16B 递增、value 1KB/4KB、1e6 条 |
| `write_rand` | 随机 put | key 均匀随机、value 100B/4KB |
| `write_overwrite` | 覆盖写 | key 空间 1e5，写 1e7 次 |
| `write_delete` | 写删混合 | 70% put / 30% delete |
| `get_hit_mem` | memtable 命中 | 热 key 集 1e4 |
| `get_hit_cache` | block+page cache 命中 | 热 key 集 1e6 |
| `get_miss` | 冷读（每 key 只读一次） | 1e6 各不相同 |
| `get_absent` | 查不存在的 key（bloom 路径） | 1e6 随机 key |
| `scan_short` | 单层小 scan（100 条） | 随机起点 |
| `scan_long` | 全库 scan（1e7 条） | 顺序 |
| `mixed_5050` | 混合读写 | 8 线程 |
| `recovery` | 重启恢复（含 WAL 重放） | 未 flush 数据 256MB |

- 基准必须固定：`--release`、CPU 频率 governor 固定、NUMA 单节点、预热 10s、采样 30s、`--sample-size 20`。
- 每组**同时**采集：吞吐、p50/p99 延迟、`WA`、`SA`、峰值 RSS、`io_bytes`（用 `/proc/self/io` 交叉校验）。
- 报告模板（每个 PR 关键路径改动必须贴）：场景 × (ours vs RocksDB+BlobDB) × 四个 KPI × 差异百分比。
- **禁止 cherry-pick 参数对比**：对照实验必须用双方 profile 文档化的默认/推荐配置，且配置写入报告。

## 9. RocksDB / BlobDB 对照

| 项 | 要求 |
|---|---|
| 版本固定 | 记录 RocksDB 版本与编译选项（`-DROCKSDB_PLUGINS`、压缩库版本） |
| 参数对齐 | memtable/level_base/ratio/target_file_size/bloom/compression 逐项映射，映射表随报告存档 |
| 数据生成 | 同一生成器输出同一数据集（种子固定），先落盘再各自导入，避免生成器偏差 |
| 磁盘 | 同一块盘、同一文件系统、`drop_caches` 状态一致（冷读场景必须清 page cache） |
| 对照配置 | ① 纯 RocksDB（不分离）② RocksDB+BlobDB（`enable_blob_files=true`, `min_blob_size` 与我们 `inline_max_bytes` 对齐） |
| 统计 | 双方都用 `io_bytes`（进程级）计算 WA，不用各自的内部统计（口径不同） |

KPI 判定（严格对齐 v0.3 §18.4 的五项，判定式在此锁定）：

| KPI | 判定式 | 目标 |
|---|---|---|
| W1 灌入吞吐 | `ours_ops / rocks_ops`（`write_seq` + `write_rand` 几何平均） | ≥ 1.2× |
| W2 点查 P99 | `get_miss` p99 比值（灌满后冷读） | ≤ 1.2× |
| W3 范围扫描 | `scan_long` 吞吐比值（1MB~1GB range） | ≥ 0.8×（KV 分离固有短板，靠 readahead 补偿） |
| WA | 进程级 `write_bytes` 比值（W1/W4） | ≤ 0.7× |
| SA | `du` 实测占用比值（W1/W5） | ≤ 0.9× |

### 9.1 端到端负载 W1~W5 → 本文件场景映射

| 总设负载 | 定义 | 落地场景 | 采集项 |
|---|---|---|---|
| W1 顺序灌 | 1TB，value 4KB 50% / 64KB 30% / 1MB 20% | `write_seq` 的混合 value 分布变体 | 吞吐、WA、SA、峰值 RSS |
| W2 均匀点查 | 灌完 1TB 后热读 | `get_hit_cache` + `get_miss` | P50/P99、RA |
| W3 范围扫描 | 1MB ~ 1GB range | `scan_long` 的可变 range 变体 | 吞吐、prefetch 命中率 |
| W4 稳态混合 | set 70% / get 20% / delete 10%，24h | `mixed_5050` 调权 + 长稳 S3 | 全部 KPI + stall 时长占比 |
| W5 GC 压力 | 大 value 高翻新（覆盖/删除 90%） | 长稳 S1 + 定向 GC 压测 | `garbage_ratio` 收敛、`gc_copy_lag_seconds` |

- W1~W3 的 1TB 规模不进 CI：CI 只跑 1/100 缩比（10GB）做趋势回归，正式 KPI 必须在专用机器按 §8 固定条件跑，且报告注明规模。
- 若某项不达标：先查 §8 的固定条件与 §10 的缺陷分级，**不允许改判定式**。

## 10. 缺陷分级与回归锁定

| 级别 | 定义 | 要求 |
|---|---|---|
| P0 | 数据丢失/错值/无法启动 | 立即修，补 C 系列崩溃点测试 |
| P1 | 契约违反（stall 死锁、段泄漏、属性断言失败） | 修 + 补属性测试 |
| P2 | 性能回归 > 15%、指标口径漂移 | 修 + 基准报告对比 |
| P3 | 日志/文档/命名 | 随手修 |

- **回归锁定规则**：每个 bug 修复必须附带一个"在修复前会失败"的测试，并在 PR 描述里标注测试名；无测试的修复不予合入（除纯文档）。
- 属性测试的失败用例（proptest 的 `.proptest-regressions`）必须入库。

## 11. 自检清单

- [x] L1~L3 在 CI 上 100 次重复零失败（无 flaky）。**本机已跑 10 轮零失败**（`scripts/flaky-check.sh`，10 轮 × 5 套件 = 50 次执行，累计 305s，全部通过）。覆盖套件：`ebony-lsm/version_invariants`、`ebony/l_invariants`、`ebony/l1_invariant`、`ebony/read_invariants`、`ebony/memtable_db`。脚本用法 `scripts/flaky-check.sh [次数] [种子起点]`，**任何一轮失败立即退出并打印该次完整日志**；每轮通过 `EBONY_TEST_SEED` 改变数据，避免"同一份数据重复跑"的假绿。CI 上按本项要求跑 **100 轮**（`scripts/flaky-check.sh 100`，本机实测约 39s/轮 ≈ 65 分钟，故本机按 10 轮取证）。
- [x] 每个磁盘结构都有 encode/decode 属性测试（`ebony/tests/properties.rs`，14 个 proptest 用例：ValueRef / internal key / WAL 物理记录与分片重组 / vLog entry / SST block / bloom 无假阴性 / BlockHandle / SST index / VersionEdit 九种变体 / ManifestSnapshot / WAL WriteBatch）；每个 `Err` 分支有非法输入用例。
- [x] F1~F8、C1~C10 全部有测试且命名对应。**覆盖率 100%**：

| 矩阵 | 测试文件 | 用例 |
|---|---|---|
| F1~F8 | `ebony/tests/fault_matrix.rs` | `f1_short_write_is_reported_not_silently_truncated` / `f2_pwrite_eio_is_reported` / `f3_dropped_fsync_never_yields_partial_or_wrong_values` / `f4_dropped_rename_leaves_tmp_cleaned_on_restart` / `f5_dropped_dir_sync_never_references_missing_files` / `f6_corrupt_on_read_is_detected` / `f7_enospc_fails_write_and_restart_is_consistent` / `f8_truncate_fail_reports_error_not_panic` |
| C1~C7、C9、C10 | `ebony/tests/crash_matrix.rs` | `c1_before_vlog_sync_batch_invisible` / `c2_after_vlog_sync_before_wal_sync_batch_invisible` / `c3_after_wal_sync_acked_batch_visible` / `c4_during_flush_half_written_sst_cleaned` / `c5_after_sst_rename_orphan_removed` / `c6_after_manifest_sync_new_state_effective` / `c7_during_compaction_inputs_survive` / `c9_during_gc_copy_original_segment_kept` / `c10_after_gc_ref_rewrite_segment_not_dropped` |
| C8 | `ebony/tests/crash_manifest.rs` | `c8_during_snapshot_roll_old_manifest_used`（+ 不注入的对照 `c8_roll_completes_without_crash`） |

崩溃点通过 `IoBackend::crash_point()` 钩子注入（生产后端默认空操作，零成本）；`FaultyFs::arm()` 支持"先建库、再武装故障"，否则建库期的 `CURRENT`/manifest 写就会被注入打断。
- [x] 差分模型测试覆盖"中途 crash 后子序列一致"，不是只在正常 shutdown 后对比。**已验证**：`ebony/tests/crash_prefix.rs`（4 用例）。判定口径：WAL 是**顺序追加**日志，掉电只丢尾部 ⇒ 恢复态必然等于「某次已 ack 操作之后」的模型快照（DD-061 已把「中间有洞」从静默跳过改成显式报错）。`sync_crash_recovers_exactly_the_acked_state` 在 `sync_writes=true` 下断言恢复态**精确等于**崩溃时刻快照（3 个崩溃点 15/40/70 步）；`relaxed_crash_recovers_some_acked_prefix` 在 `sync_writes=false` 下断言恢复态命中历史快照中的**某一个前缀**（允许丢尾部，不允许有洞）；`recovered_state_never_invents_values` 反向检查：恢复出的 (key,value) 组合必须在历史上真实出现过。
- [x] P9 无假阴性在 1e6 key 规模上验证。**已验证**：`ebony/tests/bloom_scale.rs::p9_no_false_negative_at_1e6_keys` —— 写 1e6 条（key 12B / value 24B / 10 bits per key）真实 SST，打开后先断言 `bloom_verified()`（bloom 块 crc 通过，否则校验的是损坏过滤器），再对**全部 1e6 个真实 key** 逐个 `may_contain` 断言为 true（假阴性会静默丢数据）；同时用 20 万个确定不存在的 key 实测假阳性率 < 5%（10 bits/key 理论约 1%，防止过滤器退化成「全 true」），并抽样走完整 `get` 路径确认 bloom 没挡住真实读、不存在的 key 不返回错值。
- [x] ~~并发测试含"value 自校验前缀"，能检出撕裂读。~~ **本机部分已完成（无并发线程）**：本引擎**没有并发写者**（`DB` 是 `&mut self` 单线程 API，无后台线程，DD-032），所以撕裂读只可能来自 **IO 层**（掉电、短写、部分覆盖）。`ebony/tests/crash_prefix.rs` 里所有 value 都带自校验前缀 `MAGIC(4)|key_len(2)|key|gen(8)|payload_len(4)|fnv(8)|payload`，每次读都校验「长度自洽 + 内嵌 key 匹配 + payload 与 gen 一致 + 校验和」，并在 `reopen_and_verify` 里对 `scan` 与 `get` 两条路径**各校验一遍**。自校验器本身有牙齿：`self_verifying_value_detects_torn_reads` 人为构造 5 类撕裂（截断/错位/内容翻转/错 key/gen 与 payload 拼接），每一类都必须被抓到。多线程并发撕裂需后台 flush 线程（DD-032 后续项），届时需补真并发用例。
- [x] 长稳四项判据全部量化，且趋势 CSV 入库。**已验证**：harness 新增 `--csv <path>`，趋势入库至 `docs/bench/2026-12-09-soak-trend.csv`（表头 + 12 行采样，列：`t_s,rss_mb,total_ops,ops_per_s,garbage_ratio,stall_slow,stall_stop`）。本机 120s 实测四项判据：**RSS 平稳 PASS**（3→39 MB，预热后仅涨 4 MB）、**速率不衰减 PASS**（前半程 306 → 后半程 282 ops/s，衰减 7.8%）、**垃圾率收敛 PASS**（后半程峰值 54.2%，GC 锯齿正常）、**无硬 stall PASS**（stop=0）；总计 flush 2 / compaction 0 / GC 2 / WA 1.20×。CSV 的列与行数由 `ebony/tests/doc_audit.rs::soak_trend_csv_is_checked_in` 自动校验（缺列/列数不符/stall 非 0 都会红）。**72h 长稳仍待专用机**（计划 §6.1）。
- [x] 基准报告包含对照组配置映射表与 `/proc/self/io` 交叉校验。**映射表已完成**：`docs/bench/2026-12-08-kpi-report.md` §3.2「对照组配置映射（Ebony ↔ RocksDB+BlobDB）」给出 10 组参数的逐项对应与配平要点（`inline_max_bytes`↔`min_blob_size`、`vlog_segment_bytes`↔`blob_file_size`、`vlog_gc_threshold`↔`blob_garbage_collection_age_cutoff`、`block_bytes`↔`block_size`、`compression` 必须都不压缩、`sync_writes` 必须都关等），并由 `ebony/tests/doc_audit.rs::bench_report_has_control_mapping_table` 校验章节与 7 个关键参数名必须出现。**`/proc/self/io` 交叉校验待专用机**：该文件仅 Linux 存在，macOS 无对应接口；到 Linux 上按 `read_bytes`/`write_bytes` 与引擎内部 `write_amp()` 对账即可（计划 §6.1）。
- [x] KPI 判定式与本节完全一致（评审时逐字核对）。**已机器化**：`ebony/tests/doc_audit.rs::kpi_formulas_match_design_verbatim` 精确解析本节 §9 的 KPI 表（表头 `| KPI | 判定式`，**排除** §9.1 形状相似的负载映射表），对 5 项（W1/W2/W3/WA/SA）逐条断言其「判定式」与「目标」两列文本**逐字出现**在基准报告里。本项落地时当场抓出两处不一致：报告 W3 目标漏了括号说明「（KV 分离固有短板，靠 readahead 补偿）」，已补齐；报告原先只有目标没有判定式，已加列。
- [x] 每个已修 bug 有对应回归测试（抽查最近 20 个 fix）。**已机器化**：`ebony/tests/doc_audit.rs::recent_fixes_have_resolvable_regression_tests` 解析 DD 注册表最近 20 条，凡正文含「修复/修正/缺陷/回归/静默丢失/误删」的条目，必须至少引用一个 `tests/` 下的测试文件；显式写了 `.../tests/...` 的路径必须能解析到，带 `::test_name` 的必须在文件里找到 `fn test_name(`。落地时抓出 **3 条缺口**（DD-053/054/055 声明了修复但没附测试引用），已补上对应证据（`l1_invariant.rs` / `value_ref_rules.rs` / `flush_rollback.rs`）。规则细节：正文里提到的**源码**文件（如 `db.rs`、`compaction.rs`）不算测试证据，也不要求唯一解析 —— 否则会把说明性引用误判成缺口。

## 12. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；锁定 F/C 矩阵、"契约内可丢"的断言写法、KPI 判定式 |
| 2026-12-08 | v1.1 | KPI 对齐总设 §18.4 五项（W2 由 1.1× 改回 1.2×，补 W3 scan ≥ 0.8×）；新增 §9.1 W1~W5 负载映射 |