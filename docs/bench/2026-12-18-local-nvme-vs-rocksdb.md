# 本机 NVMe 回归：Ebony vs RocksDB 8.11.4，三种口径（2026-12-18）

## 1. 目的与结论

在 `192.168.1.93`（24 核 / 27 GB / 本地 NVMe）上重跑引擎对比，回答一个问题：
**2026-12-09 那轮（60 核 ECS，页缓存丢不掉）的结论在"真能丢页缓存、真 fsync"的机器上还成立吗？**

结论分三层，因为这台机器上"引擎本身"和"端到端"是两个不同的答案：

| 口径 | W1 写 | W2 未命中读 P99 | W3 范围扫描 | 命中点查吞吐 |
|---|---|---|---|---|
| **A. 引擎口径**（tmpfs，无盘，CV<5%） | **1.82× / 1.68×** | **0.1×（快 10×）** | 1.02× | 0.63× |
| **B. 真实盘冷读**（静置后丢页缓存） | — | — | **5.16×** | 1.46× |
| **C. 真实盘写**（默认持久化语义） | **0.13×**（最好轮 0.36×） | — | — | — |

1. **引擎本身仍然领先**：拿掉磁盘和 fsync 干扰（tmpfs）后，fillseq **1.82×**、
   fillrandom **1.68×**、未命中读 **1.80×**，全部 CV<5%。这修正了 12-09 的 1.445×/1.47×
   ——那个数被 ECS 的 CPU 配额和热读口径叠加污染了。
2. **真实盘写的 0.13× 是持久化语义差，不是引擎慢**。ebony 在每次 flush 时对 SST 与
   manifest 各做一次 `fdatasync`，关库时再同步所有 vLog 段；RocksDB 8.11.4 在
   `--sync=0`、`bytes_per_sync=0` 下对 flush 输出**不做任何 fsync**（见 §4.3 的源码依据）。
   本机 `fdatasync` 16 MB 约 12~27 ms，连续写 4 GB 后盘的持续写从 ~1.3 GB/s 掉到 ~100 MB/s，
   这 8 倍差距由这一条决定。
3. **冷读是 ebony 更强、但读放大更差**：冷读下 readrandom **1.46×**、seekrandom **5.16×**；
   代价是每次 4 KB 命中读实际从盘上读 36.8 KB（RocksDB 8.2 KB，4.5×），因为 16 KB block
   + vLog 段是按块读的。RocksDB 每次读的 P50 反而高（115 µs vs 4.6 µs）。

> 与 12-09 那轮**不能混比绝对值**（机器、盘、页缓存状态全不同）。可比的是"引擎间比值"，
> 而且只在同一口径内可比。

## 2. 环境

| 项 | 值 |
|---|---|
| 主机 | `zhb-G1619-05`（192.168.1.93），迷你主机 |
| CPU / 内存 | 24 线程（AMD Ryzen AI 9 HX 370）/ 27 GB |
| 盘 | 本地 NVMe WD SN540，`/root` 466 GB |
| OS | Ubuntu 26.04.1 LTS，kernel 7.x |
| 三轮 loadavg | 0.23 / 0.48 / 0.6~1.1（后台仅 benchmark 自身） |
| 绑核 | `taskset -c 18` + `nice -n -20` |
| 线程 | 单线程（两侧一致） |
| `drop_caches` | **可写**（与 12-09 的 ECS 不同，那台是只读容器） |

构建：

- ebony `dbcmp`：rustc 1.100.1，`RUSTFLAGS="-C target-cpu=native"`，
  sha256 `943725c9…`
- RocksDB `db_bench`：8.11.4，`DEBUG_LEVEL=0`（带 `-march=native`），sha256 `2e8d1add…`

> 构建坑：Ubuntu 26.04 的系统 `libgflags` 是 GCC 15 的 `libstdc++` 编的，
> 用 `g++-13` 编 RocksDB 会在链接期报 `CXXABI_1.3.15 / GLIBCXX_3.4.32 not found`。
> 解法：**对象用 `g++-13` 编（8.11.4 源码在 GCC 15 下编不过）、最终链接用 `g++-15`**。
> 两侧 ABI 兼容，`db_bench` 冒烟 292k ops/s 正常。

## 3. 参数配平

与 12-09 完全一致（脚本 `scripts/compare/run_compare.sh` 的 `BASE` 常量）：

| 参数 | 值 |
|---|---|
| 键数 / value | 200,000 / 4,096 B |
| 读次数 / 扫描 | 20,000；seek 256 × 1,000 |
| min blob / blob file | 512 B / 256 MB |
| block size / target file | 16 KB / 16 MB |
| write buffer / bloom | 64 MB / 10 bits |
| 压缩 / sync | none / off |
| 重复 | 3 次取中位数，报 CV |

## 4. 三种口径

### 4.1 A：引擎口径（tmpfs，无盘干扰）

把 `BASE` 指到 `/dev/shm/bench`（符号链接到同一份二进制），数据集落在 tmpfs：
写不进块层、读不碰盘，两侧都只剩 CPU + 内存路径。**这是唯一能干净比"引擎"的口径。**

| 指标 | ebony | rocksdb | ours / rocks | CV（ours / rocks） |
|---|---|---|---|---|
| fillseq | **396,713 op/s** | 217,717 | **1.82×** | 0.20% / 0.30% |
| fillrandom | **280,147 op/s** | 167,132 | **1.68×** | 0.32% / 0.67% |
| readrandom（命中） | 332,837 op/s | **525,610** | 0.63× | 1.61% / 2.22% |
| readmissing（未命中） | **5,730,735 op/s** | 3,190,810 | **1.80×** | 4.27% / 0.52% |
| seekrandom | **3,141 op/s** | 3,084 | 1.02× | 0.35% / 0.07% |
| 命中点查 P50 / P99 | 1.9 / 8.0 µs | **1.54** / 6.87 µs | 1.23× / 1.16× | — |
| 未命中 P99 | **0.1 µs** | 1.0 µs | **0.1×** | — |
| 扫描 P50 / P99 | **259** / 601.6 µs | 315 / **378.8** µs | 0.82× / 1.59× | — |
| 空间放大（du） | 830.6 MB | 834.8 MB | 0.995× | — |

**读这张表**：

- 写与未命中读**结构性领先**（1.7~1.8×），CV 全在 5% 以内，可复现。
- **命中点查吞吐 0.63×** 是唯一明确的短板，P99 也只落后 1.16×（12-09 是 0.86×）。
  根因仍是 DD-087/088 的 4 KB 访存墙，与拷贝、CRC、绑定都无关。
- **范围扫描回到 1.02×**：12-09 的 1.36× 是那个 ECS 上的块缓存/顺序读优势，
  在 tmpfs 上没有顺序 IO 可言，两者回到同一起跑线。
- tmpfs 下 `write_bytes=0`（不进块层），所以 **WA 只能用口径 C 的数据算**。

### 4.2 B：真实盘冷读（建库 → sync → 静置 → 丢页缓存 → 读）

先 `fillseq` 建库、`sync` 等回写落定、静置 5 s，之后每轮再 `sync` + 静置 3 s +
`echo 3 > drop_caches` 才开测——目的是不让"上一阶段 1.4 GB 脏页的写回"和读测试抢盘
（不做静置时，RocksDB 的命中读 P50 会从 115 µs 抖到 57 µs、吞吐差 2 倍）。

| 指标（3 轮中位数） | ebony | rocksdb | ours / rocks |
|---|---|---|---|
| readrandom | **12,977 op/s**（CV 2.1%） | 8,895（CV 16.7%） | **1.46×** |
| readrandom P50 / P99 | **4.6 µs** / 317.8 µs | 115.3 µs / **206.5 µs** | 0.04× / 1.54× |
| 每次命中读的实际盘读 | 736.6 MB / 20k = **36.8 KB** | 163.6 MB / 20k = **8.2 KB** | **4.5× 读放大** |
| seekrandom | **1,089 op/s**（CV 2.6%） | 211（CV 0.7%） | **5.16×** |
| seekrandom P50 / P99 | **845 µs** / 1,771 µs | 5,214 µs / 11,950 µs | 0.16× / 0.15× |
| 每次 seek 的盘读 | 618 KB | 608 KB | 1.02× |

**两个反直觉但可复现的事实**：

1. **读放大 4.5× 却仍快 1.46×**：ebony 每次命中读要拉 16 KB block + 16 KB 对齐的 vLog 段读
   （36.8 KB/次），RocksDB 只读 8.2 KB。但 RocksDB 每次读的 P50 是 115 µs
   （单线程、每次 get 都走一遍 seek + blob 读），ebony 是 4.6 µs——**延迟差 25 倍，
   吞吐差 1.46 倍**，说明瓶颈在每操作固定开销而不是带宽。
2. **seekrandom 在两个口径下方向相反**：冷读 5.16×（顺序读优势兑现），tmpfs 1.02×
   （没有顺序 IO 可省）。引用这条数字时必须带口径。

### 4.3 C：真实盘写——为什么是 0.13×

同一台机器、同一份库、真盘：`fillseq`/`fillrandom` 各 5 轮、**两引擎交替**、每轮前
`sync` 等回写落定再清库，消除轮间写回干扰。

| bench | ebony（5 轮） | rocksdb（5 轮） | 中位数比值 |
|---|---|---|---|
| fillseq | 18,537 / 18,649 / 21,134 / 26,506 / **58,146** | 55,217 / 158,222 / **160,204** / 160,726 / 161,672 | **0.13×**（最好轮 0.36×） |
| fillrandom | 18,780 / 19,978 / 25,789 / 26,301 / **44,060** | 43,288 / 43,325 / **47,191** / 53,789 / 143,258 | **0.55×** |

写放大 **0.577×**（816 MB vs 1,414 MB）、空间放大 **0.995×**（与 12-09 的 0.513× / 0.996×
同量级，SA 一致，WA 因两侧落盘节奏不同略有出入）。

**根因（已核到源码，不是猜测）**：

- ebony 的写路径每 flush 一个 SST 就 `fdatasync` 一次（`sst/writer.rs`），
  manifest 提交再同步一次；`DB::close()` 会把所有 vLog 段同步一遍。
- RocksDB 8.11.4 在 `bytes_per_sync=0`（默认）时，`WritableFileWriter::Sync()` 里
  `pending_sync_` 恒为假 ⇒ **flush 出来的 SST 一次都不落盘**；即便设了
  `bytes_per_sync`，`PosixWritableFile::RangeSync` 走 `sync_file_range`
  （不 flush 盘缓存）。`--sync=0` 又让 WAL 也不同步。
- 本机 `fdatasync` 实测：空闲时 16 MB 平均 **12 ms**（等效 1.33 GB/s），
  有并发写回时 **27 ms**（590 MB/s）；连续写 4 GB 后盘的持续写掉到 ~100 MB/s
  （816 MB / 8 s）。ebony 因为要真落盘，直接吃到这条曲线；
  RocksDB 的写入停在 page cache，测到的是内存速度。

所以这 8 倍差的是**"已经 flush 的数据在掉电后是否还在"**，不是引擎的数据通路。
ebony 最好那一轮 58,146 op/s（3.44 s）与 12-09 ECS 上的 58,745 op/s 基本一致，
说明**引擎侧没有回退**；差的是那块盘在 4 GB 连续写之后的持续写能力。

**取舍建议**：需要"RocksDB 同级（更弱）持久化、换写吞吐"的场景，目前**没有开关**——
`sync_writes=false` 只关掉逐写 WAL 同步，flush 时的 SST/manifest fsync 是硬编码的。
这条已作为后续候选（`sst_sync` 选项或改走 `sync_file_range`），未在本轮实现。

> **2026-12-19 补正**：上面"根因"里"ebony 慢在 flush 时的 fsync"这半句已被实测推翻。
> `Options::flush_sync=false` 落地后，同参数、同二进制 A/B（5 轮交替）`fillseq` 中位
> 18,792 → 18,666 op/s（−0.7%）；`strace` 侧全库只有 1 个 SST、13 次 `fdatasync`、
> 合计 96 ms，占 8.75 s 的 1.1%；进程 user+sys 仅 0.67 s，其余 6.9 s 是内核按设备速率
> 做脏页限流。真正拉开差距的是"RocksDB 只需把 800 MB 写进 page cache 就返回，写回落在
> 测量窗口之外"，以及本机持续写带宽本身会从 ~700 MB/s 掉到 ~100 MB/s。
> 数据见 [`2026-12-19-flush-sync-ab.md`](2026-12-19-flush-sync-ab.md)。

## 5. 与 2026-12-09 那轮相比，哪些结论变了

| 指标 | 12-09（60 核 ECS，热读） | 本轮 A（tmpfs，引擎口径） | 说明 |
|---|---|---|---|
| fillseq | 1.474× | **1.82×** | ECS 是共享配额、CPU 被限，RocksDB 那侧更吃亏 |
| fillrandom | 1.312× | **1.68×** | 同上 |
| readmissing | 1.82× | **1.80×** | 一致，DD-091 的效果稳定复现 |
| seekrandom | 1.347× | 1.02× | 热口径下没有顺序 IO 优势，12-09 的 1.35× 是块缓存效应 |
| 命中点查吞吐 | 0.763× | 0.63× | 方向一致，机器越快差距越明显 |
| 命中点查 P99 | 0.855× | 1.16× | 方向反转，两轮都在 ±20% 内，属平台差异 |

**结论层面的修正**：12-09 的"写 1.47×、扫描 1.35×"应更新为
**"引擎口径写 1.8×、扫描在建库冷读下 5×/热口径持平"**，并明确
"端到端写吞吐取决于盘的 fsync 能力与持久化策略，不能用一个倍数概括"。

## 6. 复现命令

```bash
# 环境（Ubuntu 26.04）：依赖 + Rust + RocksDB
apt-get install -y g++-13 libgflags-dev libsnappy-dev liblz4-dev libzstd-dev libbz2-dev
curl https://sh.rustup.rs -sSf | sh -s -- -y --profile minimal      # rustc 1.100.1
curl -L https://github.com/facebook/rocksdb/archive/refs/tags/v8.11.4.tar.gz | tar xz
cd rocksdb-8.11.4 && make -j12 db_bench DEBUG_LEVEL=0 CC=gcc-13 CXX=g++-13
# 若链接报 CXXABI_1.3.15 / GLIBCXX_3.4.32：改用 g++-15 重链（对象不重编）
make -j12 db_bench DEBUG_LEVEL=0 CC=gcc-15 CXX=g++-15

# A. 引擎口径（tmpfs）
mkdir -p /dev/shm/bench && ln -sfn /root/bench/ebony /dev/shm/bench/ebony
ln -sfn /root/bench/rocksdb-8.11.4 /dev/shm/bench/rocksdb-8.11.4
BASE=/dev/shm/bench NUM=200000 VSIZE=4096 READS=20000 SEEK=256 SEEK_READS=1000 \
  REPEAT=3 TASKSET_CPU=18 DROP_CACHE=0 OUT=/root/bench/results-tmpfs \
  ./scripts/compare/run_compare.sh

# C. 真实盘（口径同 12-09，但本机能丢页缓存）
BASE=/root/bench REPEAT=3 TASKSET_CPU=18 OUT=/root/bench/results-nvme \
  ./scripts/compare/run_compare.sh
```

冷读专项（B）与 5 轮交替写 A/B 用的是一次性脚本，输出已归档在
[`2026-12-18-raw/coldread.tsv`](2026-12-18-raw/coldread.tsv) 与
[`2026-12-18-raw/write-interleaved-ab.tsv`](2026-12-18-raw/write-interleaved-ab.tsv)。

## 7. 原始数据

- [`2026-12-18-raw/tmpfs/`](2026-12-18-raw/tmpfs)：口径 A 的 `raw.tsv` + `env.txt`
- [`2026-12-18-raw/nvme-cold/`](2026-12-18-raw/nvme-cold)：口径 C（脚本原样跑）的 `raw.tsv` + `env.txt`
- [`2026-12-18-raw/coldread.tsv`](2026-12-18-raw/coldread.tsv)：口径 B 的 3×2 轮
- [`2026-12-18-raw/write-interleaved-ab.tsv`](2026-12-18-raw/write-interleaved-ab.tsv)：口径 C 的 5 轮交替

## 8. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-18 v1 | 首版：本机 NVMe 三轮口径（tmpfs 引擎 / 真实盘冷读 / 真实盘写），定位写端 8 倍差距为 fsync 语义差，修正 12-09 的写/扫描倍数 |