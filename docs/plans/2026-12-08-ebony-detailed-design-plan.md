# 计划：Ebony 详细设计文档集（深化设计）推进计划

| 项 | 值 |
|---|---|
| 计划编号 | PLAN-2026-12-08-DD |
| 状态 | 已确认范围，推进中 |
| 输入基线 | `docs/design/2026-12-08-ebony-lsm-design.md`（总体设计 v0.3） |
| 产出位置 | `docs/design/detailed/`（01~12）+ `README.md` 索引 |
| 事实源 | 本计划文档（进度以 `[ ]` / `[x]` 为准） |

---

## 1. 目标

把总体设计 v0.3（21 章，覆盖"做什么/为什么"）逐层下沉为**可直接照着写代码**的详细设计文档集（覆盖"怎么做/数据结构/状态机/失败路径/验收方式"）。

三条硬约束：

1. **零矛盾**：任何与总体设计 v0.3 冲突的内容，必须以"补充决策（DD-xx）"显式登记，并在索引文档 §3 汇总，不得静默改口径。
2. **可实现**：每篇必须落到具体结构体字段、字节布局、状态迁移、错误码、锁序之一，禁止停留在"可考虑/建议"。
3. **可验收**：每篇末尾给出"自检清单"，逐条能对应到测试用例或基准项，作为后续实现阶段的验收锚点。

## 2. 前置条件

- [x] 已通读总体设计 v0.3 全文（21 章）。
- [x] 已确认历史结论（memodb 记忆）：设计文档已完成、实现未开始、下一步为计划文档。
- [x] 目录 `docs/design/detailed/` 与 `docs/plans/` 已建立。
- [x] 仓库尚未初始化 git（`git status` 报 not a repository），文档版本以文件内"状态/变更记录"承担。

## 3. 文档清单与拆分依据

拆分主线 = **一次数据流的生命周期**：写入 → 内存结构 → 落盘格式 → 索引组织 → 大 value 侧 → 元数据与恢复 → 读取 → IO → 调参 → 观测 → 验证 → 工程落地。每篇对应一个"可独立实现+独立测试"的模块边界。

| 编号 | 文档 | 核心内容 | 主要依赖 | 对应总体设计章节 |
|---|---|---|---|---|
| 00 | `README.md` | 索引、阅读顺序、术语表、补充决策汇总 | — | 全局 |
| 01 | `01-on-disk-format.md` | 全量二进制格式：valueRef / WAL record / vLog entry / SST block-restart-index-bloom-footer / manifest edit / snapshot；字节序、对齐、CRC 覆盖域、版本兼容 | — | §3.3 §6.1 §8 §9.1 §13.1 |
| 02 | `02-write-path-wal.md` | writer 临界区、seqno、WriteBatch、buffer 分配、commit pipeline 状态机、group commit 调度、双侧 fsync 顺序与失败处理、stall 交互 | 01 | §6 §7.5 |
| 03 | `03-memtable.md` | skiplist 节点布局、arena 分配、并发协议、immutable 轮转、迭代器快照、flush 交接与幂等 | 01 | §5 |
| 04 | `04-lsm-compaction.md` | Version/FileMeta/Run、picker 评分、trivial move、intra-level merge、输出切分、range 锁与并发、compaction 状态持久化、stall 控制器、per-seg live 计量 | 01 06 | §7 §9.3 |
| 05 | `05-vlog-gc.md` | 段生命周期状态机、offset 预分配、committed_len、discardable 计量、GC 五阶段、限速背压、崩溃幂等、段复用 | 01 02 | §9 |
| 06 | `06-manifest-recovery.md` | Edit 类型全集、ArcSwap 版本发布、引用计数与延迟删除、snapshot 滚动、启动恢复状态机、WAL replay、vLog truncate | 01 | §13 §3.1 |
| 07 | `07-read-path-cache.md` | get 流水线逐层过滤、block cache 分片 LRU、index/bloom 驻留与 LRU、时点读迭代器、MergingIterator、scan readahead、pin 语义 | 01 04 06 | §10 §12 §3.1 |
| 08 | `08-io-layer.md` | UnifiedIo trait 细化、pread/pwrite 实现、io_uring 实现与降级、对齐缓冲池、mmap 窗口管理、带宽闸门、错误分类与重试、FaultyFs 注入点 | — | §11 §9.3 §17 |
| 09 | `09-options-tuning-cost.md` | Options 全字段与默认值、Builder 校验规则与错误表、LevelPolicy 语义、代价模型实现口径、参数扫描与建议器 | 01 04 05 | §14 |
| 10 | `10-metrics-observability.md` | 指标名/类型/单位全表、MetricsCollector trait、stall 事件上下文、日志分级、离线检查工具 | 02 04 05 07 | §15 |
| 11 | `11-testing-benchmark.md` | 测试金字塔、proptest 差分模型、FaultyFs 注入矩阵、crash 点矩阵、长稳方案、criterion 基准、RocksDB 对照 harness、KPI 采集口径 | 08 | §17 §18 |
| 12 | `12-engineering-api.md` | crate 布局与模块依赖图、公共 API 签名、错误类型全表、feature flag、依赖版本与取舍、unsafe/内存序纪律、线程模型与锁序总表、里程碑任务拆解 | 全部 | §16 §4.1 §19 |

**篇幅与深度基线**：每篇 ≥ 120 行实体内容；至少包含 1 张状态机或流程图（mermaid）、1 张字段/枚举表、1 份失败路径清单、1 份自检清单。

## 4. 里程碑（按批次串行推进）

### M-DD1 格式与写侧地基
- [x] `01-on-disk-format.md`
- [x] `02-write-path-wal.md`
- [x] `05-vlog-gc.md`
- 验收：三篇合起来能唯一确定"一次 set 产生的所有字节"；valueRef/WAL/vLog entry 三处 CRC 覆盖域无重叠无缺口；每条写入路径失败分支都有明确后果。

### M-DD2 索引组织与恢复
- [x] `04-lsm-compaction.md`
- [x] `06-manifest-recovery.md`
- [x] `07-read-path-cache.md`
- 验收：能唯一确定"一次 compaction 的文件产物与 manifest edit 序列"；能唯一确定"崩溃后任一时点重启的状态机与数据可见性"；读路径与 §10.1 流水线逐节点对齐。

### M-DD3 内存结构与 IO
- [x] `03-memtable.md`
- [x] `08-io-layer.md`
- 验收：memtable 并发协议可被无锁审计；IO 层每条失败路径有分类与后果；FaultyFs 注入点与 §17 测试矩阵一一对应。

### M-DD4 调参、观测与验证
- [x] `09-options-tuning-cost.md`
- [x] `10-metrics-observability.md`
- [x] `11-testing-benchmark.md`
- 验收：Options 每个字段有默认值+合法区间+非法值错误码；每个指标有采集点位置；每条 KPI 有可执行采集命令。

### M-DD5 工程落地与索引收口
- [x] `12-engineering-api.md`
- [x] `README.md`（索引 + 补充决策汇总 + 自检总表）
- [ ] 回写总体设计 v0.3 中因补充决策需修订的条目（若确认需要，单独提计划）
- [x] 通读总设 §9~§21，补完 README §6 第 10 项核对（结论见 README §6.1，新增 DD-018~DD-023）
- 验收：索引文档 §3 补充决策清单与各篇正文一致；每篇自检清单齐备；无 TODO 残留。

## 5. 任务清单（可执行粒度）

| # | 任务 | 涉及文件 | 验收标准 |
|---|---|---|---|
| T1 | 建立索引与目录骨架 | `docs/design/detailed/README.md` | 索引含全部 12 篇链接、术语表、DD 登记区 |
| T2 | 写 01 磁盘格式 | `01-on-disk-format.md` | 每个结构有逐字节表 + encode/decode 说明 + CRC 域图 |
| T3 | 写 02 写路径 | `02-write-path-wal.md` | 含 commit pipeline 状态机、失败恢复矩阵 |
| T4 | 写 05 vLog/GC | `05-vlog-gc.md` | 含段状态机、GC 五阶段时序、幂等性论证 |
| T5 | 写 04 compaction | `04-lsm-compaction.md` | 含 picker 评分伪码、range 锁、stall 控制器 |
| T6 | 写 06 manifest/恢复 | `06-manifest-recovery.md` | 含 Edit 全集、恢复决策树、延迟删除规则 |
| T7 | 写 07 读路径/缓存 | `07-read-path-cache.md` | 含 get 逐层算法、cache 分片与 pin、迭代器合并规则 |
| T8 | 写 03 memtable | `03-memtable.md` | 含节点布局表、并发不变式、arena 布局 |
| T9 | 写 08 IO 层 | `08-io-layer.md` | 含 trait 全签名、uring 提交/完成路径、错误分类表 |
| T10 | 写 09 调参/代价模型 | `09-options-tuning-cost.md` | 含 Options 全字段表、校验错误码表、cost 公式实现口径 |
| T11 | 写 10 metrics | `10-metrics-observability.md` | 含指标全表（名称/类型/单位/采集点） |
| T12 | 写 11 测试与基准 | `11-testing-benchmark.md` | 含注入矩阵、crash 点表、KPI 采集命令 |
| T13 | 写 12 工程/API | `12-engineering-api.md` | 含模块依赖图、API 签名、错误全表、锁序总表 |
| T14 | 索引收口与一致性自查 | `README.md` + 全篇 | DD 清单与正文一致，无悬空引用 |

## 6. 风险与约束

| 风险 | 影响 | 应对 |
|---|---|---|
| 详细设计被迫暴露总体设计中的隐含假设（如 valueRef 的 offset u48 实际只用 32 位可寻址范围） | 后续实现返工 | 每处此类点登记为 DD-xx，并给"v1 采用值 + 升级路径" |
| 各篇之间术语漂移（run/file/sstable/segment） | 交叉引用错 | 索引文档固定术语表，术语只在术语表定义 |
| 过度设计（把 P2 项写成 v1 必做） | 延误 M0 | 每篇显式标注 `v1 / P2` 标签，P2 只给接口占位不给实现 |
| 文档体量失控 | 不可维护 | 单篇 > 600 行即拆；索引维护"一页速查表" |

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-08 | 建立计划；确定 12 篇拆分与 5 个里程碑 |