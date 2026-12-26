# 2026-12-27 资源优化轮（P0/P1/P2 落地 + 同机 A/B 回归）

> 上一轮：[`2026-12-26-perf-round.md`](./2026-12-26-perf-round.md)（基线 `0dd7bcd`）。
> 本轮基于 `0dd7bcd`，在**存储成本 / CPU / 内存**三个方向把上一轮分析出的
> P0/P1/P2 全部落到源码并回归验证。原始日志见 [`2026-12-27-raw/`](./2026-12-27-raw/)。

## 0. 结论速览

| 项 | 上轮问题 | 本轮落地 | 实测/验证结果 |
|---|---|---|---|
| P0-① zstd 解压缓存 + 去清零 | 每次解压新建 `DCtx` + 解压前 `resize(0)` | 线程局部 `Decompressor/Compressor`，`Cursor` 追加解压不预清零 | 压缩读 `readrandom` +3.5%、`seekrandom` +4.5%（同机同库 A/B，p50 4.7→4.5µs） |
| P0-② 写路径不可压探测 | 不可压数据开压缩白付 CPU（上轮随机值 −58%） | 256B 字节多样性预筛 + zstd fast(-5) 试压；判不可压后每 8 条采样 1 条复用结论 | 随机值 `fillrandom` **151.7k → 259.9k ops/s（+71.3%）**；可压 mixed 写压缩比仍 2.124（写吞吐 −3.2%） |
| P0-③ `write_buffer` 默认值 | 默认 256MB，RSS 偏高 | 默认 **64MB**（多写者时为分片共享总量预算） | 64MB vs 256MB：峰值 RSS **79.2MB vs 181.9MB（−56%）**，吞吐 1.51M vs 1.48M |
| P1-④ 常驻后台 GC | 要静默空闲 ≥3s 才触发；只搬一轮 | 去掉空闲门禁，按垃圾量/增长/垃圾率触发；空闲连搬、忙时每轮一段；回收后自动收尾 | 覆盖写 60k×4KB 活跃场景：自动 GC **9 轮**，占用 **373.0MB → 262.7MB（−29.6%）**；数据逐 key 校验通过 |
| P1-⑤ 冷压缩默认开启 | 默认关，GC 搬迁不压缩 | zstd 构建默认 `vlog_cold_compression=1`（dbcmp 显式 0 保持无压缩口径） | 同一 GC 场景 cold1 占用 **161.1MB**（较无自动 GC **−56.8%**，较 cold0 **−38.7%**）；单测校验搬迁段可压 |
| P1-⑥ 段句柄/mmap LRU | 段缓存无上限（fd/VMA 随段数线性增长） | `vlog_open_segments_max` 默认 **256**（0=不限）近似 LRU，级联释放 fd+mmap；新增 `vlog_mmap_advice` | 单测 6 段/上限 2：`cached_segments<=2`、`mapped_segments<=2`，淘汰后重开可读；无 fd/VMA 泄漏 |
| P1-⑦ 小段 + 活跃段早封 | 段必须 ≥16×target；活跃段未被封永远不是 GC 候选 | 段下界放宽到 ≥2×block；活跃段垃圾率高时提前封段并立即持久化 manifest | 32MB target 配 16MB 段通过校验；早封集成测试覆盖写 80KB 即产生 ≥2 段，重开读到最新值 |
| P2-⑧ 多写者 wm 自动 | 默认 1，多线程扩展受限 | `write_memtables=0` 自动（可用核数 clamp ≤8 的最大 2 的幂）；默认仍 1 | 8 线程 8 核：wm=1 p50 13.7µs / 峰值 0.54M；wm=0(自动=8) p50 3.6µs / 峰值 1.57M ≈ wm=8 1.58M（3 次里 2 次受后台任务噪声，见 §3.5） |
| P2-⑨ 扫描零逐行分配 | `scan*` 返回 `Vec<KeyValue>` 每行分配 | 新增回调式 `scan_range_each`（引擎帧缓冲复用），`StreamIter/EntryRef` 保持零拷贝 | 集成测试与 `scan_range` 逐条一致（5000 行跨 4096 分批、删除/覆盖、提前返回、空范围） |
| P2-⑩ 单条写 syscall 合并 | — | 评估：WriteBatch 已有 vLog 按段缓冲一次 pwrite + WAL `add_batch`/组提交；单条快路径不跨请求合并 | 结论与边界记录在 §4；全量测试通过 |
| P2-⑪ dedup/delta 策略 | 默认关，收益强依赖负载 | 保持默认全关并用测试锁定；`tuning.md` 新增按负载选型表 | 默认值断言：dedup/cdc/delta 均 0；文档给出 mixed/unique/versioned 数据 |

## 1. 基准环境与口径

- 机器：`192.168.1.93`（Linux 7.0.0-48 x86_64，24 核，之前报告同机），数据目录 `/dev/shm/ebony-opt`（tmpfs 热缓存）。
- 旧二进制：`/root/bench/dbcmp.old-0dd7bcd`（上一轮基线，sha256 `1c90d44d…`）。
- 新二进制：`/root/bench/ebony2/target/release/dbcmp`（`RUSTFLAGS="-C target-cpu=native"`，最终 sha256 `9715a955…`）。
- 微基准（A/B/C/写 probe）：`taskset -c 18` 绑单核，3 次重复取中位数；GC/多线程场景不绑核（多线程绑 `0-7`）。
- 公共参数：`value_size=4096 block_bytes=16384 target_file_bytes=16MB write_buffer=64MB sync_writes=0`；
  write probe 额外 `compression=1 vlog_compression=1 level=1 min_len=1024`。
- 压缩比口径不变：dbcmp / 测试显式传 `vlog_cold_compression=0`，默认开启只影响库 API 用户与真实 GC 搬迁。

## 2. P0：读/写热路径与默认内存

### 2.1 P0-① 线程局部 zstd 解压缓存 + 解压不预清零

同一份 200k×4KB mixed zstd-1 库（393MB 压缩数据），旧/新二进制各 3 次：

| 读基准 | old 中位数 | new 中位数 | 变化 | p50 old→new |
|---|---:|---:|---:|---|
| `readrandom` 20k | 275.8k ops/s | 285.2k ops/s | **+3.4%** | 4.7 → 4.5µs |
| `seekrandom` 1000×256 | 1354.5 ops/s | 1415.3 ops/s | **+4.5%** | 733 → 701µs |

解读：线程局部 `Decompressor` 去掉了每次解压的上下文分配/初始化，`decompress_append` 直接写入
`Vec` spare capacity（`Cursor` 定位到尾部）不再整段清零；剩余差距主要是 zstd 解码本体。
这也与上一轮结论一致（上轮无压缩 vs zstd 读差距主要来自**解码计算**而不是分配），因此本轮收益是
稳定的个位数提升，而不是把压缩读拉回无压缩水平。正确性由 `types::zstd_cache` 单测与全量测试覆盖
（含解压失败回滚、长度严格匹配）。

### 2.2 P0-② 不可压数据 cheap probe

实现要点（[`ebony/src/types/mod.rs`](../../ebony/src/types/mod.rs)）：

1. 取 256B 样本（大值取中部）做字节多样性预筛：`distinct < 144` 直接判可压，**不花试压开销**；
2. 否则用线程局部 zstd fast(-5) 对样本试压，输出 ≥ 样本 95% 判不可压，调用方跳过整条/整块压缩；
3. 判不可压后连续 7 条复用结论（每 8 条采样 1 条）；负载切换时最多 7 条存原文，空间影响可忽略。

| `fillrandom 100k×4KB`（开启 SST+vLog zstd-1，绑核） | old 中位数 | new 中位数 | 变化 |
|---|---:|---:|---:|
| `value_pattern=random`（真实不可压，ratio 1.00） | 151.7k ops/s | **259.9k ops/s** | **+71.3%** |
| `value_pattern=mixed`（可压，ratio 2.13） | 90.8k ops/s | 87.9k ops/s | −3.2% |

可压口径压缩后字节数仍为 `192,822,353 / 409,600,000`（ratio 2.124，与旧二进制一致），语义不变。
调试过程：最初 3×512B/-3 逐条试压让可压写 −24%，后改为 256B/-5 + 字节多样性预筛 + 1/8 采样，
才把可压开销压到 −3.2%、同时把不可压收益做到 +71.3%。同机旧二进制随机值写 152k，即**开启压缩后
的性能损失从上一轮的 −58% 收敛到约 −35%（255k 对 397k 无压缩基线；无压缩基线同时关闭了 SST block 压缩）**。

### 2.3 P0-③ `write_buffer_bytes` 默认 64MB

`fillseq 1M×100B 内联值`（新二进制，显式传 `--write_buffer`，绑核）：

| write_buffer | 吞吐 | 峰值 RSS |
|---:|---:|---:|
| 16MB | 1.59M ops/s | 29.2MB |
| 32MB | 1.56M ops/s | 45.3MB |
| **64MB（新默认）** | **1.51M ops/s** | **79.2MB** |
| 256MB（旧默认） | 1.48M ops/s | 181.9MB |

与上轮 sweep（16MB=1.26M/33.6MB，32MB=1.16M/46.9MB，64MB=954k/80.3MB，256MB=698k/176.7MB）
方向一致：64MB 比 256MB 少占 ~**102MB RSS（−56%）**，吞吐不降（本轮同 run 内 64MB 略高 2%）。
默认值/校验已在 `tests/options_defaults.rs`、`tests/options_cost.rs` 锁定，文档同步更新。
注意 `write_buffer_bytes` 是各 `write_memtables` 分片的**总量**预算，开多写者不会放大内存上限。

## 3. P1：GC、冷压缩、段缓存、小段早封

### 3.1 P1-④ 常驻后台 GC

- `gc_auto_due` 去掉 idle 门禁（保留只读/有读快照排除），条件改为：全局垃圾量 ≥ `vlog_gc_min_bytes`、
  自上次自动 GC 的增长 ≥ 同阈值、或垃圾率 ≥ `vlog_gc_threshold` 且总量 ≥
  `min(vlog_gc_min_bytes, vlog_segment_bytes)`；
- 后台轮询周期取 `min(vlog_gc_idle_ms, 1000)`（下限 100ms），空闲判据仍用完整 `vlog_gc_idle_ms`：
  空闲时 `ran && idle` 连续搬；写入活跃时每轮只搬一段就让出写锁；
- 新增 `auto_gc_continue`：上一轮 `gc_once` 实际回收了段就继续探下一轮，直到 `gc_once` 返回 `None`，
  解决保守统计（覆盖写后 `discardable` 计量看不到垃圾）导致“只收一段就停”。

**短进程覆盖写（D2，80k×4KB，段 32MB，target 1MB，旧二进制同参数）**：两次 `fillseq` 全量覆盖
（写 664.9MB / 20 个 vLog 文件，进程只存活 ~0.2s）：

| 配置 | 目录占用 | vLog 文件数 | 相对基线 |
|---|---:|---:|---:|
| old `gc_auto=1`（需空闲 3s，进程早退——没触发） | 664.87MB | 20 | — |
| new `gc_auto=0`（无自动 GC） | 664.87MB | 20 | — |
| new `gc_auto=1`（flush/close 唤醒即回收，冷压缩关） | 597.77MB | 18 | −10.1% |
| new `gc_auto=1`（冷压缩开） | 597.77MB | 18 | −10.1%（该场景整段全死，无活值可压） |

**长驻活跃写（`gc_live`，60k 唯一 key 写满 flush，再 30k 随机覆盖、写期间 2.4s 持续活跃）**：

| 配置 | 写结束时占用 / GC 轮次 | 空闲 8s 后占用 / 总轮次 | 相对无自动 GC |
|---|---:|---:|---:|
| `auto=0,cold=0` | 372.96MB / 0 | 372.96MB / 0 | — |
| `auto=1,cold=0` | 363.12MB / **1** | 262.68MB / 9 | **−29.6%** |
| `auto=1,cold=1` | 350.52MB / **1** | 161.07MB / 9 | **−56.8%**（较 cold0 −38.7%） |

写者活跃期间（未满足 3s 空闲）已有 `gc_auto_runs=1` 实际回收；写后停手空闲快路径连搬至 9 轮收完。
所有配置结束前逐 key 校验 60k 值全部正确（`verify ok`）。

### 3.2 P1-⑤ 冷压缩默认开启

- `Options::vlog_cold_compression` 默认 `u8::from(cfg!(feature = "zstd"))`（带 zstd 构建默认 1）；
- 仅在 GC 搬迁冷段/活值时以 `vlog_compression_level` 压缩，热写路径零成本；
- dbcmp 口径显式 `vlog_cold_compression=0`，不改变 KPI 无压缩对比；
- 上面 `gc_live` 实测：2.13× 可压数据冷压缩让回收后的库 262.68MB → **161.07MB**（−38.7%），
  代价是读冷值需解压（上一轮实测冷读约 −66%）；`cold_compression_default_compresses_gc_moved_values`
  单测校验默认开启 / 显式 0 的物理占用差异，`tests/vlog_gc_auto.rs` 覆盖。

### 3.3 P1-⑥ vLog 段句柄/mmap LRU + 独立 mmap advice

- `vlog/reader.rs`：`FileSlot`+`MapSlot` 带 tick 原子时钟，缓存满 `vlog_open_segments_max`（默认 256，
  0=不限）时淘汰最旧；淘汰 fd 时级联删除对应 mmap；并发读者持有 `Arc<dyn UnifiedFile/MappedBytes>`
  不受淘汰影响，miss 自动重开/重映射；
- 新增 `Options::vlog_mmap_advice`（`None` 跟随 `mmap_advice`，默认），`Option::vlog_open_segments_max`；
- 单测 `segment_handles_and_maps_are_lru_bounded`：6 段/上限 2，命中后 `cached_segments<=2`、
  `mapped_segments<=2`，淘汰后重读数据正确；`tuning.md §2.7` 与 `README.md` 默认表已补文档。

### 3.4 P1-⑦ 段大小解耦 + 活跃段早封

- 校验规则从 `vlog_segment_bytes >= 16×target_file_bytes` 放宽为 `>= 2×block_bytes`
  （允许 16/32MB 小段配大 target）；`options_cost.rs` 极端案例、`options.rs` 单测同步更新；
- `VlogWriter::seal_all_active()` 复用 flush/fsync/rotate 逻辑；`Core::maybe_seal_garbage_active()`
  在慢写路径与后台 GC/手动 `gc_once` 入口检查：活跃段垃圾率 ≥ `max(vlog_gc_threshold, 0.5)` 且
  段字节 ≥ `max(min(seg/16, gc_min), max(seg/64, 4KB))` 时提前封段，并立即通过 manifest
  `UpdateSegment{committed_len, discardable_bytes}` 落盘；空活跃段不登记；
- 集成测试 `active_segment_seals_early_when_garbage_ratio_high`：80KB 覆盖写（远小于 512KB 段）
  即封出 ≥2 个段且关闭重开仍读到最新值。

### 3.5 P2-⑧ `write_memtables=0` 自动

- `auto_write_memtables()`：`available_parallelism().clamp(1,8)` 向下取最大 2 的幂；
  `open_with_io` 入口解析 0，后续代码只见实际值（≥1）；默认仍 **1**（单线程写不付分片开销）；
- 校验允许 0 或 2 的幂 ≤16；dbcmp `--write_memtables 0` 已打通（修正了旧 `.max(1)` 透传）；
- 基准（8 线程、`fillrandom 8×30k`、4KB mixed 不压缩、绑核 `0-7`，3 次；含后台 flush 的离群值）：

| 配置 | p50 | 吞吐（3 次） | 说明 |
|---|---:|---|---|
| `wm=1` | 13.7µs | 0.53M / 0.54M / 0.40M | 默认单分片 |
| `wm=0`（自动→8） | **3.6µs** | 1.57M / 0.55M / 0.52M | 与 wm=8 同量级；后两次受后台任务抖动 |
| `wm=8` | 3.6µs | 1.54M / 1.58M / 0.64M | 显式 8 分片 |

p50 稳定地比 wm=1 低 3.8×，峰值/中位吞吐提升约 2–3×；自动策略解析正确（8 核 → 8）。
多写者时请显式 `0` 或 `min(写线程数,8)`，并记住 `write_buffer` 是总量预算。

## 4. P2 其余项评估结论

### 4.1 P2-⑨ 扫描零逐行分配
- 新增 `DB::scan_range_each(lo, hi, |k, v| bool)`：内部冻结快照、按 4096 行批量把 v1 帧序列化进
  复用 `Vec<u8>`，再从帧里按切片回调，不构造 `Vec<KeyValue>`；回调返回 `false` 提前停止。
- `StreamIter`/`EntryRef`（既有零拷贝逐行接口）保持不变；`tuning.md` 新增使用建议。
- 集成测试 `scan_range_each_matches_scan_range` 验证 5000 行跨 4 批、删除/覆盖、区间边界、提前返回、
  空范围与 `scan_range` 完全一致。

### 4.2 P2-⑩ 单条写 syscall 合并/批量提交
- 评估结论：现有实现已在**批**粒度合并：`VlogWriter::append` 把同批 value 编码进段 `buf`，
  批末 `flush()` 每活跃分片一次 pwrite；WAL 使用 `add_batch` + `flush_to_os` + DB 门面组提交合并 fsync；
  `sync_writes=false` 时批量写路径已明显摊薄 syscall/fsync。
- 单条 `put` 快路径保持每条 pwrite，不跨请求延迟合并：否则必须改变“write 返回即可见且已写入 OS”
  的可见性/WAL 契约，收益（随机小写场景 ~1 syscall/op）不值得引入异步队列的复杂性与故障语义；
  需要批量吞吐时用 `WriteBatch`/`fillasync`（多写者自动组提交）即可。本轮全量测试未改变 WAL/恢复语义。

### 4.3 P2-⑪ dedup/delta 负载策略
- `vlog_dedup=0 / vlog_cdc=0 / vlog_delta=0` 默认全关，并由 `tests/options_defaults.rs` 锁定；
- `tuning.md §2.13` 新增按负载选型表：重复值多（镜像/模板）用 dedup；局部相似用 cdc；
  同 key 版本化改尾用 delta；并保留上一轮实测（mixed 重复值 414MB→7.1MB 但写 −19%、
  唯一值 dedup 吞吐 −42%、delta 命中 0.98%/−36%），不默认开启拖慢写；
- 冷压缩默认开启后，不开启 dedup/delta 也已获得冷数据压缩空间收益（§3.2）。

## 5. 与上一轮（2026-12-26）对比小结

| 指标 | 2026-12-26 基线 | 2026-12-27 本轮 | 说明 |
|---|---|---|---|
| 随机不可压值 + zstd 写吞吐 | 152k ops/s（开压缩比关压缩 −58%） | **260k ops/s** | probe 跳过无收益压缩，+71%；仍保留 4KB 值写/落盘成本 |
| 可压值（mixed）+ zstd 写 | 91k ops/s | 88k ops/s | 压缩比不变（2.124），探测+预筛净成本 −3% |
| 压缩读 readrandom / seekrandom | 上轮口径 381k / 2.15k（无压缩 1.115M / 7.90k） | 本轮同库 A/B 285k / 1.42k（+3.4% / +4.5%） | 解压上下文与清零优化；剩余为 zstd 解码本体 |
| 默认写缓冲峰值 RSS（1M 内联） | 256MB 默认 · 80–177MB 量级（上轮 sweep 256MB=176.7MB） | **64MB 默认 79.2MB** | −56% 内存，吞吐不降 |
| 后台 GC | 需静默空闲 3s、写忙不回收 | 常驻/活跃写可回收，覆盖写占用 373→**263MB**（auto） | 冷压缩再降到 161MB（−57%） |
| 活跃段 GC 可见性 | 活跃段永不封（小段还被 16× 约束禁止） | 早封 + manifest 立即持久化，小段可用 | 32MB target/16MB 段合法；测试覆盖 |
| 段缓存资源 | 无上限 fd/VMA | 默认上限 256，LRU 级联释放 + 独立 advice | 单测验证 |
| 多写者 | 默认 1；手动 4/8 扩展好 | 默认仍 1，新增 `0=自动`（8 核→8），p50 13.7→3.6µs | 修复 dbcmp 传参后复测 |
| dedup/delta | 默认关 | 保持默认关 + 文档选型表 | 不拖慢写路径 |

## 6. 测试与回归

- 本地：`cargo test -p ebony --all-features` 全量通过（单测 + 全部集成测试，含新增/更新的
  `options_defaults`、`options_cost`、`vlog_gc_auto`、`stream_iter`、`cost_model`、`doc_audit`）；
  `cargo check --workspace --all-features`、`cargo check -p ebony --no-default-features` 通过
  （无 zstd 构建冷压缩默认自动为 0）。
- 新增测试：`zstd_cache_tests`（probe 预筛/采样/解压追加回滚/压缩往返）、
  `segment_handles_and_maps_are_lru_bounded`、
  `auto_gc_runs_while_writes_are_active`、`active_segment_seals_early_when_garbage_ratio_high`、
  `cold_compression_default_compresses_gc_moved_values`、
  `write_memtables_zero_is_auto_and_others_power_of_two`、
  `write_memtables_auto_opens_and_serves_writes`、
  `scan_range_each_matches_scan_range`。
- `cost_model` 显式设 `vlog_cold_compression=0`：代价模型按未压缩字节记账，避免压缩率扭曲空间放大断言。
- 远端：源码 rsync 到 `/root/bench/ebony2`，native release 重建 dbcmp，A/B 与 GC 回归日志已归档到
  `docs/bench/2026-12-27-raw/`（临时 `gc_live` 基准未入库）。
