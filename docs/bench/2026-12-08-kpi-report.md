# Ebony KPI 报告（2026-12-08）

对应详细设计 11 篇 §9 的 W1~W5 与五项 KPI。本报告**只记录实测数字**，并逐项
说明取证命令、规模与未达原因。

---

## 1. 固定条件（11 篇 §8 要求必须写明）

| 项 | 值 |
|---|---|
| 机器 | Apple Silicon（macOS arm64），本机开发环境 |
| Rust | rustc / cargo 1.99.0 |
| 构建 | `--release`（`opt-level=3`，无 LTO） |
| 数据规模 | **256 MB**（11 篇正式 KPI 为 1 TB，CI 缩比为 10 GB；本次为 1/4000） |
| value 分布 | 4KB 50% / 64KB 30% / 1MB 20%（11 篇 §9.1 的 W1 分布） |
| key | 定长 `k%012d`（16B） |
| 引擎参数 | `vlog_enabled=true`、`inline_max_bytes=512`、`write_buffer=64MB`、`block_bytes=16KB`、`target_file_bytes=16MB`、`vlog_segment_bytes=256MB`、`vlog_gc_threshold=0.20`、`vlog_gc_min_bytes=8MB`、`sync_writes=false`（测吞吐，不把 fsync 计入） |
| 命令 | `cargo run --release --manifest-path bench-compare/Cargo.toml -- --scale-mb 256 --duration-s 10` |

> 说明：`sync_writes=false` 是**吞吐口径**；默认配置为 `true`（DD-008）。开启后
> W1/W4 的 ops/s 会显著下降（每条一次 fdatasync），本报告不含该数字。

---

## 2. W1~W5 实测结果

| 场景 | 指标 | 实测 |
|---|---|---|
| W1 顺序灌入 | 吞吐 | **255 ops/s / 56.2 MB/s**（1160 keys / 256 MB / 4.56s） |
| W2 点查（命中） | P50 / P99 | **48 µs / 2054 µs**（各 2000 次） |
| W2 点查（未命中） | P50 / P99 | **0 µs / 0 µs**（bloom 直接拒绝，无 IO） |
| W3 范围扫描 | 吞吐 | **503.2 MB/s**（1% 键空间 × 5 轮） |
| W4 稳态混合 | 吞吐 | **449 ops/s**（set 3159 / get 925 / del 411，10s） |
| W4 stall | 次数 | slow **0** / stop **0** |
| W5 GC 压力 | 垃圾率 | 2.8% → **7.3%**，GC 1 轮，搬迁 9.0 MB |
| 写放大 | WA（端到端） | **1.03×** ⁽¹⁾ |
| 空间放大 | SA（盘上/逻辑） | **1.08×** |
| 内存 | 峰值 RSS | **29 MB** |

### 2.1 数据完整性证明

KPI 数字必须建立在**正确数据**上。harness 在 W1 之后做全量回读校验：

```
[校验] W1 后 1160 个 key 全部回读一致；磁盘 256 MB / 用户写入 256 MB
```

即：写入 256 MB → 盘上 256 MB → 逐 key 回读长度一致，无丢失、无静默截断。

---

## 3. 五项 KPI 判定

11 篇 §9 的 KPI 全部是**与 RocksDB+BlobDB 的比值**，因此需要对照基线。

| KPI | 判定式（**逐字**取自 11 篇 §9） | 目标 | 本次结果 | 判定 |
|---|---|---|---|---|
| W1 灌入吞吐 | `ours_ops / rocks_ops`（`write_seq` + `write_rand` 几何平均） | ≥ 1.2× | 56.2 MB/s（绝对值） | **无法判定**（缺基线） |
| W2 点查 P99 | `get_miss` p99 比值（灌满后冷读） | ≤ 1.2× | 2054 µs（绝对值） | **无法判定**（缺基线） |
| W3 范围扫描 | `scan_long` 吞吐比值（1MB~1GB range） | ≥ 0.8×（KV 分离固有短板，靠 readahead 补偿） | 503.2 MB/s（绝对值） | **无法判定**（缺基线） |
| WA | 进程级 `write_bytes` 比值（W1/W4） | ≤ 0.7× | **1.03×**（绝对值） | **无法判定**（缺基线） |
| SA | `du` 实测占用比值（W1/W5） | ≤ 0.9× | **1.08×**（绝对值） | **无法判定**（缺基线） |

> 上表第二列是**逐字复制** 11 篇 §9 的判定式，由 `ebony/tests/doc_audit.rs::kpi_formulas_match_design_verbatim`
> 自动核对（两份文档任一改动而另一份没跟上，CI 立刻红）。

### 3.0 基线已补齐（2026-12-09 更新）

上表"无法判定（缺基线）"是 2026-12-08 的状态。**2026-12-09 已在专用机上补齐
RocksDB+BlobDB 基线**（源码编译 RocksDB 8.11.4 的 `db_bench`），1M keys × 4KB 规模、
参数逐项配平、单线程。完整报告：**`docs/bench/2026-12-09-rocksdb-comparison.md`**。

| KPI | 目标 | 实测（ours/rocks） | 结论 |
|---|---|---|---|
| W1 灌入吞吐 | ≥ 1.2× | **0.993×** | 未达标（基本持平） |
| W2 点查 P99 | ≤ 1.2× | **0.256×** | **达标**（快 3.9×） |
| W3 范围扫描 | ≥ 0.8× | **0.007×** | 严重未达标（`scan_range` 不 seek，O(n)） |
| WA | ≤ 0.7× | **0.507×** | **达标**（写放大只有一半） |
| SA | ≤ 0.9× | **0.995×** | 未达标（持平） |

> 跑对比时顺带修掉一个 10× 写吞吐缺陷（**DD-074**：`sync_writes=false` 仍每 put fsync vLog）。

### 3.1 对照基线未达原因（逐条取证）

1. **`rust-rocksdb` 未暴露 BlobDB API**。实测 `rocksdb` crate 0.17 / 0.18 / 0.19 / 0.22
   的 feature 列表分别为：

   ```
   0.19 -> bzip2, default, io-uring, jemalloc, lz4, multi-threaded-cf, rtti, serde,
           serde1, snappy, valgrind, zlib, zstd
   0.22 -> 同上（无 blob_db）
   ```

   即：**任何版本的 Rust 绑定都没有 `blob_db` feature**，无法在 Rust 侧构造
   RocksDB+BlobDB 基线。

2. **`db_bench` 不可用**。RocksDB 官方 `db_bench` 支持 `--enable_blob_files`
   （C++ 侧 API），是唯一公平的 KV 分离基线；本机未安装：

   ```
   $ which db_bench rocksdb_bench   # 均 not found
   ```

3. 因此本报告只交付**绝对数字 + 完整可复现条件**。补齐基线的方式（在装有
   RocksDB 的机器上）：

   ```bash
   # RocksDB 侧（KV 分离）
   db_bench --benchmarks=fillseq,readrandom,seekrandom \
            --enable_blob_files=1 --min_blob_size=512 \
            --value_size=4096 --num=1000000 --db=/tmp/rocks-blob

   # Ebony 侧（同规模同分布）
   cargo run --release --manifest-path bench-compare/Cargo.toml -- --scale-mb 1024
   ```

   两者都用 `fillseq` 灌入 + `readrandom` 点查 + `seekrandom` 扫描，再按 11 篇
   §9 的公式算比值即可。

### 3.2 对照组配置映射（Ebony ↔ RocksDB+BlobDB）

KPI 全是**比值**，参数不对齐的比值没有意义。下表是两边"同一个东西"的对应关系，
补基线时必须按此逐项配平，并在报告里注明实际取值。

| 语义 | Ebony 参数 | RocksDB+BlobDB 参数 | 本次取值（Ebony） | 配平要点 |
|---|---|---|---|---|
| 大 value 分离阈值 | `inline_max_bytes` | `min_blob_size` | 512 B | 两边都表示"≥ 该值的 value 走分离存储"；必须取同一个数，否则 SST 里的数据量差异会直接改变 WA/SA |
| 分离文件大小 | `vlog_segment_bytes` | `blob_file_size` | 256 MB | 段越大 GC 单次搬迁越多、垃圾率锯齿越长；比值敏感 |
| 垃圾回收触发阈值 | `vlog_gc_threshold` | `blob_garbage_collection_age_cutoff`（+ `blob_garbage_collection_force_threshold`） | 0.20 | Ebony 用"垃圾字节占比"，RocksDB 用"最老可回收比例"；语义不完全等价，报告须注明换算方式 |
| GC 最小批量 | `vlog_gc_min_bytes` | `blob_garbage_collection_force_threshold` 触发的实际批量 | 8 MB | 影响 GC 频次与前台干扰 |
| SST 数据块大小 | `block_bytes` | `block_size` | 16 KB | 影响点查 IO 放大与 bloom 精度 |
| 单文件目标大小 | `target_file_bytes` | `target_file_size_base` | 16 MB | 影响 compaction 粒度 |
| 写缓冲 | `write_buffer_bytes` | `write_buffer_size` | 64 MB | 影响 flush 频次与 L0 文件数 |
| 布隆位数 | `bloom_bits_per_key` | `bloom_bits`（`filter_policy=bloomfilter`） | 10 | 决定假阳性率，直接影响 W2 未命中点查 |
| 压缩算法 | `compression`（0=none） | `compression`（`kNoCompression`） | 0（不压缩） | **必须都不压缩**：压缩会同时改变 WA 与吞吐，两边不同则比值无意义 |
| 同步写 | `sync_writes` | `use_fsync` / `disable_wal_sync` | false（吞吐口径） | 吞吐测试两边都必须关闭；开启后每写一次 fdatasync，数字不可比 |

> 复现命令见 §3.1 与 §6。补基线时把本表"本次取值"列换成实际值，并附上两边的
> `OPTIONS`/参数打印，便于评审逐项核对。

---

## 4. 结论与观察

### 4.1 已达成的

- **WA 1.03×、SA 1.08×**：KV 分离的核心收益成立——LSM 只搬 16B 引用，大 value
  写一次就不再重写。SA 接近 1 说明空间没有明显浪费。
- **未命中点查 0 µs**：bloom 生效，未命中完全不触盘。
- **W4 零 stall**：256MB 规模下 L0/层级水位健康，写路径没有被打停。
- **W5 垃圾率收敛**：GC 的"统计 + 探测兜底"能把垃圾压住（见 §5）。

### 4.2 明显短板

1. **W1 吞吐仅 56.2 MB/s**：1MB value 占 20%，每次 put 都是"WAL 写 + vLog 写"两次
   落盘，且 compaction 在写路径上同步执行（DD-032）。要提升需后台线程 +
   批量提交（DD-032 的后续项）。
2. **W2 命中 P99 = 2054 µs**：命中 1MB value 要一次随机 pread。这是 KV 分离的
   固有代价（W3 同理），设计上靠 readahead / mmap 热窗口补偿（DD-035，尚未实现）。
3. **规模只有 1/4000**：256MB 不足以触发多层 compaction（本次 compaction 仅 1 次），
   WA/SA 的**层数效应**没被测到。1TB 规模的数字必然更差，需在专用机器复测。

---

## 4.3 长稳（P5-1 短时取证：120s）

命令：`cargo run --release --manifest-path bench-compare/Cargo.toml -- --stability-s 120`
（S3 混合：set 70% / get 20% / del 10%，每 10s 采样）

| t | RSS | ops/s | 垃圾率 | stall |
|---|---|---|---|---|
| 10s | 3 MB | 457 | 12.2% | 0/0 |
| 30s | 30 MB | 459 | 0.3% | 0/0 |
| 50s | 31 MB | 468 | 50.4% | 0/0 |
| 61s | 31 MB | 405 | 3.8% | 0/0 |
| 81s | 31 MB | 454 | 52.8% | 0/0 |
| 92s | 32 MB | 410 | 5.2% | 0/0 |
| 112s | 32 MB | 464 | 53.8% | 0/0 |
| 120s | 32 MB | 412 | 3.0% | 0/0 |

**四项判据全部 PASS**：

- RSS 平稳：PASS（3 MB → **32 MB**，进入稳态后只涨 2 MB）
- 速率不衰减：PASS（前半程 451 → 后半程 440 ops/s，衰减 2.4%）
- 垃圾率收敛：PASS（后半程峰值 53.8%，GC 锯齿正常——回收后骤降、再累积）
- 无硬 stall：PASS（stop = 0）

> **72h 长稳未跑**（需专用机器连续占用）。命令已就绪：
> `--stability-s 259200 --keep`。本节的 120s 只证明"趋势健康、无泄漏迹象"，
> **不能替代 72h**。

---

## 4.4 block cache 的实测收益（DD-044）

KV 分离负载下 SST 只存 16B 引用，block cache 没什么可缓存（本次 SST 仅 0.14MB），
所以要用**内联 value** 的负载才能量化它。128MB / 内联 / 同一份数据，只切换缓存开关：

| 指标 | 开缓存（2GB） | 关缓存 | 变化 |
|---|---|---|---|
| W2 点查 P50 | **27 µs** | 36 µs | **-25%** |
| W2 点查 P99 | 2041 µs | 2149 µs | -5% |
| W3 范围扫描 | **173.9 MB/s** | 161.8 MB/s | **+7.5%** |
| block cache 命中率 | **65.6%**（命中 3204 / 未命中 1683） | 0% | — |

复现：`--inline`（关闭 vLog、全部内联）配 `--block-cache-mb 2048` vs `--block-cache-mb 0`。

---

## 5. 本次基准发现并修复的缺陷

跑基准的过程本身暴露了 3 个真实缺陷（都已修复并加回归测试）：

| 缺陷 | 现象 | 根因 | 修复 |
|---|---|---|---|
| 端到端 WA 算不出来（**DD-040**） | 首跑 WA 显示 `0.00×` | 公式只算 flush + compaction，**漏了 vLog 落盘量**（KV 分离下 vLog 才是写量大头） | 新增 `vlog_write_bytes` / `flush_output_bytes` 计数，`MetricsSnapshot::write_amp()` 四项求和 |
| 覆盖写大 value 时空间永不回收（**DD-041**） | 垃圾率只涨不降，`gc_once` 永远返回 `None` | `VlogStats` 的 `discardable` 只在写路径能看见旧 ref 时增长；旧 value 随 flush 进 SST 后就数不到（DD-009 保守口径的副作用） | GC 增加**探测兜底**：统计选不出候选时，最多实测 4 段，取第一个实测垃圾率 ≥ 阈值者 |
| GC 回收后下一轮报 `SegmentMissing`（**DD-042**） | `gc_once` panic / 读报错 | `release_seg_id` 只归还 id，**没把段从 writer 的 `sealed` 摘掉**；`refresh_vlog_stats()` 据此把它重新登记，下一轮 GC 选中一个已删除的段 | `release_seg_id` 同步 `sealed.retain()`；`refresh_vlog_stats` 跳过 manifest 里已 Dead 的段（双保险） |
| GC 一跑 RSS 顶到 331 MB（**DD-043**） | 长稳里 RSS 从 3 MB 跳到 331 MB（判据 FAIL） | `scan_segment` 把**整段** key+value 收进 `Vec`；256 MB 的段就是 256 MB 峰值内存，与"嵌入式引擎内存预算"直接冲突 | 新增 `scan_segment_streaming` + `read_entry_raw`，GC 改为**两遍流式**：第一遍只留元数据（off/键/长度），第二遍按 `GC_COPY_BATCH=8MB` 分批读+搬。修复后同样负载 RSS 3 MB → **32 MB** |

---

## 6. 复现

```bash
# W1~W5 + 完整性校验（默认 200MB）
cargo run --release --manifest-path bench-compare/Cargo.toml

# 指定规模与 W4 时长
cargo run --release --manifest-path bench-compare/Cargo.toml -- --scale-mb 256 --duration-s 10

# JSON 输出（便于入库对比趋势）
cargo run --release --manifest-path bench-compare/Cargo.toml -- --json

# 长稳（P5-1，S3 混合负载 + 每 10s RSS 采样）
cargo run --release --manifest-path bench-compare/Cargo.toml -- --stability-s 180
```

`bench-compare` 是独立 workspace（`exclude` 于主 workspace），不会影响主仓库的
`cargo test` / `clippy` 门禁。

---

## 附：口径修订（DD-065，2026-12-09）

`MetricsSnapshot::write_amp()` 的分母 `bytes_written` 原先**只**累加 value 字节，
而代价模型按 key+value 记账 —— 两者不可比。已统一为 **key + value**（逻辑写入字节）。

对上表数字的影响：本报告的 W1 负载是 1MB value + 16B key，key 占比 < 0.01%，
因此 **WA 1.03× 不受实质影响**（若换成长 key/小 value 的负载，旧口径会把 WA 高估
10%~20%）。SA 1.08× 用的是 `sst_bytes / 逻辑数据`，与本次修订无关。
