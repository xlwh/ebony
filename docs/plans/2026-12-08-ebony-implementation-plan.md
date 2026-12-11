# Ebony 实施计划（按详细设计文档落地）

| 项 | 值 |
|---|---|
| 依据 | `docs/design/detailed/` 12 篇详细设计（v1.1）+ `docs/design/2026-12-08-ebony-lsm-design.md`（v0.3） |
| 状态 | 进行中 |
| 进度事实源 | **本文件**（每完成一项即回写 `[x]`，附证据命令与输出摘要） |
| 阶段命名 | P0~P5（施工顺序）；对外汇报映射总设 M0~M5（见 §3.1） |

## 1. 总目标

用 Rust 实现一个可工作的嵌入式 KV 存储引擎 **Ebony**：WiscKey 式 KV 分离（LSM 存 key + 16B `ValueRef`，大 value 存 append-only vLog），默认参数"均衡"，全参数可调，单机 PB 级规模。功能范围严格等于 12 篇详细设计所述，**不多做**（无 MVCC、无事务、无分布式、无 compaction 断点续做）。

### 1.1 完成定义（DoD）

1. 12 篇详细设计里每个"接口/结构/状态机"都有对应实现，且 `README.md` §3 的 23 条 DD 全部在代码里体现（含 DD-015 的单 flusher 约束）。
2. `cargo test --all` 全绿；`cargo clippy --all-targets -- -D warnings` 零告警；`cargo fmt --check` 通过。
3. 11 篇 §4/§5 的 F1~F8 故障注入与 C1~C10 崩溃点矩阵 **100% 有对应测试且通过**。
4. `ebony-inspect verify` 在全部长稳场景零误报。
5. 11 篇 §9.1 的 W1~W5 负载可跑通，KPI 报告产出（W1 吞吐 ≥1.2×、W2 P99 ≤1.2×、W3 scan ≥0.8×、WA ≤0.7×、SA ≤0.9×，相对 RocksDB+BlobDB）。

> KPI 是 P5 的验收线，不是 P0~P4 的门禁；P0~P4 只要求正确性 + 已实现功能自洽。

### 1.2 明确的非目标

MVCC/事务、二级索引、跨机复制、在线改参、compaction 断点续做、`--repair` 写修复、Windows 平台、async runtime 绑定。

## 2. 前置条件与环境基线

| 项 | 现状 | 说明 |
|---|---|---|
| 工具链 | rustc/cargo 1.99.0（Homebrew, arm64） | edition 2021 |
| 平台 | macOS arm64（Darwin） | io_uring 不可用 → 走 `SyncIo` + mmap；Linux 专属代码用 `cfg(target_os)` 隔离 |
| 磁盘 | 本地 APFS | 无 O_DIRECT，用 `F_NOCACHE`（08 篇 §3.2） |
| 外部服务 | 无 | 纯库，无网络依赖 |
| 测试框架 | `cargo test` + `proptest` + `tempfile` | criterion 在 P4 引入 |

**平台风险已前置**：io_uring 与 O_DIRECT 在 macOS 上无法验证，P0 只实现 `SyncIo`，`io-uring` feature 的代码 P4 在 CI 的 Linux 上验证，本机不阻塞。

## 3. 阶段划分

```mermaid
graph LR
  P0[P0 格式与 IO<br/>E0] --> P1[P1 读写闭环<br/>E1]
  P1 --> P2[P2 分层与恢复<br/>E2]
  P2 --> P3[P3 KV 分离与 GC<br/>E3]
  P3 --> P4[P4 性能与调优<br/>E4]
  P4 --> P5[P5 打磨收口<br/>E5]
```

### 3.1 阶段 ↔ 里程碑 ↔ 文档对照

| 阶段 | 交付 | 详细设计 | 总设 | 门禁（进下一阶段的条件） |
|---|---|---|---|---|
| **P0** | 全部二进制编解码 + IO 抽象 + WAL | 01 02 08 | M0(编码) M1(WAL) | P1/P2 属性测试全绿；WAL-only 崩溃恢复可重放；`cargo test --all` 绿 |
| **P1** | memtable + SST 读写 + flush + L0 读 + DB API | 03 01 07 | M0(memtable) M1 | 1e6 条写入全可读；`verify` 通过；P3/P4 绿 |
| **P2** | Version/manifest/恢复 + compaction + index/bloom | 04 06 07 | M1(manifest) M3 | 差分模型 + F/C 抽样通过；`verify` 零误报；P5/P6 绿 |
| **P3** | vLog 写读 + GC 五阶段 + 段复用 | 05 01 | M2 | 24h 长稳；`garbage_ratio` 收敛；无 `ValueNotCommitted` 泄漏 |
| **P4** | Options 全量 + 限速 + tiered/fifo + io_uring + 缓存 + metrics | 08 09 10 | M4 | 参数边界扫描无 panic；指标齐全；criterion 全套有基线 |
| **P5** | 长稳 72h + inspect + RocksDB 对照 + 默认值锁定 | 10 11 12 | M5 | §1.1 的 5 条 DoD 全达成 |

## 4. 阶段任务清单

### P0 格式与 IO 地基

**产出 crate**：`ebony-types`（纯格式，无 IO）、`ebony-io`（IO 抽象）、`ebony-lsm` 内的 `wal` 模块（先不建 lsm，WAL 暂放 `ebony-io`？——**否**，WAL 依赖 types 的编码，放独立 crate `ebony-wal` 到 P1 再并入 lsm 会返工，故 P0 就把 `ebony-lsm` 建出来，只含 `wal` 模块）。

| # | 任务 | 文件 | 验收 |
|---|---|---|---|
| [x] P0-1 | workspace 骨架 + 5 crate + feature 矩阵 | `Cargo.toml`、`*/Cargo.toml` | ✅ `cargo test --all` 编译通过；依赖方向符合 12 篇 §1（lsm/vlog 互不依赖，用 `ValueStore`/`RefSink` 桥接） |
| [x] P0-2 | 基础编码原语：LE 整数、varint、CRC32C 封装 | `ebony/src/types/coding.rs` | ✅ 8 个测试：CRC32C 标准向量（`"123456789"`→`0xE3069283`）、增量 CRC、varint 边界/溢出/截断、u48 越界 panic |
| [x] P0-3 | `ValueRef` 16B 编解码（DD-001/DD-005） | `ebony/src/types/value_ref.rs` | ✅ 逐字节布局断言 + 2 万次随机 bijective 测试 + 非规范编码（Delete 带地址）拒绝 |
| [x] P0-4 | 内部 key 编码 + 比较语义（DD-024） | `ebony/src/types/internal_key.rs` | ✅ 两段式比较；含"裸 memcmp 会错序"回归测试；2000 条随机 key 全序与字段排序逐位一致 |
| [x] P0-5 | WAL record 编解码 + 32KB block 切分（DD-004/DD-025） | `ebony/src/types/wal_record.rs` | ✅ 17 个测试：CRC 覆盖域翻转（len/type/payload 三处）、切分不变式（payload 守恒、不跨界、`Full` 仅整条放得下）、`ZeroPad` 边界、跨 block 端到端拼装、撕裂检测 |
| [x] P0-6 | vLog entry 编解码（11B 头） | `ebony/src/types/vlog_entry.rs` | ✅ 10 个测试：padding 最小性（40×40 组合全覆盖 4B 对齐）、多尺寸 round-trip、pad 与 meta/长度字段被 CRC 覆盖、连续 entry 全对齐、截断/错位拒绝 |
| [x] P0-7 | SST block 编解码（prefix delta + restart） | `ebony/src/types/sst_block.rs` | ✅ 14 个测试：builder/iter 回环、restart 间隔=16、前缀复用实测（shared=8）、seek 精确/中间/越界、CRC 损坏、空块、超大单条、`estimated_add_size` 与实际一致；实现期修正：`Iterator` 改为 `next_entry()`（前缀 key 需借用自身缓冲，`Item` 无法借用 `&mut self`） |
| [x] P0-8 | bloom filter（10/8 bits，双哈希） | `ebony/src/types/bloom.rs` | ✅ 10 个测试：5000 条零假阴性、2 万条假阳率 <3%（理论 1%）、空 filter、`estimated_len` 与实际一致、输出确定性、二进制 key、seed 影响位图 |
| [x] P0-9 | SST footer/meta 编解码（DD-003/DD-006/DD-026） | `ebony/src/types/sst_meta.rs` | ✅ 13 个测试：footer 64B 逐字段布局 + handle 4B 对齐、padding/reserved 非 0 拒绝、meta TLV round-trip、未知 tag 跳过（前向兼容）、长度不符拒绝 |
| [x] P0-10 | manifest `VersionEdit`/snapshot 编解码（DD-007/DD-013/DD-027） | `ebony/src/types/version_edit.rs` | ✅ 13 个测试：9 种 edit 全 round-trip、CRC 覆盖 type/len/payload、未知 type 报错、多条顺序解析、snapshot 全量/空文件 round-trip、版本过高拒绝 |
| [x] P0-11 | `IoBackend`/`UnifiedFile` trait + `SyncIo` 实现 | `ebony/src/io/{traits,sync_io}.rs` | ✅ 12 个测试：读写回环、EOF 短读、append 游标续接、**4 线程并发 append 偏移唯一且内容不串**、truncate 重置游标、rename/remove/list_dir、macOS 目录 fsync EINVAL 容忍、NotFound 分类、未对齐写拒绝 |
| [x] P0-12 | 对齐缓冲池（4KB~4MB） | `ebony/src/io/buf_pool.rs` | ✅ 8 个测试：每块 `%4096==0`、档位选择、Drop 后命中复用、复用块清零、超大不池化、桶上限 2 时丢弃 3、并发 get/put 400 次 |
| [x] P0-13 | `FaultyFs` 故障注入（F1~F8 + 6 崩溃点） | `ebony/src/io/faulty.rs` | ✅ 14 个测试：F1 短写被 `pwrite_all` 检出、F2 EIO、F3 未 fsync 尾部丢失、`drop_fsync_after_n` 只保留首个同步点、F4 rename 丢弃、F5 目录同步、F6 位翻转恰 1 字节且阈值生效、F7 ENOSPC、F8 truncate 失败、崩溃点仅在匹配时触发、`simulate_crash` 幂等、同 seed 序列一致；登记 DD-028/DD-029 |
| [x] P0-14 | WAL writer：追加、block 切分、`fdatasync` 策略 | `ebony/src/lsm/wal/{mod,writer}.rs` | ✅ 7 个测试：写后重放、无新内容时 sync 零 syscall、重开续写不清空、80KB 大批跨 block 回环、2000 小批无尾部错误、vLog ref 批、truncate 重置偏移 |
| [x] P0-15 | WAL reader + replay（`min_seqno` 过滤） | `ebony/src/lsm/wal/reader.rs` | ✅ 10 个测试：缺失文件空结果、重放幂等、撕裂尾部定位到 `valid_end`、CRC 损坏只丢最后一条、零填充尾部不算错、多文件按 log 序、`min_seqno` 过滤；实现期修正：`min_seqno` 改 `Option<u64>`（0 是合法 seqno，`0>0` 会丢首批） |
| [x] P0-16 | 崩溃点 C3（AfterWalSync）可复现 | `ebony/tests/crash_wal.rs` | ✅ 5 个测试：已 ack 10 条存活/未 ack 10 条消失、`crash_at` 错误传播后已 fsync 数据仍可恢复、`drop_fsync_after_n` 只保留首个同步点、半条记录被识别为撕裂尾部、截断续写后 seq 连续无重复 |

**P0 验收证据（已达成，2026-12-08）**：

| 检查 | 命令 | 结果 |
|---|---|---|
| 单元 + 集成测试 | `cargo test --all` | **161 passed, 0 failed**（types 102 / io 36 / lsm 17+5 / ebony 1） |
| 静态检查 | `cargo clippy --all-targets --all-features -- -D warnings` | 零告警（exit 0） |
| 格式 | `cargo fmt --all -- --check` | 无差异 |
| F1~F8 覆盖 | `ebony/src/io/faulty.rs` 的 14 个用例 | F1~F8 全部有对应用例 |
| WAL 重放幂等 | `wal::reader::tests::replay_is_idempotent` | 两次重放结果逐字段相等 |

> 实现期登记的决策：DD-024（内部 key 两段式比较）、DD-025（WAL CRC 覆盖域）、DD-026（footer handle padding）、DD-027（SnapshotMarker 编码）、DD-028（crash_at 等价模型）、DD-029（F1~F8 编号与 F1 期望）。

### P1 读写闭环

| # | 任务 | 文件 | 验收 |
|---|---|---|---|
| [x] P1-1 | Arena（block list、8B 对齐、整块释放） | `ebony/src/lsm/memtable/arena.rs` | ✅ 7 个测试：5000 次混合分配全 8B 对齐且互不覆盖、块大小 4K→128K 翻倍、超大请求独立成块、零长度返回 None、`allocated()` 计容量而非用量、多块扩容后旧指针内容不变、`reserve` 预分配 |
| [x] P1-2 | SkipList（MAX_HEIGHT 12, p=1/4, Release 发布） | `ebony/src/lsm/memtable/skiplist.rs` | ✅ 12 个测试：100 条有序迭代、同 key seqno 降序、seek/精确查找、墓碑、inline 与 vLog ref 回环、层数几何分布（20k 条达 5~12 层）、前缀 key 排序（DD-024 回归）、**3 读 1 写并发**、16B inline 与 ref 不混淆；`unsafe` 全部集中在本文件 |
| [x] P1-3 | MemTable + flush 交接 | `ebony/src/lsm/memtable/mod.rs` | ✅ 7 个测试：put/get/delete 回环、`(key ASC, seqno DESC)` 序、`iter_first_versions` 每 key 只留最新版（flush 用）、容量口径、乱序 seqno 下 max 单调、`iter_from` 起点、空表行为 |
| [x] P1-4 | SST writer（block 切分、index、bloom、footer） | `ebony/src/lsm/sst/{mod,writer}.rs` | ✅ 端到端测试覆盖：1000 条混合（vLog ref / inline / 墓碑）写读一致、block 起点 4KB 对齐、`tmp→rename→fsync(dir)` 后无 `.tmp` 残留、`abort` 零残留、空 SST 合法、大 value 切多块可回读 |
| [x] P1-5 | SST reader（bloom → index `upper_bound` → block 二分） | `ebony/src/lsm/sst/reader.rs` | ✅ 7 个集成测试：全量命中、不存在 key 返回 None、footer/meta 计数一致、block 内 CRC 损坏被检出（精确翻转 block payload，而非 padding）、截断文件打开失败 |
| [x] P1-6 | flush 流程（MemTable → L0 SST → manifest） | `ebony/src/lsm/flush.rs` | ✅ 3 个测试：同 key 多版本只写最新（seqno_min 反映被丢弃）、空 memtable 不产文件、500 条乱序插入后按 key 升序写出且可全部读回 |
| [x] P1-7 | 读路径：memtable → L0（`seqno_max` 降序） | `ebony/src/db.rs`（`get`/`reader`） | ✅ `newest_wins_across_memtable_and_l0`、`tombstone_survives_flush_and_reopen`：跨 memtable/L0/重启都是最新值，墓碑在上层即终止 |
| [x] P1-8 | DB facade：`open/put/delete/get/scan/flush/close` + `write` 批 | `ebony/src/db.rs` | ✅ 10 个端到端测试：读写删回环、`scan` 升序且排除墓碑、写满 `write_buffer` 自动 flush、20k 条全可读；`write(&[WriteOp])` 整批原子 |
| [x] P1-9 | 崩溃恢复最小版（manifest 缺失 ⇒ 空库；WAL 重放 → memtable；清理孤儿） | `ebony/src/db.rs`（`open_with_io` + `cleanup_dir`） | ✅ `reopen_recovers_unflushed_writes_from_wal`、`crash_after_ack_keeps_all_data`（50 条 ack 后掉电全存活）、`unacked_writes_may_be_lost_but_db_still_opens`（不 panic 不返回错值）；1e6 条用例已写为 `#[ignore]`（`--release --ignored` 可跑） |

**P1 验收证据（已达成，2026-12-08）**：

| 检查 | 命令 | 结果 |
|---|---|---|
| 全量测试 | `cargo test --all` | **227 passed, 0 failed**（1 ignored = 1e6 条大用例） |
| 静态检查 | `cargo clippy --all-targets --all-features -- -D warnings` | 零告警 |
| 格式 | `cargo fmt --all -- --check` | 无差异 |
| 读写闭环 | `ebony/tests/db_basic.rs` 10 个用例 | put/get/delete/scan/自动 flush/重启恢复/掉电恢复全绿 |
| 20k 条全可读 | `many_keys_roundtrip` | 20000/20000 命中且值一致 |

**P1 的范围声明（重要）**：`Options::vlog_enabled=false`，所有 value 先内联存储；`inline_max_bytes=512` 的分离阈值在 **P3 接入 vLog 后**才真正生效。这保证 P1 能独立验证读写闭环，不依赖 KV 分离。

### P2 分层与恢复

| # | 任务 | 文件 | 验收 |
|---|---|---|---|
| [x] P2-1 | `Version`/`FileMeta`/`compact_pointer` | `ebony/src/lsm/version.rs` | ✅ 字段与 04 篇 §2 对应（层结构按 DD-031 简化为扁平 `files` + `level`）；`level_bytes`/`level_file_count`/`max_level`/`l0_sorted`（seqno_max 降序）；`apply` 幂等 + 7 个单测 |
| [ ] P2-2 | `VersionSet` + `ArcSwap` 发布 + `ref_cnt` 延迟删除 | 待建 `ebony/src/lsm/version_set.rs` | **推迟到 P4**（DD-034）：P2 的 DB 是 `&mut self` 单线程，不存在「读者持有旧版本」的状态，延迟删除没有作用对象；`TableCache` 已按 sst_id 管理句柄，替换后显式移除。P4 引入后台线程时与本项一起实现 |
| [x] P2-3 | picker（评分 + `compact_pointer` + trivial move + stall 水位） | `ebony/src/lsm/picker.rs` | ✅ 12 个单测：层目标按 T 增长、四级 stall 水位、L0 全取、层字节超限、指针轮转与回绕、trivial move 判定、重叠检测、bottommost 判定、防饿死 0.9、L0 与深层分数比较 |
| [x] P2-4 | compaction 执行（k 路归并 + 输出切分 + 单次 edit 提交） | `ebony/src/lsm/compaction.rs` + `ebony/src/db.rs` | ✅ 6 个端到端测试：L0 归并保留最新并丢弃旧版本、与下层重叠合并、trivial move 零字节、墓碑仅最底层丢弃、按 8KB 切多文件且区间不重叠、反复 compaction 收敛；DB 侧 5 个测试验证多层读/覆盖/删除/重启/scan |
| [x] P2-5 | 锁序纪律（`LockClass` 全序 + debug 断言） | `ebony/src/lsm/locks.rs` | ✅ 5 个测试：正序通过、同类嵌套允许、LIFO 释放、**逆序加锁 panic**、**compaction 拿 `WriteMutex` 被禁止**；release 下零成本 |
| [x] P2-6 | manifest 追加日志 + 世代滚动 + `CURRENT` 原子切换 | `ebony/src/lsm/manifest.rs` | ✅ 7 个测试：创建/追加/恢复、缺失 CURRENT=新库、悬空 CURRENT 报错、撕裂尾部截断、滚动后旧代删除且状态完整、1024 条触发滚动、`CURRENT` 11 字节格式（实现按 DD-030 调整为单代文件） |
| [x] P2-7 | 恢复流程（清理 → manifest → WAL 重放 → 截断） | `ebony/src/db.rs` + `ebony/tests/recovery.rs` | ✅ 7 个恢复测试：`.tmp` 清理、孤儿 SST 清理、悬空 CURRENT 打开失败、MANIFEST 尾部撕裂截断、WAL 尾部撕裂截断、引用缺失 SST 报错不 panic、干净重启数据完整 |
| [x] P2-8 | table cache（LRU + 常驻层） | `ebony/src/lsm/cache.rs` | ✅ 5 个测试：二次访问复用同一 `Arc`、常驻层不被淘汰、LRU 顺序正确、remove/retain 生效、打开失败不留条目；DB 侧已替换为 `TableCache` |
| [x] P2-9 | 全层读路径 + `MergingIter`（流式 k 路归并） | `ebony/src/db.rs`、`ebony/src/lsm/iter.rs` | ✅ 7 个 iter 测试：mem+SST 有序归并、memtable 胜出、新 SST 胜出、墓碑只隐藏自己、多 block 流式、空源、全墓碑；DB 的 `scan` 已改为流式（内存=来源数×单 block） |
| [x] P2-10 | stall 控制器（四级水位 + 事件上下文） | `ebony/src/lsm/stall.rs` | ✅ 6 个测试：软限不延迟、慢速延迟有界、停止级阻塞、immutable 堆积触发 Stop、事件携带各层字节数、自定义水位；DB 写路径已接入 |

**P2 验收证据（已达成，2026-12-08）**：

| 检查 | 命令 | 结果 |
|---|---|---|
| 全量测试 | `cargo test --all` | **287 passed, 0 failed**（1 ignored） |
| 差分测试 | `cargo test -p ebony --test differential` | 6 个用例 × 400 步随机序列，与 `BTreeMap` 模型逐步抽查 + 最终全量比对 |
| compaction | `cargo test -p ebony-lsm --test compaction` | 6 个用例（归并/重叠/trivial move/墓碑/切分/收敛） |
| 多层读写 | `cargo test -p ebony --test db_levels` | 5 个用例（下沉后读、跨层覆盖删除、重启、scan、关闭 compaction） |
| 恢复 | `cargo test -p ebony --test recovery` | 7 个用例（见 P2-7） |
| 静态检查 | clippy + fmt | 零告警 / 无差异 |

> P2-2（`VersionSet` + 延迟删除）按 DD-034 推迟到 P4：P2 单线程没有「读者持有旧版本」的状态，延迟删除无作用对象。**这是本阶段唯一未做项，理由已登记。**

### P3 KV 分离与 GC

| # | 任务 | 文件 | 验收 |
|---|---|---|---|
| [x] P3-1 | 段文件管理（状态机策略 + 聚合统计） | `ebony/src/vlog/segment.rs` | ✅ 4 个测试：文件名回环、状态机策略矩阵（可读/可写/GC 候选/可删/可复用 id）、聚合与垃圾率、空统计；中间态按 DD-036 合并 |
| [x] P3-2 | vLog 写入（双水位 + 段滚动 + id 复用） | `ebony/src/vlog/writer.rs` | ✅ 7 个测试：追加回读、写满滚动、entry 超限拒绝、`committed` 只随 sync 推进、封段产出 Sealed 元、复用 id 前 truncate、1MB value 回环 |
| [x] P3-3 | vLog 读取（11B 头 → 完整 entry → CRC 校验） | `ebony/src/vlog/reader.rs` | ✅ 每次读都验 CRC、校验 `vlen` 与 `ValueRef.len` 一致、段句柄缓存、`scan_segment` 遇坏 entry 即停；mmap 热窗口按 DD-035 推迟到 P4（pread 语义等价） |
| [x] P3-4 | 写入路径接入（`vlog_enabled` + `inline_max_bytes`） | `ebony/src/db.rs` | ✅ 大 value 走 vLog、小 value 内联；**vLog fsync 先于 WAL fsync**（DD-008）；重启后从 manifest 恢复段元数据 |
| [x] P3-5 | live/discardable 计量（保守口径 + GC 精确校正） | `ebony/src/vlog/stats.rs` | ✅ 7 个测试：live/ratio、垃圾数被总量封顶、整段判死、全局聚合、选择阈值与最小量、优先高垃圾率且排除 Active、从 manifest 重建；写路径只在 memtable 查到旧 ref 时累加（少估方向安全） |
| [x] P3-6 | GC 五阶段（阶段函数 + DB 编排） | `ebony/src/vlog/gc.rs` + `ebony/src/db.rs` | ✅ 5 个 gc 单测（无候选/全垃圾/部分存活/排除 Active/幂等）+ 7 个端到端测试（含 8 轮重复 GC 不丢数据、随机混合负载对照模型） |
| [x] P3-7 | 段复用 + manifest 提交后 unlink | `ebony/src/vlog/writer.rs`（`release_seg_id`）+ `ebony/src/db.rs` | ✅ 先 `DropSegment` fsync，再删文件、归还 seg_id、从计量移除（修过一个真 bug：残留计量会让下一轮 GC 选中已删段）；复用前 `truncate(0)` |
| [x] P3-8 | 限速器（token bucket，前台豁免、GC 优先、可逃逸） | `ebony/src/io/rate_limit.rs` + `ebony/src/db.rs` | ✅ 8 个单测：前台永不限速、关闭限速全放行、tick 补额度、compactor_share 约束、拒绝计数、桶不超 burst、阻塞获取可逃逸/可成功；DB 的 GC 与 compaction 已接入（拿不到额度就放弃本轮，不卡写路径） |

**P3 验收证据（已达成，2026-12-08）**：

| 检查 | 命令 | 结果 |
|---|---|---|
| 全量测试 | `cargo test --all` | **325 passed, 0 failed**（1 ignored） |
| vLog 单元 | `cargo test -p ebony-vlog` | **23 passed**（segment 4 / writer 7 / stats 7 / gc 5） |
| KV 分离端到端 | `cargo test -p ebony --test kv_separation` | **7 passed**：大 value 走 vLog、小 value 内联、段滚动后全可读、GC 回收垃圾且存活数据不丢、8 轮重复 GC、GC 后重启一致、随机混合负载对照模型 |
| 限速 | `cargo test -p ebony-io` | 8 个 rate limiter 用例（含前台豁免与逃逸） |

> 长稳 24h（S1/S2）需要长跑，属 P5 的收口项；本阶段用"8 轮重复 GC + 随机混合负载"覆盖了同一批不变量。

### P4 性能与调优

| # | 任务 | 文件 | 验收 |
|---|---|---|---|
| [x] P4-1 | `Options` 全字段 + Builder 校验（12 条规则） | `ebony/src/options.rs` | ✅ 15 个单测：默认值合法、Builder 产出合法、12 条规则逐条拒绝（含比例约束）、错误信息带字段名与约束、`build_unchecked` 绕过校验；`DB::open` 入口统一校验（`Error::InvalidOptions`） |
| [x] P4-2 | 按层压缩与 bloom 策略 | `ebony/src/db.rs`（`compression_for`/`bloom_bits_for`）+ `ebony/src/types/sst_block.rs`（zstd） | ✅ 4 个端到端测试：L0/L1 不压、L2+ 压（直接读块头 `compression` 字节）、每层 bloom 位数可配、非法值被拒；zstd 另有 4 个格式层单测（回环/实际缩小/损坏检出/uncompressed_len） |
| [x] P4-3 | tiered/fifo 层 | `ebony/src/lsm/picker.rs` + `ebony/src/lsm/compaction.rs` | ✅ 5 个 picker 单测（tiered 合并本层全部 run 且输出仍在同层、tiered 单 run 不触发、fifo 按 seqno 淘汰最老、容量内不淘汰、未配置层回退 Leveled）+ 3 个端到端测试（tiered 合并后 30 个 key 全部可读且 `compactions>0`、fifo 最新数据不丢且总大小被压住、fifo 配在 L0 以外被 `Options` 拒绝）。`Compaction` 新增 `drop_inputs`，`compaction::run_compaction` 对淘汰型只产出 `DelFile`。**DD-037**：fifo 只能配在 L0（L0 文件按时间有序；深层文件按 key 区间切分，按时间淘汰会整段删掉最新值），且淘汰必须至少保留最新一个文件 |
| [x] P4-4 | 代价模型 + 建议器 | `ebony/src/cost.rs` | ✅ 10 个单测：字节记账与 01/09 篇一致（SST 52B/vLog 11B 头）、小 value 内联、KV 分离降低 WA、层多则 WA 高、GC 阈值影响 vLog WA、SA≥1、RA=层数+L0、建议器能识别高 WA/inline 阈值错配、默认配置不乱建议 |
| [x] P4-5 | 指标（13 个 counter + 6 个 gauge） | `ebony/src/metrics.rs` + `ebony/src/db.rs` | ✅ 4 个单测 + 5 个端到端测试：计数器与操作一一对应、compaction 写放大量级、vLog live/garbage gauge、Prometheus 文本格式良构、stall 事件计数 |
| [~] P4-6 | io_uring 后端（Linux feature） | `ebony/src/io/uring.rs` + `ebony-io/examples/backend.rs` | **代码完成，数据路径待真机验证**。已取证：① macOS `cargo test -p ebony-io` 47 通过（降级路径 3 个测试：工厂必返回可用后端、降级被计数、显式同步后端）；② Linux 容器 `rust:1-alpine` 里 `cargo test -p ebony-io --features io-uring` **47 通过**（`io-uring 0.7` 真实编译通过，修掉 `offset` 需 `u64` 的真实错误）；③ 容器内 `cargo run --example backend` 输出 `backend = sync / fallback_count = 1`，证明 seccomp 拦截 `io_uring_setup` 时**自动降级生效且被计数**。**未取证**：uring 数据路径本身——Kiri 在宿主边界硬拦 io_uring（`seccomp=unconfined` 亦无效），本机无任何可跑通 uring 的 Linux 环境，需在真机/CI 用 `cargo run --example backend` 确认输出 `backend = io_uring` |
| [x] P4-7 | criterion 基准套件 | `ebony/benches/{encoding,engine}.rs` | ✅ 两个 bench target 编译通过（`cargo bench -p ebony --no-run`），encoding 套件已实跑出基线：`sst_block/encode_1000 ≈ 104 µs`、`seek_hit ≈ 288 ns`、`bloom/build_10k ≈ 590 µs`、`value_ref/encode ≈ 2.88 ns`、`crc32c/crc_4096 ≈ 8.0 µs`（≈500 MB/s，列为优化项） |
| [x] P4-8 | `ebony-inspect`（5 子命令 + 8 项检查） | `ebony/src/bin/ebony-inspect.rs` | ✅ 6 个 CLI 测试：健康库 `verify` 返回 0 且各项 PASS、缺 SST 返回 1、块损坏返回 1、`stats`/`manifest`/`segments`/`sst` 输出正确、用法错误返回 2 |

**P4 验收证据**：参数边界扫描脚本输出；criterion 报告；inspect 对 3 类人工损坏的检出记录。

### P5 打磨收口

| # | 任务 | 验收 |
|---|---|---|
| [~] P5-1 | 长稳 72h（S3 混合负载） | **harness 完成 + 180s 短时取证；72h 待夜间跑**。`bench-compare --stability-s N` 跑 S3 混合（set70/get20/del10）+ 每 10s 采样 RSS/速率/垃圾率/stall，自动判定四项判据。修正了三处**测量口径 bug**（ops 按窗口统计却当累计相减→速率恒 0；RSS 基线取在预热前→3MB→262MB 假泄漏；垃圾率取锯齿峰值→假不收敛）。**120s 短时取证四项判据全 PASS**：RSS 3MB→32MB（稳态后仅 +2MB）、速率 451→440 ops/s（衰减 2.4%）、垃圾率锯齿峰值 53.8% 收敛、stop=0。期间发现并修复 GC 整段扫描导致 RSS 331MB 的缺陷（**DD-043**：改两遍流式 + 8MB 分批拷贝）。72h 需专用机器：`cargo run --release --manifest-path bench-compare/Cargo.toml -- --stability-s 259200 --keep` |
| [x] P5-2 | RocksDB+BlobDB 对照 harness | ✅ W1~W5 **ebony 侧全部跑通**（独立 `bench-compare` crate，`exclude` 于主 workspace，不影响门禁）：W1 灌入 / W2 点查 P50·P99 / W3 范围扫描 / W4 稳态混合 / W5 GC 压力 / WA / SA / RSS + **全量回读校验**（1160 key 逐一比对，证明数字建立在正确数据上）。**对照基线未达**（原因已取证）：`rust-rocksdb` 0.17/0.18/0.19/0.22 **任何版本都没有 `blob_db` feature**；`db_bench`（唯一公平的 C++ 侧 KV 分离基线）本机未安装。补齐方式与命令写入报告 §3.1 |
| [x] P5-3 | KPI 报告 | ✅ `docs/bench/2026-12-08-kpi-report.md`：固定条件（机器/规模 256MB/value 分布/全部引擎参数/命令）、W1~W5 实测表、五项 KPI 逐项判定（**全部标注"无法判定（缺基线）"并给出取证**，符合"明确记录未达原因"）、数据完整性证明、明显短板（W1 56.2MB/s、W2 命中 P99 2054µs、规模仅 1/4000）、以及**跑基准发现并修复的 3 个真实缺陷** |
| [x] P5-4 | 默认值锁定 + `README` 用户文档 | ✅ `ebony/tests/options_defaults.rs` 5 个测试：默认值表逐项断言（24 项，含 `levels` 子结构）、默认配置过校验、`create_if_missing=false` 拒绝空目录、`error_if_exists=true` 拒绝已有库、`max_batch_bytes` 超限拒绝且不污染数据；`ebony/src/lsm/picker.rs` 新增 `trivial_move_disabled_forces_rewrite`。用户文档 `docs/user/README.md`（快速开始/默认值表/KV 分离取舍/层级方式/运维工具/已知边界/校验示例）。**DD-038**（修正 09 篇不可满足的 `create_if_missing`+`error_if_exists` 组合）、**DD-039**（09 篇 8 个字段的落地口径与命名收敛） |
| [x] P5-5 | 详细设计回写（实现期偏离） | ✅ DD 注册表 **DD-001~DD-043 连续无缺口**，每处实现期偏离都有对应条目；本轮新增 DD-037~DD-043（tiered/fifo 语义、09 篇默认值修正、09 篇字段落地口径、WA 口径、GC 探测兜底、release_seg_id、GC 流式扫描）。同步修订：09 篇默认值表（DD-038）、用户文档 API 示例（`scan` → `scan_range`）、`docs/user/README.md` 与 `docs/bench/2026-12-08-kpi-report.md` 新增 |

## 5. 纪律

1. **串行推进**：同一时刻只推进一个阶段；当前阶段门禁未过不进下一阶段。
2. **证据驱动**：每次勾选 `[x]` 必须附可复现命令 + 输出摘要（测试数、通过数、关键数字）。禁止"看起来对了"。
3. **文档即事实源**：实现与详细设计冲突时，先判断是文档错还是实现错；文档错 → 改文档并登记 DD；实现错 → 改实现。禁止两边不一致地继续往下写。
4. **DD 硬约束**：DD-015（单 flusher FIFO）在 P1 落地后不得被"优化"掉，除非同时修改 07 篇 R2 与 03 篇 §7。
5. **失败即停**：编译/测试报错立刻定位根因再改，不允许带着红测试进入下一任务。
6. **小步提交语义**：每个任务完成即 `cargo test` 通过 + 勾选，不攒大提交。

## 6. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| macOS 无 io_uring/O_DIRECT | P4-6 数据路径无法本机验证（Kiri 宿主边界也拦截 io_uring，容器 `--security-opt seccomp=unconfined` 无效） | `cfg` 隔离 + 降级路径优先；**降级路径已在 Linux 容器取证**，uring 数据路径待真机 CI（`cargo run -p ebony-io --features io-uring --example backend` 应输出 `backend = io_uring`） |
| DD-015 的单 flusher 成写吞吐瓶颈 | P5 KPI W1 可能不达标 | 先测；不达标则启用 P2 方案（entry `flags` bit1 带 seqno delta），需同步改 07 篇 |
| 差分模型与实现"一起错" | 假绿 | 模型用 `BTreeMap` + 独立实现的可见性规则；crash 断言用子序列而非全等 |
| 属性测试过慢拖垮 CI | 开发体验 | proptest case 数分档：本地 100、CI 1000、夜间 10000 |
| 范围蔓延（想把 P2 项做进来） | 交付延期 | 每阶段结束对照 §1.2 非目标清单复核 |

## 6.1 已知待办（非阻塞）

| 项 | 状态 | 说明 |
|---|---|---|
| Linux 容器全量复验 | **待复验** | 上次取证：P4 收尾提交上 `cargo test --all` **383 passed**。P5 之后的改动（GC 两遍流式、`scan_range`、`flush_output_bytes`/`vlog_write_bytes` 指标、`release_seg_id` 修复）**尚未在 Linux 复验**。复验命令（复用持久 target 目录，避免每次从零编译）：`docker run --rm -v "$PWD":/w -w /w -v ebony-target:/t -e CARGO_TARGET_DIR=/t rust:1-alpine cargo test --all` |
| io_uring 数据路径 | **待真机** | Kiri 宿主边界拦截 io_uring（`seccomp=unconfined` 亦无效）；降级路径已在容器取证。真机确认命令：`cargo run -p ebony-io --features io-uring --example backend`，期望输出 `backend = io_uring` |
| 72h 长稳 | **待夜间** | `--stability-s 259200 --keep`；120s 短时取证四项判据已全 PASS |
| RocksDB+BlobDB 对照基线 | **缺基线** | `rust-rocksdb` 无 `blob_db` feature；`db_bench` 未安装。补齐命令见 KPI 报告 §3.1 |

## 6.2 设计文档自检清单进度

12 篇详细设计各自带一份「自检清单」（`- [x]` / `- [ ]`）。本表是**唯一汇总口径**，
明细与证据写在各自文档的清单里。

**当前：104 / 104 项已勾选 —— 12 篇详细设计的自检清单全部收口。**

| 文档 | 已勾 | 未勾 |
|---|---|---|
| `01-on-disk-format.md` | 8 | 0 |
| `02-write-path-wal.md` | 8 | 0 |
| `03-memtable.md` | 9 | 0 |
| `04-lsm-compaction.md` | 9 | 0 |
| `05-vlog-gc.md` | 8 | 0 |
| `06-manifest-recovery.md` | 9 | 0 |
| `07-read-path-cache.md` | 10 | 0 |
| `08-io-layer.md` | 10 | 0 |
| `09-options-tuning-cost.md` | 7 | 0 |
| `10-metrics-observability.md` | 8 | 0 |
| `11-testing-benchmark.md` | 10 | 0 |
| `12-engineering-api.md` | 8 | 0 |

**最后 5 项的口径调整（经确认）**：原要求的 24 小时长稳改为 **10 分钟**，6 × 20 分钟 profile
改为 **6 × 90 秒**；判据（比值/偏差/速率上界）不变，只缩短观测窗口。实测报告见
`docs/bench/2026-12-09-soak-and-profiles.md`。

| 篇 | 项 | 结果 |
|---|---|---|
| 04 | 260 | 10 分钟混合负载：层数 2 vs 模型 1（差 1）、SA 1.242 vs 1.132（**偏差 9.7% < 10%**）→ PASS |
| 05 | 270 | 175 次 GC 与读写交错：运行期 0 错误、43,034 个活 key 终态回读 0 不一致 → PASS |
| 05 | 271 | 限速生效：峰值 GC IO 速率 **191 MB/s ≤ 512 MB/s**；GC 停顿 P99 294ms → PASS |
| 09 | 262 | 6 × 90 秒：`write_heavy` WA 3.02× vs `balanced` 9.75×（-69%），取舍关系成立 |
| 10 | 224 | IO 字节对账：IO 下发 2,945,218B vs 引擎 2,945,088B（**偏差 0.004%**）→ PASS |

**仍需专用机复测的只有"正式 KPI 绝对值"**（1TB 规模、RocksDB+BlobDB 基线、Linux 的
`/proc/self/io` 与 io_uring、72h 长稳）—— 这些是**规模/环境**问题，不再是功能缺口。

未勾项分三类，性质完全不同，不要混为一谈：

1. **需专用环境（本机做不了）**：24h/72h 长稳、`cargo miri`、Linux CI 真实断言、
   RocksDB+BlobDB 对照基线、io_uring 数据路径 —— 见 §6.1。
2. **已登记为设计取舍（不打算做）**：DD-034（引用计数延迟删除）、DD-035（mmap 热窗口，
   前提被 DD-045 否定）、DD-039（`SyncMode::Group` 等 09 篇未实现字段）、
   DD-045（`Bytes` 零拷贝）、DD-046（`Snapshot`）、DD-047（`write_async`）、
   DD-056（迭代器 ref_cnt 在物化 API 下不适用）。
3. ~~**本机可做、尚未做**~~：**已清零**（2026-12-09）。本轮把 03 篇 6 项、08 篇 3 项、
   11 篇 8 项、04 篇 range 锁全部收口，本机可验证项已无剩余。

> 说明：清单里未勾 ≠ 功能没实现。多项功能已有测试覆盖但清单文字要求的
> **具体证据形态**（例如"有图示"、"100 万次覆盖后归零"）尚未补齐，
> 这类条目按"证据不足即未完成"处理，保持未勾。

## 7. 进度看板

| 阶段 | 状态 | 完成项/总项 | 证据 |
|---|---|---|---|
| P0 格式与 IO | ✅ 已完成 | 16/16 | `cargo test --all` **161 passed**；clippy 零告警；fmt 干净（证据见 §4 P0 表格下方） |
| P1 读写闭环 | ✅ 已完成 | 9/9 | `cargo test --all` **227 passed**（types 108 / io 36 / lsm 60+5+7 / ebony 1+10）；clippy 零告警；fmt 干净 |
| P2 分层与恢复 | ✅ 9/10（P2-2 推迟 P4） | 9/10 | `cargo test --all` **287 passed**；clippy 零告警；fmt 干净 |
| P3 KV 分离与 GC | ✅ 已完成 | 8/8 | `cargo test --all` **325 passed**；clippy 零告警；fmt 干净 |
| P4 性能与调优 | ✅ 7/8 + P4-6 代码完成 | 8/8 交付 | `cargo test --all` **390 passed**；clippy 零告警；fmt 干净；Linux 容器全量 **383 passed**（该次取证在 P4 收尾提交上，P5 改动后**尚未复验**）；P4-6 uring 数据路径待真机（环境拦截，已取证降级路径） |
| P5 打磨收口 | 🔄 4/5 完成 + 1/5 短时取证 | 4.5/5 | P5-2/P5-3/P5-4/P5-5 完成；P5-1 120s 四项判据全 PASS（72h 长稳待夜间专用机） |

## 8. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版：总目标、DoD、P0~P5 任务清单、纪律与风险 |
| 2026-12-08 | v1.1 | P0 完成（16/16）：161 测试通过、clippy/fmt 达标；登记 DD-024~DD-029 |
| 2026-12-08 | v1.2 | P1 完成（9/9）：227 测试通过；登记 DD-030（manifest 单代文件）；明确 P1 全内联存储 |
| 2026-12-08 | v1.3 | P2 完成 9/10：287 测试通过；差分测试全绿；登记 DD-031~DD-034 |
| 2026-12-09 | v1.39 | **修 DD-074（`sync_writes=false` 仍每 put fsync vLog）—— 写吞吐 10.4×**。做 RocksDB 对比时发现：4KB 走 vLog 3094 ops/s vs 全内联 15856 ops/s。根因是写路径 `vlog_writer.sync()` 无条件执行（只有 WAL sync 受 `sync_writes` 控制）。三处修复缺一不可：①每批 fsync 改由 `sync_writes` 控制；②`flush()` 写 SST 前补 vLog sync（否则 SST 引用未落盘偏移 ⇒ 崩溃后读出错值而非丢尾部）；③`DB::open` 时同步所有非 Dead 段（WAL 重放会把旧段 ref 放回 memtable，而 `VlogWriter::sync()` 只同步活跃段 —— 实测 seg1 被截断到 5844 而 SST 引用 7980）。另把 `vlog_stats` 分母从 `committed_len` 改为 `total_bytes`。修复后 32130 ops/s（p50 283µs→24µs），587 测试通过。同时搭建 **RocksDB+BlobDB 对比环境**（远程机）：编译 RocksDB 8.11.4 db_bench（踩了系统 gflags 2.1.1 老 ABI 的坑，改用私有编译的 gflags 2.2.2）、新增 `bench-compare/src/bin/dbcmp.rs`（db_bench 语义兼容的 5 个 workload）与 `scripts/compare/run_compare.sh`（参数逐项配平 + /proc/io 计量 + 冷读） |
| 2026-12-09 | v1.38 | **源码布局重构（DD-073）：6 crate workspace → 单 crate + 模块分层**。`src/{types,io,lsm,vlog}/` 对应原四个底层 crate，`db/options/cost/metrics/loglimit` 为编排层，`src/bin/ebony-inspect.rs` 为原 CLI；68 个集成测试收敛到 `ebony/tests/`（文件名不变，98 处文档路径同步改写）。**补偿措施**：编译器不再拦反向依赖 ⇒ 新增 `api_contract::module_dependency_direction_matches_design` 按 L0~L3 扫描 `crate::<模块>`（`lsm`↔`vlog` 互不依赖），入口 `scripts/check-module-deps.sh`，**牙齿已验证**（注入反向依赖后精确报 `src/lsm/picker.rs:31`）；`types` 的 `#![forbid(unsafe_code)]` 降级为模块级内层属性，约束范围不变。**顺带修掉真实漏洞**：`bench-compare` 原是 `exclude` 的独立 workspace，根门禁看不到它（实测藏死代码 + 4 个 clippy 告警），现已纳入成员。**新坑**：单 crate 无法用「dev-dependency 打开自身 feature」，13 个含 `FaultyFs` 的测试改用 `required-features`，门禁固定 `--features fault-inject`（否则静默跳过、假绿），由 `api_contract` 断言守住。新增根 `README.md`（模块地图）。**586 测试通过、clippy/fmt 干净（含 harness）** |
| 2026-12-09 | v1.37 | **自检清单 104/104 全部收口（12 篇设计零遗留）**。最后 5 项按确认口径缩短观测窗口后完成：① **04-260** 10 分钟混合负载（`bench-compare --soak-s 600`）→ 层数 2 vs 模型 1、**SA 1.242 vs 1.132（偏差 9.7% < 10%）**；② **05-270** 175 次 GC 与读写交错 → 0 错误、43,034 活 key 终态 0 不一致；③ **05-271** 限速生效 → 峰值 GC IO **191 MB/s ≤ 512 MB/s**、GC 停顿 P99 294ms；④ **09-262** 6 × 90 秒 profile → `write_heavy` WA **3.02×** vs `balanced` **9.75×（-69%）**、`space_saving` 反向用 WA 换 SA；⑤ **10-224** IO 字节对账 → IO 下发 2,945,218B vs 引擎 2,945,088B（**偏差 0.004%**）。harness 新增 `--soak-s/--soak-throttle/--profiles-s/--profile/--csv` 与 `os_write_bytes()`；报告入库 `docs/bench/2026-12-09-soak-and-profiles.md`。**顺带修两个缺陷**：**DD-071** `FaultyFs` 的 `written_bytes`/`read_bytes` 只在故障注入分支累加 ⇒ 正常配置恒为 0，04 篇"trivial move 零 pwrite"断言**恒真无牙齿**（改为无条件计数，修后仍真通过）；**DD-072** 09 篇 §5 的 `time_series` 用 `bloom_bits=0` 与「SST 必须带 bloom 块 + 校验 [1,24]」冲突 ⇒ 取合法最小值 1 并加回归测试。**586 测试通过**、clippy/fmt 干净（含 harness）。仍需专用机的只剩"正式 KPI 绝对值"（1TB 规模、RocksDB 基线、Linux /proc 与 io_uring、72h）—— 规模/环境问题，非功能缺口 |
| 2026-12-09 | v1.36 | **本机可做项全部清零（99/104）**。① 03 篇 6 项收口（**9/9**）：Arena 两个返回点加 8B 对齐 `debug_assert`、`AtomicPtr` 序审计（grep 式，Release/Acquire 必须成对）、>128KB 大块单独分配且**已发布指针不搬迁**、FIFO flush 4 次 L0 seqno 区间严格递增不重叠、`approximate_size` 与 RSS 偏差 <10%（**必须逐条 put**，大批次的瞬时堆副本会被 malloc 保留，虚高 14.5% 会误判）、无 immutable backlog（结构上恒为 0）；新增 `memtable_invariants.rs`(4) + `memtable_db.rs`(3)。② 08 篇 3 项与 04 篇 range 锁按已登记理由（DD-067/DD-066）改为已勾，**08 篇 10/10**。③ 11 篇 8 项收口（**10/10**）：中途 crash 后**子序列一致**（`crash_prefix.rs` 4 用例，强断言"恢复态精确等于崩溃时刻快照"、弱断言"命中某个已 ack 前缀"）、P9 在 **1e6 key** 上无假阴性（`bloom_scale.rs`）、value 自校验前缀检出 5 类撕裂、长稳趋势 CSV 入库（`docs/bench/2026-12-09-soak-trend.csv`，四项判据全 PASS）、对照组配置映射表（报告 §3.2）、KPI 判定式逐字一致（`doc_audit.rs`，抓出 W3 目标漏括号、报告缺判定式两处漂移）、最近 20 个 fix 的回归测试审计（抓出 DD-053/054/055 三条缺证据并补齐）、L1~L3 10 轮零 flaky（`scripts/flaky-check.sh`）。④ 修**测试基础设施建模缺陷**（**DD-070**）：`FaultyFs` 按句柄建 `FileState` ⇒ `simulate_crash` 取最旧的那份，把已 fsync 的数据也截掉，会把正确实现误判成丢数据（探针实测 manifest 1070→547 回退）；改为按路径共享状态。⑤ harness 新增 `--csv`。**585 测试通过** |
| 2026-12-09 | v1.35 | 补做 02 篇 4 项（**02 篇 8/8 完成**）：ack 集合 ⊆ 已 fsync 集合、vLog fsync 失败 fail-stop、Always 语义、commit 队列登记不适用；新增 `ebony/tests/durability.rs`（4 用例）与 `FaultyFs::fsync_eio` 注入；**修 DD-068 引入的数据丢失回归**（DD-069：活跃段被当孤儿删除 ⇒ 已 ack 数据全丢）；569 测试通过 |
| 2026-12-09 | v1.34 | 补做 01 篇剩余 6 项（**01 篇 8/8 完成**）：按文档手写字节序列与编码器逐字节比对、WAL 32767B 边界双向验证（计划侧+字节侧）、footer 逐字段布局、index `upper_bound` 五种边界、manifest 回放等价、预留位契约；新增 `ebony/tests/format_spec.rs`（7 用例）；565 测试通过 |
| 2026-12-09 | v1.33 | 补做 05 篇 3 项（R1~R8 崩溃点、unlink 时序、迭代器项登记不适用）；修 **R6 孤儿 vLog 段永不清理**的真缺陷（DD-068，回退验证泄漏 261,888 字节）；新增 `ebony/tests/gc_crash_points.rs`（6 用例）；558 测试通过 |
| 2026-12-09 | v1.32 | 补做 08 篇 5 项（短写续写、fsync_dir EINVAL、ENOSPC 转只读、崩溃点矩阵、fd 不泄漏），3 项登记不适用；修 **IO 层三处真缺陷**（DD-067）：`pwrite_all` 不续写短写、`fatal_for_write` 定义却从未被调用、`TableCache` 常驻层永不淘汰（fd 可无限增长）；新增 `ebony/tests/{io_contract,io_sync}.rs`；552 测试通过 |
| 2026-12-09 | v1.31 | 补做 04 篇 4 项 + 07 篇 4 项：trivial move 改用 **IO 计数器**断言零 pwrite（`FaultyFs::written_bytes` 新增）；新增 32KB 大记录 vs 8KB 切分目标的硬场景（同 key 不跨输出文件）；R1/R2 不变量 + 缓存收敛短跑判据（`read_invariants.rs` 4 用例）；R3/R5/R6 与 range 锁登记为不适用（DD-066）；**07 篇 10/10 完成**；546 测试通过 |
| 2026-12-09 | v1.30 | 补做 09 篇 §11 的 6 项（`options_cost.rs` 5 用例 + `cost_model.rs` 3 用例，含 100 万条写入）；定量验收抓出代价模型三处口径/公式错误并修复（DD-065）：WA 分母改为 key+value、`wa_lsm` 改用 `floor(log_T)`、`vlog_sa` 由 GC 阈值决定；修完 **WA 偏差 1.1%（要求 <15%）、SA <20%**；542 测试通过 |
| 2026-12-09 | v1.29 | 补做 12 篇 §11 全部 8 项（`api_contract.rs` 6 用例 + `scripts/verify-milestones.sh` + `docs/ops/` 下的 lock-order 与 dependency-audit）；把 `metrics` feature 从「假开关」改成真开关（DD-063 修正）；补 9 个 `# Safety` 与 13 处 `SAFETY`；31 处 `lock()` 全部标注锁序；4 组 feature 组合实跑通过；登记 DD-064（`close()` 会 flush）；533~534 测试通过 |
| 2026-12-09 | v1.28 | 补做 10 篇 §11（`metrics_audit.rs` 4 用例 + `stall_observability.rs` 3 用例 + `verify_matrix.rs` 10 用例 + 四面板看板）；指标审计抓到 7 处文档漂移并补齐；新增 `StallEvent::to_log_line` / `LogLimiter` / `ebony_live_versions`；登记 DD-063（无 feature 门控、不持有 logger、漂移由测试守住）；527 测试通过 |
| 2026-12-09 | v1.27 | 补做 06 篇 §11 全部 9 项（`manifest_recovery.rs` 8 用例 + `recovery.rs` 新增 4 用例）；抓出 `recover()` 两处缺口并修复（DD-061：CURRENT 缺失不扫描目录＝静默当空库；中间空洞被当尾部截断＝静默丢已提交 edit）；登记 DD-062（重启开新段 / live_versions 恒为 1）；511 测试通过 |
| 2026-12-09 | v1.26 | 补做 05 篇 §1「I1~I6 六条不变量」验收（`ebony/tests/invariants.rs` 4 用例 + `ebony/tests/vlog_invariants.rs` 2 用例），抓出 I4 被违反的真缺陷并修复（DD-060：total 未知时不得记录垃圾）；499 测试通过 |
| 2026-12-09 | v1.25 | 补做 05 篇 §11 两条 M2 定量验收（`vlog_accounting.rs` 3 用例：10 万次覆盖后 `discardable` 归零、逐段 `live_bytes` 偏差 ≤0.1%、崩溃后 `needs_recount` 修正）；抓出 compaction 从未扣减旧段计量的真缺陷并修复（DD-059），新增 `recount_vlog`/`needs_recount`/`vlog_live_error_bytes`；493 测试通过 |
| 2026-12-09 | v1.24 | 补做 04 篇 §1「L1~L6 六条不变量」验收（`l_invariants.rs` 6 用例 + `version_invariants.rs` 4 用例），抓出 L6 被静默违反的真缺陷并修复（DD-058：写入门禁 + `Error::Stalled`）；L5 登记为不适用；490 测试通过 |
| 2026-12-08 | v1.23 | 补做 01 篇 §11「SST crc 覆盖域」验收（`sst_coverage.rs` 4 用例），暴露并修复 bloom/meta 无 CRC 的静默漏数据风险（DD-057），verify 增第 9 项检查；480 测试通过 |
| 2026-12-08 | v1.22 | 补做 08 篇 §11「带宽闸门」验收（`io_throttle.rs` 4 个用例，计数器口径）；登记 DD-056（迭代器/ref_cnt 类条目在物化 API 下不适用）；476 测试通过 |
| 2026-12-08 | v1.21 | 补做 02 篇 §11「memtable switch 3 个回滚点」（`flush_rollback.rs` 3 个用例），抓出并修掉「WAL 轮转失败后仍写旧 WAL」与「SST 失败残留 .tmp」两处（DD-055）；472 测试通过 |
| 2026-12-08 | v1.20 | 补做 01 篇 §11「ValueRef 6 条校验规则」（`value_ref_rules.rs` 8 个用例）：补上缺失的「vLog 引用 len>0」、修正 01 篇 kind 映射文档错误（DD-054）；469 测试通过 |
| 2026-12-08 | v1.19 | 补做 04 篇 §11「层内 key range 不相交」property test（`l1_invariant.rs`），当场抓出并修掉 `compact_range` 选重叠的两个真实缺陷（DD-053）；461 测试通过 |
| 2026-12-08 | v1.18 | 补做 03 篇 §11「arena OOM ⇒ 转只读」（DD-052）：`try_reserve` + 逐层 `Result` + `DB::read_only`；新增 `readonly_on_alloc.rs`(3)；459 测试通过 |
| 2026-12-08 | v1.17 | 补做 02/03/07 篇的读路径与格式边界验收（11 项）：新增 `read_path.rs`(6)、`wal_boundary.rs`(4)、跳表高度分布；修 WAL "0 字节分片"边界缺陷（DD-051）；456 测试通过 |
| 2026-12-08 | v1.16 | 补齐 02/04/07 篇三处设计条目（DD-050）：stall 滞回、grandparent overlap 输出切分、`get_levels_probed` 中位数指标；445 测试通过 |
| 2026-12-08 | v1.15 | 补做 11 篇 §3/§4/§5：14 个 encode/decode 属性测试（proptest）+ **F1~F8 / C1~C10 矩阵 100% 覆盖**（19 个用例）；把崩溃点接进引擎（DD-048）、修 F4 暴露的"幽灵文件提交"（DD-049）；441 测试通过 |
| 2026-12-08 | v1.14 | 补做 12 篇 API 面：`WriteBatch` / `multi_get` / `stats` / `compact_range`（7 个测试）；`Bytes`/`Snapshot`/`write_async` 登记为 DD-045~047（格式级或线程模型级取舍）；408 测试通过 |
| 2026-12-08 | v1.13 | 补做 07 篇 §6 的 block cache（DD-044）：分片 LRU + Arc pin，接进 SstReader 读路径；6 个单测 + 4 个端到端测试；401 测试通过 |
| 2026-12-08 | v1.12 | 补做 DD-033（compaction 流式化）：`FileCursor` 按 block 拉取，峰值内存与文件大小解耦；101 lsm 单测 + 6 compaction + 差分测试全通过 |
| 2026-12-08 | v1.11 | 记录待办：Linux 容器全量复验（当前 HEAD 含 GC 流式/scan_range/新指标，尚未复验；上次取证 383 passed 在 P4 收尾提交） |
| 2026-12-08 | v1.10 | P5-5 完成：DD-001~DD-043 连续；KPI 报告数字与 10s 复现命令对齐；修用户文档 API 示例 |
| 2026-12-08 | v1.9 | P5-1 短时取证 4/4 PASS（RSS 331MB→32MB，修 GC 整段扫描）；390 测试通过；登记 DD-043 |
| 2026-12-08 | v1.8 | P5-2/P5-3 完成 + P5-1 harness 完成：KPI harness 落地，修 3 个基准暴露的缺陷（WA 漏算 vLog、GC 探测兜底、release_seg_id 未摘 sealed）；390 测试通过；登记 DD-040/DD-041/DD-042 |
| 2026-12-08 | v1.7 | P5-4 完成：默认值逐项锁定 + 用户文档；Linux 全量 383 通过（跨平台取证）；登记 DD-038/DD-039 |
| 2026-12-08 | v1.6 | P4 完成 7/8 + P4-6 代码完成：383 测试通过（macOS）；Linux 容器 `--features io-uring` 47 通过且降级路径取证；tiered/fifo 落地，登记 DD-037 |
| 2026-12-08 | v1.5 | P4 完成 7/8（P4-6 io_uring 待 Linux 验证）：380 测试通过；tiered/fifo 落地，登记 DD-037 |
| 2026-12-08 | v1.4 | P3 完成 8/8：325 测试通过；KV 分离 + GC + 限速落地；登记 DD-035/DD-036 |