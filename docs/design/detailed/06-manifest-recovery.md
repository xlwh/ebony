# 06 Manifest、Version 生命周期与崩溃恢复

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §13、§3.1（时点读）、§8.4 §9.4 |
| 依赖 | 01 篇（edit / FileMeta / SegmentMeta 编码）、02 篇（WAL 与 log_number）、04 篇（compaction 产物） |
| 被依赖 | 07 篇（读路径引用 Version）、05 篇（段删除时序） |
| 状态 | 草案 v1.0 |
| 范围 | manifest 追加与 snapshot、Version 发布与引用计数、文件删除时机、启动恢复状态机、WAL replay |

## 1. 职责与边界

manifest 是**唯一权威的元数据来源**：任何"某个文件是否存在且有效"的判断，只以 manifest 为据，不以目录扫描结果为准（目录扫描只用于清理孤儿与诊断）。

manifest **不**负责：

- 数据本身的持久性（WAL / vLog / SST 各自 fsync）；
- 元数据的"每写必提交"（写路径的 ack 只依赖 WAL fsync，不依赖 manifest）；
- 段的垃圾计量精度（只是缓存持久化，见 05 篇 DD-009）。

## 2. 目录布局与文件命名

```
<db_dir>/
  CURRENT                 # 一行十进制 snapshot 编号，10 字节定长补零 + '\n'
  MANIFEST-00000042       # snapshot（01 篇 §7.2）
  MANIFEST                 # 当前追加日志（edit 流）
  LOCK                     # 独占锁（flock），防止多进程打开同一 DB
  00000001.wal            # log_number = 1
  00000002.wal
  00000100.sst            # sst_id
  00000003.vlog           # seg_id
  LOG / LOG.old           # 人类可读运行日志（非权威）
```

- 打开时 `flock(LOCK, LOCK_EX | LOCK_NB)`；失败返回 `AlreadyOpen`。
- `CURRENT` 采用 "写 `CURRENT.tmp` → fsync → rename → fsync(dir)"。
- **DD-013**：v0.3 §13.1 描述"每 compaction 一批 `fdatasync` + rename `MANIFEST.tmp → MANIFEST`"已在 01 篇 DD-007 改为"追加式 MANIFEST + 周期 snapshot"，本篇据此定义 `CURRENT` + `MANIFEST-N` + `MANIFEST` 三件套。

## 3. Edit 与提交流程

```rust
pub struct VersionEdit {
    pub seqno: Option<u64>,          // SetSeqno
    pub added_files: Vec<FileMeta>,  // AddFile
    pub deleted_files: Vec<(u8, u64)>,
    pub added_segs: Vec<SegmentMeta>,
    pub updated_segs: Vec<SegUpdate>,   // committed_len / discardable
    pub dropped_segs: Vec<u32>,
    pub min_log_number: Option<u64>,
    pub compact_pointers: Vec<(u8, Vec<u8>)>,
}
```

提交（`apply(edit)`）严格按序：

1. **前置条件校验**（纯内存）：edit 引用的 SST 文件必须已 `rename` 完成；被删文件不属于当前活跃 Version 以外的版本。
2. 编码为 edit record（01 篇 §7.1）追加进 `MANIFEST` 文件缓冲；满 `manifest_write_buffer`（默认 64KB）或显式提交时 `pwrite` + `fdatasync`。
3. 构建新 `Version`：`old.apply(edit)`，`id = old.id + 1`。
4. `ArcSwap::store(new_version)` 原子发布。
5. 登记删除候选：旧版本独有且不再被引用的文件 → 删除队列（§5）。
6. 若 edit 条数 ≥ `manifest_snapshot_interval`（1024）→ 触发 snapshot 滚动（§4）。

**顺序纪律**：`fdatasync`（步骤 2）必须在 `ArcSwap::store`（步骤 4）之前。理由：若先发布后落盘，崩溃会丢失 edit，而内存中已按新状态运行过（可能已删除旧文件）→ 无法恢复。

## 4. Snapshot 滚动

```
write MANIFEST-<n+1>.tmp (header + 全量 FileMeta/SegmentMeta + crc)
  → fdatasync → rename MANIFEST-<n+1>
  → 写 CURRENT.tmp(n+1) → fsync → rename CURRENT → fsync(dir)
  → 之后新建空 MANIFEST（追加日志），并删除 MANIFEST-<n> 与旧 MANIFEST
```

- snapshot 内含 `last_edit_seq`：新 `MANIFEST` 的第一条 edit 以此为基线，回放时据此判断是否需要衔接。
- 崩溃在 snapshot 中途：`CURRENT` 仍指旧编号 → 使用旧 snapshot + 旧 `MANIFEST`（旧 `MANIFEST` 在切换完成后才删除，故仍完整）。新 `MANIFEST-<n+1>` 视为孤儿删除。
- 旧 `MANIFEST` 的删除必须晚于 `CURRENT` 切换完成 + `fsync(dir)`。

## 5. 引用计数与延迟删除

`Version` 是读路径的"时点快照"（v0.3 §3.1）。删除文件的判据是"**没有任何存活的 Version 引用它**"。

```rust
fn on_version_dropped(v: &Version, current: &Version) {
    for f in v.all_files() {
        if !current.contains(f.sst_id) && f.external_ref == 0 {
            delete_queue.push(sst_id_to_path(f.sst_id));
        }
    }
}
```

| 对象 | 可删除条件 | 谁触发 |
|---|---|---|
| 旧 SST | 不在当前 Version 中，且引用它的所有旧 Version `ref_cnt == 0` | 旧 Version 的 `Drop` |
| 旧 WAL (`<log>.wal`) | 其绑定的 memtable 已 flush，且该 flush 的 manifest edit 已提交，且 `log_number < min_log_number` | flusher 提交回调 |
| 旧 vLog 段 | 05 篇 §7 契约（回写批次过 manifest 提交 + `ref_cnt==0`） | GC |
| 旧 `MANIFEST-<n>` | `CURRENT` 已切换到更新的编号 | snapshot 滚动末尾 |
| `*.tmp` | 启动时一律删除 | 恢复流程 |
| 孤儿 `.sst` / `.vlog`（manifest 无记录） | 启动时删除 | 恢复流程 |

- 迭代器持有 `Arc<Version>`，因此"打开迭代器 → compaction 删除旧文件"不会导致迭代器读到缺失文件；延迟删除是时点读语义的实现基底。
- 删除队列由单个 cleaner 线程串行执行，避免与 GC 的 unlink 交错产生竞态；删除失败（EBUSY）重试 3 次后记录告警（不阻塞）。

## 6. 启动恢复状态机

```mermaid
stateDiagram-v2
  [*] --> 打开目录
  打开目录 --> 加锁: flock LOCK
  加锁 --> 读CURRENT: 成功
  加锁 --> 目录扫描修复: LOCK 失败 → 返回 AlreadyOpen
  读CURRENT --> 加载Snapshot: CURRENT 存在且 MANIFEST-N 存在
  读CURRENT --> 目录扫描修复: CURRENT 缺失 / 目标缺失
  加载Snapshot --> 回放Edits: 校验 crc 与版本
  回放Edits --> 校验引用: 尾部遇到坏 edit → 截断到最后一个合法 edit
  校验引用 --> 清理孤儿: 所有 SST / vLog 文件与 manifest 引用对账
  清理孤儿 --> vLog截断: 各段 truncate 到 committed_len
  vLog截断 --> WAL重放: 从 persisted_seqno 起
  WAL重放 --> 固化L0: 重放数据 flush 成 L0 + 提交 manifest
  固化L0 --> 就绪: 删除陈旧 WAL、置 needs_recount
  目录扫描修复 --> 加载Snapshot: 找到最大 MANIFEST-N
  目录扫描修复 --> 拒绝打开: 无任何可用 manifest → RecoveryFailed
```

### 6.1 逐步细则

| 步 | 动作 | 失败处理 |
|---|---|---|
| 1 | `flock(LOCK)` | `AlreadyOpen` |
| 2 | 读 `CURRENT` → `n` → 打开 `MANIFEST-n`，校验 header + tail crc | `CURRENT` 缺失/目标缺失 → 扫描目录取最大可校验的 `MANIFEST-n`；全失败 → `RecoveryFailed` |
| 3 | 回放 `MANIFEST` 追加日志：逐条 decode，遇 crc 错或长度越界 → **截断到最后一条合法 edit**（记录日志 `manifest_truncated_at`），继续 | 若坏点不在尾部（后面还有合法 edit，说明中间有空洞）→ `RecoveryFailed`（不可猜测） |
| 4 | 构建 `Version`；`min_log_number`、`persisted_seqno`、各段 `committed_len` 就位 | 字段缺失 → 用保守默认（`persisted_seqno = 0`，全 WAL 重放） |
| 5 | 引用对账：manifest 中每个 SST / 段必须存在；目录中未被引用的 `*.sst` / `*.vlog` / `*.tmp` 删除 | SST 缺失 → `RecoveryFailed`（不静默降级）；vLog 段缺失 → 记录 `missing_segments`，启动后该段相关 key 读报 `SegmentMissing`（不阻塞启动，因为是单键问题） |
| 6 | vLog 各段 `truncate(committed_len)`；`reserved_len` 重置为 `committed_len`；置 `needs_recount=true` | `truncate` 失败 → `BackgroundError`（数据可读，禁止写） |
| 7 | WAL replay（§7） | 坏 record → 视为未提交尾部，`truncate` 到最后一个合法 record |
| 8 | 重放产生的数据写成一个或多个 L0 SST（`target_file_size(0)` 切分），`fdatasync + rename`，提交 `VersionEdit{AddFile, SetSeqno, min_log_number}` | 失败 → `BackgroundError`（WAL 保留，下次重启重试，幂等） |
| 9 | 删除 `log_number < min_log_number` 的 WAL 文件 | 失败仅告警 |
| 10 | 就绪：启动后台线程（flusher / compactor / gc / cleaner） | — |

**DD-014（顺序澄清）**：v0.3 §13.2 把 "vLog truncate" 放在 "WAL replay" 之后。两者无数据依赖（WAL 里的 ref 必定指向已 committed 的 vLog 数据，因为 vLog fsync 先于 WAL fsync），但先 truncate 可以保证重放期间任何读都不会看到未提交尾部。v1 实现取"**先 truncate 再 replay**"，语义不变，安全性更高。

### 6.2 关键不变量的恢复期校验（启动即断言）

- `committed_len <= reserved_len` 对每段成立（否则 `RecoveryFailed`）。
- 每个 `kind=VLog` 的 ref，其 `seg_id` 必须在 manifest 中（在 `replay` 与 `scan` 两条路径上都校验）——发现悬空 ref 时记录 `dangling_refs_total` 计数，读时返回 `ValueCorrupt`。
- `persisted_seqno <= max(seqno in manifest edits)`。

## 7. WAL replay 细节

```
for each wal file in ascending log_number:
    if log_number < manifest.min_log_number: skip (独立删除)
    parse records; 对每条 entry:
        if entry.seq <= persisted_seqno: skip   // 已固化到 SST
        else: memtable.insert(entry)            // 同 key 多版本按 seqno 保留最新
    if memtable.size >= write_buffer: 固化成一个 L0（步骤 8 循环）
剩余 memtable → 固化成 L0
```

- 重放**不产生新的 WAL 写入**，也不经过 writer 临界区（恢复期单线程，无并发写入）。
- 重放期间 vLog **不重新写入**：ref 仍指向原段原 offset（数据已持久）。因此重放只重建键侧。
- 重放结束后 `persisted_seqno = 最后一条重放记录的 seq`，`seqno` 计数器同步。
- **幂等性**：若崩溃发生在步骤 8 的 manifest 提交之前，下次启动会重复重放同一批 WAL，产生内容相同的 L0 文件（不同 sst_id）。因旧文件未被 manifest 引用 → 被清理，不产生重复数据。
- WAL 重放上限保护：`recovery_max_wal_bytes`（默认不限）；超过时记录 `recovery_large_replay` 告警（说明 checkpoint 频率过低）。

## 8. 错误分类

| 错误 | 触发 | 语义 |
|---|---|---|
| `AlreadyOpen` | flock 失败 | 调用方错误 |
| `RecoveryFailed{ reason }` | manifest 不可用 / SST 缺失 / 结构断言失败 | **拒绝打开**，不做部分恢复 |
| `UnsupportedVersion` | format_version 过高 | 拒绝打开 |
| `BackgroundError` | flush / truncate / snapshot 失败 | 打开成功，只读可用，写拒绝 |
| `Corrupt{ file, offset, reason }` | 单文件单块损坏 | 单键读失败，不传染 |
| `SegmentMissing{ seg_id }` | 段文件缺失 | 单键读失败（§6.1 步 5） |

- **P2**：`DB::open_repair(dir, opts)` 提供"尽力恢复"模式（丢弃损坏 SST、重建 manifest），v1 明确不提供，避免把数据丢失藏在便利 API 后面。

## 9. 时点读与 Version 交互（与 07 篇的契约）

```rust
pub struct Snapshot {
    version: Arc<Version>,     // 钉住文件集合
    seqno: u64,                // 读可见的最大 seqno（v1 = 创建时刻的 persisted 可见水位）
}
impl Drop for Snapshot { /* 递减 ref_cnt；可能触发延迟删除 */ }
```

- 迭代器与 `get` 都通过 `Snapshot` 读；`get` 可以只钉 `Version`（生命周期在单次调用内）。
- `Version` 的 `ref_cnt` 用 `AtomicUsize`，在 `Drop` 中递减到 0 时执行 §5 的删除候选择集。

## 10. 指标

| 指标 | 类型 | 采集点 |
|---|---|---|
| `ebony_manifest_edits_total` | counter | 提交 |
| `ebony_manifest_apply_seconds` | histogram | 步骤 1→5 |
| `ebony_manifest_snapshots_total` | counter | snapshot 滚动 |
| `ebony_manifest_bytes` | gauge | 追加日志大小 |
| `ebony_recovery_seconds{phase}` | histogram | 六个阶段分别计时 |
| `ebony_recovery_wal_replayed_bytes_total` / `_records_total` | counter | replay |
| `ebony_recovery_truncated_wal_total` | counter | 未提交尾部截断 |
| `ebony_manifest_truncated_edits_total` | counter | 坏 edit 截断 |
| `ebony_orphan_files_removed_total{kind}` | counter | 启动清理 |
| `ebony_dangling_refs_total` | counter | 悬空 ref 检测 |
| `ebony_live_versions` | gauge | `Version` 引用计数总和（排查迭代器泄漏） |

## 11. 自检清单

- [x] manifest 提交先 fsync 后发布的顺序有代码级断言。**已验证**：`ebony/tests/manifest_recovery.rs::edit_visible_only_after_fsync` —— 先正常落一条（fsync 成功），再用 `drop_fsync_after_n: Some(0)` 丢弃之后所有 fsync，落第二条，`simulate_crash()` 截断到最后一个成功 fsync 的长度。断言：第一条**可见**、第二条**不可见**。若实现把"发布"放在 fsync 之前，第二条就会带着未落盘状态被恢复出来。
- [x] snapshot 与追加日志衔接：滚动后回放结果与连续追加等价（差分测试）。**已验证**：`manifest_recovery.rs::snapshot_roll_equals_continuous_appends` —— A 单 manifest 连续追加 1200 条不滚动；B 同一串 edit 在 `should_roll()` 为真时滚动一次。断言两边的 `Version` **完全相等**（`Version: PartialEq`）且 A/B 的 manifest 代数不同（确认 B 真的滚动过）。
- [x] `CURRENT` 缺失时能从目录扫描恢复；存在多个 `MANIFEST-n` 时选最大可校验者。**已验证**：`manifest_recovery.rs::missing_current_recovers_largest_valid_manifest`（MANIFEST-1 与 MANIFEST-7 并存、删掉 CURRENT → 选 7 并**回写 CURRENT**）、`unparsable_largest_manifest_is_skipped`（MANIFEST-9 只有坏头 → 跳过它退回 1）、`no_manifest_at_all_is_empty_db`（一个都没有 ⇒ 空库而非报错）。**该验收发现 `recover()` 原本不做目录扫描**（CURRENT 缺失直接返回 `None`，等于把有数据的库当空库打开），已实现（**DD-061**）。注意 `CURRENT` **存在但指向缺失文件**时仍然报错、不回退 —— 回退等于静默丢掉已提交的 edit（`dangling_current_does_not_fall_back`）。
- [x] manifest 尾部半条 edit 被截断并可启动；中间空洞导致 `RecoveryFailed`。**已验证**：`torn_tail_is_truncated_and_openable`（砍掉末尾 3 字节 → 打开成功、`had_tail_error=true`、截断点之前的 edit 全部生效）与 `middle_hole_fails_recovery`（翻掉第 5 条记录 payload 的一个字节、后面仍有有效记录 → `recover` 返回错误）。**该验收发现原实现把任何解码错误都当成"尾部截断"**（中间空洞会静默丢掉损坏点之后所有已提交 edit），已改为"损坏点之后还能解析出记录 ⇒ 中间空洞 ⇒ 报错"（**DD-061**）。
- [x] SST 缺失 → `RecoveryFailed`；vLog 段缺失 → 启动成功 + 单键错误。**已验证**：SST 部分见 `ebony/tests/recovery.rs::missing_referenced_sst_reports_error_not_panic`；vLog 部分见 `recovery.rs::missing_vlog_segment_opens_but_errors_on_that_key` —— 跨 2 个段写入后删掉**最早**的段：打开成功、被删段上的 key 返回错误（错误信息指明 vLog 段）、其它段上的 key 照常可读。这正是 KV 分离的**故障隔离**收益：value 容器缺失不拖垮整个库。
- [x] WAL 重放幂等：连续两次崩溃重放不产生重复 key。**已验证**：`recovery.rs::wal_replay_is_idempotent` —— 造"已 flush 的 SST + 只在 WAL 里的尾巴"后不 close 直接重开（第一次重放），记录全量 scan 与 `seqno`；再重开一次（第二次重放）后两者必须**完全相同**，且 scan 里没有重复 key。
- [x] ~~迭代器存活时旧 SST 不被删除~~ **不适用**：`scan` / `scan_range` 返回**物化后的 `Vec<KeyValue>`**，内部迭代器与 SST 句柄在调用返回前释放，没有迭代器逃逸出调用（**DD-056**）。若将来引入流式迭代器，必须同时落地 DD-034 的引用计数延迟删除。
- [x] 段 `committed_len` 截断后再写入，offset 从 `committed_len` 继续（无空洞）。**本实现给出更强的等价保证**：**重启一律开新段**（`next_seg_id = max + 1`，见 `DB::open`），新写的 offset 从 0 开始、旧段完全不被触碰 ⇒ 结构上不可能出现空洞。**已验证**：`recovery.rs::restart_appends_to_new_segment_not_old_one`（重启后 `.vlog` 段数增加、旧段文件仍在、新旧数据都可读）+ `ebony/tests/invariants.rs::i1_*`（新段首个 offset 为 0）。见 **DD-062**。
- [x] `ebony_live_versions` 在压测后回到基线（无 Version 泄漏）。**已验证（结构层面）**：`Version` 由 `DB` **独占持有**（不是 `Arc`），每次提交原地替换，因此存活数恒为 1，不存在泄漏可能；gauge 已加入指标表（`ebony_live_versions`）。`recovery.rs::live_versions_gauge_stays_at_baseline` 在 40 轮 put/flush 过程中逐步断言恒为 1，并检查 Prometheus 渲染。24h 长跑仍需专用机（§6.1）。

## 12. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；登记 DD-013（CURRENT+snapshot 三件套）、DD-014（恢复顺序澄清） |