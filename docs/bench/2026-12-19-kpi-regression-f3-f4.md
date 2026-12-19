# 192.168.1.93 复测：KPI 回归（F1~F4 之后）+ F3/F4 专项（2026-12-19）

## 1. 目的与结论

F1（格式 v2）、F2（Snapshot/watch/stats）、F3（组提交）、F4（StreamIter）全部落地后，
在 `192.168.1.93` 上回答两个问题：

1. **有没有回退**：既有 5 类 workload 与 2026-12-18 基线（`2026-12-18-local-nvme-vs-rocksdb.md`）相比是否掉性能？
2. **新特性值多少**：F3 组提交能把「同步写」的写吞吐抬多高、F4 `StreamIter` 比批量游标快多少？

结论：

| 问题 | 结论 | 证据 |
|---|---|---|
| 是否回退 | **没有**。同日 old（pre-F1）/ new（HEAD）**同库双拷贝 5 轮交替**：fillseq −0.35%、readrandom +0.48%、seekrandom +0.9%，P99 差 ≤1% | §3.2 |
| KPI 比值 | 与 2026-12-18 基线**全部落在 ±6%**（写 1.78× vs 1.82×、随机写 1.61× vs 1.68×、未命中读 1.81× vs 1.80×、扫描 0.97× vs 1.02×、命中点查 0.60× vs 0.63×） | §3.1 |
| F3 组提交 | 100B 内联值、`sync=1`：K=1 时 **2,633 op/s**（与 RocksDB `--sync=1` 的 2,645 持平）；K=32 **64,544 op/s（24.5×）**；K=128 **177,702 op/s（67×）**，`write_async` 的 P99 稳定在 3.0~3.4 µs | §5 |
| F4 StreamIter | **175.2 ns/行**，比 `batch=1` 快 **46×**、比 `batch=16` 快 **3.96×**、比 `batch=64` 快 1.94×；`batch≥256` 只有 1.25~1.41×（未达 1.5× 目标）；RSS +0 KB | §6 |

两条本轮新发现（影响以后所有横比）：

- **这台机器核间不同频**：`cpu0` 最高 5.16 GHz（Zen5），`cpu18` 只有 3.29 GHz（Zen5c）。
  历史数据绑的是 `cpu18`，所以**只能在同一绑核口径内横比**；不绑核时绝对吞吐高 1.3~2×（§2.3）。
- **ebony 的真实盘读在这轮是热读**（mmap 页在 `drop_caches` 后仍驻留，`read_bytes=0`），
  所以真实盘表的读数字**不能**当冷读用；冷读结论仍以 2026-12-18 的专项为准。

## 2. 环境与口径

### 2.1 环境

| 项 | 值 |
|---|---|
| 主机 | `zhb-G1619-05`（192.168.1.93），AMD Ryzen AI 9 HX 370，24 线程 / 27 GB |
| 盘 | 本地 NVMe WD SN540，ext4 |
| OS | Ubuntu 26.04.1 LTS |
| 测前 loadavg | 0.34 / 0.64 / 1.13（后台只有 benchmark 自身） |
| 线程 | 单线程（两侧一致） |
| 重复 | 3 次取中位数、报 CV；每轮前 `rm -rf` 库 + `sync` + `echo 3 > drop_caches` |

构建：`RUSTFLAGS="-C target-cpu=native"`，rustc 1.100.1；RocksDB 8.11.4 `db_bench`
（`DEBUG_LEVEL=0`，二进制与 2026-12-18 同一份）。本轮 `dbcmp` 新增 `fillasync` /
`--async_group K` / `--group_commit`，见 §5。

### 2.2 三套口径（与基线一一对应）

| 代号 | 库落在 | 绑核 | 用途 |
|---|---|---|---|
| T18 | `/dev/shm`（tmpfs） | `cpu18` | 与 2026-12-18「A. 引擎口径」逐项对标 |
| T0 | `/dev/shm` | 不绑 | 用户指定口径；看这台机器的峰值 |
| D18 | `/root/bench`（真盘） | `cpu18` | 与基线「C. 真实盘」对标 |
| D0 | `/root/bench` | 不绑 | 用户指定口径 |

### 2.3 为什么必须单独确认「绑核 18」这件事

同一份 RocksDB 二进制、同一份参数，tmpfs 上：

| | 绑 `cpu18` | 不绑 | 倍差 |
|---|---|---|---|
| rocksdb fillseq | 215,221 | 440,261 | **2.05×** |
| ebony fillseq | 383,516 | 565,456 | 1.47× |

`cpu0` 的 `cpuinfo_max_freq` 是 5,157,895 kHz，`cpu18` 是 3,289,474 kHz。
绑 `cpu18` 等价于把测试锁在低频核上，且 RocksDB 的纯内存路径对频率更敏感（2.05× vs 1.47×）——
这也解释了为什么**不绑核时写比值从 1.78× 掉到 1.28×**：不是 ebony 变慢，是 RocksDB 那侧吃了高频核的红利。
ebony 写路径里有更多与频率无关的固定开销（syscall、分配），所以时钟红利吃得少。

## 3. KPI 回归（T18，与基线同口径）

### 3.1 全量跑：新旧二进制各自对 RocksDB

`run_compare.sh`，`REPEAT=3`，200k × 4 KB，绑 `cpu18`，tmpfs。

| 指标 | HEAD（F1~F4） | 2026-12-18 基线 | 变化 | ours/rocks（HEAD） | ours/rocks（基线） |
|---|---|---|---|---|---|
| fillseq | 383,516 | 396,713 | −3.3% | **1.78×** | 1.82× |
| fillrandom | 269,745 | 280,147 | −3.7% | **1.61×** | 1.68× |
| readrandom（命中） | 319,410 | 332,837 | −4.0% | 0.60× | 0.63× |
| readmissing | 5,815,783 | 5,730,735 | +1.5% | **1.81×** | 1.80× |
| seekrandom | 2,987 | 3,141 | −4.9% | 0.97× | 1.02× |
| 命中 P50 / P99 | 1.9 / 9.2 µs | 1.9 / 8.0 µs | P99 +15% | 1.27× / 1.35× | 1.23× / 1.16× |
| 未命中 P99 | 0.1 µs | 0.1 µs | — | 0.1× | 0.1× |
| 扫描 P50 / P99 | 272 / 623 µs | 259 / 602 µs | +5% / +4% | 0.86× / 1.64× | 0.82× / 1.59× |

同日用 **F1 之前的二进制**（`/root/bench/ebony-base`）跑同一套：

| 指标 | pre-F1 | F1-only | F1+F2 | HEAD |
|---|---|---|---|---|
| fillseq | 389,825 | 386,990 | 393,551 | 383,516 |
| fillrandom | 276,703 | 271,413 | 274,160 | 269,745 |
| readrandom | 365,011 | 326,576 | 366,023 | 319,410 |
| readmissing | 5,533,503 | 5,922,976 | 5,775,536 | 5,815,783 |
| seekrandom | 3,226 | 2,980 | 3,073 | 2,987 |

**这张表本身就是噪声的证明**：同一个 pre-F1 二进制，2026-12-18 测 332,837 的 readrandom，
今天测 365,011（+9.7%）；F1-only 与 F1+F2 的 readrandom 差了 12%，而 F2 并没有改读路径的性能。
ebony 的 readrandom 在**进程间**有 ±7% 的抖动（同一进程内 CV 只有 1.6%），所以「逐版本全量跑」
不足以判定回退，必须做下一节的同库交替 A/B。

### 3.2 严格 A/B：同一份库、两个二进制、5 轮交替

做法：用 pre-F1 二进制建一份库 → `cp -a` 成两份 → old / new 各用一份、每轮交替跑。
这样两侧读的是**同一批 SST/vLog 字节**，排除了建库随机性与写回时机差异。

| workload | old（pre-F1）中位 | new（HEAD）中位 | 差异 | old / new P99 |
|---|---|---|---|---|
| fillseq（每轮新建库） | 393,818 | 392,437 | **−0.35%** | 3.9 / 3.9 µs |
| readrandom（fillseq 建的库） | 252,275 | 253,486 | **+0.48%** | 9.6 / 9.6 µs |
| readrandom（fillrandom 建的库，KPI 实际场景） | 353,869 | 353,942 | **+0.02%** | 7.2 / 7.3 µs |
| seekrandom | 2,517 | 2,540 | **+0.9%** | 398 / 396 µs |

**结论：F1~F4 没有带来可测的读写回退。** §3.1 里 −3~5% 的差，量级与这台机器上「同二进制跨进程」
的抖动（±7%）一致，被 A/B 证伪。

> 附带发现：HEAD 打开一份 v1 格式的库后，manifest 版本会被抬到 3，之后 pre-F1 二进制**打不开**
> 这份库（`MANIFEST 版本过高`）。这是预期内的前向不兼容，但做老/新对照实验时必须**用库副本**
> 而不是同一个目录。

## 4. KPI 回归（真实盘）

`run_compare.sh`，`BASE=/root/bench`，`REPEAT=3`。

| 指标（绑 `cpu18`） | ebony | rocksdb | 比值 | 基线（2026-12-18） |
|---|---|---|---|---|
| fillseq | 249,389（CV 2.2%） | 136,322 | **1.83×** | 0.13× |
| fillrandom | 199,836 | 132,665 | **1.51×** | 0.55× |
| readrandom | 20,740 | 21,255 | 0.98× | 1.46× |
| readmissing | 2,127,348 | 1,076,831 | 1.98× | — |
| seekrandom | 641 | 129 | **4.97×** | 5.16× |
| 命中 P50 / P99 | 2.6 / 279 µs | 56.3 / 146 µs | 0.05× / 1.92× | 0.04× / 1.54× |
| WA（fillseq write_bytes） | 697 MB | 1,536 MB | **0.454×** | 0.577× |
| SA（du） | 831.1 MB | 834.2 MB | 0.996× | 0.995× |

**两条差异必须带口径解释，不能当回退**：

1. **写从 0.13× 变成 1.83×，是「盘有没有被写回打满」的差别**。2026-12-18 那轮的 18.5k op/s
   是在连续写 4 GB、盘持续写掉到 ~100 MB/s 之后测的；本轮每轮前 `sync` + `drop_caches`，
   816 MB 在 8 s 内全部进 page cache（`write_bytes` 697 MB），盘没进饱和区。
   两轮能横比的只有 **WA 0.454×（基线 0.577×）与 SA 0.996×**，以及"引擎侧没回退"这一点。
2. **读这轮是热读，不是冷读**。ebony 走 mmap，`echo 3 > drop_caches` 回收不掉仍被映射的页，
   所以 `read_bytes=0`、P50 2.6 µs；RocksDB 每轮只读 40 KB，也基本在内存里。
   因此 readrandom 0.98×（基线冷读 1.46×）**不能**拿来否定冷读结论；
   唯一方向一致的是 seekrandom **4.97×（基线 5.16×）**。
   冷读请以 [`2026-12-18-local-nvme-vs-rocksdb.md`](2026-12-18-local-nvme-vs-rocksdb.md) §4.2 为准。

不绑核（D0）的同一套：fillseq 283k / 152k（1.86×）、fillrandom 257k / 148k（1.74×）、
seekrandom 721 / 130（5.5×）、命中 P99 236 / 149 µs（1.58×）、WA 0.50×。方向与绑核一致。

## 5. F3 专项：组提交（`write_async` + 提交组大小 K）

### 5.1 新增的测量入口

`bench-compare/src/bin/dbcmp.rs` 增加了：

- `--benchmarks fillasync`：每 K 条 `write_async` 只对**最后一条** `wait()`，即每 K 条一次 fsync；
- `--async_group K`：提交组大小（默认 32，K=1 即"逐条同步写"）；
- `--group_commit 0|1`：直接透传 `Options::group_commit`。

**参数选择的关键**：必须用 **100B 内联值**（`--value_size 100 --inline_max 512`）。
4 KB 值会走 vLog，而 vLog 段的 fsync 不参与组提交——实测 4 KB 值下 K=32 只有 2,401 op/s，
组提交完全被 vLog 的逐写 fsync 吃掉。这是 F3 当前的边界，不是 bug。

### 5.2 结果（20,000 条 × 100 B，`sync=1`，真盘，绑 `cpu18`，3 轮中位）

| 配置 | ops/s（3 轮） | 中位 | 相对 K=1 | 单条等效耗时 | 物理写（20k 条） | 每操作写 |
|---|---|---|---|---|---|---|
| ebony K=1（逐条 fsync） | 2,156 / 2,633 / 2,633 | 2,633 | 1.0× | 380 µs | 87.6 MB | 4.38 KB |
| ebony K=8 | 19,300 / 19,526 / 19,870 | 19,526 | 7.4× | 51 µs | 15.9 MB | 0.80 KB |
| ebony K=32 | 65,466 / 63,094 / 64,544 | 64,544 | **24.5×** | 15.5 µs | 8.27 MB | 0.41 KB |
| ebony K=128 | 192,946 / 177,702 / 138,270 | 177,702 | **67×** | 5.6 µs | 6.35 MB | 0.32 KB |
| RocksDB `--sync=1` | 2,646 / 2,636 / 2,645 | 2,645 | 1.0× | 378 µs | — | — |
| RocksDB `--sync=0` | 739,234 / 744,102 / 739,918 | 739,918 | 281× | 1.4 µs | — | — |

读法：

- **K=1 与 RocksDB `--sync=1` 完全持平**（2,633 vs 2,645，差 0.5%），说明 ebony 的逐条 fsync
  路径没有额外开销；差距只在"一次 fsync 带几条写"。
- **K=32 是实用档**：24.5× 提升，P99 仍是 3.1 µs（`write_async` 返回延迟不受影响，
  变长的只有每 K 条一次的 `wait()`）。K=128 再翻 2.7×，但 CV 升到 16%
  （末轮 138k：156 次 fsync 的抖动全落在总时长 113 ms 里）。
- **物理写放大同步下降**：4.38 KB/op → 0.41 KB/op（K=32）。逐条 fsync 时 20,000 条只写了 2 MB 数据，
  却产生 87.6 MB 物理写（43.8×），来自每次 fsync 触发的块落盘（4 KB 页）与 ext4 事务提交。
- 与 `--sync=0` 的 740k 还差 4.2×（K=128），这部分就是每 128 条一次 fsync 的必然成本；
  想再往上只能加大 K 或换 `sync_file_range` 这类"不保证掉电"的语义。

## 6. F4 专项：`StreamIter`

`cargo run --release --example measure_stream_iter`（200,000 行 × 100 B 内联值，同一进程内对比）：

| 方式 | 总耗时 | 每行 | 相对 `StreamIter` |
|---|---|---|---|
| `scan_range` 全量物化 | 39.08 ms | 195.4 ns | 慢 12% |
| `ScanCursor` batch=1 | — | 8,058.6 ns（每批重定位 7.86 µs） | **46.0×** |
| `ScanCursor` batch=16 | — | 693.4 ns（7.97 µs） | **3.96×** |
| `ScanCursor` batch=64 | — | 339.4 ns（9.22 µs） | 1.94× |
| `ScanCursor` batch=256 | — | 246.7 ns（13.13 µs） | 1.41× |
| `ScanCursor` batch=1024 | — | 218.7 ns（23.82 µs） | 1.25× |
| **`StreamIter`** | **35.04 ms** | **175.2 ns** | 1.00× |

- 对 `batch=1` 的 46× 是"每批重定位 7.9 µs"的直接体现：逐条游标每次都要重新定位 block，
  而 `StreamIter` 一次定位后顺着 block 走。
- 对 `batch=16/64` 仍是 3.96× / 1.94×，**满足 ≥1.5× 的验收线**；
  但 `batch≥256` 只有 1.25~1.41×——批量足够大时 `ScanCursor` 的重定位已被摊薄，
  `StreamIter` 的优势回到"省一次 Vec 物化"（比 `scan_range` 快 12%）。
- RSS +0 KB（全量与 20,000 行子区间都是），流式语义成立。

## 7. 复现命令

```bash
# 同步 + 构建（远端无 .git，rsync 不要加 --delete）
rsync -a --exclude '.git' --exclude 'target' --exclude 'data' \
  /Users/zhb/workspace/ebony/ root@192.168.1.93:/root/bench/ebony/
ssh root@192.168.1.93 'cd /root/bench/ebony && \
  RUSTFLAGS="-C target-cpu=native" cargo build --release -p bench-compare --bin dbcmp'

# T18：引擎口径、绑核（与 2026-12-18 基线同口径）
BASE=/dev/shm/bench REPEAT=3 TASKSET_CPU=18 DROP_CACHE=0 \
  OUT=/root/bench/results-2026-12-19-tmpfs-pin18 ./scripts/compare/run_compare.sh
# T0：不绑核
BASE=/dev/shm/bench REPEAT=3 DROP_CACHE=0 \
  OUT=/root/bench/results-2026-12-19-tmpfs ./scripts/compare/run_compare.sh
# D18 / D0：真实盘
BASE=/root/bench REPEAT=3 TASKSET_CPU=18 OUT=/root/bench/results-2026-12-19-nvme-pin18 \
  ./scripts/compare/run_compare.sh
BASE=/root/bench REPEAT=3 OUT=/root/bench/results-2026-12-19-nvme \
  ./scripts/compare/run_compare.sh

# 同库交替 A/B（读）
bash /root/bench/ab-read-randdb.sh      # fillrandom 建库场景
bash /root/bench/ab-read-write.sh       # fillseq 建库 + 写路径
bash /root/bench/ab-seek5.sh            # seekrandom 5 轮

# F3
bash /root/bench/f3-group.sh
# 单点手测
/root/bench/ebony/target/release/dbcmp --db /root/bench/data/f3 --benchmarks fillasync \
  --num 20000 --value_size 100 --inline_max 512 --sync 1 --async_group 32

# F4
cd /root/bench/ebony && cargo run --release --example measure_stream_iter
```

## 8. 原始数据

- [`2026-12-19-raw/tmpfs-pin18/`](2026-12-19-raw/tmpfs-pin18)：T18 的 `raw.tsv` + `env.txt`
- [`2026-12-19-raw/tmpfs/`](2026-12-19-raw/tmpfs)：T0
- [`2026-12-19-raw/nvme-pin18/`](2026-12-19-raw/nvme-pin18)：D18
- [`2026-12-19-raw/nvme/`](2026-12-19-raw/nvme)：D0
- [`2026-12-19-raw/ab-base/`](2026-12-19-raw/ab-base)、[`ab-f1/`](2026-12-19-raw/ab-f1)、[`ab-f2/`](2026-12-19-raw/ab-f2)：中间版本全量跑
- [`2026-12-19-raw/ab-samedb.tsv`](2026-12-19-raw/ab-samedb.tsv)：同库双拷贝 3 轮（读）
- [`2026-12-19-raw/ab-read-randdb.tsv`](2026-12-19-raw/ab-read-randdb.tsv)：fillrandom 建库 5 轮读 A/B
- [`2026-12-19-raw/ab-seek5.tsv`](2026-12-19-raw/ab-seek5.tsv)：seekrandom 5 轮 A/B
- [`2026-12-19-raw/f3-group.tsv`](2026-12-19-raw/f3-group.tsv)：F3 K 扫描
- [`2026-12-19-raw/f4-streamiter.txt`](2026-12-19-raw/f4-streamiter.txt)：F4 例程输出

## 9. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-19 v1 | 首版：F1~F4 后的 KPI 回归（绑核/不绑核、tmpfs/真盘）+ 同库交替 A/B 证无回退；F3 组提交 K 扫描；F4 StreamIter 对比。记录核间不同频与 mmap 热读两个口径陷阱 |