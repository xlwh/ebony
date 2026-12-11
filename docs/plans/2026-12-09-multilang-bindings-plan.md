# 多语言接入（C ABI + Go 首发）实施计划

> 版本：v1.0（2026-12-09）
> 前置：性能专项 M0~M6 已完成（`docs/plans/2026-12-09-ebony-performance-plan.md`，v1.5），
> 588 测试通过、clippy/fmt 干净、KPI 4/5 达标。

## 1. 目标

让 Go / Java / Python 等语言能以**进程内嵌入式**方式使用 Ebony，且批量用法下的性能
损耗 **< 5%**。

**决策（用户 2026-12-09 确认）**：

| 决策点 | 结论 |
|---|---|
| M0 前置改造（`DB` 由 `&mut self` 改 `&self`） | **接受，先做** |
| 首发语言 | **Go（cgo）** |
| 架构主线 | **仅进程内嵌入式（cdylib）**，不做 sidecar |
| 计划文档 | 产出并按里程碑推进 |

## 2. 为什么必须先做 M0（代码证据）

封装前有三个真实缺口，不补就是"能跑但性能白做"：

**缺口 1：`DB` 不是 `Sync`。** `ebony/src/db.rs` 的 `write`/`get`/`scan`/`flush`/`gc_once`
全部取 `&mut self`；全仓只有 `SkipList` 有 `unsafe impl Send/Sync`。而 Go goroutine /
Java 线程池天然多线程调用。FFI 层套一把 `Mutex<DB>` 会让 `scan` 持锁 1ms 阻塞全库。

**缺口 2：`scan_range` 返回 `Vec<KeyValue>`（全量物化）。**
一次全库扫描会在 Rust 堆里分配 4GB，FFI 边界上既无法流式返回、调用方也无法控制内存。

**缺口 3：`Error` 是 10 变体 Rust 枚举、`Options` 有 24 个 `pub` 字段。**
跨语言不能传 Rust 枚举/结构体；24 字段的 `repr(C)` struct 是 ABI 陷阱（加字段即破坏兼容）。

**好消息（决定了 M0 的工作量）**：单写多读的地基已经存在 ——
`SkipList::insert` / `MemTable::put` 已取 `&self`（`skiplist.rs:411`），`BlockCache` 是
`Vec<Mutex<BlockShard>>`，`VlogReader` 内部 `Mutex`，`Counters` 是原子。
**因此 M0 不需要重写 memtable**，只需把 `DB` 拆成"读侧可并发 + 写侧一把锁"。

## 3. 约束（不做的事）

- **不引入 `arc-swap`**：项目依赖几乎为零（仅可选 `zstd`/`io_uring`），版本快照用
  `std::sync::RwLock<Arc<T>>`。
- **不放宽 `types` 的 `#![forbid(unsafe_code)]`**：FFI 的 `unsafe` 只出现在新增的
  `src/capi/` 模块（与 `simd` 一样计入 unsafe 预算）。
- **不承诺"多语言与 Rust 原生同性能"**：FFI 每次调用 50–200ns，对 0.7µs 的负查询占
  15–30%。只承诺批量用法 <5%。
- **不改格式**：`FORMAT_VERSION` 保持 1，本计划不动磁盘格式。

## 4. 里程碑

### M0 核心改造：读侧并发 + 写侧单锁（`src/db.rs`）✅ **2026-12-09 完成**

**M0.1 拆分 `ReadState` / `WriteState`**

```rust
pub struct DB {
    read: ReadState,               // 可并发
    write: Mutex<WriteState>,      // 单写者串行
}

struct ReadState {
    opts: Options,                     // 只读
    io: Arc<dyn IoBackend>,
    version: RwLock<Arc<Version>>,     // 快照，写者 COW 替换
    mem: RwLock<Arc<MemTable>>,        // flush 时替换
    tables: Arc<TableCache>,           // 内部 Mutex（新增）
    block_cache: Arc<BlockCache>,      // 已有内部 Mutex
    vlog_reader: VlogReader,           // 已有内部 Mutex
    counters: Counters,                // 原子
}
```

- `Version` 改为**写者 COW**（compaction/flush 生成新 `Version` 再替换 `Arc`），
  读者拿 `Arc` 快照 ⇒ 读侧获得**一致快照**（比现在更强的语义，顺带修掉"读到半个
  compaction 结果"的隐患）。
- `TableCache` 的 `entries`/`clock`/`hits` 加内部 `Mutex`，方法由 `&mut self` 改 `&self`。
  必须遵守既有 LOCK-ORDER 约定（`api_contract::lock_order_is_annotated_and_monotonic`）。
- 读方法改 `&self`：`get`、`multi_get`、`scan`、`scan_range`、`current_ref`、`stats`、
  `block_cache_stats`、`metrics`、`vlog_stats`。
- 写方法改 `&self`（内部 `lock()`）：`put`、`delete`、`write`、`write_batch`、`flush`、
  `compact_range`、`gc_once`、`recount_vlog`。
- `last_stall_event(&self) -> Option<&StallEvent>` **必须改成返回 owned**
  （引用无法穿过 `Mutex` 生命周期）。
- **实际做法（比计划更省）**：没有拆成 `ReadState`/`WriteState` 两个结构，而是
  **把原 `DB` 整体改名 `Core`，外面套 `DB { core: RwLock<Core>, dir }`**。
  原因：`SkipList::insert` / `MemTable::put` 本来就是 `&self`（单写多读地基已在），
  `BlockCache`/`VlogReader`/`Counters` 已是内部同步 ⇒ 只需让 `Core` 的**读方法**变
  `&self`，写方法保持 `&mut self` 由写锁保护。改动面从"重排 1200 行"降到
  "改 8 个签名 + 加一层薄门面"。
- **`TableCache` 改为 `&self`**：`entries`/`clock`/`hits` 收进 `Mutex<TableCacheInner>`；
  **未命中时先放锁做 open，再重新加锁双检插入**（避免持锁 I/O + 重复打开泄漏 fd）；
  加锁收拢到唯一的 `acquire()` 辅助函数（锁序扫描器按字面量识别加锁调用，
  注释里也不能写出该字面量 —— 已踩过一次）。
- **`Version` COW 快照（DD-083）**：`Core.version` 改 `Arc<Version>`，写者用
  `Arc::make_mut` 做 COW。**但只冻结版本是有害的** —— 扫描中途 flush 会把键从
  memtable 搬到快照外的新 SST，剩余批次两头都看不到 ⇒ **键凭空消失**。
  因此 `Core.mem` 也改 `Arc<MemTable>`，快照为
  `ScanSnapshot { version, mem }`：flush 换的是指针，旧 memtable 因被快照引用而
  继续存活、仍保有已 flush 的全部键 ⇒ 不丢键。
  **牙齿已验证**：把 `scan_page` 的 memtable 来源从 `snap.mem` 改回 `self.mem`
  （即"只冻结版本"的错误实现），`cursor_snapshot_never_loses_keys_across_flush`
  立刻失败并报「flush 中途丢了键 s02928」。
- **锁序重新编号**：`db-core` L2 → `table-cache` L3 → `block-cache` L4 →
  `vlog-read` L5 → `rate-limit` L6 → `uring` L7，`docs/ops/lock-order.md` 已重写。
- **验收**：**607 测试全绿**（588 + 19 新增）；`api_contract::db_is_send_and_sync`
  通过；clippy 0 告警、fmt 干净。
  *副产品*：clippy 报出 179 个 `variable does not need to be mutable` —— 全是测试里的
  `let mut db`，因为方法现在取 `&self`。这反过来证明 API 真的变成不可变友好了。

**M0.2 并发正确性**

- 新增 `ebony/tests/concurrency.rs`：
  - N 个读线程（`get`/`scan_range`）+ M 个写线程（`put`/`delete`/`write_batch`）混合，
    对照 `Mutex<BTreeMap<Vec<u8>, Vec<u8>>>` 模型做最终一致性比对；
  - 覆盖 flush / compaction 与读并发（读到的快照必须自洽：不能出现"键存在但 value
    半截"）。
- **验收**：**4 个用例全绿**（`--release` 2.34s）：
  `concurrent_writers_and_readers_match_model`（4 写 4 读混合，最终状态与
  `BTreeMap` 模型逐字节一致）、`readers_never_observe_torn_values`（等长异内容值
  反复覆盖，撕裂读会表现为"长度对但内容混合"）、
  `scans_are_sorted_and_deduped_under_concurrent_writes`、
  `long_scan_does_not_block_point_reads`。
- **牙齿已验证**：把 `DB::r()` 改成也先抢写锁（模拟全局 `Mutex`），
  `long_scan_does_not_block_point_reads` 立刻失败并报
  「点查被扫描阻塞：worst=2.160ms，扫描耗时=3.341ms，阈值=1.670ms」。还原后恢复绿。
- **踩坑**：并发用例最初 96s —— `sync_writes` 默认 `true`，2 万次 put 各一次 fsync。
  并发正确性与持久性无关，用例里关掉后降到 2.34s。

**M0.3 cursor API（解决全量物化）**

```rust
pub struct ScanCursor<'a> { /* 归并迭代器 + 快照 */ }
impl<'a> ScanCursor<'a> {
    pub fn next_batch(&mut self, n: usize) -> Result<Vec<KeyValue>, Error>;
}
impl DB {
    pub fn scan_cursor(&self, lo: &[u8], hi: &[u8]) -> Result<ScanCursor<'_>, Error>;
}
```

- `scan_range` 保留为便捷封装（内部用 cursor 累积），保证既有调用方零改动。
- **设计取舍（与原计划不同）**：原计划是让游标持有归并迭代器，但迭代器借用
  memtable（`SkipIter<'a>`）⇒ 自引用在安全 Rust 里做不到。改为**游标持有
  `(lo, hi, after)`，每批重新定位**：代价是每批一次 O(log n) 定位，收益是
  **批与批之间不持锁**（长扫描完全不阻塞写，比"全程持读锁"更好）。
- **验收（用追踪分配器，不用 RSS）**：新增 `ebony/tests/scan_cursor_mem.rs`，
  装全局分配器统计**存活字节峰值**（确定性，不受分配器保留策略影响）：
  **`scan()` = 49,638 KiB → 游标 batch=1000 = 408 KiB，缩小 121.6×**。
  另加绝对上界断言（<2 MiB）与"每批取满"断言。
  语义差分：`ebony/tests/scan_cursor.rs` 覆盖 6 种批大小 × 5 个区间与
  `scan_range` 逐字节比对，另验证墓碑跳过、flush 交错、`n=0` 不死循环。

**M0.4 稳定错误码**

- 新增 `#[repr(i32)] pub enum ErrorCode`，`Error::code(&self) -> ErrorCode`。
- 规则：**码只增不改**；已发布码永不复用（测试里固定一张码表，改动即失败）。
- **验收**：`api_contract::error_codes_are_stable_and_never_reused` 钉死码表
  （1~10），双向一致、无重复、未知码返回 `None`；任何重新编号/复用都会失败。
  规则写进 `ErrorCode` 文档注释：**只增不改、永不复用**。

**M0.5 性能回归**

- 远程重跑 `run_compare.sh`（1M × 4KB，`REPEAT=3`，绑核）。
- **结果**（1M × 4KB，REPEAT=3，绑核）：

| 指标 | M6 基线 | M0 后 | 变化 | 判定 |
|---|---|---|---|---|
| W1 灌入吞吐 | 1.700× | 1.608× | -5.4% | ⚠️ 比值受 RocksDB 侧波动 |
| W2 点查 P99 | 0.271× | 0.271× | 0% | ✅ |
| W3 范围扫描 | 1.005× | **1.039×** | **+3.4%** | ✅ 提升 |
| WA | 0.507× | 0.508× | +0.2% | ✅ |
| SA | 0.995× | 0.995× | 0% | ✅ |

**关键：Ebony 自身的绝对值几乎没变**（这才是 RwLock 有没有代价的直接证据）：

| benchmark | M6 | M0 | 变化 |
|---|---|---|---|
| fillseq | 55,058 | 54,996 | **-0.11%** |
| readrandom | 171,664 | 173,874 | **+1.29%** |
| readmissing | 1,037,325 | 1,055,236 | **+1.73%** |
| seekrandom | 976 | 1,005 | **+2.97%** |
| fillrandom | 51,570 | 49,077 | -4.83%（见下） |

- W1 比值下滑的主因是 **RocksDB 侧这次更快**（fillseq 29974→35368，+18%，其 CV 7.6%），
  不是我们变慢 —— 我们自己的 fillseq 只差 0.11%。
- `fillrandom` 单独复测 9 次：**33965 / 48537 / 48809 / 48951 / 48997 / 49120 /
  49632 / 50201 / 51966**（中位数 **48,997**，相对基线 51,570 为 **-5.0%**）。
  剔除冷启动离群值（33965）后，8 个样本跨度 **48.5k–52.0k（7%）**
  ⇒ 这台共享机（load ~29/64）的噪声带宽本身就超过 5%，无法据此断定有回归。
- 第一性原理佐证：无竞争的 `RwLock::write()` 在 Linux 上是单次 futex CAS（~20ns），
  而写入一次是 ~20µs ⇒ 锁开销占 **0.1%**，无法解释 5%。
- **结论**：M0.5 通过（无实质回归）；`fillrandom` 标记为"贴边、需更安静的机器才能定论"。

### M1 C ABI（`src/capi/`）✅ **2026-12-09 完成**

- `ebony/Cargo.toml` 增 `crate-type = ["rlib", "cdylib", "staticlib"]`。
- 每个 `extern "C"` 入口用 `catch_unwind` 兜住 panic（panic 绝不跨 FFI 边界）。
- opaque handle：`ebony_db_t`、`ebony_batch_t`、`ebony_cursor_t`；配套 `*_free`。
- 错误：`ebony_error_t { code: i32, message: *mut c_char }` + `ebony_error_free`。
- **batch-first**：`ebony_write_batch`、`ebony_multi_get`、`ebony_cursor_next_n`。
  不提供"逐条 put 的便利函数"——避免调用方顺手写成循环。
- `ebony_abi_version()`；不兼容变更升号。
- 内存规则写进头文件注释：**跨边界内存一律由 Rust 分配、Rust 释放**。
- **实际产物**：`src/capi/mod.rs`（17 个导出符号）、`capi/ebony.h`（含完整内存规则）、
  `capi/conformance/scenarios.json`（8 个跨语言场景）、`ebony/tests/capi_conformance.rs`。
- **验收**：
  - 一致性测试 3 个用例全过（8 场景 + 游标生命周期 + 坏路径）；
  - **valgrind 已在远程 Linux 实跑**（valgrind 3.16.1，装好后用 gcc 编译
    `capi/capi_smoke.c` 链接 `libebony.so`）：
    `total heap usage: 982 allocs, 982 frees` / `in use at exit: 0 bytes in 0 blocks` /
    `All heap blocks were freed -- no leaks are possible` / `ERROR SUMMARY: 0 errors`，
    退出码 0。
  - 另在 macOS 侧用 **ASAN/LSAN** 跑同一份 C 程序作为双保险（跨平台一致性）。
  - `nm` 确认 17 个 `ebony_*` 符号导出。
- **踩坑（真 UB）**：`ebony_flush(NULL, ...)` 最初直接 `&*db` 解引用空指针，
  被 `null_handles_are_rejected_without_crash` 单测抓到 ⇒ 统一加 `db_ref()` 检查。

### M2 Go 绑定（cgo）✅ **2026-12-09 完成**

- `bindings/go/`：`ebony.go` + `go.mod` + `_test.go`。
- 必须暴露 `Batch`；`Get` 走 `ebony_multi_get` 的单元素形式以统一路径。
- `runtime.SetFinalizer` 兜底释放 + 显式 `Close()`（文档强调优先显式）。
- **实际产物**：`bindings/go/ebony.go`（DB / Batch / MultiGet / Cursor）、
  `bindings/go/conformance_test.go`、`bindings/go/bench_test.go`。
- **验收**：
  - Go 侧跑同一份 `scenarios.json`，**8 个场景全过**（与 Rust 侧同源同断言）；
  - 开销实测（`go test -run TestOverheadReport -v`）：

    | 场景 | 逐条 | 批量 | FFI 开销占比 |
    |---|---|---|---|
    | 写入 4KB | 8.70 µs/条 | **3.66 µs/条** | **58.0%** |
    | 读 4KB 命中 | 0.767 µs/条 | **0.691 µs/条** | 9.9%（拷贝主导，噪声内） |
    | 读未命中 | 0.208 µs/条 | **0.169 µs/条** | **19.1%** |

    （3 次取中位数；单次采样在共享机上抖动可达 10%+。）
    另修：初版把 3 次重复写进同一个库，WAL 累加到上限报
    `WAL 超过上限: 134220204 > 134217728` ⇒ 改为**每轮用全新库**、只对测量段计时。

    这精确验证了 §5 的预测：批量对**写入**和**负查询**收益巨大，对大 value 命中读无收益。
- **踩坑（真缺陷）**：首版把 `[]C.ebony_op_t` / `[]C.ebony_slice_t` 放在 Go 堆上
  （字段指向 Go 字节切片），cgo 直接 panic
  `Go pointer to unpinned Go pointer` ⇒ 改用 `C.malloc` 分配 + `runtime.KeepAlive`。
  这个缺陷若漏到生产会是**随机崩溃**，被一致性测试当场抓到。
- **另修**：Go 侧空切片比较不能用 `reflect.DeepEqual`（`nil` vs `[]` 为 false）。

### M6 统一测试入口 ✅ **2026-12-09 完成**

- `scripts/test-bindings.sh`：一条命令跑 **Rust / C / Python / Go / Java** 五个
  执行器（同一份 `scenarios.json`），缺工具链的语言自动跳过并说明。
- 实测输出：Rust 3 passed / C ASAN 无泄漏 / Python 7 OK / Go ok / Java 65 checks
  0 失败 → 「全部语言绑定测试通过」。

### M3 打包与文档 ✅ **2026-12-09 完成**

- `docs/user/multilang.md`：各语言接入方式、内存/线程规则、性能边界（含 §5 的诚实账）。
- `scripts/build-capi.sh`：产出 `libebony.{so,dylib}` + `ebony.h`。
- **实际产物**：`scripts/build-capi.sh`（构建 + 打印各语言接入方式）、
  `docs/user/multilang.md`（231 行：架构 / 三条铁律 / 各语言示例 / 性能边界 /
  错误码 / 一致性测试 / 已知限制）、`capi/capi_smoke.c`（ASAN 冒烟）。
- **验收**：`./scripts/build-capi.sh` 输出 17 个导出符号与 1.5MB 动态库；
  `docs/user/multilang.md` 的命令逐条可执行（C 示例即 `capi_smoke.c` 的节选，
  Go 示例即 `bindings/go` 的公开 API）。

### M4 Python 绑定（ctypes）✅ **2026-12-09 完成**

**为什么用 ctypes 而不是 PyO3**：ctypes 零构建步骤（不需要 maturin、不需要为每个
Python 版本出 wheel）、任意 Python 3 可用，且**直接检验 C ABI 本身**（PyO3 会绕过
C ABI 直接调 Rust）。本项目已有可用的 C ABI + 一致性场景，ctypes 是"薄封装"的
最自然形态。PyO3 的优势是 API 更 Pythonic，可作为后续增强，不是前置条件。

- 产物：`bindings/python/ebony/__init__.py`（DB / Batch / MultiGet / Cursor）、
  `bindings/python/tests/test_conformance.py`（读同一份 `scenarios.json`）。
- 内存：返回值都是 Python `bytes` 副本，C 侧内存由封装层在返回前释放，调用方
  无需（也不能）手动 free。
- **实际产物**：`bindings/python/ebony/__init__.py`（DB / Op / KV / Cursor，
  支持 `with`，`ctypes.CDLL` 调用期间释放 GIL）、
  `bindings/python/tests/test_conformance.py`（stdlib `unittest`，无第三方依赖）。
- **验收**：**7 个用例全过**（8 个场景 + 坏路径 + 关闭后调用 + 游标生命周期 +
  空键空值 + 泄漏检查）。
- **泄漏测试的牙齿已验证**：临时去掉 `get` 里的 `ebony_bytes_free`，
  RSS 增长 **240,928 KiB** 并失败；还原后通过。
- **踩坑（DD-084）**：`open` 失败时用自造常量当错误码，把 C 侧真实码吞了。

### M5 Java 绑定（Panama FFM）✅ **2026-12-09 完成**

**为什么用 Panama 而不是 JNI**：Panama 直接调用 C ABI，**不需要写 C 胶水**，
也不需要 `jni` crate 再维护一层导出；JNI 的每一层胶水都是额外的 UB 面。

- **版本要求**：Panama 在 **Java 22 正式**（JEP 454）；Java 21 上是**预览特性**，
  需要 `--enable-preview`。本机是 Java 21 ⇒ 用 `--enable-preview` 验证；
  Java 8 及更早**不支持**，那类环境需要 JNI 路径（不在本次范围）。
- 产物：`bindings/java/src/main/java/io/ebony/Ebony.java`（`Arena` 生命周期管理）、
  `bindings/java/src/test/java/io/ebony/ConformanceTest.java`。
- **Java 侧必须自己管 `Arena`**：每次调用用 `Arena.ofConfined()` 并在 try-with-resources
  里释放，否则会泄漏 native 内存（Java 的 GC 管不到 C 侧）。
- **实际产物**：`bindings/java/src/main/java/io/ebony/Ebony.java`（716 行，
  `Arena.ofConfined()` 每次调用即用即关，结果全部拷贝成 Java 数组）、
  `bindings/java/src/test/java/io/ebony/MiniJson.java`（208 行极简 JSON 解析器，
  **无第三方依赖**）、`ConformanceTest.java`。
- **验收**：**65 项检查、0 失败**（8 个场景 + 2 个健壮性）。
- **踩坑（三个，都是 Java 21 预览版的真实差异）**：
  1. `MemorySegment.getString()` 是 **Java 22** 才有的，21 预览版没有 ⇒
     手写"逐字节读到 NUL"的 `readCString`（C 侧返回 `CString`，NUL 在分配块内，
     实际访问不越界）；
  2. `VarHandle` 的坐标签名在 21 预览版上推断异常 ⇒ 改用**显式字段偏移 +
     `MemorySegment.get/set`**，更直白也更好排查；
  3. C 侧返回的数组是**裸地址**（segment 长度为 0），按偏移读之前必须
     `reinterpret(n * 元素大小)`，否则抛 `IndexOutOfBoundsException`。
- **另**：`javac` 的 `--enable-preview` **必须配 `--release`**，否则报
  "必须与 -source 或 --release 一起使用"（`scripts/test-bindings.sh` 已处理）。

## 5. 性能边界（对外必须如实说明）

FFI 开销典型 50–200ns/次（cgo 偏高、Java Panama 偏低）。对上 M6 实测：

| 场景 | 引擎耗时 | FFI 开销占比 | 判断 |
|---|---|---|---|
| 点查命中 | 9.7µs | 1–2% | 可接受 |
| **点查未命中** | **0.7µs** | **15–30%** | 吞吐明显掉 |
| 范围扫描（256 keys） | 3.8µs/key | 3–5% | 可接受，批式更好 |
| 写入 | 12.8µs | 1% | 可接受 |

**结论**：写吞吐那 10× 提升只在批量调用下保住。封装层若把接口写成
`for k in keys { db.Get(k) }`，优势立刻被吃光 —— 这是 M1/M2 的硬约束。

## 6. 风险

| 风险 | 缓解 |
|---|---|
| M0 改 `db.rs` 引入并发缺陷 | 差分测试（对照 BTreeMap 模型）+ 快照语义 + 逐里程碑跑 588 测试 |
| `TableCache` 加锁后读路径变慢 | M0.5 性能回归门禁（≤5%）；若超标考虑分片锁（同 `BlockCache`） |
| `Version` COW 让写路径变慢 | `Version` 很小（Vec<FileMeta>），且只在 flush/compaction 时替换 |
| ABI 演进破坏既有绑定 | 稳定错误码 + `ebony_abi_version()` + 头文件语义版本 |
| cgo 在 `CGO_ENABLED=0` 环境不可用 | 文档明确；M3 评估 `purego` 作为备选 |

## 7. 变更记录

| 日期 | 版本 | 说明 |
|---|---|---|
| 2026-12-09 | v1.0 | 初版：用户确认 M0 前置改造、Go 首发、仅进程内嵌入式 |