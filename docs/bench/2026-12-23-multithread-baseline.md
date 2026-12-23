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
