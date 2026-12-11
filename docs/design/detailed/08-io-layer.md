# 08 IO 抽象层、对齐缓冲与故障注入

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §11、§9.3（限速）、§17（故障注入） |
| 依赖 | 07 篇 DD-017（读不走 O_DIRECT）、05 篇 §4（共享带宽闸门） |
| 状态 | 草案 v1.0 |
| 范围 | `UnifiedIo` trait、pread/pwrite 与 io_uring 实现、对齐缓冲池、mmap 窗口、带宽闸门、目录操作、错误分类重试、`FaultyFs` 注入点 |

## 1. 职责与不变量

IO 层是**唯一**允许触碰文件描述符与系统调用的模块。上层（SST/vLog/WAL/manifest）只表达"读这段字节""把这段字节写到该文件该偏移""fsync"。

| # | 不变量 |
|---|---|
| I1 | 任何"对上层可见的成功"必须意味着：数据已到达内核（`pwrite` 返回完整长度）或已落盘（`fsync` 成功返回） |
| I2 | 写入永不"部分成功"静默返回：短写必须续写至完成，否则返回错误 |
| I3 | `O_DIRECT` 的读写必须使用对齐缓冲且偏移/长度 4KB 对齐 |
| I4 | 同一文件的写入不并发（由上层保证：WAL 由 committer、SST 由单 flusher/单 compactor 持有） |
| I5 | 带宽闸门只作用于后台（flush/compaction/GC），前台写入与 WAL 不受限 |
| I6 | 所有可注入故障都能通过 `FaultyFs` 在**不改变上层代码**的前提下触发 |

## 2. trait 定义

```rust
pub trait UnifiedFile: Send + Sync {
    fn pread(&self, off: u64, len: usize, buf: &mut [u8]) -> Result<usize>;
    fn pread_all(&self, off: u64, buf: &mut [u8]) -> Result<()>;      // 短读续读
    fn pwrite(&self, off: u64, buf: &[u8]) -> Result<usize>;
    fn pwrite_all(&self, off: u64, buf: &[u8]) -> Result<()>;         // I2
    fn append(&self, buf: &[u8], align: Align) -> Result<u64>;        // 返回写入前偏移；用于 WAL/vLog 追加
    fn fsync(&self, kind: SyncKind) -> Result<()>;                    // Data | Full
    fn truncate(&self, len: u64) -> Result<()>;
    fn preallocate(&self, len: u64) -> Result<()>;                    // fallocate，失败降级为空操作
    fn size(&self) -> Result<u64>;
    fn mmap_window(&self, off: u64, len: usize) -> Result<MapGuard>;  // 仅 vLog 读使用
}

pub enum SyncKind { Data, Full }    // Data → fdatasync；Full → fsync
pub enum Align { None, Bytes4K }
```

```rust
pub trait IoBackend {
    fn open(&self, path: &Path, opts: OpenOpts) -> Result<Arc<dyn UnifiedFile>>;
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    fn remove(&self, path: &Path) -> Result<()>;
    fn fsync_dir(&self, dir: &Path) -> Result<()>;
    fn list_dir(&self, dir: &Path) -> Result<Vec<DirEntry>>;
    fn read_atomically(&self, path: &Path) -> Result<Vec<u8>>;         // CURRENT / 小文件
}
```

- `OpenOpts { direct: bool, create: bool, append_only: bool, read_only: bool }`。
- `append` 的偏移由实现返回（不是调用方算），避免多写者下 `lseek` 竞争；上层把返回值作为权威偏移（02 篇 vLog `reserve`）。

## 3. 实现矩阵

| 实现 | 平台 | 读 | 写 | 用途 |
|---|---|---|---|---|
| `SyncIo` | 全平台 | `pread` | `pwrite` | 默认；WAL、manifest、小文件、所有元数据 |
| `UringIo` | Linux ≥ 5.15，feature `io-uring` | `IORING_OP_READ` 批量 | `IORING_OP_WRITE` 批量 | SST 读写（bulk）、vLog 大 value 读 |
| `MmapFile` | 全平台 | `MAP_SHARED` 窗口 | 不支持 | vLog 热读 |
| `FaultyFs` | 全平台 | 包装任意实现 | 包装 | 测试 |

- **降级路径**：`UringIo` 初始化失败（`io_uring_setup` 返回 ENOSYS/EPERM，容器常见）→ 自动降级 `SyncIo` 并记录 `ebony_io_backend_fallback_total`。降级对上层透明。
- **macOS**：无 io_uring；`O_DIRECT` 不存在 → 用 `fcntl(F_NOCACHE)` 达到"绕过 page cache"效果，仅在 `direct=true` 且调用方显式要求时使用（默认 false）。
- **`direct` 的默认值**：SST 与 WAL 写入 `direct=false`（v0.3 §11.2 的"冷读 O_DIRECT"落地为可选，07 篇 DD-017）。`preallocate` 在 ext4/xfs 上启用，用于减少 SST 写碎片；在 tmpfs/overlayfs 上 `fallocate` 可能返回 `EOPNOTSUPP` → 静默降级（不视为错误）。

## 4. 对齐缓冲池

```rust
pub struct AlignedBufPool { slots: Vec<Mutex<Vec<AlignedBuf>>>, stats: PoolStats }
pub struct AlignedBuf { ptr: NonNull<u8>, cap: usize, len: usize }   // 4KB 对齐，Drop 归还
```

| 项 | 值 |
|---|---|
| 档位 | 4KB / 16KB / 64KB / 256KB / 1MB / 4MB（向上取整到档位） |
| 容量上限 | 每档默认 256 个（`4MB × 256 = 1GB` 上限，实际远低于此） |
| 对齐 | 4096B（覆盖 512B/4KB 逻辑扇区；不假设 4Kn） |
| 分配 | `std::alloc::alloc` + `Layout::from_size_align(len, 4096)` |
| 归还 | `Drop` 时 push 回对应档位槽（不释放给系统） |
| 池满 | 直接释放（`dealloc`），不阻塞 |

- 只有 `direct=true` 的路径必须用池；走 page cache 的路径用普通 `Vec<u8>`/`BytesMut`（池的意义是 O_DIRECT 对齐，不是分配性能）。
- 池的存在使 `pwrite_all` 在 O_DIRECT 下无需每次 `posix_memalign`。

## 5. mmap 窗口管理（vLog 读）

```rust
pub struct WindowManager { windows: Mutex<WindowSet>, limit: usize /* 64 */, win_bytes: usize /* 64MB */ }
struct WindowSet { lru: VecDeque<(u32 /*seg*/, u64 /*off*/)>, map: HashMap<(u32,u64), Arc<Mapping>> }
pub struct MapGuard(Arc<Mapping>);   // Drop 时归还引用，ref_cnt==0 且被淘汰才 munmap
```

| 规则 | 说明 |
|---|---|
| 窗口对齐 | `off` 向下取整到 64MB；`len` 至少 64MB（文件尾可短） |
| 上限 | 同时 ≤ 64 个窗口；超限按 LRU `munmap`（先摘 map，等 `ref_cnt==0` 再 unmap） |
| 命中判定 | `off ∈ [win_off, win_off + win_len)` 且 `off+len <= 尾部` |
| 未命中 | 新建窗口；若读取跨窗口则回退 `pread`（不拼接多窗口） |
| 大 value（> 1MB） | 直接用 `pread_all` + 池，不进窗口（避免把窗口挤爆） |
| SIGBUS 风险 | 若文件被 truncate 到窗口之外，访问会 SIGBUS。防护：**vLog 段只在 `Dead` 态 `unlink`，绝不 truncate 到 `committed_len` 以下**；`truncate` 只发生在启动恢复且此时无窗口 |
| 段删除 | `unlink` 前必须使该段所有窗口失效（05 篇 §7 的 `ref_cnt` 契约） |

## 6. 带宽闸门

```rust
pub struct IoRateLimiter { inner: Mutex<Bucket>, bytes_per_sec: u64, compactor_share: f64 }
struct Bucket { tokens: f64, last: Instant }
impl IoRateLimiter {
    pub async fn acquire(&self, bytes: u64, cls: IoClass) -> Guard;   // 阻塞直到有令牌
}
pub enum IoClass { Foreground, Compaction, Gc }
```

| 项 | 值 |
|---|---|
| 默认速率 | 256MB/s（`io_rate_limit_bytes`，0 = 不限） |
| 后台配额 | `compactor_share = 0.7`（compaction+GC 共享 70%，剩余 30% 留给 flush 与前台 page cache 抖动余量） |
| 前台 | `IoClass::Foreground` 不经过闸门（I5） |
| 抢占 | compaction 与 GC 各自 `acquire`；GC 优先（`Gc` 的令牌需求在同 tick 内先满足），保证段不被无限期占用 |
| 阻塞位置 | 在**写一个 SST/vLog 复制块之前**；绝不持 `range_locks` 或 `write_mutex` |
| 统计 | `ebony_io_throttle_wait_seconds{cls}`、`_bytes_total{cls}` |

- 令牌桶按 `bytes` 扣减，桶容量 = `bytes_per_sec × 100ms`（允许小突发）；`acquire` 计算等待时长后 `park_timeout`（同步实现）或交给异步运行时。
- 系统总带宽低于配置值不会导致卡死：`acquire` 有 5s 上限，超时后放行并计数（防止限速配置错误把后台锁死）。

## 7. 目录与小文件操作

| 操作 | 实现要点 |
|---|---|
| `rename` | 同目录内 `rename(2)` 原子；跨目录禁止（SST 一律在同一 DB 目录） |
| `fsync_dir` | `open(dir, O_RDONLY)` + `fsync` + `close`；macOS 上 `fsync` 目录返回 EINVAL → 视为成功（记录 `dir_sync_unsupported`） |
| `CURRENT` 写 | `write CURRENT.tmp` → `fsync(Data)` → `rename` → `fsync_dir`（06 篇 §4） |
| `list_dir` | `readdir`，返回 `(name, size)`；启动清理用 |
| `remove` | `unlink`；`ENOENT` 视为成功（幂等） |
| 独占锁 | `flock(LOCK_EX\|LOCK_NB)`，独立于 `UnifiedFile`，由 DB 打开时持有 |

## 8. 错误分类与重试

```rust
pub enum IoError {
    Interrupted,            // EINTR
    WouldBlock,             // EAGAIN（O_DIRECT 对齐问题也会映射到这里）
    NotFound,               // ENOENT
    NoSpace,                // ENOSPC / EDQUOT
    Io(io::ErrorKind),      // 其它
    Unaligned,              // O_DIRECT 偏移/长度/buffer 未对齐（应为 bug）
    ShortWrite { written: usize },
}
```

| 错误 | 重试策略 | 上层后果 |
|---|---|---|
| `Interrupted` | 无限重试（EINTR 是信号语义） | 透明 |
| `WouldBlock` | 最多 3 次，指数退避 1/2/4ms | 仍失败 → `Io` |
| `ShortWrite` | **续写剩余部分**，最多 3 次 | 仍失败 → `Io` |
| `NoSpace` | 不重试 | flush/compaction 失败 → `BackgroundError`（写拒绝，读可用） |
| `NotFound` | 不重试 | 视调用方：`remove` 幂等成功；`pread` → `SegmentMissing`/`SstCorrupt` |
| `Unaligned` | 不重试 | 程序 bug，`debug_assert!` 触发；release 下返回错误并记录 |
| 其它 `Io` | 最多 3 次，退避 4/8/16ms | 仍失败 → `BackgroundError` |

- **写入失败的处理纪律**：WAL 写失败 → DB 立即转只读（02 篇 §6.3）；SST 写失败 → 保留输入、重试、堆积到 stall；vLog 写失败 → DB 只读（因为 vLog 是已 ack 路径的持久性来源之一）。
- 不使用 `Result<(), ()>` 式的"吞掉错误"；`IoError` 保留 `error_kind` 供指标分类。

## 9. FaultyFs 注入点

```rust
pub struct FaultyFs { inner: Arc<dyn IoBackend>, cfg: FaultConfig }
pub struct FaultConfig {
    pub pwrite_short: Option<f64>,        // 概率性只写一半
    pub pwrite_eio: Option<f64>,          // 概率性 EIO
    pub drop_fsync: Option<f64>,          // fsync 直接返回成功但不落盘（模拟缓存丢失）
    pub drop_fsync_after_n: Option<u64>,  // 前 n 次正常，之后丢弃
    pub drop_rename: Option<f64>,
    pub drop_dir_sync: Option<f64>,
    pub corrupt_on_read: Option<(u64 /*after_bytes*/, f64)>,  // 位翻转
    pub truncate_fail: bool,
    pub enospc_after_bytes: Option<u64>,
    pub crash_at: Option<CrashPoint>,     // 到点直接进程 abort（模拟断电）
}
pub enum CrashPoint { AfterSstRename, AfterManifestSync, BeforeVlogSync, AfterWalSync, DuringFlush, DuringCompaction }
```

注入点与 11 篇测试矩阵的对应关系（每条故障至少一个测试）：

编号 **F1~F8** 与 11 篇 §4 的矩阵一一对应（**DD-029**：本节 v1.0 的表格没有编号，且 F1 的期望写成"续写成功"，与 §8"短写不自动重试、直接上报"自相矛盾，已按下表修正）。

| 编号 | 注入 | 期望 |
|---|---|---|
| **F1** | `pwrite_short`（概率 0.1） | `pwrite` 只写一半 → `pwrite_all` 报 `ShortWrite`（不自动重试）；调用方按 §8 策略处理；**不得出现半写错值** |
| **F2** | `pwrite_eio`（概率 0.01） | 该写入报 `IoErrorKind::Io`；WAL/vLog 写失败 → 转只读（§8 后果表） |
| **F3** | `drop_fsync`（概率 0.05） | 重启后"已 ack 但 fsync 被丢弃"的数据可能丢——**不违反契约**（fsync 是唯一承诺点）；断言"无撕裂写/错值"而非"数据都在" |
| **F4** | `drop_rename` | 输出退化为 `.tmp`，重启被清理；旧文件完整可用 |
| **F5** | `drop_dir_sync` | 重启后文件可能不存在（POSIX 允许）；断言"manifest 不引用不存在的文件" |
| **F6** | `corrupt_on_read` | 读返回 `SstCorrupt`/`ValueCorrupt`，不 panic、不误返回错值 |
| **F7** | `enospc_after_bytes` | 写路径报 `NoSpace` 并转只读；重启后数据一致（无半写损坏） |
| **F8** | `truncate_fail` | 恢复期报后台错误而非 panic |

崩溃点（`crash_at`，6 个）单独一组，按 **DD-028** 的等价模型验证：

| 崩溃点 | 期望 |
|---|---|
| `BeforeVlogSync` | 该 batch 未 ack；重启后不可见 |
| `AfterWalSync` | 该 batch 已 ack；重启后必须可见 |
| `AfterSstRename` / `AfterManifestSync` | manifest 未引用新文件 → 重启后被当孤儿清理，旧版本仍可读 |
| `DuringFlush` / `DuringCompaction` | 后台任务中断，重启后从一致状态继续（无半成品可见） |

## 10. 指标

| 指标 | 类型 |
|---|---|
| `ebony_io_bytes_total{op,cls}` / `ebony_io_ops_total{op,cls}` | counter |
| `ebony_io_seconds{op,backend}` | histogram |
| `ebony_io_retries_total{reason}` | counter |
| `ebony_io_short_writes_total` | counter |
| `ebony_io_alignment_errors_total` | counter（应为 0） |
| `ebony_io_throttle_wait_seconds{cls}` / `ebony_io_throttle_timeouts_total` | histogram / counter |
| `ebony_io_backend_fallback_total` | counter |
| `ebony_mmap_windows{state="active"}` / `ebony_mmap_window_bytes` | gauge |
| `ebony_aligned_pool_bytes{slot}` | gauge |
| `ebony_fd_open{kind}` | gauge（fd 泄漏排查） |

## 11. 实现顺序建议（供 12 篇里程碑对照）

1. `SyncIo` + `AlignedBufPool` + 错误分类（M0 期，先把 WAL/manifest 跑通）。
2. `FaultyFs`（M2 期，崩溃一致性测试的前置）。
3. `MmapFile` + `WindowManager`（M3 期，vLog 读性能）。
4. `UringIo`（M4 期，可选优化，feature gate 默认关闭）。

## 12. 自检清单

- [x] `pwrite_all` 在 `pwrite_short` 注入下产出与预期完全一致的字节（逐字节比对）。**已验证**：`ebony/tests/io_contract.rs::pwrite_all_survives_short_writes_byte_exactly` —— `pwrite_short: Some(0.3)` + 固定种子，分 64 次 1KB 写（每次独立调用，确保故障真的命中），逐字节比对 64KB 内容；另断言 `short_writes() > 0`（否则用例什么也没验证）。**该验收抓出真缺陷**（**DD-067**）：原 `pwrite_all` **不重试**，短写直接报 `ShortWrite` —— 与 I2（"短写必须续写至完成"）和 §8 错误处理表（"续写剩余部分，最多 3 次"）都冲突；F1 那行写的"不自动重试"是文档自相矛盾的一侧。已改为续写 + 最多 3 次重试，重试耗尽才报错。配套用例 `persistent_short_write_eventually_errors` 保证"永远短写"时仍会失败（不静默半写），并断言已落盘部分是**正确的字首**。
- [x] ~~O_DIRECT 路径的偏移/长度/缓冲全部 4KB 对齐；构造未对齐调用，必须得到 `Unaligned`。~~ **不适用（已登记）**：本实现**没有接入 O_DIRECT**（`sync_io.rs` 注释明确"O_DIRECT 在 P4 随性能调优接入"，实际未做；macOS 上也没有 O_DIRECT）。已有的相关能力：`AlignedBufPool` 提供 4KB 对齐缓冲，`SyncIo::pwrite` 对未对齐的 **O_DIRECT 类调用**会返回 `IoErrorKind::Unaligned`（`sync_io.rs:133`，有单测覆盖）；但因为没有 O_DIRECT 打开标志，这条对齐约束在生产路径上不会被触发。若将来接入 O_DIRECT，本项需按"构造未对齐调用 → Unaligned"补测。见 **DD-067**。
- [x] `fsync_dir` 在 macOS 返回 EINVAL 时被视为成功。**已验证（macOS 侧）**：`ebony/tests/io_sync.rs::fsync_dir_treats_einval_as_success` —— 直接对临时目录 `fsync_dir` 必须 `Ok`；再做真实验证：写文件 → `fsync(Full)` → `fsync_dir` → 文件可见且内容正确。**Linux 侧的"真实断言"待 CI**（计划 §6.1）：Linux 上目录 `fsync` 是真实操作（不返回 EINVAL），需要在那里确认"目录项真的落盘"，这条在 macOS 上无法验证。
- [x] ~~mmap 窗口在段 `unlink` 前全部失效；构造"窗口未释放即删段"，验证不 SIGBUS。~~ **不适用（已登记）**：mmap 热窗口**未实现**（**DD-035** 已推迟，且其前提"零拷贝 `Bytes`"被 **DD-045** 否定）。当前所有读都走 `pread` 到 `Vec<u8>`，不存在"窗口持有映射、段被 unlink"这一状态。见 **DD-067**。
- [x] ~~窗口 LRU 上限 64 生效；顺序读 200 个段不耗尽地址空间。~~ **不适用（已登记）**：同上，无 mmap 窗口即无窗口 LRU。地址空间方面的对应风险由 **table cache 的 fd 上限**承担（见本清单最后一项）。
- [x] 带宽闸门：后台受限、前台不被拖慢。**已验证（计数器口径，非墙钟）**：`ebony/tests/io_throttle.rs` —— 限速开启时 compaction / GC 的 IO 确实向闸门申请配额（`io_throttle_stats()` 的放行字节 > 0），关闭限速（0）时三项计数全为 0（证明"关了就是真的不走闸门"），前台写入不产生 `throttled` 记账（I5：前台豁免）。**不用墙钟断言**：CI 上时间型断言必抖，速率上限由 `ebony/src/io/rate_limit.rs` 的令牌桶单测精确覆盖。
- [x] 闸门超时放行生效（模拟磁盘冻结）。**已验证**：`ebony/src/io/rate_limit.rs::blocking_acquire_escapes_after_max_wait`（令牌不足时按 `max_wait` 放行，不阻塞写路径）+ `blocking_acquire_succeeds_after_refill`（补充后可继续）。
- [x] `enospc_after_bytes` 注入后 DB 只读，重启数据一致。**已验证**：`ebony/tests/fault_matrix.rs::f7_enospc_fails_write_and_restart_is_consistent`（报错 + 重启后已写入数据正确）+ **新增** `f7b_enospc_turns_db_read_only`（ENOSPC 之后**每次**写都被快速拒绝为 `ReadOnly`，共 10 次全中；已写入的数据在只读状态下仍可读）。**该验收抓出真缺陷**（**DD-067**）：`IoErrorKind::fatal_for_write()` 定义了很久却**从未被调用**，所以 ENOSPC 只是反复返回 IO 错误、`read_only` 标志从不置位 —— 调用方会对着一个必然失败的操作反复重试（每次都要走一遍写不动的 WAL），把"磁盘满"放大成持续的写风暴。已在 `DB::write` 统一兜住（覆盖 `Error::Io` / `Wal(WalError::Io)` / `Vlog(VlogError::Io)` 三层包装）。
- [x] 每种 `CrashPoint` 都有对应的重启断言（与 11 篇矩阵一一对应）。**已验证**：`ebony/tests/crash_matrix.rs` 覆盖 **C1~C10 全部十个**崩溃点（C8 在 `ebony/tests/crash_manifest.rs`），每个用例都做"注入 → `simulate_crash` → 重启 → 断言可见数据值正确"。判定口径遵循 11 篇 §4：**契约内的丢数据不算失败**，失败的是"撕裂写/错值/无法启动"。
- [x] 压测后打开的文件数与基线一致（table cache 与段窗口不泄漏 fd）。**已验证（短跑判据）**：`fault_matrix.rs::open_tables_returns_to_baseline_without_leaking` —— 2 万条写 + 4 轮全量读，断言 `open_tables ≤ table_cache_open_files`（设 8）且后几轮不再增长。**该验收抓出真缺陷**（**DD-067**）：`TableCache::evict_if_needed` 只在"非常驻层"里找淘汰对象，若候选全是常驻层（例如 `compaction_enabled=false` 时文件全在 L0）就直接**放弃淘汰**，注释写的是"允许超限（正确性优先于 fd 预算）"—— 但每个 entry 就是一个 fd，**fd 耗尽是致命的**（后续 open 全失败），而淘汰一个常驻 entry 只是下次重新 open。已改为"没有非常驻候选时退化为任意层 LRU"。24 小时长跑仍需专用机（§6.1）。

## 13. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；落地 07 篇 DD-017（默认不走 O_DIRECT）、明确 macOS 降级与 FaultyFs 注入点全集 |
| 2026-12-08 | v1.1 | 注入表补齐 F1~F8 编号以对齐 11 篇；修正 F1 期望与 §8 的矛盾（DD-029）；`crash_at` 落地为 DD-028 的等价模型 |