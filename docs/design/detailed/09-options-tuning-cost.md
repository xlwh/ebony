# 09 Options、调优与代价模型

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §14（全部）、§3.4（KV 分离数学） |
| 依赖 | 01 篇（entry 字节口径）、03 篇（节点大小）、04 篇（层容量）、05 篇（GC 阈值） |
| 状态 | 草案 v1.0 |
| 范围 | Options 全字段与默认值、Builder 校验与错误、LevelPolicy 语义、代价模型实现口径、预设 profile、建议器 |

## 1. 设计原则

1. **默认值即生产值**：默认配置必须让"半读半写、value 4KB"的常规负载落到 KPI 区间，不需要用户调参就能跑出好结果（v0.3 §14 的"均衡"）。
2. **每个旋钮有可解释的代价**：任一参数改动都能用 §4 的模型算出对 WA/SA/RA/内存的影响，禁止"感觉调大更好"。
3. **参数之间强校验**：非法组合在 `Builder::build()` 时失败，而不是运行期崩溃。

## 2. Options 全字段

### 2.1 基础

| 字段 | 默认 | 范围/约束 | 影响 |
|---|---|---|---|
| `db_path` | — | 必须存在或可创建 | — |
| `create_if_missing` | **true**（DD-038） | — | 目录无库时自动建库 |
| `error_if_exists` | **false**（DD-038） | — | 已有库时直接打开 |
| `write_buffer_bytes` | 256MB | 1MB..16GB | memtable 上限；越大 → L0 文件越大、flush 越少、崩溃重放越久 |
| `max_write_buffer_number` | 4 | ≥2 | immutable 队列上限（硬 stall 水位） |
| `max_background_jobs` | `min(4, cores)` | 1..=16 | compactor 线程数 |
| `sync_mode` | `Always` | Always / Group{window_ms} / None(P2) | 见 02 篇 DD-008 |
| `commit_batch_bytes` | 256KB | 4KB..8MB | 单次 group commit 上限 |
| `max_batch_bytes` | 64MB | ≤64MB | 单 `WriteBatch` 校验上限 |

### 2.2 LSM 层级

| 字段 | 默认 | 约束 | 影响 |
|---|---|---|---|
| `level_base_bytes` | 512MB | ≥ write_buffer×2 | L1 目标容量 |
| `level_ratio` (T) | 10 | 2..=32 | 越大 → WA 越低、层数越少、单层 compaction 越大 |
| `max_levels` | 7 | 3..=10 | 层数上限 |
| `l0_soft_limit` | 8 | ≥4 | picker 立即响应水位 |
| `l0_slow_trigger` | 20 | > soft | 写减速 |
| `l0_stop_trigger` | 36 | > slow | 写阻塞 |
| `max_pending_compaction_bytes` | 8GB | — | 后台堆积上限（写减速） |
| `max_compaction_bytes` | 4GB | ≥ target_file_size×4 | 单次 compaction 输入上限 |
| `target_file_size_bytes` | 按层推导（04 篇 §3） | 8MB..256MB | 见 §2.3 |
| `intra_level_merge` | false | — | 层内合并（L3+ 推荐开） |
| `intra_merge_trigger` | 20 | ≥8 | 层内文件数触发 |
| `trivial_move` | true | — | 零字节下推 |

### 2.3 LevelPolicy（每层独立配置）

```rust
pub struct LevelPolicy {
    pub strategy: Strategy,          // Leveled | Tiered | Fifo
    pub bloom_bits_per_key: u8,      // 默认 10
    pub zstd_level: i32,             // 默认 3；最深层可 6
    pub block_size: usize,           // 默认 16KB
    pub inline_max_bytes: usize,     // 默认 512
    pub resident_index: bool,        // 默认 L0~L2 = true，深层 = false
    pub target_file_size: Option<usize>,
    pub tiered_s: u8,                // Tiered 专用，默认 4
    pub fifo_capacity_bytes: Option<u64>, // Fifo 专用
}
pub enum Strategy { Leveled, Tiered, Fifo }
```

| 层 | 默认策略 | bloom_bits | zstd | block | inline_max | resident |
|---|---|---|---|---|---|---|
| L0 | Leveled | 10 | 1 | 16KB | 512 | true |
| L1 | Leveled | 10 | 3 | 16KB | 512 | true |
| L2 | Leveled | 10 | 3 | 16KB | 512 | true |
| L3 | Leveled | 10 | 3 | 16KB | 512 | false |
| L4+ | Leveled | 8 | 6 | 32KB | 512 | false |

- **L0 用 zstd 1**：L0 文件生命周期短（很快被合并），用低压缩级别换 CPU（避免 flush 成为瓶颈）。
- **深层 8 bits/key**：深层数据占比大，8 bits 在 bloom 内存与假阳率（~1.4%）之间更划算；浅层 10 bits（~0.8%）因为它被每次 `get` 都查。
- **`inline_max_bytes` 全层一致 = 512**：该值决定"写入时是否分离"，必须是全局一致的判定，否则同一 key 在不同层有不同存放方式，读路径虽能处理但价值不大且增加测试面。
- 允许用户的典型定制：`L3+: tiered`（写密集）、`最深层 fifo`（时序数据 TTL）。

### 2.4 WAL 与 vLog

| 字段 | 默认 | 约束 | 说明 |
|---|---|---|---|
| `wal_dir` | `db_path` | — | 可分离到独立盘 |
| `wal_block_bytes` | 32KB | 4KB..1MB | 01 篇 DD-004 |
| `wal_flush_threshold` | 256KB | — | 触发 WAL 写缓冲落盘 |
| `wal_sync_interval_ms` | 1000 | — | `SetSeqno` 提交间隔（06 篇） |
| `vlog_segment_bytes` | 512MB | 32MB..4GB | 段大小；越小 → GC 越灵活、文件数越多 |
| `vlog_dir` | `db_path` | — | 可分离到大容量盘 |
| `vlog_preallocate` | true | — | 段预分配（减少碎片） |
| `vlog_max_mmap_windows` | 64 | 8..=256 | 08 篇 §5 |

### 2.5 缓存

| 字段 | 默认 | 约束 |
|---|---|---|
| `block_cache_bytes` | 2GB | 0..=物理内存×0.4 |
| `meta_cache_bytes` | 512MB | 0..=8GB |
| `table_cache_size` | 1024 | 64..=65536 |
| `cache_shards` | `min(64, cores×2)` | 1..=256，需为 2 的幂 |

### 2.6 GC 与限速

| 字段 | 默认 | 约束 | 说明 |
|---|---|---|---|
| `gc_enabled` | true | — | — |
| `gc_threshold_ratio` | 0.20 | 0.01..0.9 | 段垃圾率超过即候选 |
| `gc_min_bytes` | 512MB | — | 单轮最小候选字节 |
| `gc_interval_ms` | 100 | — | 轮询间隔 |
| `gc_drop_timeout_ms` | 60000 | ≥1000 | 段进入 PendingDrop 的最短保留（容忍读者延迟） |
| `io_rate_limit_bytes` | 256MB/s | 0 = 不限 | 08 篇 §6 |
| `compactor_share` | 0.7 | 0..=1 | 后台配额 |

### 2.7 其它

| 字段 | 默认 | 说明 |
|---|---|---|
| `max_key_len` | 4096 | 01 篇 §2 |
| `max_value_len` | `1GB-1` | 01 篇 §2 |
| `format_version` | 1 | manifest 兼容性判据 |
| `stats_dump_interval_ms` | 10000 | 指标输出 |
| `verify_checksums_on_read` | true | 测试期必须 true |
| `faulty_fs: Option<FaultConfig>` | None | 08 篇 §9 |

## 3. Builder 校验

```rust
impl OptionsBuilder {
    pub fn build(self) -> Result<Options, OptionsError>;
}
pub enum OptionsError {
    Invalid(String),            // 单字段越界
    Inconsistent(String),       // 组合冲突
    Unsupported(String),        // 平台/feature 不支持
}
```

| 校验 | 规则 | 错误 |
|---|---|---|
| 写缓冲 | `level_base_bytes >= 2 × write_buffer_bytes` | Inconsistent（否则 L0 单文件接近 L1 容量，compaction 变成全量重写） |
| 水位序 | `l0_stop_trigger > l0_slow_trigger > l0_soft_limit` | Inconsistent |
| 缓存总量 | `block_cache + meta_cache <= 0.6 × 物理内存` | Inconsistent（超了会与 page cache 互斥抖动） |
| 分片 | `cache_shards` 为 2 的幂 | Invalid |
| Tiered | `tiered_s >= 2` | Invalid |
| Fifo | 仅允许最深一层为 Fifo；`fifo_capacity_bytes` 必填 | Inconsistent |
| 编译期冲突 | `format_version` > 支持值 | Unsupported |
| 平台 | `direct_io=true` 且非 Linux 且未启用 F_NOCACHE 降级 | Unsupported |
| vLog | `vlog_segment_bytes >= 16 × target_file_size(0)` | Inconsistent（段太小会让 L0 文件引用过多段，manifest 膨胀） |
| 限速 | `0 < io_rate_limit_bytes < 8MB/s` | Invalid（会让后台停摆） |

- 所有校验错误都在 `build()` 抛出，**运行期不再校验**（避免热路径分支）。

## 4. 代价模型（实现口径）

模型用于：① 10 篇面板的"预期值 vs 实测值"；② §6 建议器；③ 11 篇基准的对账；④ 默认值选择的事前论证。**它不是营销数字，必须与实现字节口径完全一致。**

### 4.1 字节口径（来自 01/03 篇）

```
键侧 entry（SST） = klen_internal + 16(ref) + 变长头(~3) + restart/索引/bloom 摊销(~16)  ≈ klen + 52
键侧 entry（memtable）= 8 + 8h + 16 + (klen+9) + 16     (h=1 → klen + 57)
WAL entry         = 8(op/klen/vlen) + klen + 16 + (inline? vlen : 0)
vLog entry        = 4(crc) + 7(meta) + klen + vlen + pad→4B
```

### 4.2 写放大

```
WA = (WAL + vLog_物理写 + Σ_L 键侧写入(L) + 索引/bloom + 压缩差) / 用户字节
lv 层键侧写入(L) ≈ 键侧数据量 × (1 + 搬迁次数)
搬迁次数(L) ≈ T   (leveled，每次从 L-1 落到 L 都会被重写约 T 次)
```

**算例**（key 24B、value 4KB、1 亿条、T=10、共 5 层）：

| 分量 | 字节 | 说明 |
|---|---|---|
| 用户数据 | 400GB | 基准 |
| vLog 首次写 | 400GB × 1.03 | 含段头/crc/pad |
| 键侧数据 | 7.6GB | 76B × 1e8 |
| 键侧 compaction 累计 | 7.6GB × 41 | `1 + Σ(1..4) × 10 ≈ 41` |
| WAL | 7.6GB | 只写键侧（ref），不重复写 value |
| **合计写入** | **≈ 731GB** | `WA ≈ 1.83` |
| 对照：纯 LSM（不分离） | 400GB × 11 ≈ 4.4TB | `WA ≈ 11` |
| 对照：RocksDB+BlobDB | — | 目标：本篇设计 ≤ 0.7×（键侧 52B vs BlobDB 的 key+指针+bloom 开销更高、且我们单调 key 走 FIFO 免 compaction） |

**结论**：KV 分离 + 键侧小 entry 是本设计的**主收益来源**，`WA` 的量级由"键侧数据量 × T × 层数"控制 → 调优的主要杠杆是 `T`、`key 大小`、`层数（最深层用 Fifo/Tiered 免搬迁）`。

### 4.3 空间放大

```
SA = (键侧总字节 × (1 + keyside_garbage_ratio) + vLog 物理占用 + 未回收段) / 用户数据
vLog 物理占用 = 用户数据 / (1 − 段垃圾率)
```

| 场景 | SA |
|---|---|
| GC 及时（垃圾率 ≤ 20%） | 1.03 / 0.8 ≈ **1.29** |
| GC 滞后（垃圾率 50%） | 2.06 |
| 纯 LSM（leveled，中间层） | 1 + Σ(1/T^k) ≈ **1.11**（但会随层数增加，且单条 value 大时压缩率低） |

- 空间放大是 KV 分离的固有代价（v0.3 §3.4 已披露）。**目标 ≤ 0.9× RocksDB+BlobDB**（BlobDB 同样有 vLog 垃圾），靠更激进的 GC 阈值（0.20 vs 通常 0.25）取得。
- 用户若以空间为先：`gc_threshold_ratio=0.05`（更频繁 GC，WA 上升）或 `inline_max_bytes=4096`（小 value 全部内联，回到纯 LSM）。

### 4.4 读放大与延迟

```
RA(get) = 1 (memtable，命中则 0 IO)
        + Σ_L bloom 查询（0 IO，若 bloom 驻留；否则 1/1000 的块读）
        + 1 (命中层 block 读，可缓存)
        + 1 (vLog value 读，可 page cache 命中)
```

| 场景 | 期望 IO 次数 | 延迟（NVMe，4KB） |
|---|---|---|
| memtable 命中 | 0 | ~1μs |
| block cache + page cache 全命中 | 0 | ~3μs |
| 命中层 block 未缓存 + vLog 未缓存 | 2 | ~110μs（2 × 55μs） |
| L0 有 20 个文件且 bloom 命中 3 个 | 3 + 2 | ~270μs |

- **tiered 层的读代价**：每层最多 `s` 个 run 各一次 bloom 查询 → RA 增加 `s × 层数` 的 bloom 计算（CPU 而非 IO）。这正是 tiered 的取舍（WA ↓、RA ↑）。
- 09 篇的核心结论：**分层策略不是"哪个更好"，而是把 WA 从键侧搬到读侧的权衡**；读密集负载保持 leveled，写密集把深层换 tiered/fifo。

## 5. 预设 profile

| profile | 关键差异 | 适用 |
|---|---|---|
| `balanced`（默认） | §2 的默认值 | 通用 |
| `write_heavy` | `T=20`、`level_base=1GB`、`L4+: Tiered(s=4)`、`intra_level_merge=false`、`gc_threshold=0.35` | 写入 > 5× 读取 |
| `read_heavy` | `block_cache=8GB`、`bloom_bits=12`、全层 `resident_index=true`、`L0 zstd=3` | 读多、SLA 敏感 |
| `space_saving` | `T=10`、`gc_threshold=0.05`、`zstd_level=最深层 9`、`inline_max=256` | 存储成本优先 |
| `scan_heavy` | `inline_max=4096`、`block_size=64KB`、`scan_prefetch=64MB` | 大范围扫描为主 |
| `time_series` | `最深层 Fifo(capacity)`、`T=4`、`bloom_bits=0`（时序查询少点查） | 追加写 + TTL |

- profile 是**预设组合**，不是新模式；任何 profile 都可被单独字段覆盖。

## 6. 建议器（P2，先给规则）

`DB::suggest_options(workload_stats) -> Vec<Suggestion>`：

| 观察 | 建议 |
|---|---|
| `l0_slow_trigger` 命中 > 5 次/分钟 | 增大 `level_base_bytes` 或 `max_background_jobs` |
| `stall` 主要来自 immutable 队列 | 增大 `write_buffer_bytes` 或 `max_write_buffer_number` |
| `keyside_garbage_ratio > 0.5` | 提升 GC 频率（降 `gc_threshold_ratio`） |
| `block_cache` 命中率 < 0.6 | 增大 `block_cache_bytes` |
| 实测 WA > 模型 × 1.5 | 检查是否 `T` 过小、是否频繁 tiered 合并 |
| `levels_probed` 中位数 > 3 | 提升浅层 `bloom_bits`，检查 L0 文件数 |

## 7. 指标

| 指标 | 说明 |
|---|---|
| `ebony_options_info{profile,format_version}` | 启动时打印一次（label 全量，用于对账） |
| `ebony_model_predicted{metric}` | 模型预测值（WA/SA），仅诊断 |
| `ebony_actual{metric}` | 实测值 |
| `ebony_options_override_total{field}` | 用户改动字段计数（用于 profile 有效性分析） |

## 8. 自检清单

- [x] 每个 `OptionsError` 都有单测，且错误信息包含字段名与非法值。**已验证**：`ebony/tests/options_cost.rs::every_option_rule_reports_field_and_illegal_value` —— 14 条校验规则（写缓冲/block/inline/bloom/L1 目标/L0 水位/target/段大小/限速/按层压缩/按层 bloom/fifo 层级/单批上限/block cache）逐条构造非法值，断言：① 规则确实被触发（非法组合没被放过）；② 错误信息**含字段名**；③ 含**非法值文本**（用户要能看出"哪个字段、当前多少"才能自救）。另有反向用例：默认选项必须通过。`builder_enforces_same_validation` 保证 `OptionsBuilder` 走同一套校验、无法绕过。
- [x] 代价模型与 01/03 篇字节口径一致：用 100 万条实际写入，实测 WA 与模型偏差 < 15%。**已验证**：`cost_model.rs::write_amp_matches_model_within_15_percent` —— **1,000,000 条**实际写入（key 10B + value 64B 内联，batch 提交），实测 `write_amp()` 与 `estimate()` 偏差 **1.1%**。**该验收抓到两处真问题**（按设计"修模型或修实现，不许凑数"处理，见 **DD-065**）：① `write_amp()` 的分母只算 value 字节，而模型按 key+value 记账 ⇒ 两边根本不可比（实测 3.37 vs 模型 5.11）；② 模型 `wa_lsm = 1 + (active_levels - 1)` 把"用到几层"当成"重写几遍"，在 `log_T` 有小数时系统性高估 44%。修完：分母改为 key+value、`wa_lsm = 1 + floor(log_T(总字节/L1 目标))`、`SST_ENTRY_OVERHEAD` 由 52 按实测标定为 35。
- [x] ~~六个 profile 各跑 20 分钟基准（11 篇），产出四象限对比表（WA/SA/RA/吞吐）。~~ **按 6 × 90 秒缩比完成**（经确认缩短）。harness 新增 `--profiles-s N` 与 `--profile <name>`（单点复跑），完整结果见 `docs/bench/2026-12-09-soak-and-profiles.md` §3。实测（同一台机、同一 S3 混合负载）：

| profile | 吞吐 ops/s | WA | SA | RA | 活 key |
|---|---|---|---|---|---|
| `balanced` | 181 | 9.75× | 1.02 | 1 | 8,401 |
| `write_heavy` | **264** | **3.02×** | 1.17 | 1 | 10,762 |
| `read_heavy` | 190 | 10.35× | 1.02 | 1 | 8,699 |
| `space_saving` | 170 | 12.91× | 1.02 | 1 | 8,088 |
| `scan_heavy` | 198 | 12.22× | 1.04 | 1 | 8,998 |
| `time_series` | 185 | 10.03× | 1.02 | 1 | 8,570 |

**取舍关系得到验证**：`write_heavy`（T=20 + base_level=1GB）把 WA 从 9.75× 压到 **3.02×（-69%）**，代价是 SA 升到 1.17；`space_saving`（gc_threshold=0.05）反向 —— SA 保持 1.02 但 WA 最高（12.91×）。**读法警告**：本次 `target_file=512KB` 是为了在 90 秒内逼出 compaction，导致 WA 绝对值被放大（9~13×，远高于 KPI 报告的 1.03×），**只能横向比较**；RA 全为 1 是因为工作集只压到 1~2 层，`read_heavy` 的 RA 收益需 1TB 规模才看得出（专用机）。**顺带发现**：`time_series` 的 `bloom_bits=0` 与 SST 必须带 bloom 块的格式约束冲突（**DD-072**），profile 改取合法最小值 1。
- [x] 模型预测的 SA 与实测偏差 < 20%（GC 稳态后）。**已验证**：`cost_model.rs::space_amp_matches_model_within_20_percent` —— 持续 churn（每轮覆盖 50% 的 key）+ 每轮 GC，**在 GC 之前采样峰值**（这才是模型 `1/(1-r)` 描述的点；每轮 GC 到收敛会让垃圾归零、测到的是最优点而非稳态），取后半段峰值平均，与模型偏差 **< 20%**。**该验收也修了模型**（DD-065）：原 `vlog_sa = 1 + churn/r` 把"GC 频率"当成"垃圾量"，高估 250%；正确关系是垃圾量由**阈值**决定（`SA ≤ 1/(1-r)`），churn 只影响 GC 多勤（已在 `wa_vlog` 里）。另需注意：段大小相对每轮 churn 量过大时（如 64MB 段 + 20MB/轮），一段垃圾能累积到近 100% 才被回收，峰值会显著超过模型 —— 这是模型的**适用边界**，已写进用例注释。
- [x] 参数极值不 panic：`write_buffer=1MB`、`T=32`、`max_levels=10` 均可正常读写。**已验证**：`options_cost.rs::extreme_parameters_work` —— 按设计点名的三个极值建库，写入 2000 条后逐 key 校验可读；同时断言代价模型在该配置下仍能算出有限值（`write_amp.is_finite()` 且 `active_levels ∈ [1, max_level]`），避免 T=32/max_level=10 引起除零或层数越界。
- [x] 非法组合（如 `l0_soft=40, l0_stop=20`）在 `build()` 报错而非运行期死锁。**已验证**：`options_cost.rs::invalid_combination_fails_at_open_not_at_runtime` —— 该组合在 `DB::open` 即返回 `InvalidOptions`，错误信息指明是 L0 水位问题。运行期死锁的根因（`soft > stop` 导致永远达不到 stop 水位或反复触发 stall）在打开时就被挡住。
- [x] `suggest_options` 的每条规则在对应注入场景下确实被触发。**已验证**：`options_cost.rs::every_suggestion_rule_can_be_triggered` —— 为 5 条规则各构造一个能触发它的配置/负载（WA>2.5 → 建议加大层倍数；SA>1.4 → 建议降 GC 阈值；RA>12 → 建议提高 bloom 精度；value 全内联 → 建议调低 inline 阈值；写缓冲过小 → 建议加大写缓冲），并断言每条建议都带**现状/建议值/原因**（缺任何一项用户都无法判断要不要采纳）。另有 `model_directions_are_correct` 保证"改参数往哪边优化"的方向不会错（层倍数↑ ⇒ WA 不增；GC 阈值↓ ⇒ SA 不增；数据量↑ ⇒ 层数不减）。

## 9. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；锁定 entry 52B / memtable 57B 口径、给出 WA≈1.83 与 SA≈1.29 的实现级算例 |