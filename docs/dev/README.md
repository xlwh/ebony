# Ebony 开发文档

这份文档写给**要改引擎代码**的人：模块边界在哪、一次写从 WAL 到 SST 经过哪些阶段、
哪些不变量一旦破了会静默丢数据、提交前必须跑哪些门禁。

只想知道怎么用，看 [`../user/README.md`](../user/README.md)。设计取舍的来龙去脉在
[`../design/`](../design/)（总体设计）与 [`../design/detailed/`](../design/detailed/)
（12 篇详细设计 + DD 偏离登记）。

---

## 1. 仓库结构

```
ebony/                 引擎主体（单 crate，DD-073）
  src/                 分层模块，见 §3
  tests/               68 个集成测试二进制（不是单测）
  benches/             criterion：engine.rs（端到端）、encoding.rs（编码/CRC）
  examples/            profile_hit / profile_read / profile_vlogget … 剖析程序
  src/bin/             ebony-inspect（verify / stats / manifest / segments / sst）
capi/                  ebony.h、conformance/scenarios.json、capi_smoke.c
bindings/              go / python / java（同一份场景、同一组断言）
bench-compare/         RocksDB / Pebble 对照基线
docs/                  user / dev / design / ops / bench / plans
scripts/               门禁脚本，见 §2
```

工作区只有两个成员：`ebony` 与 `bench-compare`。**引擎是一个 crate**——早期是
5 个 crate 靠编译器强制分层，合并后改由扫描测试守（DD-073，见 §3）。

---

## 2. 门禁：提交前必须全绿

```bash
cargo test -p ebony --all-targets --features fault-inject     # 全量
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
./scripts/check-module-deps.sh        # 依赖方向（实际是 api_contract 里的一个用例）
./scripts/verify-milestones.sh        # E0~E5 分组验收，改到哪个里程碑跑哪个
./scripts/flaky-check.sh 20 1         # 20 轮 × 5 套不变量，查 flaky（CI 跑 100）
./scripts/build-capi.sh && ./scripts/test-bindings.sh   # 动了 capi/ 或绑定才需要
```

**`--features fault-inject` 不能省。** 含 `FaultyFs` / `FaultyIo` 的 13 个集成测试用
`required-features` 声明依赖它：不带这个 feature 时只有 **55** 个集成测试二进制
（带是 **68** 个），**少的 13 个零提示消失**。
`tests/api_contract.rs` 会检查 `scripts/verify-milestones.sh` 确实带了这个参数。

几个容易误读的点：

| 现象 | 真实原因 |
|---|---|
| `cargo test --all` 没丢套件 | 靠 `bench-compare` 的 feature 统一，属于偶然耦合，**不能依赖** |
| 单轮全绿就够了吗 | 不够。并发/绑定类缺陷单轮几乎必然通过（DD-090 单轮绿、`-count=3` 必炸） |
| clippy 只在 E5 跑 | E5 里带 `-D warnings`，所以 warning 也是失败 |

---

## 3. 模块地图与依赖方向

合并成单 crate 后编译器不再拦反向依赖，改为**扫描源码**：一个模块只能引用
**同层或更底层**的模块。表在 [`ebony/tests/api_contract.rs`](../../ebony/tests/api_contract.rs)
的 `layer_rank()`，与 12 篇 §1.1 一一对应。

| 层 | 模块 | 职责 |
|---|---|---|
| L0 | `types` / `simd` | 纯数据与编码（entry、ValueRef、bloom、CRC）。`simd` 是 L0 里**唯一允许 `unsafe`** 的模块（硬件 CRC，DD-077/DD-086） |
| L1 | `io` | `IoBackend` 抽象：`pread`/`pwrite`、`mmap`、`io_uring`、`FaultyFs`、限速 |
| L2 | `lsm` / `vlog` / `verify` / `lock` | SST 与版本、vLog 段与 GC、离线校验、目录锁。**`lsm` ↔ `vlog` 必须互不依赖**（GC 的编排责任在 `db`） |
| L3 | `db` / `options` / `cost` / `metrics` / `loglimit` / `backup` / `namespace` / `watch` / `lib` | 编排层：`DB` 门面、参数、代价模型、指标、备份、命名空间、变更订阅 |
| L4 | `capi` | C ABI。**不允许被下层反向依赖**，是唯一允许 `extern "C"` 与 `catch_unwind` 的模块 |

新增顶层模块要同时改三处，否则 `api_contract` 直接红：`lib.rs` 的 `pub mod`、
`layer_rank()`、12 篇 §1.1 的分层表。

---

## 4. 读路径

`DB::get` → `Core::lookup` → `lookup_inner_via`，按**新鲜度递减**逐级找：

```
memtable → imm（新→旧）→ L0（文件新→旧）→ L1 → … → Ln
```

- `imm` 是 DD-125 引入的"已冻结、待落盘"列表；它比 L0 新、比 `mem` 旧。
  回滚路径可能让它短暂出现多个元素，读路径必须按序逐个找。
- L0 走 `Version::level_idx(0)` 的**预排序索引**，先做 key 区间裁剪，再 bloom、
  再索引块定位数据块（DD-091：每次 get 重建层内文件列表曾吃掉未命中读 28%）。
- L1+ 只需一次区间查找：层内文件按 `smallest_key` 升序，层序即新鲜度，命中即返回。
- **墓碑即终点**（R4）：文件里读到 tombstone 直接返回"不存在"，不能继续往更深的层找。
- 找到 `Found { value_ref, inline }` 后由 `resolve_found` 决定形态：内联直接返回；
  vLog 引用交给 `VlogReader`（优先 `mmap`，没有则 `pread`），并剥掉 TTL 的 8B 前缀。

三个实现约束：

1. **读只持 `core` 读锁**，不做长 IO 之外的写操作；`get_into` 复用调用方缓冲，
   热路径（批量读、订阅、GC 判活）不要用会分配的 `get`。
2. **游标每批之间释放锁**（`next_batch` 返回即放），峰值内存与批大小成正比。
   快照必须**同时**冻结 `version` 与 `mem`（DD-083），只冻结版本会在中途 flush 时丢键。
3. key-only 读不碰 value 体：不读 vLog、不校验 value CRC，但 **TTL 判定照旧**
   （DD-123）。

---

## 5. 写路径

所有写都走 `DB::write_staged`，形态固定：

```rust
// ebony/src/db.rs
fn write_staged<T, F>(&self, f: F) -> Result<T, Error> {
    let _writer = self.write_mu.lock();   // L1，串行化写者
    self.relieve()?;                      // 锁外：flush / compaction
    let out = { let mut core = self.w(); f(&mut core)? };  // L3，只做短操作
    self.relieve()?;                      // 锁外：写后泄压
    Ok(out)
}
```

`write_inner`（短临界区内）的顺序**不可交换**：

1. `max_batch_bytes` 校验 → 超限直接拒绝（别让一条批把 memtable 一次撑爆）。
2. Stop 水位 → 返回 `Err(Stalled)`。**必须在落盘之前判断**，否则调用方拿到 Err
   却已经有部分数据可见。
3. 逐条决定形态：delete / 内联 / vLog；vLog 实体的 TTL 写成 `[expire][value]`。
4. **vLog 先落盘**：`flush` 缓冲 →（`sync_writes` 才）`fsync` → 段滚动了就立刻写
   manifest。WAL 里的 ref 绝不能指向未落盘的 vLog 位置（DD-008）。
5. WAL `add_batch` →（`sync_writes` 才）`sync`。**这是 ack 承诺点**。
6. 再写 memtable（可见性）。分配失败 → 记 `read_only = true` 并返回
   `Err(ReadOnly)`：WAL 里已有记录，重启会重放，继续写只会反复失败。
7. `seqno`、计数器、stall 记账。
8. 最后才 `watchers.publish`：**只有整批都成功才发事件**，失败路径不能发。

内存模式（`Options::in_memory`）没有 WAL，也就没有承诺点；`wal_enabled=false`。

### 5.1 staged flush / compaction

长 IO 一律拆成"短锁 prepare → 锁外 run → 短锁 commit"：

| 阶段 | 持锁 | 做什么 |
|---|---|---|
| `flush_prepare` | 短持写锁 | mem 非空 → `mem::replace` 冻结并 `imm.insert(0)`；否则取最旧的 `imm` 补落盘。产出 `FlushTask` |
| `flush_run` | **无锁** | 写 SST 文件、fsync |
| `flush_commit` | 短持写锁 | 应用 manifest 编辑、`SetSeqno(self.seqno)`、从 `imm` 摘除、按条件轮转 WAL |
| `flush_rollback` | 短持写锁 | **按身份**摘除，并按 `from_active` 精确放回 `mem` 或 `imm` 正确位置 |

`relieve()` 的触发条件：`imm` 非空（回滚残块优先补落盘）、或 memtable 超
`write_buffer_bytes`、或 WAL 用量到 90%；之后再看 L0 是否到 Stop 决定 compaction。

---

## 6. 锁模型

完整分层见 [`../ops/lock-order.md`](../ops/lock-order.md)。与本层最相关的三条：

- **L1 `db-write-mu` → L3 `db-core`**：写者先拿 `write_mu`，再在短临界区里拿
  `core` 写锁。顺序不能反。
- **永远不持 `db-core` 跑长 IO**（DD-125）。SST 落盘、compaction 重写、vLog GC
  的数据搬运都在锁外。
- 新增任何 `.lock()` / `.read()` / `.write()` 站点，必须在同一行上方写
  `// LOCK-ORDER: L<层> <名字>`。`api_contract` 会扫描并核对层号——这是**字面量
  契约**，批量 `sed` 顺延层号很容易写坏（我们真的把 `L10` 改成过 `L20`）。

---

## 7. 关键不变量

破一条就可能静默丢数据。每条都有"牙齿"测试，改相关代码先跑它们。

| 不变量 | 为什么 | 守它的测试 |
|---|---|---|
| `imm.len() ≤ 1`（回滚路径除外） | 多 flusher 会让 DD-015 的新鲜度模型失效 | `concurrency.rs` |
| WAL 上限 ≥ 2 × `write_buffer_bytes` | 否则 memtable 还没满，WAL 先拒绝追加（DD-085） | `wal_limit.rs` |
| flush 失败必须精确回滚可见性 | 丢了可见性 = 丢数据；放错位置 = 旧值复活 | `flush_rollback.rs` |
| manifest `seqno` 只增不下调 | 旧→新顺序落盘时下调会让重放覆盖新数据 | `sequence.rs` |
| 保留 key 前缀 `0x00` / `0x01` 不许用户写 | namespace / watch 元数据占用 | `namespace.rs` |
| v1 SST entry **没有 seqno** | 所以范围删除必须物理重写，不能用墓碑（DD-096） | `drop_range.rs` |
| 快照同时冻结 `version` + `mem` | 只冻结版本会在中途 flush 时丢键（DD-083） | `scan_cursor.rs` |
| 写失败不发订阅事件 | 否则订阅方看到"从未发生"的写 | `subscribe.rs` |
| 只读打开不改目录字节 | 只读库要和写者共存且可反复打开 | `readonly_open.rs` |
| 每次读都验 value CRC | `vlog_verify_entries > 0` 才放宽，默认关闭（DD-088） | `vlog_verify_skip.rs` |

---

## 8. 测试地图

68 个集成测试二进制，按职责分组（`tests/` 下按名字找）：

| 分组 | 代表套件 |
|---|---|
| 格式与 IO | `properties` `format_spec` `value_ref_rules` `wal_boundary` `io_contract` `io_sync` `io_throttle` `sst_roundtrip` `sst_coverage` `crc_hw` |
| 崩溃与恢复 | `crash_wal` `crash_manifest` `crash_matrix` `crash_prefix` `recovery` `manifest_recovery` `fault_matrix` `durability` |
| LSM 不变量 | `version_invariants` `l_invariants` `l1_invariant` `memtable_invariants` `flush_rollback` `bloom_scale` `invariants` |
| 读路径 | `read_path` `read_invariants` `read_index_consistency` `scan_cursor` `scan_cursor_mem` `rev_scan` `snapshot_view` `block_cache` `db_levels` |
| vLog | `kv_separation` `vlog_invariants` `vlog_accounting` `vlog_verify_skip` `gc_crash_points` |
| 能力面 | `ttl` `drop_range` `subscribe` `namespace` `backup` `level_kinds` `per_level_policy` `memory_mode` `readonly_open` `readonly_on_alloc` |
| 工程契约 | `api_contract` `api_surface` `options_defaults` `options_cost` `stall_observability` `metrics_audit` `cost_model` `dir_lock` `cli` |
| 文档一致性 | `doc_audit`（KPI 判定式逐字一致、最近 40 条 DD 都有可解析的回归测试、长稳 CSV 存在） |
| 并发 | `concurrency`（含慢 flush 不阻塞读） |
| 差分 | `differential`（与参考实现/模型对拍） |

写新测试的门槛是**有牙齿**：把实现改回错误版本，测试必须变红。
只断言"调用不 panic"的测试没有价值——`doc_audit` 里"修复前失败"的用例才是模板。

---

## 9. 扩展流程

1. **先改设计**：`docs/design/detailed/` 对应篇。行为变更写清"原设计 → 现实现 → 原因"。
2. **登记 DD**：`docs/design/detailed/README.md` 追加一行
   `| DD-xxx | 阶段 | 问题 + 修法 + 证据 | 关联篇 |`。**证据必须是能解析到的
   测试名**（`doc_audit` 只扫最近 40 条，但请都写）。
3. **写代码 + 测试**：新分支先问"错误实现会不会让这条测试红"，不会就补。
4. **性能改动**：criterion A/B（同机同参），把数字写进
   [`../bench/`](../bench/) 对应报告；**>5% 的回退必须解释或修掉**，不许"浮动"了事。
5. **同步文档**：`options_defaults` 锁默认值表，`metrics_audit` 锁指标表，
   `api_surface` 锁公开 API。改这三样时对应文档不跟着改，测试会红。
6. **提交**：代码与测试一笔（`feat`/`fix`），DD 登记与文档一笔（`docs`）。

---

## 10. 调试手段

| 手段 | 用途 |
|---|---|
| `FaultyFs` / `FaultyIo`（`--features fault-inject`） | 注入短写、EIO、`fsync` 失败、rename 延迟；崩溃点 `C1/C2/C3` 覆盖 vLog 与 WAL 的落盘间隙 |
| `EBONY_TEST_SEED` | 让随机化套件在不同轮次跑不同数据（flaky 筛查靠它） |
| `ebony-inspect verify <dir>` | 10 项一致性检查，退出码 0/1/2 |
| `ebony-inspect manifest\|segments\|sst` | 看编辑序列、段垃圾率、单文件块级详情 |
| `db.metrics()` / `render_prometheus()` | 13 counter + 6 gauge，含 `compaction_write_amp()` 等派生量 |
| `db.block_cache_hit_ratio()` | 低于 80% 说明缓存不够或访问太随机 |
| `examples/profile_*.rs` | 分段剖析点查 / vLog 取值 / 工作集，复现 bench 里的数字 |
| `db.stats()` / C ABI `ebony_stats` | 层级文件数、SST/vLog 字节、seqno，排"数据在 L0 堆着" |

写路径出问题先看 `read_only` 是否被置上：分配失败会 fail-stop 转只读，这是设计
行为而不是崩溃；错误文案里带原因。

---

## 11. 踩过的坑（照着避开）

- **不带 `--features fault-inject`**：13 个套件静默消失，你会在"全绿"里发布一个
  没跑故障矩阵的版本。
- **`LOCK-ORDER` 注释是字面量**：批量改层号会把 `L10 test-sink` 变成 `L20`，
  扫描用例立刻红。改层号请用精确匹配。
- **DD 行不写测试名**：`doc_audit` 会把注册表变成红线，且后人无法验证修复。
- **文档断言与代码脱钩**：像"没有 TTL""写锁阻塞读"这类句子不会被测试抓到，
  改行为时请顺手 `grep` 一遍 `docs/`。
- **cgo 边界**：C 会写的内存一律用 C 分配并清零（`calloc`/`memset`），每个字段显式
  赋值；绑定测试用 `-count=3` 以上才抓得住写屏障类崩溃（DD-089 / DD-090）。
- **给"延迟落盘"做优化**：必须枚举 close / rotate / flush / **drop** 所有退出路径，
  DD-092 就是漏了 drop 把"重启靠 WAL 重放"的契约弄红了。