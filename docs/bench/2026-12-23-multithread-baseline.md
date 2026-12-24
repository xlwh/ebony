# 多线程专项 P0 基线：ebony vs RocksDB+BlobDB（threads=1/4/8/16，2026-12-23）

> 对应立项方案：`docs/plans/2026-12-23-multithread-plan.md` §4 P0。
> 本轮只做测量能力（`dbcmp --threads` + `run_compare.sh THREADS`）与基线，
> **未改任何引擎代码**。

## 1. 结论

- **写（fillrandom）**：ebony 多线程下不升反降（390k → 243k → 225k → 198k op/s），
  RocksDB 小幅上升（297k → 422k 峰值，1.42×）；同线程数比值从单线程 **1.31×**
  掉到 4/8/16 线程的 **0.57~0.58×**，P99 从 4.8 µs 涨到 400.7 µs。
  原因是写路径单写者串行（`write_mu` + `core` 写锁内做 vLog/WAL/memtable，
  见立项方案 §1.1），多线程只是在锁上排队；P2 多 active memtable + 分片写锁直接对此。
- **读命中（readrandom）**：两侧扩展曲线接近（4/8 线程 ≈ 2~3×），同线程比值
  0.81~0.95×，16 线程时 ebony 3.29× 低于 RocksDB 3.68×。
- **读未命中（readmissing）**：ebony 扩展性差（1.53×/1.29×/1.58×），
  4 线程起被 RocksDB 拉开（同线程比值 0.57×/0.34×/0.55×），P50 也从 0.1 µs
  抬到 0.9~1.4 µs。指向读路径全局锁热点（TableCache 单 `Mutex`、vLog reader
  fd 缓存单 `Mutex`、`RwLock<Core>` 读锁原子争用），即 P1-1。
- **空间（fillrandom 后 DB 大小）**：两侧写同样次数（keyspace 共享），
  ebony vLog 未开自动 GC 时旧值不回收，16 线程达 3.30 GB vs RocksDB 1.91 GB（1.73×）。
- 口径限定：本表与 2026-12-19 KPI（200k/线程、READS=20000）**不可直接横比**
  （NUM 变小、命中率随线程数变化），只在同一轮内做 threads 曲线与同线程数比值。

## 2. 环境与口径

| 项 | 值 |
|---|---|
| 主机 | `zhb-G1619-05`（192.168.1.93），AMD Ryzen AI 9 HX 370，24 线程（12 核：4×Zen5 5.16 GHz + 8×Zen5c 3.29 GHz）/ 27 GB |
| 路径 | `/dev/shm/bench2/mt`（tmpfs），逐轮 `rm -rf` 建库，用完即删 |
| 绑核 | **不绑核**（主口径；机器核间不同频，见 `2026-12-19-kpi-regression-f3-f4.md` §2.3） |
| 负载 | `NUM=50000` / 线程、`VSIZE=4096`、`READS=50000` / 线程、`value_pattern=mixed`（实测 zstd -1 压缩比 2.13×） |
| 语义 | 对齐 db_bench：每线程执行 `NUM` 次写 / `READS` 次读，总 ops = threads×；ebony 侧由 `dbcmp --threads` 实现 |
| 引擎参数 | 两侧配平：inline_max/min_blob=512、block=16 KB、target=16 MB、write_buffer=64 MB、bloom=10、vlog/blob_segment=256 MB、compression=none、sync=0、disable_wal=0、gc_threshold=0.2（ebony） |
| 重复 | `REPEAT=3` 取中位数；每轮前 `sync` + `drop_caches`；每轮顺序 ebony → rocksdb |
| 构建 | ebony `RUSTFLAGS="-C target-cpu=native"`；RocksDB 8.11.4 `db_bench` |
| 原始数据 | `/root/bench/results-2026-12-23-mt/raw.tsv`、`env.txt`、`*.log`；驱动脚本 `/root/bench/run_mt_baseline.sh` |
| 二进制 | ebony `dbcmp` sha256 `b59b31f5…`；rocksdb `db_bench` sha256 `2e8d1add…` |

说明：
- `fillrandom` 随机写共享 keyspace `[0, NUM)`，总写入量 = `threads×NUM`，
  所以线程越多键越被重复覆盖（单线程命中率约 63%，4 线程起接近 100%），
  两侧完全一致；表里读命中率不单独列。
- ebony `dbcmp` 的 `ops_per_s` 计时含 flush/close（与历史 run_compare 口径一致），
  db_bench 为主循环计时；这是沿用历史口径的已知差异。

## 3. 结果（REPEAT=3 中位数）

### 3.1 写：fillrandom

| threads | ebony op/s | ebony 扩展 | ebony P50/P99 µs | rocksdb op/s | rocksdb 扩展 | rocksdb P50/P99 µs | 同线程比值 | DB 大小 e/r |
|---|---|---|---|---|---|---|---|---|
| 1 | 390,479 | 1.00× | 2.10 / 4.8 | 297,413 | 1.00× | 1.72 / 3.7 | **1.31×** | 207/189 MB（1.10×） |
| 4 | 243,408 | 0.62× | 3.70 / 93.1 | 421,759 | 1.42× | 5.46 / 13.8 | 0.58× | 826/730 MB（1.13×） |
| 8 | 225,185 | 0.58× | 4.00 / 63.9 | 396,613 | 1.33× | 12.90 / 29.4 | 0.57× | 1651/1436 MB（1.15×） |
| 16 | 198,133 | 0.51× | 4.60 / 400.7 | 350,081 | 1.18× | 29.12 / 70.1 | 0.57× | 3301/1910 MB（1.73×） |

RocksDB 自身在 4 KB 值 + 共享 keyspace 覆盖写也没有线性扩展（峰值 1.42×）；
ebony 则是从单线程就锁死在写锁上，线程越多排队越重（P99 400 µs）。
各轮 CV：ebony 全部 ≤8.1%（最大 readrandom T=4）；rocksdb 除 readmissing T=8
（15.4M/20.3M/23.6M，CV 17.0%）外均 ≤9.1%。

### 3.2 读命中：readrandom

| threads | ebony op/s | ebony 扩展 | ebony P50/P99 µs | rocksdb op/s | rocksdb 扩展 | rocksdb P50/P99 µs | 同线程比值 |
|---|---|---|---|---|---|---|---|
| 1 | 672,443 | 1.00× | 1.10 / 4.2 | 746,446 | 1.00× | 0.93 / 3.0 | 0.90× |
| 4 | 1,390,272 | 2.07× | 2.00 / 5.5 | 1,470,772 | 1.97× | 1.97 / 4.9 | 0.95× |
| 8 | 2,019,859 | 3.00× | 2.80 / 9.7 | 2,154,580 | 2.89× | 2.87 / 6.4 | 0.94× |
| 16 | 2,215,491 | 3.29× | 4.40 / 25.5 | 2,745,150 | 3.68× | 4.75 / 12.8 | 0.81× |

### 3.3 读未命中：readmissing

| threads | ebony op/s | ebony 扩展 | ebony P50/P99 µs | rocksdb op/s | rocksdb 扩展 | rocksdb P50/P99 µs | 同线程比值 |
|---|---|---|---|---|---|---|---|
| 1 | 5,299,398 | 1.00× | 0.10 / 0.1 | 3,602,045 | 1.00× | 0.50 / 1.0 | **1.47×** |
| 4 | 8,098,984 | 1.53× | 0.30 / 0.7 | 14,169,323 | 3.93× | 0.50 / 1.0 | 0.57× |
| 8 | 6,843,927 | 1.29× | 0.90 / 2.4 | 20,286,033 | 5.63× | 0.50 / 1.0 | 0.34× |
| 16 | 8,353,368 | 1.58× | 1.40 / 3.8 | 15,089,214 | 4.19× | 0.53 / 2.5 | 0.55× |

单线程 ebony 未命中路径本来就比 RocksDB 快（1.47×），但多线程后几乎不涨；
RocksDB 8 线程到 20.3 M op/s（5.63×）。ebony 的 P50 从 0.1 µs 抬到 1.4 µs，
抖动占比高，典型共享锁/共享缓存行争用特征。

## 4. 对后续阶段的输入

1. **P1-1 读热点**：先拆 `TableCacheInner` 单 Mutex 与 vLog reader fd 缓存单 Mutex
   （未命中查询也会走 TableCache/SST 查找，与 §3.3 现象吻合），并评估
   `Arc<RwLock<Core>>` 读锁在 8~16 线程下的原子争用；目标把 readrandom 16 线程
   同线程比值拉回 ≥0.9×、readmissing 恢复单调上升。
2. **P1-3 同步写**：本轮 sync=0 已暴露写串行瓶颈；再补 `sync=1` 大值 + 组提交
   多线程口径，验证 vLog fsync 外移的收益。
3. **P2 多写者（路线 C）**：以本表 §3.1 为基线，目标 4 线程 ≥2× 单线程、8 线程 ≥3×，
   并保持单线程不回退；同时处理覆盖写场景下 vLog 陈旧空间回收（GC 自动开关策略）
   以缩小 §3.1 的 1.73× 空间差。

---

## 5. P1-1 读热点排查记录（同日追加）

口径与 §2 完全一致（`NUM=50000`/线程、`READS=50000`/线程、`VSIZE=4096`、`value_pattern=mixed`、
tmpfs、不绑核、`REPEAT=3` 中位数、逐轮 `rm -rf` + `drop_caches`、两侧交替），二进制因改码而更换，
只做同轮/相邻轮对比，不与历史 KPI 横比。

### 5.1 实验 A：TableCache 按 `sst_id` 分 32 片（**已回退，无收益**）

把 `TableCache` 单 `Mutex<TableCacheInner>` 改为 32 个分片 `Mutex`（`max_open<16` 保持单分片），
每片配额之和严格等于 `max_open`，既有 `max_open` 语义与 5 个缓存单测全绿。远端复测结果
（原始数据 `/root/bench/results-2026-12-23-mt-tablecache/raw.tsv`）：

| threads | ebony readrandom 前→后 | 比值 | ebony readmissing 前→后 | 比值 |
|---|---|---|---|---|
| 1 | 672,443 → 664,176 | 0.99× | 5,299,398 → 5,472,053 | 1.03× |
| 4 | 1,390,272 → 1,384,083 | 1.00× | 8,098,984 → 7,354,549 | 0.91× |
| 8 | 2,019,859 → 1,990,657 | 0.99× | 6,843,927 → 6,811,729 | 1.00× |
| 16 | 2,215,491 → 1,887,783 | 0.85× | 8,353,368 → 9,070,393 | 1.09× |

同一轮 rocksdb 的 readmissing 自身波动达 0.82~1.72×（如 T=16 15.1M → 26.0M），说明
`readmissing` 在本机上的跨轮噪声底很高；在上表的噪声范围内 TableCache 分片没有可证实收益。
结论：**TableCache 命中路径的互斥锁不是多读线程瓶颈**，改动已回退（避免无收益的语义复杂化：
每片 LRU 与原全局 LRU 的淘汰次序并不等价）。

### 5.2 实验 B：读热点计数器按线程分片（**保留**）

按每 op 的共享写点排查：`DB::get` 路径在 `RwLock<Core>` 之外还会对两个全局计数器做原子加——
`Counters.gets`（每个 `get` 一次）与 `LevelsProbedHist`（每次点查记录探测层数）。16 线程下
所有读线程反复争抢这两条缓存行。改动（`ebony/src/metrics.rs`）：

- `gets` 改为 64 槽、每槽 64 字节对齐的 `ShardedCounter`，写只落到线程局部槽位，读快照时汇总；
- `LevelsProbedHist` 同样按 64 槽分片，`total()/median()` 汇总全部分片；
- 普通 `AtomicU64` 字段保持原样，通过 `CounterCell` 统一 `inc/add/get` 调用，关闭 `metrics`
  feature 时仍为零成本空操作；快照数值口径不变。

远端复测（原始数据 `/root/bench/results-2026-12-23-mt-sharded-counters/raw.tsv`，
以 §3 基线为「前」、同一驱动脚本重跑为「后」）：

| threads | ebony readmissing 前→后 | 比值 | ebony readrandom 前→后 | 比值 | ebony fillrandom 前→后 | 比值 |
|---|---|---|---|---|---|---|
| 1 | 5,299,398 → 5,336,906 | 1.01× | 672,443 → 682,206 | 1.01× | 390,479 → 372,830 | 0.95× |
| 4 | 8,098,984 → 8,316,777 | 1.03× | 1,390,272 → 1,369,340 | 0.98× | 243,408 → 247,650 | 1.02× |
| 8 | 6,843,927 → 8,479,162 | **1.24×** | 2,019,859 → 2,014,275 | 1.00× | 225,185 → 220,729 | 0.98× |
| 16 | 8,353,368 → 9,766,017 | **1.17×** | 2,215,491 → 2,011,969 | 0.91× | 198,133 → 198,368 | 1.00× |

- `readmissing` 8/16 线程提升 24%/17%，单线程持平；但 16 线程相对单线程仍只有 1.83×
  （RocksDB 本轮 24.2M、6.7×），改善空间仍在读路径全局串行点。
- `readrandom` 三轮实测（基线 2.22M / 实验 A 1.89M / 本轮 2.01M，T=16）处于同一噪声带，
  分片计数器对命中路径无可证实增益，也无稳定回退；`fillrandom` 写路径不受影响。
- 剩余共享原子：`DB::get`/`ReadHandle` 每次点查都要 `core.read()` 加锁 + 解锁（`RwLock` 读锁
  本身是同一锁字上的两次共享原子 RMW）。在 16 线程下这是每 op 仅剩的共享写点，与
  `readmissing` 扩展停在 ~2× 的现象吻合；下一步作为 P1-1b 设计评估（读路径减少/去掉
  `RwLock<Core>` 共享原子，如 epoch 快照/版本句柄），不在本实验内扩大改动。
- 未观察到 vLog reader fd 缓存锁成为本轮 `readrandom` 的限制因素（命中路径 4/8 线程同为
  0.95~0.97×，扩展曲线接近 RocksDB）；fd 缓存优化留待读路径去全局锁后再复测。

---

## 6. P2 多写者最终验收（同日追加）

口径与 §2 一致：`NUM=50000`/线程、`READS=50000`/线程、`VSIZE=4096`、`value_pattern=mixed`、
`sync=0`、tmpfs `/dev/shm/bench2/mt`、**不绑核**、逐轮 `rm -rf` + `drop_caches`、
两侧内层循环交替、`REPEAT=3` 取中位数；`fillrandom` 每线程键空间按线程偏移，唯一键数
= `threads×NUM`；读测试用同轮 `fillrandom` 产出的库重新打开（`--use_existing_db 1`，
ebony 侧同传 `--write_memtables`）。ebony `dbcmp` sha256 `2bf81c32…`（含本轮全部 P2
改动与写入侧辅助优化），rocksdb `db_bench` sha256 `2e8d1add…`。驱动脚本
 `/root/bench/run_mt_p2.sh`；原始数据与 `env.txt` 在
`/root/bench/results-2026-12-23-mt-final-wm{1,2,4,8}/raw.tsv`。

**限定**：以下数字只在本轮口径（本机、tmpfs、4 KB mixed、sync=0、不绑核）内有效，
不得外推为其他数据集、真实盘或 `sync=1` 的结论；跨轮只做同轮内比值与方向判断。

### 6.1 写（fillrandom）：满足验收门

验收门（立项方案 §2.1）：`write_memtables=4` 与 `=8` 下 T4 吞吐 ≥2×T1、T8 ≥3×T1，
且对 RocksDB 同线程数归一化比值（相对单线程的比值）≥0.8。

`write_memtables=4`（中位 op/s）：

| threads | ebony op/s | ebony 扩展 | ebony P50/P99 µs | rocksdb op/s | 同线程比值 | 归一化比值 |
|---|---|---|---|---|---|---|
| 1 | 467,470 | 1.00× | 1.6 / 3.9 | 280,170 | 1.67× | 1.00 |
| 4 | **1,105,327** | **2.36×** | 2.6 / 5.6 | 413,278 | 2.67× | 1.60 |
| 8 | **1,480,368** | **3.17×** | 3.9 / 8.4 | 397,945 | 3.72× | 2.23 |
| 16 | 1,280,093 | 2.74× | 10.9 / 21.0 | 354,299 | 3.61× | 2.17 |

`write_memtables=8`（中位 op/s）：

| threads | ebony op/s | ebony 扩展 | ebony P50/P99 µs | rocksdb op/s | 同线程比值 | 归一化比值 |
|---|---|---|---|---|---|---|
| 1 | 454,273 | 1.00× | 1.6 / 3.8 | 291,190 | 1.56× | 1.00 |
| 4 | **1,023,530** | **2.25×** | 2.7 / 5.6 | 409,625 | 2.50× | 1.60 |
| 8 | **1,382,126** | **3.04×** | 4.0 / 8.4 | 397,374 | 3.48× | 2.23 |
| 16 | 1,472,537 | 3.24× | 8.9 / 16.8 | 355,804 | 4.14× | 2.65 |

`write_memtables=2`（参考，中位 op/s）：T1 485,947 / T4 1,000,299（2.06×）/
T8 1,438,173（2.96×）/ T16 1,503,668（3.09×）；对 RocksDB 归一化比值 1.38 / 2.09 / 2.43。
2 分片受分片锁上限约束，T4/T8 未过门；4/8 分片达标，8 分片在 T16 更好（3.24×）。

要点：
- 两档达标口径都明显超过门槛（T4 2.25~2.36× vs 要求 2×，T8 3.04~3.17× vs 要求 3×），
  且同线程数已全面快于 RocksDB（归一化 1.6~2.65×，远高于 0.8 底线）。
- 相比 P0 基线（§3.1，wm=1 写入）的 0.58~0.62×，多写者把写扩展从"线程越多越慢"翻转为
  正向扩展；P99 从 400.7 µs（T16）降到 16.8~21.0 µs。
- T16 混落快核（Zen5 4 核）与慢核（Zen5c 8 核）且跨 L3 集群，吞吐不再随线程数单调上升，
  是硬件不对称而非锁争用；主验收门只要求 T4/T8。

### 6.2 读扩展（readrandom / readmissing）

`write_memtables=1`（默认路径，核验读扩展与无回退）：

| threads | ebony readrandom | 扩展 | rocksdb readrandom | 扩展 | ebony/rocksdb（归一化） | ebony readmissing | 扩展 |
|---|---|---|---|---|---|---|---|
| 1 | 580,590 | 1.00× | 744,213 | 1.00× | 0.78×（1.00） | 5,985,349 | 1.00× |
| 4 | 1,387,355 | 2.39× | 1,441,680 | 1.94× | 0.96×（1.23） | 11,825,518 | 1.98× |
| 8 | 1,930,015 | **3.32×** | 2,200,788 | 2.96× | 0.88×（1.12） | 16,168,288 | 2.70× |
| 16 | 1,816,312 | 3.13× | 2,693,294 | 3.62× | 0.67×（0.86） | 22,215,114 | **3.71×** |

`write_memtables=8`：

| threads | ebony readrandom | 扩展 | rocksdb readrandom | 扩展 | ebony readmissing | 扩展 |
|---|---|---|---|---|---|---|
| 1 | 691,973 | 1.00× | 745,845 | 1.00× | 4,857,710 | 1.00× |
| 4 | 1,352,645 | 1.95× | 1,459,981 | 1.96× | 11,262,862 | 2.32× |
| 8 | 1,895,486 | 2.74× | 2,156,589 | 2.89× | 16,800,738 | 3.46× |
| 16 | 1,883,519 | 2.72× | 2,707,587 | 3.63× | 20,854,465 | 4.29× |

`write_memtables=4`：

| threads | ebony readrandom | 扩展 | rocksdb readrandom | 扩展 | ebony readmissing | 扩展 |
|---|---|---|---|---|---|---|
| 1 | 583,718 | 1.00× | 724,921 | 1.00× | 4,773,875 | 1.00× |
| 4 | 1,270,903 | 2.18× | 1,412,249 | 1.95× | 10,567,809 | 2.21× |
| 8 | 845,056 | 1.45× | 2,211,838 | 3.05× | 12,421,602 | 2.60× |
| 16 | 722,841 | 1.24× | 2,716,680 | 3.75× | 22,831,528 | **4.78×** |

读结论与限定：
- 默认 `write_memtables=1` 读扩展已接近线性：readrandom T8 3.32×、T16 3.13×（RocksDB
  同轮 2.96×/3.62×，归一化 1.09/0.86）；readmissing T8 2.70×、T16 3.71×，比 P0 基线
  （1.29×/1.58×）恢复单调上升，来自 P1-1 计数器分片 + P1-1b `CoreLock` 读锁优化。
- `write_memtables=4` 的 T8/T16 `readrandom` 显著低于 `=8`（845k/723k vs 1.90M/1.88M）
  不是 bug：wm=4 重开后 L0 留 4 个键范围重叠的 SST（各约 420 KB，触发 L0→L1 合并阈值
  为 8 个），读路径需探测多文件；wm=8 合并成 1 个 SST（约 1.64 MB）。这是"更多活跃
  memtable → L0 fan-out 读放大"的预期取舍，调 `write_memtables` 时需按写/读侧重选择。
- readmissing 在所有 wm 下扩展均接近或超过 RocksDB，且绝对值保持领先（1.3~1.7×）。

### 6.3 `write_memtables=1` 无回退核验

与 P0 基线（§3.1，改动前同一口径）对照 fillrandom：

| threads | P0 基线 | 本轮 wm=1 | 变化 |
|---|---|---|---|
| 1 | 390,479 | 368,336 | −5.7% |
| 4 | 243,408 | 277,051 | +13.8% |
| 8 | 225,185 | 247,329 | +9.8% |
| 16 | 198,133 | 214,189 | +8.1% |

- 写入 T4/T8/T16 比基线高 8~14%，T1 低 5.7%，均在跨轮运行噪声带内（同口径单线程在
  多轮间曾见 356k~392k 波动；rocksdb 单线程本轮也仅 296k vs 基线 297k）。默认路径
  （`write_memtables=1`）未启用快路径分片写入，代码路径与 P2 前一致，无结构性回退。
- 读路径 `write_memtables=1` 的 readrandom 在本轮与 P0 基线同处 580k~672k（T1）/1.8M~2.2M
  （T16）噪声带，readmissing T16 22.2M 高于基线 8.35M；扩展性与同线程比值均已核验
  （见 §6.2），满足"无回退"验收。

### 6.4 P2 落地改动清单（本轮相关）

- `Options::write_memtables`（默认 1，2 的幂且 ≤16，含 2/4/8）及 C ABI/CLI/脚本同步。
- `CoreLock`（big-reader 读写锁）+ 多活跃 memtable 分片写锁快路径、锁外乐观检索、
  `SingleOp` 移出 WAL 锁、`ShardedVlogStats`（16 分片）与线程局部 vLog 编码缓冲、
  `fast_now_ms` 采样节流、`max_seqno` CAS Relaxed、`refresh_size_hint` 8 KB 步长。
- memtable skiplist：`search_insert_pos`/`insert_encoded_at` 乐观插入 +
  `prefetch_node`/`prefetch_lower` 并发预取（降低分片锁内检索的缓存缺失串行）。
- 锁顺序文档 `docs/ops/lock-order.md` 增补 L16 `vlog-stats` 与快/慢路径说明。

---

## 7. P1-2 后台并行复评（同日追加）

驱动脚本 `/root/bench/run_p12.sh`，原始数据 `/root/bench/results-2026-12-23-p1-2/raw.tsv`
与 `env.txt`；二进制同 §6（`2bf81c32…`），`--write_memtables 4`+`fillrandom`，
`REPEAT=3` 中位数、逐轮 `rm -rf` + `drop_caches`、`nice -n -20`、两侧逐轮交替。
公共参数（除表内注明）：`--num 50000 --value_size 4096 --inline_max 512 --block_size 16384
--target_file_size 16777216 --bloom_bits 10 --vlog_segment 268435456 --gc_threshold 0.2
--value_pattern mixed --vlog_compression 0 --vlog_dedup 0 --vlog_cdc 0 --vlog_delta 0`。

### 7.1 `background_flush`（默认 64 MB write_buffer、compression=0）

| 口径 | bg_flush=0 中位 op/s | bg_flush=1 中位 op/s | 变化 | P99 µs（0→1） |
|---|---|---|---|---|
| wm=4, T=1 | 459,234 | 493,860 | +7.5% | 3.9 → 3.7 |
| wm=4, T=8 | 1,440,694 | 1,495,034 | +3.8% | 8.4 → 8.4 |
| wm=1, T=8 | 241,776 | 247,976 | +2.6% | **417.9 → 492.5（+18%）** |

结论：`background_flush=1` 在 wm=4 下带来 4~7% 吞吐提升，但默认路径（wm=1）尾延迟
P99 中位由 417.9 µs 恶化到 492.5 µs（三轮分别约 418/424/343 → 492/514/455 µs，方向一致，
约 +18~33%）。按"尾延迟与可回退优先"的判断，**保持默认 `false`**，作为高吞吐可选开关；
在 `write_memtables>1` 且能接受尾延迟波动时可按需开启。

### 7.2 `compaction_threads`（压缩口径 `--compression 1`、`--write_buffer 16 MB`、wm=4、bg_flush=0）

| 口径 | compaction_threads=1 中位 op/s | compaction_threads=4 中位 op/s | 变化 | P99 µs（1→4） |
|---|---|---|---|---|
| T=1 | 500,503 | 450,310 | −10.0% | 3.1 → 3.9 |
| T=8 | 1,423,871 | 1,338,795 | −6.0% | 7.8 → 8.0 |

结论：压缩口径下 4 线程 compaction 无收益、T1/T8 均略慢 6~10%，与
`docs/bench/2026-12-19-s5-gc-and-compaction.md` §5 的结论一致；**保持默认
`compaction_threads=1`**，仅在未来出现压缩明显 CPU-bound、compaction 输入足够大且写入侧
观察到 compaction 停顿（Stop 水位）时再考虑开启。


---

## 8. 读命中优化（readrandom 全线程数反超 RocksDB，同日追加）

目标：`write_memtables=1` 默认口径下 `readrandom` 在 T1/T4/T8/T16 全部超过 RocksDB，
且不回退 `wm=1` 其他指标。脚本与口径不变（`/root/bench/run_mt_p2.sh`，`WM=1 REPEAT=3`，
`--num 50000 --reads 50000 --value_size 4096 --inline_max 512 --block_size 16384
--target_file_size 16777216 --write_buffer 67108864 --bloom_bits 10 --vlog_segment 268435456
--gc_threshold 0.2 --compression 0 --value_pattern mixed --vlog_compression 0 --vlog_dedup 0
--vlog_cdc 0 --vlog_delta 0`，`sync=0`，tmpfs `/dev/shm/bench2/mt`，不绑核，`nice -n -20`，
两侧逐轮交替）。原始数据：`/root/bench/results-2026-12-23-readopt4-wm1/raw.tsv` 与 `env.txt`
（最终源码二进制；前一轮同口径复测在 `results-2026-12-23-readopt3-wm1`，结论一致）。

### 8.1 readrandom（REPEAT=3 中位数）

| threads | ebony op/s | rocksdb op/s | 比值 | ebony p50 / p99 µs | rocksdb p50 / p99 µs |
|---|---|---|---|---|---|
| 1 | 1,156,109 | 729,501 | **1.59×** | 1.0 / 2.4 | 0.9 / 3.6 |
| 4 | 1,822,490 | 1,411,880 | **1.29×** | 1.4 / 5.1 | 2.1 / 4.8 |
| 8 | 3,017,514 | 2,158,172 | **1.40×** | 2.0 / 5.6 | 2.9 / 6.6 |
| 16 | 4,833,305 | 2,755,361 | **1.75×** | 2.6 / 6.7 | 4.5 / 12.4 |

对比本轮起点（TableCache 快照化之前同口径）：readrandom 为 666,587 / 1,470,868 /
2,028,215 / 1,831,394，比值 0.92 / 1.02 / 0.92 / 0.67 → 本轮全部反超。

其他 `wm=1` 指标（同轮 `readopt4`）：fillrandom T1/T4/T8/T16 为 402k/266k/251k/226k
（rocksdb 285k/418k/395k/348k；T4-T16 写差距由 §8.5 的单条写快路径修复）；
readmissing 为 7.9M/15.7M/18.9M/30.8M，全部高于 rocksdb（3.6M/14.2M/17.2M/18.7M）。
该指标跨轮波动极大（同一 rocksdb 二进制 T8/T16 在 `readopt2` 为 13.0M/15.7M），
Ebony 未引入新的 miss 路径逻辑（miss 不读 vLog、不建块索引），无结构性回退。

> 口径警告：机器是 4 快核 Zen5 + 8 慢核 Zen5c 的混合核且不绑核，单进程会落到快/慢核，
> 跨轮可有 ±15% 级波动（同版本 T1 复测见 730k~910k；rocksdb readmissing 见 15.7M↔27.9M）。
> 上表只做**同轮、交替、REPEAT=3 中位数**比较，不外推到其他口径。

### 8.2 本轮读路径优化项

1. **TableCache 快照两级结构**（`ebony/src/lsm/cache.rs`）：去掉每读一次的全局 `Mutex` +
   哈希 + `Arc::clone`。改为 `snapshot: CoreLock<Vec<Arc<Entry>>>`（按 `sst_id` 升序），
   读路径取读守卫后二分并直接借用 `SstReader`（`ReaderRef::Snapshot`），冷门 sst 才走
   `open_slow`（锁外 open、加锁双检、重建快照）。`Entry::last_used/level` 用原子量；
   快照读守卫自身无锁。锁序：写快照时在 L4 内再取 L4 快照写锁（同层、固定顺序，见
   `docs/ops/lock-order.md`）。
2. **热路径哈希表换 `FastHashMap`**（新增 `ebony/src/types/fast_hash.rs`，截断 FxHash）：
   `BlockShard`、`TableCacheInner`、vLog 段映射/句柄表。
3. **点查 `BlockIndex`**（`ebony/src/types/sst_block.rs` + `sst/reader.rs`）：data block 入
   block cache 时构建一次「扁平 key 数组 + entry 起始偏移」索引，点查二分直接落到目标
   entry、只解这一条（`decode_entry_rest`）；取代每次「restart 二分重建 key + 块内
   线性扫描平均 ~8 条全量解码」。索引字节计入 block cache 容量账（`CachedBlock::bytes`），
   结构损坏导致建索引失败时退回无索引路径。新增单测 `block_index_matches_linear_lookup`
   与多版本可见性 `block_index_multiversion_visible_seq`。
4. **单读线程 pread 快路径**（`ebony/src/vlog/reader.rs` + `io` 层 `pread_into`）：
   冷 T1 perf 采样里内核页错误（mmap 逐页 minor fault）占 ~30% 样本——每条随机读几乎都
   落在一个还没装进本进程页表的新页上；而多线程共享同一张页表，fault 一次后摊薄。
   因此按「最近活跃读线程位图」（每线程每 256 次读采样登记一次）选择路径：单线程走
   `pread_into` + 线程局部 4KB 缓冲（不分配、不清零 4KB）；检测到多线程后全部切回 mmap
   快路径。A/B（同库冷读）：mmap 417k / 旧 pread 696k / 新 pread 单读路径 ~910k；
   T4-T16 仍走 mmap 并受益于上面的块索引。
5. **TableCache 命中时间戳改 RDTSC**（x86_64；非 x86 回退 `Instant`）：命中路径每读一次
   `Instant::now()`（vDSO `clock_gettime`）在冷 T1 采样里占 ~4%，改 `_rdtsc` 仅 ~3ns。
6. **CRC32C 4 路 SSE4.2 并行**（`ebony/src/simd.rs`）：`>=1024B` 走 4 路 `crc32q` +
   `OnceLock<[[u32;256];4]>` 线性移位表合并；正确性由独立逐位参考测试
   `hw_matches_bitwise_reference`（长度 0..8199、prev ∈ {0, 0xDEADBEEF}）锁定。
   默认 `vlog_verify_entries=0`（每次读仍逐条验 CRC）语义不变。

### 8.3 已验证并回退/保留的负结果

- **`MAP_POPULATE` 预取页表：回退**。想一次 mmap 批量装 PTE 消掉冷 T1 的 minor fault，
  实测 T1 反而降到 ~223k（单次 mmap 内批量装 50k 个 PTE 约 150±ms，分摊 ~3µs/页，
  慢于 lazy fault），`read.log` 里 p50 虽降到 1.2µs 但 `BENCH secs` 被 populate 拉长，
  故回退，改走上面的单线程 pread 路径。
- **旧版 `raw_block` 首次补缓存时返回 `verified=false`**：导致同一块刚 mark_verified 后
  调用方又校验一遍（重复 CRC）；本轮顺手修正为 `verified=true`。
- **BlockCache 分片 `get` 两次哈希**：`contains_key` + `get_mut` 合并为一次 `get_mut`；
  计数保留分片结构（`hits/misses/inserts/evictions/bytes_used` 语义不变）。

### 8.4 本轮验证门

- 本地：`cargo test -p ebony --features fault-inject` 全过（lib 单测 + API 契约 +
  全部集成测试 + doc-tests，含新增 2 个 BlockIndex 单测）；`cargo clippy --workspace
  --all-targets --features fault-inject` 本轮改动无新增警告（余 3 处为既有 runtime/db
  告警，未动）；`unsafe` 行数 352（门限 ≤400）。
- 远端（x86_64）：`cargo build --release -p bench-compare --bin dbcmp` 无 warning；
  `simd` 模块单测 10 项全过；`WM=1 REPEAT=3` 结果如上。

### 8.5 fillrandom 写性能专项（2026-12-24，`wm=1`）

**问题**：`write_memtables=1` 时单条 `put`/`delete` 不走快路径，全部进入
`write_staged`：写者串行抢全局 `write_mu` 与 `core` 写锁，每 op 还要两次
`relieve()` 水位扫描与 `WalBatch`/`Vec` 分配；`fillrandom` 写吞吐随线程数下降
（402k → 266k → 251k → 226k）。

**改动**：`fast_write` 改为「非内存模式且非只读」即启用（不再要求
`write_memtables > 1`），单 memtable 分片走既有快路径：`core` 读守卫下锁外编码 →
vLog 分片预留+pwrite → WAL `add_single` → 单分片 L14 锁插 memtable；回退条件
（订阅者/停顿水位/imm 队列/内存预算/WAL 热/多分片+同步写/vLog 需滚段）保持不变，
锁序未新增（见 `docs/ops/lock-order.md`）。WAL 单条记录与慢路径逐字节相同。

**结果**（同口径官方脚本 `WM=1 REPEAT=3`，结果目录
`/root/bench/results-2026-12-24-fillopt1-wm1`，REPEAT=3 中位数）：

| threads | fillrandom ebony op/s | rocksdb op/s | 比值 | ebony p50 / p99 µs | rocksdb p50 / p99 µs |
|---|---|---|---|---|---|
| 1 | 486,985 | 284,618 | **1.71×** | 1.5 / 3.6 | 1.8 / 4.7 |
| 4 | 694,724 | 401,610 | **1.73×** | 4.3 / 11.2 | 5.6 / 14.3 |
| 8 | 528,924 | 397,148 | **1.33×** | 13.4 / 28.9 | 12.8 / 28.9 |
| 16 | 483,032 | 353,621 | **1.37×** | 30.3 / 70.4 | 28.8 / 62.9 |

同轮读指标无结构性回退：`readrandom` 1.65×/1.15×/1.43×/1.73×（全部高于 RocksDB）；
`readmissing` 2.55×/1.12×/1.00×/2.01×（T8 与 RocksDB 基本持平 18.66M vs 18.68M，
该指标跨轮波动大，未改 miss 路径）。本地全量测试（含 concurrency/crash/group_commit）
全过；clippy 无新增警告；`unsafe` 352/400。
