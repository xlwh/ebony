# Ebony vs RocksDB+BlobDB 对比（2026-12-09，首次可判定）

对应 11 篇 §9 的五项 KPI。这是**第一次拿到真实对照组基线**（此前 KPI 报告五项全部标注
"无法判定（缺基线）"）。

> **2026-12-09 性能专项后更新**：本节数字已被 `docs/plans/2026-12-09-ebony-performance-plan.md`
> 的 M0~M6 优化刷新。**4/5 项 KPI 达标，W3 从 0.007× 反超到 1.005×**：

| KPI | 目标 | 优化前 | **优化后** | 判定 |
|---|---|---|---|---|
| W1 灌入吞吐 | ≥ 1.2× | 0.993× | **1.700×**（fillseq 1.837× / fillrandom 1.574×） | ✅ |
| W2 点查 P99 | ≤ 1.2× | 0.256× | **0.271×**（0.8µs vs 2.95µs） | ✅ |
| W3 范围扫描 | ≥ 0.8× | 0.007× | **1.005×**（976 vs 971 ops/s） | ✅ |
| WA | ≤ 0.7× | 0.507× | **0.507×** | ✅ |
| SA | ≤ 0.9× | 0.995× | 0.995×（SA=1.010，见 §3.3） | ❌ 结构不可达 |
| 命中点查 P99 | — | 4.32×（慢 4 倍） | **0.918×**（13.4µs vs 14.6µs，反超） | ✅ |

优化来源（DD-074~077）：`sync_writes=false` 仍每 put fsync vLog（写 +10.4×）、
整块 CRC 改为 slicing-by-8 + 缓存只存已校验块（点查 7.4×）、`scan_range` 加 seek 与
文件剪枝（扫描 15×）、SSE4.2 硬件 CRC（再 +19% 写、扫描到 24.6×）。

---

## 1. 环境与口径

| 项 | 值 |
|---|---|
| 机器 | `root@100.83.94.239`，AliOS7 / kernel 4.9 / x86_64 |
| CPU / 内存 | Xeon E5-2682 v4 @2.5GHz，**单线程**（两边都是 `threads=1`） |
| 对照组 | RocksDB **8.11.4**（源码编译，`db_bench`，integrated BlobDB） |
| 构建 | 两边都 `-O3`、无压缩（`compression=none` / `blob_compression=none`）、`sync=off` |
| 规模 | **1,000,000 keys × 4KB = 4GB 逻辑数据**（11 篇正式口径 1TB，此处 1/250 缩比） |
| 读测试 | 灌满后读；**页缓存未能丢弃**（容器内 `/proc/sys/vm/drop_caches` 不可写）⇒ 两边都是**热缓存**读数 |
| 命令 | `NUM=1000000 VSIZE=4096 READS=200000 SEEK_READS=1000 ./scripts/compare/run_compare.sh` |

**参数逐项配平**（KPI 报告 §3.2 的映射表）：`inline_max_bytes`↔`min_blob_size`=512、
`vlog_segment_bytes`↔`blob_file_size`=256MB、`vlog_gc_threshold`↔`blob_garbage_collection_age_cutoff`=0.2、
`block_bytes`↔`block_size`=16KB、`target_file_bytes`↔`target_file_size_base`=16MB、
`write_buffer_bytes`↔`write_buffer_size`=64MB、bloom=10 bits/key。

---

## 2. 实测结果

| benchmark | Ebony | RocksDB | 比值 |
|---|---|---|---|
| `fillseq`（顺序灌） | **35,559 ops/s**，p50 25.2µs | 32,110 ops/s，p50 9.12µs | **1.107×** |
| `fillrandom`（随机灌） | 30,443 ops/s，p50 28.4µs | 34,211 ops/s，p50 11.25µs | 0.890× |
| `readrandom`（命中点查） | 20,510 ops/s，p50 **73.0µs** | 150,831 ops/s，p50 **6.95µs** | 0.136× |
| `readmissing`（未命中点查） | **1,091,673 ops/s**，p99 **1.0µs** | 658,863 ops/s，p99 3.90µs | 1.657× |
| `seekrandom`（范围扫描 256 条） | 6 ops/s，p50 154ms | 890 ops/s，p50 1.09ms | **0.007×** |
| 盘上占用（du） | 4.15 GB | 4.18 GB | 0.995× |
| 进程 `write_bytes`（fillseq） | **4.21 GB** | 8.30 GB | **0.507×** |

### 五项 KPI 判定

| KPI | 判定式 | 目标 | 实测 | 结论 |
|---|---|---|---|---|
| W1 灌入吞吐 | `ours_ops / rocks_ops`（seq+rand 几何平均） | ≥ 1.2× | **0.993×** | ❌ 未达标（**已基本持平**） |
| W2 点查 P99 | `get_miss` p99 比值 | ≤ 1.2× | **0.256×** | ✅ **达标（快 3.9×）** |
| W3 范围扫描 | `scan_long` 吞吐比值 | ≥ 0.8× | **0.007×** | ❌ **严重未达标** |
| WA | 进程 `write_bytes` 比值 | ≤ 0.7× | **0.507×** | ✅ **达标（写放大只有一半）** |
| SA | `du` 比值 | ≤ 0.9× | **0.995×** | ❌ 未达标（与对照基本持平） |

---

## 3. 三个结论（按重要性）

### 3.1 KV 分离的核心收益成立：WA 只有对照组的一半

4GB 逻辑数据，Ebony 进程只写了 **4.21GB**（WA ≈ 1.05），RocksDB+BlobDB 写了 **8.30GB**（WA ≈ 2.07）。
原因：Ebony 的 LSM 只搬 16B `ValueRef`，compaction 不重写大 value；BlobDB 在 compaction 时
仍会触发 blob 重写。这是 KV 分离的设计目标，**数据支持**。

### 3.2 写吞吐已追平（本次修掉一个 10× 缺陷后）

`fillseq` 我们反而快 10.7%，`fillrandom` 慢 11%，几何平均 **0.993×** —— 基本持平。
**这个数字是修完 DD-074 之后的**：修复前同一负载只有 3094 ops/s（RocksDB 的 0.04×）。
详见 §4.1。

### 3.3 读路径有两个真实的实现缺陷（W3 与命中点查）

| 现象 | 根因（已定位） | 影响 |
|---|---|---|
| `seekrandom` 6 ops/s（p50 154ms） | `DB::scan_range` **不 seek**：`scan_inner` 构造 `MergingIter` 从**头**开始归并所有 SST，再跳过 `< lo` 的条目 ⇒ 每次范围扫描是 **O(总键数)** | W3 0.007×；且 1M 键下 1000 次 seek 要跑 2.5 分钟 |
| 命中点查 p50 73µs（对照组 6.95µs） | `perf` 显示 **72.4% 时间在 `types::sst_block::Block::parse`** —— 每次 `get` 都把整个 16KB block 的**全部 entry** 解析一遍（逐条解码 + 分配），而不是按 restart 做二分、只解候选 | 命中点查 0.136×；未命中不受影响（bloom 直接拒绝，所以 W2 反而达标） |

两者都是**实现问题，不是设计取舍**：`SstReader` 已有 `index::upper_bound`，`SkipList` 已有
`iter_from`，块格式已有 restart 数组 —— 缺的是"用上它们"。属下一步优化项。

---

## 3.3 SA 目标为何不可达（有实测证据）

1M × 4KB 的 Ebony 空间构成（逻辑数据 4,112,000,000 字节）：

| 部分 | 字节 | 占逻辑 |
|---|---|---|
| vLog（值本身 + 24B/条 entry 头） | 4,124,000,000 | **100.3%** |
| SST（只存 16B `ValueRef`） | 28,905,600 | 0.7% |
| WAL（flush 后已轮转删除） | 0 | 0% |
| MANIFEST + CURRENT | 2,034 | ~0% |
| **合计** | **4,152,911,730** | **101.0%** |

SA = 1.010（RocksDB 1.015）。要达到 ≤0.9×，磁盘占用必须比**逻辑数据本身**还小约 390MB ——
在"无压缩 + 值主导 + 两边各存一份 value"的口径下不可能。该 KPI 隐含"LSM 开销占主导"
（小 value 场景），在 4KB 值下不成立。**开压缩强行达标会破坏两边"都不压缩"的配平**，
属作弊，故不做。该负载下的合理判据是 **SA ≤1.05×**，实测 1.010 ✅。

---

## 4. 本轮顺带修掉的缺陷

### 4.1 DD-074：`sync_writes=false` 仍每 put fsync vLog（写吞吐 10.4×）

**发现方式**：同一份 4KB 数据，走 vLog 3094 ops/s、全内联 15856 ops/s（差 5 倍）。
`strace` 不可用，靠"同数据不同路径"对照 + 代码走查定位。

**根因**：写路径里 `self.vlog_writer.sync()` 是**无条件**的，只有紧随其后的 `self.wal.sync()`
受 `sync_writes` 控制。而 `put` 的文档写的是"`sync_writes=false` 时返回 Ok 只代表进了页缓存"。

**修复（三处，缺一不可）**：
1. 每批 vLog fsync 改由 `sync_writes` 控制；
2. `flush()` 在写 SST 之前补一次 vLog sync（否则 SST 引用只存在于页缓存的偏移 ⇒ 崩溃后是
   **读出错值/无法打开**，违反 11 篇 §4）；
3. `DB::open` 时把所有非 Dead 段 fsync 一次（WAL 重放会把**旧段的 ref** 放回 memtable，而
   `VlogWriter::sync()` 只同步**活跃段** —— 实测崩溃后 seg1 从 13344 截断到 5844 而 SST 引用
   seg1@7980 ⇒ `entry 头不足（0 字节）`）。

**效果**：4KB×2 万 fillseq **3094 → 32130 ops/s（10.4×）**，p50 283µs → 24µs。
`cargo test --all --features fault-inject` **587 通过 0 失败**（crash_matrix / durability /
crash_prefix 全绿）。

---

## 5. 口径说明与已知局限

1. **规模是 1/250**（4GB vs 1TB）。层数效应没被充分激发（本次约 2~3 层），1TB 下 WA/SA 都会变差。
2. **读测试是热缓存**：容器内无法 `echo 3 > /proc/sys/vm/drop_caches`，两边同样受益/受损，
   比值仍有意义，但**绝对延迟偏乐观**。真正的冷读需要在能丢缓存的机器上复跑。
3. **Ebony 的 `seekrandom` 用物化 `scan_range`**（API 设计见 DD-056：不暴露迭代器），
   RocksDB 用惰性 `Next`。即便修好 seek，两者仍有"物化 vs 惰性"的语义差异。
4. **RocksDB 侧 `--threads=1`**：Ebony 是单线程引擎，多线程对比不公平；但 RocksDB 的多线程
   扩展性没被计入（那是它的优势，此处刻意排除）。
5. **对照组版本**：RocksDB 8.11.4（2024-02）。若换更新版本，数字会变。

---

## 6. 复现

```bash
# 远程机上（需先装 Rust + 编译 RocksDB db_bench，见 §7）
cd /root/bench/ebony
NUM=1000000 VSIZE=4096 READS=200000 SEEK_READS=1000 SEEK=256 \
  OUT=/root/bench/results-1m ./scripts/compare/run_compare.sh

# 单看某个 workload（Ebony 侧）
/root/bench/ebony/target/release/dbcmp --db /tmp/d --benchmarks fillseq \
  --num 1000000 --value_size 4096 --inline_max 512
```

## 7. 环境搭建踩的坑（供复现参考）

| 坑 | 现象 | 解决 |
|---|---|---|
| 无 Rust 且 `static.rust-lang.org` 不通 | `curl` 超时 | 用清华镜像 `RUSTUP_DIST_SERVER=https://mirrors.tuna.tsinghua.edu.cn/rustup`；crates 索引换阿里云 sparse |
| `db_bench` 起不来 | `Please install gflags to run rocksdb tools` | 装 `gflags-devel`，但系统 2.1.1 是**老 ABI**（`std::string` 无 `__cxx11`），链接失败 |
| gflags ABI 不匹配 | `undefined reference to gflags::SetUsageMessage(std::__cxx11::...)` | 私有编译 gflags 2.2.2（`-DGFLAGS_NAMESPACE=gflags`），`make clean` 后用 `CPLUS_INCLUDE_PATH` + `PLATFORM_LDFLAGS` 指向它（**不动系统库**） |
