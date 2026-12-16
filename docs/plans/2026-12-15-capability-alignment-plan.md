# 能力对齐立项：把 bbolt / badger 的生产级接口补进 v1 格式（M0~M6）

> 版本：v1.0（2026-12-15）
> 起因：三方对比（[能力与性能报告](../bench/2026-12-15-ebony-vs-bbolt-badger.md)）给出
> 的能力差集里，有一批**不需要动存储格式**就能补齐的接口；它们卡住的是"生产接入"
> 而不是引擎能力。
> 边界：**快照读（时间点读）/ 异步提交 / 流式迭代器不在本文档范围**。这三项需要给
> SST entry 加回 seqno，属格式级取舍，单独立项见
> [格式 v2 立项](2026-12-15-format-v2-mvcc-plan.md)。本文档只做 v1 格式内的能力对齐。

## 0. 一句话结论

按"改动是否触碰磁盘格式"把 15 项差集切成三档：

| 档位 | 内容 | 处置 |
|---|---|---|
| **A. 纯接口缺失** | 统计指标导出、手动 vLog GC、`verify`、压缩/缓存参数、只读打开、打开超时 | M0，**最高优先级**：不改格式、不改语义，只是没导出来 |
| **B. 引擎内有机制、缺对外语义** | 读事务（当前视图快照）、写事务显式化、范围/前缀删除、备份/恢复、反向遍历与 Seek、自增序列、命名空间、变更订阅、内存模式 | M0~M6，逐项设计；其中范围删除与 TTL 需要**格式小版本**（见 §5.2） |
| **C. 格式级** | 时间点快照读、异步提交、流式迭代器 | **不在本文档**，见格式 v2 立项 |

另外两项（Merge、加密）列入"本次不做"，理由写在 §3.2 —— 不是遗漏，是它们的
成本结构和 A/B 档完全不同。

## 1. 立项判据

不按"bbolt/badger 有所以我们要有"来排，按三条判据：

1. **接入门槛**：缺了它，宿主语言用户根本没法把 ebony 放进生产。
   （备份/恢复、只读打开、目录锁、可观测指标属于这一条 —— 没有备份就没有 DBA 会批。）
2. **场景刚需**：缓存类与多业务共库的高频诉求。
   （TTL、前缀/范围删除、命名空间、序列属于这一条。）
3. **纯导出**：引擎里已经实现了，只是 C ABI / Go 绑定没暴露。
   （`stats()`、`gc_once`、`verify`、`Options` 的二十多个字段属于这一条 —— 投入产出比最高。）

第 3 条优先于第 1、2 条：它的成本是"写绑定"，而收益是"用户立刻能观测、能调优"。

## 2. 现状盘点

`ebony` 为 Rust API；ABI 指 `capi/ebony.h`；Go 指 `bindings/go`。

| 能力 | Rust | C ABI | Go | bbolt | badger | 处置 |
|---|---|---|---|---|---|---|
| 写事务（多条原子提交） | `WriteBatch` + `write_batch` | `ebony_write_batch` | `WriteBatch` | `DB.Update` | `DB.Update` | **M0**：补显式句柄语义与文档 |
| 读事务（当前视图） | 内部 `ScanSnapshot`（DD-083），未公开 | 无 | 无 | `DB.View` | `DB.View` | **M0**：公开 `DB::snapshot()` + C ABI `ebony_snapshot_new/_free/_get/_multi_get/_cursor_new`（当前视图，只冻结 Version + memtable 身份；**不含** `_new_at`/`_seqno`，那两项归格式 v2 在同一类型上新增） |
| 时间点快照读 / `NewTransactionAt` | 无（DD-046） | 无 | 无 | 只读事务（页级 MVCC） | 有 | **格式 v2** |
| TTL（逐条过期） | 无 | 无 | 无 | 无 | `Entry.WithTTL` | **M1**（格式小版本，§5.2） |
| 范围删除 | 无（只有 `compact_range`，不删数据） | 无 | 无 | `Bucket.DeleteBucket`（整桶） | `DropPrefix` / `DropAll` | **M1** |
| 备份 / 恢复 | 无 | 无 | 无 | `Tx.Copy/CopyFile` | `Backup/Load` | **M2** |
| 只读打开 | 仅 OOM 降级（DD-052），无打开选项 | 无 | 无 | `Options.ReadOnly` | `Options.ReadOnly` | **M0** |
| 目录独占 / 打开超时 | **无锁**（已核实） | 无 | 无 | `flock` + `Options.Timeout` | `LOCK` 文件 | **M0**（新发现缺口） |
| 统计指标 | `stats()` / `metrics()` / `block_cache_stats()` | 无 | 无 | `DB.Stats()` | `Levels()` / `Size()` | **M0** |
| 一致性校验 | `ebony-inspect verify`（独立二进制） | 无 | 无 | `Tx.Check()` | 无 | **M0** |
| 手动 vLog GC | `gc_once()` / `recount_vlog()` | 无 | 无 | — | `RunValueLogGC` | **M0** |
| 打开参数 | `Options` 24 字段 | 只有 4 个标量 | 只有 4 个字段 | 少数 | 多 | **M0** |
| 反向遍历 | 无（游标只有前向） | 无 | 无 | `Cursor.Last/Prev` | `Iterator.Reverse` | **M3** |
| Seek | `scan_range` 只能定区间 | 游标只有 `lo` | `NewCursor(lo,hi)` | `Cursor.Seek` | `it.Seek` | **M3** |
| 桶 / 命名空间 | 无 | 无 | 无 | `Bucket`（可嵌套） | 无（靠 key 前缀） | **M4**（一层前缀命名空间） |
| 自增序列 | 无 | 无 | 无 | `NextSequence` | `GetSequence` | **M4** |
| 变更订阅 | 无 | 无 | 无 | 无 | `Subscribe` | **M5**（不追溯历史） |
| Merge operator | 无 | 无 | 无 | 无 | `GetMergeOperator` | 本次不做，§3.2 |
| 加密 | 无 | 无 | 无 | 无 | `EncryptionKey` | 本次不做，§3.2 |
| 内存模式 | `IoBackend` 已抽象，但无内存实现 | 无 | 无 | 无 | `InMemory` | **M6** |

两处需要强调的**新发现**（报告里只写了"缺"，没写"为什么危险"）：

1. **没有目录独占锁**（`grep` 确认 `ebony/src` 内无 `flock`/`LOCK` 文件/`create_new`）。
   两个进程同时打开同一目录会**静默写坏** —— bbolt 与 badger 都会阻塞或报错。这是
   生产接入的硬红线，必须排在 M0 第一项。
2. **`Options.ReadOnly` 不能单独实现**：没有锁，"只读打开"无法保证它读到的目录
   不会被另一个写者改。所以 M0 的只读打开必须与 M0 的锁一起落地。

## 3. 范围与非目标

### 3.1 本文档范围内

- M0 可观测性与打开语义：options builder、`stats`/`verify`/`vlog_gc` 导出、
  目录锁、只读打开、打开超时、当前视图快照（`Snapshot`，不含时间点读）。
- M1 范围写与 TTL：`drop_range` / `drop_prefix`、逐条 TTL。
- M2 备份 / 恢复（目录式 + 流式容器）。
- M3 游标：`seek` / 反向遍历。
- M4 序列 + 一层前缀命名空间。
- M5 变更订阅（只从订阅时刻起）。
- M6 内存模式。

### 3.2 明确不做

| 项 | 理由 |
|---|---|
| **嵌套桶 / 嵌套事务** | 会把 LSM 拉回 B+tree 的语义复杂度。一层命名空间 + 范围删除覆盖 80% 用法（报告 §5 的反向建议）。 |
| **SSI 冲突检测** | ebony 是**单写者**，不存在写-写冲突；跨 key 原子可见性属于格式 v2。 |
| **Merge operator** | 需要"读-合并-写"三阶段原子化，且 compaction 必须保留 operand 记录（= 再扩一次 entry 语义）。与 TTL 的 kind 扩展叠加会让读路径解码层数翻倍。单独评估，不进本计划。 |
| **静态加密** | 同时影响 IO 层、CRC 覆盖域、`verify`、备份容器四层；且与 vLog 的 mmap 读路径冲突（要么整段解密到内存，要么放弃 mmap）。单独立项。 |
| **Managed / 服务端模式** | 与本文档无关。 |
| **历史回放订阅（`since_seqno`）** | 需要 entry 带 seqno，属格式 v2。M5 只做"从订阅时刻起"。 |

## 4. 设计约束（所有工作项共用）

1. **ABI 只增不改**（DD-081、`capi/ebony.h` 三条铁律）：错误码只增不复用；加参数
   一律新符号；跨边界内存 Rust 分配、`ebony_*_free` 归还；panic 不跨边界。
2. **Options 不能用结构体**：`Options` 现在有 27 个字段（`capi/ebony.h` 的注释按 24 计），
   做成 `repr(C)` 是 ABI 陷阱。M0 引入
   **不透明句柄 + setter**（`ebony_options_t`），因为"每加一个字段就多一个 `_v3`"
   不可持续（`ebony_db_open` → `_v2` 已经发生过一次）。
3. **batch-first**：新增能力的主路径必须是批量形态（例如 `drop_range` 是一次调用，
   不是逐 key 删）。
4. **单写者 + 同步 compaction + 无后台线程**（DD-032/DD-058）：任何"需要后台慢慢做"
   的设计都不成立。范围删除、TTL 回收必须在**写路径或显式调用**内完成。
5. **零拷贝口径**（DD-045 已否决 `get` 零拷贝）：新增读接口统一返回 owned `Vec`，
   不再制造第二种内存契约。
6. **可空指针**：所有新入口先做空指针检查（DD-081 的踩坑），并附单测。

## 5. 工作项

### M0 可观测性与打开语义（纯导出 + 两个新能力）

最高优先级。M0 完成后，非 Rust 用户第一次能"看见"引擎在做什么，也第一次能安全地
把库放进生产。

#### M0.1 Options 句柄（ABI 基础设施）

```c
/* 新符号，老符号全部保留 */
ebony_options_t *ebony_options_new(void);                 /* 默认值 = Options::new */
void             ebony_options_free(ebony_options_t *);
int32_t ebony_options_set_u64(ebony_options_t *, int32_t field, uint64_t v, ebony_error_t *);
int32_t ebony_options_set_i32(ebony_options_t *, int32_t field, int32_t v, ebony_error_t *);
int32_t ebony_options_set_f64(ebony_options_t *, int32_t field, double v, ebony_error_t *);
int32_t ebony_options_set_level_compression(ebony_options_t *, size_t level, int32_t zstd_level,
                                            ebony_error_t *);
ebony_db_t *ebony_db_open_with_options(const ebony_options_t *, ebony_error_t *);
```

`field` 用**数值枚举**（`EBONY_OPT_SYNC_WRITES = 1`…），只增不改；未知 field 返回
`EBONY_ERR_INVALID_OPTIONS`。这样加参数既不改符号也不改结构体布局。字符串型参数
（`dir`）不进 setter，仍由 `open_with_options` 的兄弟符号接收：

```c
ebony_db_t *ebony_db_open_with_options_at(const ebony_options_t *, const uint8_t *dir,
                                          size_t dir_len, ebony_error_t *);
```

Rust 侧不需要改动：`OptionsBuilder` 已存在（`ebony/src/options.rs`），setter 直接
映射到它；`build()` 的校验与错误信息原样透出（这正是我们比 bbolt/badger 强的地方 ——
非法组合在打开时就失败并指出字段名）。

Go：

```go
type Options struct { /* 现有 4 字段保留 */
    ReadOnly         bool
    OpenTimeout      time.Duration
    VlogGcThreshold  float64
    VlogGcMinBytes   int64
    BlockCacheBytes  int
    TableCacheFiles  int
    IORateLimitBytes int64
    ResidentMaxLevel int
    VlogVerifyEntries int
    LevelCompression []int32
    CreateIfMissing  bool
    ErrorIfExists    bool
    InMemory         bool   // M6
}
```

零值仍可用（`Open` 内部只在字段非零时才调 setter），保持向后兼容。

**验收**

- `ebony_options_set_*` 的未知 field / 非法值都返回 `EBONY_ERR_INVALID_OPTIONS`，
  且 message 含字段名（沿用 `OptionsError` 文案）。
- 用 options 打开的库，`stats()` 能回报参数生效（例如 `block_cache` 命中率非零）。
- 老符号 `ebony_db_open` / `_v2` 行为与字节级 ABI 不变（`nm` 符号表前后对照）。
- Go：`Open` 与 `OpenWithOptions` 走同一实现，`-count=5` 连跑无 cgo 崩溃（DD-089/090 都是
  绑定层缺陷，靠重复跑与并发跑才暴露）。

#### M0.2 目录锁 + 只读打开 + 打开超时

```rust
pub enum LockMode { Exclusive, Shared }          // Shared 仅用于只读打开
pub struct Options {
    pub read_only: bool,          // 默认 false
    pub lock_timeout: Duration,   // 默认 0 = 立即失败；Duration::MAX = 永久等待
    ...
}
```

语义：

| 场景 | 行为 |
|---|---|
| 写者打开 | `LOCK` 文件 `flock(LOCK_EX)`；已有写者/读者 → 按 `lock_timeout` 等待，超时 `EBONY_ERR_LOCKED` |
| 只读打开 | `LOCK` 文件 `flock(LOCK_SH)`；可与其它读者共存，与写者互斥 |
| 只读库上的写 | `EBONY_ERR_READ_ONLY`（复用现有错误码 9，不新增） |
| 只读库的重放 | WAL **只在内存重放**，绝不 truncate、绝不写 `CURRENT`/manifest；因此能读到已 ack 但未 flush 的数据 |
| 只读库的维护 | `flush`/`compact_range`/`gc_once`/`drop_range` 一律 `EBONY_ERR_READ_ONLY` |
| 不存在且 `create_if_missing=false` | `EBONY_ERR_IO` + message 指明"库不存在"（不要报 Corrupt，DD-084 教训） |

新增错误码（**号码一次分配到底，两份立项共用一张表，避免撞号**）：

| 码 | 名称 | 归属 |
|---|---|---|
| 12 | `EBONY_ERR_LOCKED` | 本文档 M0.2 |
| 13 | `EBONY_ERR_FORMAT_UNSUPPORTED` | 本文档 M1b（manifest version=2）+ 格式 v2 |
| 14 | `EBONY_ERR_SNAPSHOT_TOO_OLD` | 格式 v2（§5.2） |
| 15 | `EBONY_ERR_CLOSED` | 格式 v2（§6，`CommitHandle::wait` 在关闭后） |

**为什么要 `Duration::MAX` 而不是 `-1`**：ABI 上是 `uint64 timeout_ms`，用
`UINT64_MAX` 表示永久等待，避免有符号哨兵值。

**与 bbolt 的故意分歧**：bbolt 的 `Options.Timeout = 0` 是"永久等待"，我们把
`lock_timeout = 0` 定义成**立即失败**。理由是默认配置下"静默卡住"比"立刻报错"难排查
一个数量级；要等的调用方显式传超时。Go 的 `OpenTimeout` 零值即 fail-fast，文档需醒目
说明（这是本次唯一的默认行为破坏点，CHANGELOG 单独列出）。

**验收**

- 两个进程：A 写者打开 → B 写者打开必须 `LOCKED`；B 只读打开必须 `LOCKED`；
  A 关闭后 B 成功（脚本级用例，`ebony/tests/dir_lock.rs`）。
- 只读打开一个"有未 flush 数据"的库：能读到全部已 ack 数据；关闭后目录内文件
  mtime/内容字节级不变（这条才抓得住"只读偷偷重放写盘"）。
- 只读打开后调用 `put` 返回 `READ_ONLY`，且库仍可读（不是永久不可用）。
- macOS + Linux 双跑：`flock` 语义在两平台一致。

#### M0.3 统计 / 校验 / GC 导出（纯导出）

```c
int32_t ebony_stats(ebony_db_t *, uint8_t **out_json, size_t *out_len, ebony_error_t *);
int32_t ebony_verify(ebony_db_t *, uint8_t **out_json, size_t *out_len, ebony_error_t *);
int32_t ebony_vlog_gc(ebony_db_t *, uint8_t **out_json, size_t *out_len, ebony_error_t *);
```

**为什么用 JSON 而不是 `repr(C)` 结构体**：指标会一直加（`MetricsSnapshot` 已有 28 个
字段，且还在增长），
结构体每加一项就是一次 ABI 破裂；JSON 只增字段，老绑定解析到未知字段直接忽略。
JSON 由 Rust 分配，用 `ebony_bytes_free` 归还（与 `ebony_get` 同一契约）。

`stats` 的 JSON 至少含：`level_files[]`、`level_bytes[]`、`sst_bytes`、`memtable_bytes`、
`vlog_live_bytes`、`vlog_garbage_bytes`、`vlog_segments`、`open_tables`、`seqno`、
`block_cache{hits,misses,ratio,used_bytes}`、以及 `metrics.rs` 全部 counter/gauge。

`verify` 复用 `ebony-inspect verify` 的 10 项检查（DD 里已有实现，抽成库函数
`DB::verify()`），返回 `{"ok":bool,"checks":[{"name","ok","detail"}...]}`。**只读**：
不修任何文件（修复是 P2 的 `--repair`）。

`vlog_gc` 返回 `{"ran":bool,"segments_considered","segments_rewritten","moved_bytes",
"garbage_before","garbage_after"}`；只读库上返回 `READ_ONLY`。

Go：

```go
func (db *DB) Stats() (Stats, error)
func (db *DB) Verify() (VerifyReport, error)
func (db *DB) VlogGC() (GcReport, error)
```

**验收**

- `Stats()` 的 `level_files` 之和 == `ebony-inspect stats` 的文件数（同一份口径，
  防"绑定自己算一套"）。
- `Verify()` 在人为翻转一个 SST 字节的库上返回 `ok=false` 且指出文件与检查项。
- `VlogGC()` 在只读库上返回 `READ_ONLY`；在正常库上 `moved_bytes>0` 且
  `garbage_after < garbage_before`。
- JSON 字段名与 `metrics.rs` 的命名表一一对应（`metrics_audit.rs` 已有审计测试，
  扩展它覆盖 JSON 输出）。

#### M0.4 当前视图快照（只导出，不含时间点读）

```rust
pub struct Snapshot { /* Arc<Version> + Arc<MemTable>，即 DD-083 的冻结集 */ }
impl DB { pub fn snapshot(&self) -> Snapshot; }
impl Snapshot {
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    pub fn scan(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error>;
    pub fn cursor(&self, lo: &[u8], hi: &[u8]) -> SnapshotCursor;
}
```

- 这只是把内部 `ScanSnapshot`（`Db::scan_snapshot`）的冻结语义**公开 + 导出**：
  同时冻结 `Version` 与 memtable 身份，因此快照期间跨 flush / compaction 都不丢键
  （DD-083 的坑已由既有实现规避，M0 不新增机制）。
- **不提供 `snapshot_at`、不提供 `seqno()`**：v1 的 SST entry 没有 seqno，任何
  "历史时点"或"按版本号定序"的承诺都是假的。这两项归
  [格式 v2 立项](2026-12-15-format-v2-mvcc-plan.md) §5.2，且复用同一个
  `ebony_snapshot_t` 类型（只加 `_new_at`/`_seqno` 两个符号）。
- 生命周期：`Snapshot` 持有 `Arc<DbInner>`，**可以比 `ebony_db_t` 活得久**；但持有期间
  compaction 无法回收被冻结的 `Version`，长时间不放会推高空间放大 —— 文档需写明
  "快照是短生命周期对象"。

**验收**

- 快照创建后写入/删除同 key，快照读到旧值、`DB.get` 读到新值（隔离性）。
- 快照期间强制 `flush` + `compact_range`，快照 `scan` 结果与创建时逐 key 一致。
- C ABI：`ebony_snapshot_get` 返回的缓冲区由 `ebony_bytes_free` 归还；
  `ebony_snapshot_free` 后其游标不再可用（`EBONY_ERR_INVALID_ARG` 或文档明确的未定义行为）。

### M1 范围写与 TTL

#### M1.1 `drop_range` / `drop_prefix`：物理删除，不是墓碑

```rust
pub struct DropOutcome { pub files_removed: usize, pub files_rewritten: usize,
                         pub bytes_rewritten: u64, pub memtable_entries_dropped: usize }
impl DB {
    pub fn drop_range(&self, lo: &[u8], hi: &[u8]) -> Result<DropOutcome, Error>;
    pub fn drop_prefix(&self, prefix: &[u8]) -> Result<DropOutcome, Error>; // = drop_range(p, next_prefix(p))
}
```

**为什么不用墓碑**：v1 的 SST entry **没有 seqno**（DD-015），而"层序 = 新鲜度"的
整条推理链（R1~R3）依赖"同一 key 的最新版本总在更浅的层"。范围墓碑没有位置表达
"我比这个区间内所有已有版本都新"，写进去会被旧数据盖住。所以只有两条路：

| 方案 | 代价 | 结论 |
|---|---|---|
| A. 扫描 + 逐 key 写墓碑 | O(区间 key 数) 次写，且删完不回收空间（等 compaction） | 只适合小区间；作为 `delete_range` 便利接口保留，超阈值拒绝 |
| B. **物理删除**：整体覆盖的文件从 manifest 摘除（trivial move 的反向），部分覆盖的文件重写过滤，memtable 重建 | O(受影响字节)，写锁内完成，立即回收空间 | **采用**，即 `drop_range` |

实现要点：

1. 取写锁（单写者 ⇒ 期间无并发写，正确性天然成立）。
2. 遍历当前 `Version`：文件 key 区间完全落在 `[lo,hi)` 内 → 记入 `removed`；有交集
   → 重写（复用 compaction 的 merge 迭代器 + 过滤谓词），产出新文件。
3. memtable：重建 skiplist 剔除区间内条目（最坏 O(memtable)，256MB 默认值下需实测）。
4. vLog：受影响的段按 `discardable_bytes` 重新计量；**整段都落在区间内才删段**，
   否则只改计数（不要为删区间去搬 512MB 段）。
5. 一次 manifest edit 提交（`AddFile/DelFile` + `seq` 前进），崩溃安全性与 compaction
   同一条路径（DD-011 已声明"不做断点续做"，本次沿用同一约束：崩溃后整体重做）。

**必须有的护栏**：`Options::drop_range_max_bytes`（默认 8GB）。超过则返回
`EBONY_ERR_STALLED` 并把 message 写成"区间过大，请分批 drop 或先 compact"。没有这条，
一次 `drop_prefix` 就能让写锁持有几分钟。

#### M1.2 TTL：格式小版本（`RefKind` 扩展），不是 v2

已核实 `RefKind` 只用了 0..3（`Value`/`Delete`/`Inline`/`VLog`），u8 还有 252 个空位。
TTL 用空位而不是动 entry 布局：

| 新 kind | 含义 | payload 布局 |
|---|---|---|
| `4 = ExpireInline` | 内联但会过期 | `[ref 16B][expire_ms u64][value]`，`ref.len = 8 + value_len` |
| `5 = ExpireVLog` | 在 vLog 且会过期 | vLog entry body 前加 8B `expire_ms`，`ref.len = 8 + vlen` |

这样 **entry 布局、`ValueRef` 16B、block/restart/bloom 全都不变**，只新增两个 kind
值与"kind → payload 前 8B"的语义。老数据（kind 0..3）新引擎照读；新数据老引擎读到
kind 4/5 会返回 `Corrupt` —— 不可接受，所以必须同时把 manifest 的 `version u16`
从 1 升到 2，老引擎打开时报 `EBONY_ERR_FORMAT_UNSUPPORTED` 而不是"数据损坏"。

manifest `version` 是**能力序号、只增不复用**，编号一次分配到底（两份立项共用，避免
落地顺序决定含义）：`1` = v1 基线、`2` = 可能出现 kind 4/5（本文档）、`3` = SST entry
逐条带 seqno（[格式 v2 立项](2026-12-15-format-v2-mvcc-plan.md) §4.3）。因此**本文档
只用到 2**；先做 TTL、后做 v2 时 v2 写 3，反过来也一样，不需要改本文档。

```rust
impl DB {
    pub fn put_with_ttl(&self, key: &[u8], value: &[u8], ttl: Duration) -> Result<(), Error>;
    pub fn expire_at(&self, key: &[u8], at_unix_ms: u64) -> Result<(), Error>; // 0 = 清除 TTL
}
impl WriteBatch { pub fn put_with_ttl(&mut self, k: &[u8], v: &[u8], ttl: Duration) -> &mut Self; }
```

C ABI（新增符号，因为 `ebony_op_t` 不能加字段 —— 那会改结构体大小）：

```c
int32_t ebony_put_ttl(ebony_db_t *, const uint8_t *k, size_t klen,
                      const uint8_t *v, size_t vlen, uint64_t ttl_ms, ebony_error_t *);
int32_t ebony_write_batch_ttl(ebony_db_t *, const ebony_op_t *ops, size_t n,
                              uint64_t ttl_ms, ebony_error_t *);   /* 整批同一 TTL */
```

Go：`PutTTL(key, value []byte, ttl time.Duration)`、
`WriteBatchTTL(ops []Op, ttl time.Duration)`。逐条不同 TTL 由 Rust/Go 的
`WriteBatch` 承担（C ABI 不为此再造一个 op 结构体）。

语义（必须写进文档，不能含糊）：

- **读**：`now >= expire_ms` ⇒ 视为不存在（`get` 返回 `found=0`，`multi_get` 该位
  为 NULL，游标不返回）。
- **compaction**：若某 key 的**最新**版本已过期，直接丢弃（可连同更旧版本一起丢）；
  若最新版本未过期，旧版本照常折叠 —— 不会因为旧版本过期而复活更旧数据。
- **scan**：过滤过期项（与 `get` 同一判定函数，防两条路径口径漂移）。
- **TTL 不改 WAL 格式**：WAL entry 的 `op` 仍是 Put，kind 已经在 ref 里。
- **时钟**：统一用 `SystemTime` 毫秒，注入点放 `Options::clock`（测试用假时钟，
  否则"永久 sleep 等过期"的测试不可写）。

**验收**

- 假时钟：写入 TTL=1s，推进 999ms 可读、1001ms 不可读；`scan` 与 `get` 一致。
- 跨 flush / compaction / reopen：过期项仍然不可见，且 compaction 后 `sst_bytes` 下降
  （证明真的回收，不是只过滤）。
- 老库（manifest version=1）用新引擎打开可读；新库用老引擎打开报
  `FORMAT_UNSUPPORTED`（用 `git stash` 版二进制做一次对照）。
- 读路径开销：`get_hit`（100B/4KB）回退 ≤2%（内部基准，见 §7）。

### M2 备份 / 恢复

bbolt 的 `Tx.Copy` 是"整库写到一个 `io.Writer`"，badger 的 `Backup` 是"写 tar 流"。
ebony 分两个层次：

#### M2.1 目录式备份（同机、快）

```rust
impl DB {
    pub fn backup_to(&self, dst: &Path) -> Result<BackupReport, Error>;
}
```

流程（全程持写锁，语义 = "备份点之后没有写"）：

1. `flush()` 把 memtable 落盘（备份目录因此**不需要 WAL**，恢复时也不重放）。
2. 写 `dst/.partial/`：`CURRENT` + 最新 `MANIFEST` + 全部被引用 SST + 全部 vLog 段
   + `BACKUP-MANIFEST`（文件名 / 大小 / crc32c，备份自校验用）。
3. 原子收尾：`fsync(dir)` → `rename(.partial → dst/ebony-<seqno>)` → `fsync(parent)`。

**关键取舍：vLog 段必须物理拷贝；SST 可硬链接但依赖一条实现约束。**

| 文件 | id 是否复用 | 写入方式 | 能否硬链接 |
|---|---|---|---|
| `seg_id.vlog` | **会复用**（01 篇 §5："`seg_id` 复用后覆盖写，不使用 `O_APPEND`"；05 篇 GC 状态机 `Dead → Active` 即复用点） | 原地 `ftruncate` + 覆盖写 ⇒ **同一个 inode 被改写** | **禁止**，必须物理拷贝 |
| `sst_id.sst` | **会复用**（DD-044：`sst_id` 会被 GC 归还，block cache 必须随之 `drop_sst`） | `写 .tmp` → `fdatasync` → `rename`（01 篇 §6.8）⇒ 新 inode 占用旧路径 | 当前实现下**安全**（硬链接绑 inode，rename 后旧内容仍在），但这是"永不原地写 SST"的实现约束，不是格式保证 |

因此：默认策略是 **SST 硬链接（同 FS）+ vLog 物理拷贝**；一旦跨 FS，两者都退化为拷贝，
`BackupReport.bytes_copied / bytes_linked` 如实回报。同时必须补一条**不变量测试**：
"备份后源库跑一轮 `VlogGC()` + 反复新建 SST 复用 id，备份目录内所有文件 crc 不变" ——
这条测试是"硬链接安全"这个假设的唯一守卫。

`BACKUP-MANIFEST` 不是可选项：它把"段被原地改写"这类静默损坏转成 restore 时的显式
`EBONY_ERR_CORRUPT`，而不是让用户拿到一份看起来能用、内容错位的库。

`BackupReport { seqno, files, bytes_copied, bytes_linked, blocked_writes_us }`。

#### M2.2 流式备份（跨机 / 归档）

容器格式 `EBONY-BACKUP v1`（**不是**库格式，不影响 v1/v2 兼容）：

```
[magic "EBAK" u32][version u16][flags u16][seqno u64][file_count u32]
重复 file_count 次: [name_len u16][name][kind u8][len u64][crc32c u32][bytes]
[manifest_bytes_len u32][manifest_bytes][crc32c u32]
```

`kind` 区分 `manifest / sst / vlog`。恢复时先校验全部 crc 再落盘（防止半截备份被
当成可用库），落盘到 `.partial` 后原子 rename。

```rust
impl DB {
    pub fn backup_to_writer(&self, w: &mut dyn Write) -> Result<BackupReport, Error>;
    pub fn restore_from_reader(r: &mut dyn Read, dst: &Path) -> Result<RestoreReport, Error>;
}
```

C ABI：

```c
int32_t ebony_backup(ebony_db_t *, const uint8_t *dst, size_t dst_len, ebony_error_t *);
/* 流式：回调写，返回 0 继续、非 0 中止 */
typedef int32_t (*ebony_write_cb)(void *ctx, const uint8_t *buf, size_t len);
int32_t ebony_backup_stream(ebony_db_t *, ebony_write_cb cb, void *ctx, ebony_error_t *);
int32_t ebony_restore(const uint8_t *src, size_t src_len, const uint8_t *dst, size_t dst_len,
                      ebony_error_t *);
int32_t ebony_restore_stream(ebony_read_cb cb, void *ctx,
                             const uint8_t *dst, size_t dst_len, ebony_error_t *);
```

Go：`Backup(dir string)`、`BackupTo(w io.Writer)`、`Restore(src, dst string)`、
`RestoreFrom(r io.Reader, dst string)`。

**验收**

- 备份 → 恢复 → 全量 `scan` 与源库逐 key/逐 value 字节一致（10 万键 × {100B, 4KB}）。
- 备份目录在源库继续写 + 跑一轮 `VlogGC()` 之后仍然可恢复（这条专抓"段 id 复用"
  的硬链接陷阱）。
- 备份期间并发写：被阻塞（不是静默丢失）；`blocked_writes_us` 如实上报。
- 恢复中途 kill -9：目标目录里只有 `.partial`，`open` 报"库不存在"；原库不受影响。
- 流式备份的容器能被 `ebony-restore` 独立解析（不依赖 Rust 侧状态）。

### M3 游标：Seek 与反向遍历

```rust
impl DB {
    pub fn scan_range_rev(&self, lo: &[u8], hi: &[u8]) -> Result<Vec<KeyValue>, Error>;
    pub fn scan_cursor_rev(&self, lo: &[u8], hi: &[u8]) -> RevScanCursor<'_>;
}
impl ScanCursor<'_> { pub fn seek(&mut self, key: &[u8]) -> Result<(), Error>; }
impl RevScanCursor<'_> { pub fn next_batch(&mut self, n: usize) -> Result<Vec<KeyValue>, Error>; }
```

实现要点：`RevScanCursor` 与正向共用 `ScanSnapshot`（DD-083 的教训同样适用：
只冻结版本不冻结 memtable 身份会丢键），`after` 换成 `before` 排他上界。SST 反向
需要 block 内"从尾部往前解 restart"（block 未压缩时可直接倒序游标；zstd 压缩块需
整块解压后倒序 —— 与正向同为 O(block)，不引入新 IO）。

C ABI：

```c
ebony_cursor_t *ebony_cursor_new_v2(const ebony_db_t *, const uint8_t *lo, size_t lo_len,
                                    const uint8_t *hi, size_t hi_len, int32_t reverse,
                                    ebony_error_t *);
int32_t ebony_cursor_seek(ebony_cursor_t *, const uint8_t *key, size_t key_len, ebony_error_t *);
```

Go：`NewCursorRev(lo, hi)`、`(*Cursor).Seek(key)`。

**验收**

- 随机区间（含空前缀、单键、跨 SST 边界、跨 vLog 段边界）：反向结果 == 正向结果反转
  （10 万键、1000 组随机区间）。
- 反向扫描中强制 `flush`（与 `cursor_snapshot_never_loses_keys_across_flush` 同构）
  不丢键、不重复。
- 性能：100B 的 `scan_rev` ≥ 正向 `scan` 的 0.8×；4KB `seek_rev256` 与
  `seek_copy256` 同量级（3.6M / 0.40M ops/s 基线）。

### M4 序列与一层命名空间

#### M4.1 自增序列

```rust
impl DB {
    pub fn next_sequence(&self, name: &[u8], step: u64) -> Result<u64, Error>;
    pub fn set_sequence(&self, name: &[u8], value: u64) -> Result<(), Error>;
    pub fn get_sequence(&self, name: &[u8]) -> Result<u64, Error>;
}
```

实现：序列值存在**保留前缀** `\x00ebony/seq/<name>` 下，与普通 key 同一个 LSM（因此
manifest/WAL/备份/恢复全都自动覆盖，不需要第五种文件格式）。写锁内 read-modify-write
⇒ 单写者下无并发问题。崩溃语义与普通写一致：`sync_writes=true` 时不跳号不重号；
`false` 时可能回退（文档明示，与 DD-008 同一条口径）。

C ABI：`ebony_sequence_next(db, name, name_len, step, out_value, err)` + `_set` + `_get`。
Go：`NextSequence(name string, step uint64) (uint64, error)` 等。

#### M4.2 命名空间 = 前缀 + 元数据（只在绑定层）

**C ABI 不做 `ebony_namespace_t`**：那会让每个读写符号都得多一个 `ns` 参数或再造一套
符号，违背 batch-first 与"只增不改"。命名空间是**纯组合**：

- 前缀编码：`[0x01][len:u8][name]`（用保留首字节与用户 key 空间隔离，文档要求用户
  key 不以 `0x00/0x01` 开头；打开时校验并拒绝）。
- 元数据：`\x00ebony/ns/<name> → {created_at, options_json}`，用于 `list`/`exists`。
- `drop` = `drop_prefix(ns_prefix)`（复用 M1，立即回收）。

Go 与 Rust 各提供一个薄包装：

```go
func (db *DB) Namespace(name string) (*Namespace, error)   // 不存在则创建
func (ns *Namespace) Put/Get/Delete/Scan/Drop(...)
```

**验收**

- 两个命名空间同名 key 互不可见；`Scan` 不泄漏另一个命名空间与前缀之外的数据。
- `Drop` 后 `Exists=false` 且 `sst_bytes` 下降（真的删了）。
- 用户 key 首字节为 `0x00/0x01` 时 `Open` 拒绝（防止与保留前缀混淆）。

### M5 变更订阅（只从订阅时刻起）

```rust
pub struct Change { pub key: Vec<u8>, pub kind: ChangeKind, pub value: Option<Vec<u8>> }
pub struct Subscription { /* Drop 时自动注销 */ }
impl DB {
    pub fn subscribe(&self, buffer: usize, include_values: bool) -> Subscription;
}
```

硬约束（写进去，不能事后发现）：

1. **写路径同步投递、永不阻塞**：写锁内投递，队列满则**丢最旧**并累加
   `dropped_events`。任何阻塞式背压都会让写停顿，等于把订阅变成写路径的故障放大器。
2. **不追溯历史**：只能收到订阅之后的写。`since_seqno` 需要 entry 带 seqno（格式 v2）。
3. **回调里禁止调用写接口**：会自死锁（写锁重入）。文档 + `debug_assert` 双保险，
   C ABI 层在回调期间置 `in_callback` 标志，检测到重入返回 `EBONY_ERR_STALLED`。

C ABI：

```c
typedef void (*ebony_change_cb)(void *ctx, const ebony_op_t *ops, size_t n, uint64_t seqno);
ebony_subscription_t *ebony_subscribe(ebony_db_t *, int32_t include_values, size_t buffer,
                                      ebony_change_cb cb, void *ctx, ebony_error_t *);
void ebony_subscription_free(ebony_subscription_t *);
```

Go：`Subscribe(SubscribeOptions) (*Subscription, error)`，内部 goroutine 把 C 回调转成
`<-chan Event`；`Close()` 保证不再回调后才返回。

**验收**

- 顺序写 10 万条，buffer 足够时收到的 key 序列与写入序列**逐条一致**（含 delete）。
- `buffer=1` 且写压满时：`dropped_events>0`、`write` 吞吐回退 ≤5%、无死锁。
- 回调内 `panic`（Rust 侧模拟）不影响引擎，订阅被自动注销。
- 回调内调用 `put` 返回 `STALLED` 而不是死锁。

### M6 内存模式

`IoBackend` 已经抽象（`SyncIo`/`UringIo`/`FaultyFs`），新增 `MemIo` 即可复用全部
LSM 逻辑：

```rust
pub struct MemIo { /* HashMap<PathBuf, Vec<u8>> + 目录树 */ }
impl IoBackend for MemIo { ... }
```

`Options::in_memory = true` ⇒ 目录仅作逻辑命名空间，不落盘（`open_with_io` 已存在）。
C ABI 走 M0 的 `ebony_options_set_u64(EBONY_OPT_IN_MEMORY, 1)`。
Go：`Options{InMemory: true}`。

**验收**

- `strace -f -e trace=openat,write` 下无数据文件写入（只允许 `/dev/urandom` 之类的读取）。
- 容量、flush、compaction、GC、`stats()` 全部与磁盘模式一致（同一套测试换 backend 跑）。
- 备份到磁盘（M2）从内存库可用 ⇒ 内存库也有数据出口。

## 6. 里程碑与 DoD

| 里程碑 | 内容 | DoD |
|---|---|---|
| **M0** | options 句柄、目录锁、只读打开、打开超时、当前视图快照、`stats`/`verify`/`vlog_gc` 导出 | 新增符号：`ebony_options_*`（6）+ `ebony_db_open_with_options[_at]`（2）+ `ebony_snapshot_*`（5）+ `ebony_stats`/`ebony_verify`/`ebony_vlog_gc`（3）；Go 全量封装；`dir_lock.rs`、`readonly_open.rs`、`snapshot_view.rs` 通过；ABI 二进制兼容（老符号 `nm` 对照）；100B/4KB 基线回退 ≤2% |
| **M1a** | `drop_range` / `drop_prefix` | 区间删除后 `sst_bytes` 立即下降；大区间返回 `STALLED` 并给出可操作 message；崩溃点矩阵（删除中断）恢复后库可用 |
| **M1b** | TTL（kind 4/5 + manifest version=2） | 假时钟用例全过；老库可读、新库老引擎报 `FORMAT_UNSUPPORTED`；读路径回退 ≤2% |
| **M2** | 备份 / 恢复（目录式 + 流式） | 往返逐字节一致；源库 GC 后备份仍可恢复；`kill -9` 只留 `.partial` |
| **M3** | `seek` / 反向游标 | 正反向逐条互为反转（1000 组随机区间）；中途 flush 不丢不重；性能 ≥0.8× 正向 |
| **M4** | 序列 + 前缀命名空间 | 命名空间隔离；`Drop` 立即回收；序列重启连续；用户 key 前缀校验 |
| **M5** | 订阅（从当前起） | 顺序一致；满队列丢最旧且写不回退；回调重入检测 |
| **M6** | 内存模式 | 无落盘（strace 证明）；同一套测试换 backend 全过；可备份到磁盘 |

依赖关系：`M0.1（options 句柄）→ 其余全部`（`read_only`/`in_memory`/护栏参数都走它）；
`M1a（drop_range）→ M4.2（namespace.drop）`；`M2 → M6`（内存库的出口）。
`M3`、`M5` 与其它项无依赖，可并行。

## 7. 验收与性能不回归

基线取自 [三方报告](../bench/2026-12-15-ebony-vs-bbolt-badger.md)（10 万键、3 轮中位数、
CV 多数 <10%）：

| 工作负载 | 100B（ops/s） | 4KB inline / vlog（ops/s） |
|---|---|---|
| `write`（batch=256） | 1,075,387 | 95,033 / 251,156 |
| `write_sync` | 1,973 | 1,659 / 980 |
| `get_hit` | 402,706（p50 2µs / p99 4µs） | 149,485（4/20µs）/ 289,221（2/9µs） |
| `get_miss` | 1,155,662 | 1,257,512 / 1,418,375 |
| `multiget` | 700,525 | 289,800 / 295,353 |
| `scan_copy` | 2,603,068 | 424,940 / 487,632 |
| `seek_copy256` | 3,629,891 | 399,965 / 473,887 |
| `mixed_90r10w` | 440,560 | 39,529 / 198,810 |
| `get_hit_conc4` | 832,006 | 422,998 / 426,361 |

规则：

1. 每个里程碑合并前跑 `bench/three-way` 的 100B 与 4KB 两个尺寸 × 全部 workload。
2. **回退 ≤3% 视为噪声**（CV 已普遍 5~30%）；**>5% 必须在 PR 里给出解释**，否则回退。
3. 新增能力必须带自己的基准，不许"只测功能不测成本"：

| 新增能力 | 基准 | 门槛 |
|---|---|---|
| `drop_prefix` | 删 10GB 前缀的耗时与写锁持有时间 | 写锁持有 ≤2s/GB；`sst_bytes` 立即下降 |
| TTL | `get_hit`/`scan_copy` 开/关 TTL 的 Δ | ≤2% |
| 备份 | GB/s 与 `blocked_writes_us` | ≥200MB/s（同 FS，SST 硬链接）；暂停写 ∝ 数据量 |
| 反向扫描 | `scan_rev` vs `scan` | ≥0.8× |
| 订阅 | 写吞吐（订阅开/关）+ 丢事件率 | 回退 ≤5% |
| 内存模式 | 与磁盘模式同 workload 的比值 | 写 ≥1.5×（去掉 fsync 与盘） |

4. 每个 C ABI 新符号都要在 `capi/capi_smoke.c` 里有调用，并在远程 Linux 上跑一次
   valgrind（DD-081 的既有流程）。

## 8. 风险与取舍

| 风险 | 影响 | 对策 |
|---|---|---|
| 目录锁改变打开行为 | 现有用户多进程共用目录（本来就错）会开始报错 | 错误码 `LOCKED` + message 明确"另一个进程持有"；CHANGELOG 标 Breaking |
| 只读打开在"无锁的旧版本库"上仍可能读到并发写 | 数据不一致 | 只读打开也要求 `LOCK_SH`；对无锁老版本目录直接拒绝（`FORMAT_UNSUPPORTED`） |
| `drop_range` 长时间持写锁 | 写停顿 | `drop_range_max_bytes` 护栏 + 分批建议；benchmark 钉住 ≤2s/GB |
| TTL 使 manifest version 升到 2 | 老引擎拒读新库 | 只升 version 不升 SST 布局；`FORMAT_UNSUPPORTED` 明确；提供 `ebony-migrate --to-v1`（只有无 TTL 数据时才允许） |
| 备份硬链接 vLog 段 | 源库 GC 复用段 id 后原地覆盖，备份静默损坏 | 段文件一律物理拷贝（01 篇 §5 的"复用后覆盖写"）；SST 的硬链接安全由 §M2.1 的不变量测试守卫；`BACKUP-MANIFEST` 全量 crc 校验 |
| 订阅回调跨 FFI | 死锁 / 重入 / panic 穿透 | 非阻塞投递 + `in_callback` 重入检测 + `catch_unwind` |
| Options setter 数值枚举 | 绑定侧硬编码错位 | `field` 常量在 `capi/ebony.h` 与各绑定**同一份**生成/校验；加 `ebony_options_field_count()` 供绑定自检 |
| 指标 JSON 无 schema | 用户解析脆弱 | `stats` 里带 `"schema": 1`；只增字段不改语义 |

## 9. DD 登记（待写入 `docs/design/detailed/README.md`）

| 编号 | 标题 | 归属 |
|---|---|---|
| DD-093 | 目录独占锁与只读打开：`LOCK` + `flock`，只读走 `LOCK_SH`，WAL 只在内存重放 | M0 |
| DD-094 | 跨语言可观测契约用 JSON 而非 `repr(C)` 结构体：`stats`/`verify`/`vlog_gc` 三个符号 + schema 版本 | M0 |
| DD-095 | TTL 用 `RefKind` 空位（4/5）+ payload 前 8B 过期时间，manifest version 1→2 | M1b |
| DD-096 | 范围删除必须是物理删除：v1 无 seqno ⇒ 墓碑无法表达"比区间内所有版本都新" | M1a |
| DD-097 | 备份容器 `EBONY-BACKUP v1`；SST 可硬链接、vLog 段必须物理拷贝（段 id 会复用） | M2 |
| DD-098 | 订阅是"从订阅时刻起"的非阻塞投递：满队列丢最旧，不追溯历史（追溯需 seqno，属 v2） | M5 |
| DD-102 | manifest `version` 是**能力序号、只增不复用**：1 基线 / 2 TTL（kind 4/5）/ 3 逐条 seqno；引擎接受 ≤ 自身支持版本，更高版本报 `FORMAT_UNSUPPORTED`。编号一次分配到底，避免两立项落地顺序决定含义 | M1b + 格式 v2 |
| DD-103 | M0 公开的 `Snapshot` 只承诺"当前视图冻结"：不提供 `snapshot_at`/`seqno()`，避免在无逐条 seqno 的格式上造出不可靠的时间点读 | M0 |

## 10. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-15 | v1.0 | 首版：从三方对比的能力差集立项；按"是否触碰格式"分 A/B/C 三档；C 档（快照读/异步提交/流式迭代器）单独立项；发现"无目录锁"这一生产红线 |