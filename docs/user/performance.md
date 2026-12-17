# 性能口径与实测数据

这份文档回答三个问题：

1. **ebony 到底多快**——给可复现的绝对数字，而不是"比 X 快 N 倍"；
2. **这些数字是怎么测出来的**——口径写清楚，你才能判断它是否适用于你的场景；
3. **怎么自己测**——以及怎么避免测错（我们踩过的坑都在 §5）。

> 一句话结论（2026-12-09 读路径优化后）：**写、扫描、写/空间放大全面领先
> RocksDB 8.11.4**（写 1.47×、扫描 1.35×、写放大 0.51×），**未命中点查
> 反超 1.82×（p99 0.2 µs vs 2.59 µs）**，命中点查 P99 领先 0.86×；
> 命中点查**吞吐**仍落后 ~0.76×（隔离长序列测试已追平 1.03×，见 §4.2），
> 根因是 4KB 大 value 的访存，与拷贝、CRC、语言绑定都无关。
>
> 一句话结论（2026-12-16，ebony / bbolt v1.5.0 / badger v4.9.6 三方同机同口径，见 §3.4）：
> **100B 写 1.43× bbolt、1.82× badger；混合读写 1.71× / 1.85×；负查询 1.60× / 2.36×；
> 命中点查与 bbolt 持平（1.00×，p99 4 µs vs 5 µs）**；4KB 开 vLog 后写 2.4× bbolt、
> 常驻内存 70 MB（内联 1075 MB）。唯一结构性落后仍是 bbolt 的 mmap 零拷贝扫描。

---

## 1. 测量口径（先看这节，否则数字没有意义）

### 1.1 硬件与环境

| 项 | 值 |
|---|---|
| 主机 | 独立 Linux 服务器（非开发机、非容器共享） |
| CPU | 60 核 x86_64（Xeon，Broadwell 级） |
| 内存 | 64 GB |
| 磁盘 | 本地 SSD，300 GB 可用 |
| OS / libc | Alibaba Group Enterprise Linux Server 7.2 / glibc 2.17 |
| 测试时 loadavg | 0.02 / 0.39（两轮），确认机器空闲 |
| 绑核 | `taskset -c 30` + `nice -n -20` |

**为什么强调"独立机器 + 绑核"**：开发机上同时跑 IDE、浏览器、编译，延迟分位数
会混入调度抖动。实测同一份代码在忙机器上 p99 能差 3 倍以上。

### 1.2 构建口径

两侧都必须满足，否则对比无效：

| 引擎 | 构建 |
|---|---|
| ebony | `cargo build --release`，`RUSTFLAGS="-C target-cpu=native"`，rustc 1.100.1 |
| RocksDB | 8.11.4，**`DEBUG_LEVEL=0`**，`-march=native` |
| Pebble / bbolt | 对应版本的 release 构建 |

**`DEBUG_LEVEL=0` 是硬要求**。RocksDB 的 `make` 默认是 `DEBUG_LEVEL=1`：带
`-g`、不定义 `NDEBUG`、断言全开，实测比 `DEBUG_LEVEL=0` 慢一大截。用默认值编出来
的 RocksDB 去对比，会得到"ebony 快好几倍"的假结论。

### 1.3 参数配平口径

引擎对比（ebony `dbcmp` vs RocksDB `db_bench`）逐项对齐：

| 参数 | 值 | 两侧一致 |
|---|---|---|
| 键数 / value 大小 | 200,000 / 4,096 B | ✓ |
| 读次数 | 20,000 | ✓ |
| 扫描 | 1,000 次 × 每次 256 条 | ✓ |
| min blob size | 512 B | ✓ |
| blob file size | 256 MB | ✓ |
| block size | 16 KB | ✓ |
| target file size | 16 MB | ✓ |
| write buffer | 64 MB | ✓ |
| bloom bits/key | 10 | ✓ |
| 压缩 | **none**（含 blob 压缩） | ✓ |
| sync | **off** | ✓ |
| 线程 | **1**（ebony 是单写者引擎） | ✓ |

**单线程是必须的**：ebony 的写入是单写者模型（见 [`tuning.md`](tuning.md) §6），
`db_bench --threads=1` 才可比。多线程对比会把"RocksDB 的并发能力"算成
"ebony 慢"，那不是同一个问题。

### 1.4 测量方法

| 项 | 做法 | 原因 |
|---|---|---|
| 热身轮 | 每个 (引擎, 基准) 先跑一轮不计入统计 | 首次打开库、页缓存未热会显著抬高 CV（实测 RocksDB 读测试 CV 曾达 26~31%） |
| 重复次数 | 3 次取**中位数** | 中位数比均值抗离群值 |
| 变异系数 | 报 CV（标准差/均值），要求 < 10% | CV 大说明环境不稳，数字不可信 |
| 冷读尝试 | 读测试前 `echo 3 > /proc/sys/vm/drop_caches` | 否则测的是页缓存 |
| IO 计量 | 读 `/proc/<pid>/io` 的 `write_bytes` / `read_bytes` | 独立于引擎内部计数，避免"自说自话" |
| 磁盘占用 | 关闭后 `du -sb` | 运行时测会把未落盘的 WAL 算进去 |

### 1.5 报什么指标

| 指标 | 含义 | 方向 |
|---|---|---|
| `ops/s` | 吞吐（中位数） | 越大越好 |
| `p50` / `p99` | 单次操作延迟分位数 | 越小越好 |
| `write_bytes` | 进程实际写盘字节（写放大分子） | 越小越好 |
| `du` | 关闭后的库目录大小（空间放大） | 越小越好 |

**只看吞吐会骗人**：P99 才决定长尾体验。ebony 的命中点查吞吐落后 RocksDB，
但 P99 反而更好（§3.1），这是"更少的后台抖动"换来的。

---

## 2. 怎么自己复现

```bash
# 引擎对引擎（需要 Linux + RocksDB 8.11.4 + db_bench）
BASE=/root/bench NUM=200000 VSIZE=4096 READS=20000 SEEK=256 SEEK_READS=1000 \
  REPEAT=3 TASKSET_CPU=30 ./scripts/compare/run_compare.sh
# 产出：$OUT/raw.tsv（逐项中位数）、$OUT/env.txt（环境快照，含两侧二进制 sha256）
```

```bash
# 多语言绑定 vs 同语言原生引擎（三引擎：ebony-cgo / pebble / bbolt）
export LD_LIBRARY_PATH=$PWD/target/release
cd bench/go-native-vs-cgo
go run . -n 50000 -vsize 100  -reps 2
go run . -n 50000 -vsize 4096 -reps 2
go run . -n 50000 -vsize 4096 -reps 2 -vlog   # 开 KV 分离
```

```bash
# 单机微基准（Rust，不依赖 RocksDB）
cargo run --release -p ebony --example bench_vlog_cache
cargo run --release -p ebony --example profile_read
cargo run --release -p ebony --example profile_hit
```

```bash
# 三引擎同机对照（ebony / bbolt / badger，需要 Linux + Go）
cd bench/three-way
go build -o threeway . && go build -o surveybin ./survey
OUT=/root/bench/results N=100000 REPS=3 ./run.sh                  # 12 个吞吐 workload
ONLY_SURVEY=1 OUT=/root/bench/results N=100000 REPS=3 ./run.sh    # 17 个能力 workload + 14 条功能用例
# 产出：raw.tsv / survey.tsv / functional.tsv / survey.tsv.err（校验行）/ env.txt
```

**报告基准时的最低要求**（否则别人无法判断可信度）：硬件与核数、loadavg、
绑核与否、两侧构建配置（尤其 RocksDB 的 `DEBUG_LEVEL`）、全部配平参数、
重复次数与 CV。

---

## 3. 实测数据

> §3.1–§3.3 来自 2026-12-09 的一轮环境（ebony vs RocksDB / Go 引擎）。完整记录与两轮原始输出见
> [`../bench/2026-12-09-remote-linux-vs-rocksdb.md`](../bench/2026-12-09-remote-linux-vs-rocksdb.md)。
> §3.4–§3.5 换成了 2026-12-16 的三引擎同机数据（含 bbolt / badger，以及本轮优化的净效果），
> 原始数据见 [`../bench/2026-12-16-raw-opt/`](../bench/2026-12-16-raw-opt)，完整分析见
> [`../bench/2026-12-16-ebony-vs-bbolt-badger-m1m6.md`](../bench/2026-12-16-ebony-vs-bbolt-badger-m1m6.md)。
> **两轮之间机器负载不同（load 3.5 → 6.2），跨轮次百分比只能按量级看。**

### 3.1 ebony vs RocksDB 8.11.4（Rust，单线程，4KB value）

| 指标 | ebony | RocksDB | 比值（ebony/RocksDB） |
|---|---|---|---|
| 顺序灌入 `fillseq` | **58,745 op/s** | 39,846 | **1.47×** |
| 随机灌入 `fillrandom` | 48,663 op/s | 37,098 | **1.31×** |
| 随机点查（命中） | 184,941 op/s | 242,391 | 0.76×（P99 见末行） |
| 随机点查（不存在） | **2,602,478 op/s** | 1,431,127 | **1.82× 反超** |
| 范围扫描 `seekrandom` | **1,697 op/s** | 1,260 | **1.35×** |
| 写放大（fillseq） | 836 MB | 1,632 MB | **0.51×** |
| 空间放大（du） | 830 MB | 834 MB | 0.996× |
| 命中点查 P99 | **14.0 µs** | 16.38 µs | **0.86×** |
| 未命中点查 P99 | **0.2 µs** | 2.59 µs | **0.077×（13×）** |

> 上表为 2026-12-09 **读路径优化后**的第三轮数据。优化前未命中读为
> 0.75×（111 万 op/s）——修复"每次点查都逐层重建文件列表"（DD-091）后
> **提升 2.33× 并反超**。三轮完整记录见
> [`../bench/2026-12-09-remote-linux-vs-rocksdb.md`](../bench/2026-12-09-remote-linux-vs-rocksdb.md) §4/§4.1。

两轮独立复跑（间隔约 30 分钟、各自清库）结论一致，灌入吞吐有 ±8% 波动
（CV 6~8%），其余稳定。

**读吞吐与 P99 的方向相反**，这是真实存在的：ebony 的单次读更慢但长尾更短。
如果你的场景对 p99 敏感（在线服务），这个组合往往比"平均更快但偶发卡顿"更好用。

### 3.2 ebony（Go cgo 绑定）vs 纯 Go 引擎

5 万键、批 256、`sync=off`、单线程、重复 2 次取中位数。

**100 B value**

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | 619,897 | 692,974 | **841,661** | 6.9 MB |
| pebble | 1,240,390 | 713,053 | 557,615 | 5.5 MB |
| bbolt | 472,544 | 1,216,311 | 2,195,595 | 16.0 MB |

**4 KB value，内联路径（显式 `vlog_enabled=false`；下表是本文数据采集时的旧默认）**

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | 80,986 | 296,287 | **848,946** | 260.8 MB |
| pebble | 89,866 | 606,180 | 373,278 | 196.2 MB |
| bbolt | 41,695 | 793,481 | 2,006,134 | 297.9 MB |

**4 KB value，vLog 路径（`-vlog`）**

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | **89,110** | 257,738 | **845,625** | 197.8 MB |
| pebble | 84,629 | 620,087 | 368,112 | 196.2 MB |
| bbolt | 41,227 | 770,141 | 1,882,821 | 297.9 MB |

**怎么读这组数**：

- **100B 命中读与 Pebble 基本持平（1.03×）** ⇒ cgo 边界本身（约 33~40 ns/次）
  不是瓶颈，跨语言接入没有引入数量级的开销。
- **4KB 命中读落后 2.0~2.4×**，但 Rust 侧同尺寸对 RocksDB 也落后 1.38× ⇒
  **差距来自引擎的 4KB 访存，不是语言绑定**。换成 Rust 直接调用不会更快。
- **未命中读一直是 ebony 快 1.5~2.3×**：bloom + 不取 value，路径更短。
- **vLog 让 4KB 写反超 Pebble（0.95×）且磁盘 260.8 → 197.8 MB**，代价是命中读
  再慢 13%。注意本基准**读前不 flush**，值还在 memtable，vLog 的优势被低估了。
- **默认值已经变了**：`vlog_enabled` 现在默认 `true`（> `inline_max_bytes` 自动分离），
  所以 4KB 负载默认走第三张表（vLog 行）。上面的内联数据只用于对照"关掉分离会怎样"；
  Go 绑定 `Options{}` 的零值会显式传 `false`，需要 `VlogEnabled: true` 才与 Rust 默认一致。

### 3.3 vLog 开关的影响（同一引擎，4KB）

| 配置 | 写 | 命中读 | 磁盘 |
|---|---|---|---|
| 内联（`vlog_enabled=false`） | 80,986 | 296,287 | 260.8 MB |
| vLog（`vlog_enabled=true`） | 89,110 | 257,738 | 197.8 MB |

**写快 10%、磁盘省 24%、读慢 13%。** 什么时候该开见
[`README.md` §3](README.md#3-什么时候开-kv-分离vlog_enabled)。
**2026-12-16 起 Rust 侧 `Options::new` 默认开**（> 512 B 自动分离），C ABI / Go 绑定
仍是显式传参。

### 3.4 ebony vs bbolt v1.5.0 vs badger v4.9.6（2026-12-16，同机同口径）

n=100,000、batch=256、reps=3 取中位数、每格前清页缓存、`taskset -c 0,1,3,5`；
括号内为 CV。`n/a` = 引擎无此能力（bbolt 无 TTL、badger 无区间删除）。

**100B**

| workload | ebony | bbolt | badger | ebony/bbolt | ebony/badger |
|---|---|---|---|---|---|
| write | **1,359,379** (8.9%) | 949,372 (6.2%) | 745,625 (10.7%) | 1.43× | 1.82× |
| get_hit | 614,788 (6.1%) | **615,254** (11.8%) | 401,569 (0.8%) | 1.00× | 1.53× |
| get_miss | **1,442,348** (0.5%) | 903,704 (4.0%) | 611,494 (10.7%) | 1.60× | 2.36× |
| multiget | 920,290 (2.6%) | **1,176,086** (3.6%) | 482,639 (2.3%) | 0.78× | 1.91× |
| scan_copy | 2,867,416 (18.1%) | **14,041,729** (4.5%) | 1,726,744 (10.6%) | 0.20× | 1.66× |
| seek_copy256 | 3,105,367 (13.4%) | **13,374,893** (1.3%) | 1,009,773 (4.3%) | 0.23× | 3.08× |
| mixed_90r10w | **470,960** (0.6%) | 275,838 (2.1%) | 255,027 (1.4%) | 1.71× | 1.85× |
| get_hit_conc4 | **1,275,841** (4.4%) | 834,377 (1.8%) | 539,478 (6.0%) | 1.53× | 2.36× |
| write_sync | 2,017（496 µs） | 1,752（571 µs） | 2,600（385 µs）¹ | 1.15× | 0.78× |

¹ badger 每次 ack 385 µs 低于实测单次 fsync 地板 480 µs，同步口径不同，不与它比；
ebony 是同口径下最快的（496 µs 里 480 µs 是 fsync，引擎自身 ~14 µs）。

**4KB**

| workload | ebony（内联） | ebony（vLog） | bbolt | badger |
|---|---|---|---|---|
| write | 99,616 | **236,223** | 98,989 | 217,753 |
| get_hit | 173,987 | 271,202 | 251,332 | **267,634** |
| get_miss | 1,261,855 | **1,487,236** | 719,608 | 589,392 |
| multiget | 291,924 | 319,121 | **383,724** | 318,072 |
| mixed_90r10w | 137,388 | **195,723** | 159,543 | 166,105 |
| get_hit_conc4 | 442,119 | **505,122** | 364,350 | 435,413 |
| 磁盘 | 701 MB | 780 MB | **596 MB** | 732 MB |
| RSS | 1075 MB | **70 MB** | 51 MB | 508 MB |

**怎么读**：

- **100B 写/混合/负查询全面领先**（1.43×/1.71×/1.60× bbolt，1.82×/1.85×/2.36× badger），
  命中点查与 bbolt 持平（1.00×），并发读 1.53×。
- **`scan`/`seek` 的原始格子不放在这张表里**：bbolt 是 mmap 零拷贝，40.4M / 36.7M ops/s
  不与 ebony 的 3.66M / 3.35M 同义；可比口径是 `scan_copy` / `seek_copy256`
  （每行都交给你一份拷贝），ebony 仍慢 4~5×，这是架构差异（见 §4.3、§6）。
- **4KB 内联是 ebony 最弱的一格**（写与 bbolt 持平、RSS 1075 MB）；**开 vLog 后写 2.4× bbolt、
  1.08× badger，RSS 降到 70 MB**，代价是同步写要落两处（`write_sync` 972 ops/s）。

### 3.5 2026-12-16 这轮优化的净效果

同轮对照（口径见 §3.4），只列有明确因果的格子：

| 改动 | 口径 | 改前 | 改后 | 说明 |
|---|---|---|---|---|
| 同步 compaction 尖刺修复 | 4KB `ns_put`（单键写） | 1,721 | **9,612** | 5.6×；剩下的是一次 1.27 s 的 L0→L1 摊薄，当时只能等下一次写在调用栈上压（DD-127 之后交给后台 worker；这一格的两个数字仍是同步时代的） |
| 内存模式写路径 | 4KB `mem_write` | 94,587 | **244,059** | 2.6×；WAL 长度预估 + 去中转拷贝 + MemIo 纯追加 |
| `drop_range` 只重写受影响区间 | 4KB `drop_range` | 11,244 | **13,641** | +21%；整文件覆盖的场景从"读+写数百 MB"降到"一次 manifest 提交"（用例断言 0 重写） |
| scan 零拷贝迭代器 | `reverse_scan` / `ns_scan` / `mem_scan` | — | **+11% / +33% / +17%** | 同机 paired A/B；取消每行 `to_vec` 与克隆 |
| `multi_get` 句柄表复用 | 100B `multiget` | 1,205,412 | **1,257,387** | +4%；锁与哈希不再是主成本，剩余在块解析分配 |

整组水位：**4KB 组 ebony 自身中位 +25%（同轮对手 −2.5%）；100B 组对手中位 −13%、ebony −6%**
（整机 load 4.5 → 6.2，这轮整机更慢），即相对位置反而改善。判据：回退 ≤3% 记为噪声、
>5% 必须在报告里解释——本轮没有需要解释的回退。

---

## 4. 为什么快 / 为什么慢（归因，不是辩解）

### 4.1 写：靠写放大减半

`fillseq` 写放大 **0.51×**（836 MB vs 1632 MB）。两个来源：

1. **KV 分离**：4KB value 在 LSM 里只占 16B 的 `ValueRef`，compaction 搬的是引用
   而不是 4KB 数据；
2. **trivial move**：单文件且下层无重叠时零字节下推。

写放大减半直接换来 compaction 的 CPU/IO 减半，所以写吞吐能到 1.4×。

### 4.2 读：4KB 命中点查的访存瓶颈

这是目前**唯一明确的性能短板**，已定量到根因（DD-087 / DD-088）：

- 用 `sample` 采样，`_platform_memcmp` 占 **53%** 的样本，调用链是
  `DB::get → Core::lookup → seek_user_key_ge → find_ge → memcmp`；
- `memcmp` 只比较约 13 字节，本身不慢——慢的是**每次比较都踩一条冷 cache line**；
- 工作集扫描证实：lookup 从 0.3 MB 的 125 ns 涨到 197 MB 的 1625 ns（**13×**），
  即耗时随工作集线性增长 ⇒ **cache/TLB miss 主导**。

内联路径下 4KB 的 value 直接进 skiplist 节点，节点间距被撑到 ~4KB，每次 key 比较
都要跳一次冷页。RocksDB/Pebble 的 value 不进索引结构，所以它们的 key 比较是密集的。

**已经做过并上线的优化**（vLog 路径，`docs/plans/2026-12-09-wal-limit-and-zerocopy-plan.md` §3）：

| 阶段 | vLog 4KB 命中读 |
|---|---|
| 起点 | 2375 ns |
| N0：两次 pread 合成一次 + 统计改原子 | 1916 ns |
| N1：段 mmap + `MADV_WILLNEED` | ~1250 ns |
| 已验证集合（可选，跳过重复 CRC） | 1083 ns |

**已经用数据否决的方案**：

- **零拷贝读接口（`get_pinned`）**：实测 `to_vec` 只值 42 ns（热）/250 ns（冷），
  而 pread 值 959 ns 且已被 mmap 解决。为 42 ns 引入 pin 生命周期 + 跨语言 release
  + 三套绑定不划算。
- **缓存 value 副本**：实测**零收益**（1250 ns vs 1250 ns）。缓存副本散落在
  195 MB 堆上，从散落堆块拷贝（375~417 ns）比从连续 mmap 拷（291 ns）更贵，
  局部性惩罚抵消了省下的 CRC。

### 4.3 扫描：靠顺序 IO + 大 block

`seekrandom` 1.36×。16 KB 的 block 让一次 seek 之后的 256 条连续读几乎全是顺序 IO。

### 4.4 未命中读：bloom 早退

1.5~2.3× 领先（2026-12-16 三方：1.60× bbolt、2.36× badger）。bloom 判定不存在就直接返回，
不进数据块。

### 4.5 这轮优化消掉的是什么（2026-12-16）

四项改动都是**消结构性浪费**，不是调参，所以收益可以从代码直接对上：

| 改动 | 原来每次操作在做什么 | 现在 |
|---|---|---|
| scan 零拷贝迭代器 | 每读一行 `clone()` 一份 key+value，再立刻丢掉；每行一次 `to_vec` | 游标 `IntoIter` 移动取出，`key_buf` 复用 |
| `multi_get` 句柄复用 | 每个 key 走一次 `TableCache::get`（互斥锁 + 哈希 + Arc 克隆） | 整个 batch 一次解析 + 二分查表 |
| `drop_range` 区间删除 | 整文件读出来、逐键过滤、再写回去 | 整文件只 append 一条 `DelFile` 并删文件 |
| 内存模式写 | 每次写都按 memtable 上限预估 WAL 长度、过一次中转 `Vec` | 按实际键值长度、直接追加到 `MemIo` |

**还没消掉的（下一批的靶子）**：① 4KB 命中点查的访存墙（§4.2，要动 value 放置或索引结构）；
② 块解析与逐行分配（`Block::parse_assuming_valid` + 每行 `Vec<u8>`，要改块格式成借用视图）。
（原来的"① 同步 compaction 尖刺"已由 DD-127 的后台 worker 处理：写者只在 L0 触及
Stop 水位时才等 compaction。）

---

## 5. 六个"测错"的坑（我们都踩过）

写在这里是因为**这些错误让结论完全反转**，而每一个当时看起来都很合理。

| # | 坑 | 后果 | 正确做法 |
|---|---|---|---|
| 1 | RocksDB 用默认 `DEBUG_LEVEL=1` | 断言全开、慢一大截，得出"ebony 快好几倍" | 显式 `DEBUG_LEVEL=0` |
| 2 | 没对齐 memtable：RocksDB 默认 4 MB，ebony 256 MB | 曾得出"写比 Pebble 快 7.3×"，对齐后其实是**持平** | 两侧统一 write buffer |
| 3 | 忘了 Pebble 默认开压缩 | 读吞吐被压到 271K，修复后 1.20M | 显式关压缩，或两侧都开 |
| 4 | 未确认 `vlog_enabled` 实际取值就声称"测的是 vLog 路径" | 默认开（> 512B 自动分离），4KB 数据其实走 vLog；显式关掉的则是内联 | 打印实际生效的配置 |
| 5 | 磁盘占用在 `close()` 之前测 | WAL 未落盘的字节被算进去 | 关闭后再 `du` |
| 6 | 拿跨轮次百分比当"优化了多少" | 整机负载漂移 10%+ 时，会把"整机变慢"读成自己的回退（2026-12-16 本轮：对手中位 −13%） | 同轮只比引擎间比值，或做同二进制 A/B |

还有一条**不属于基准、但会伪造结果**的：绑定层有 bug 时（DD-089 的 `is_delete`
未初始化），批量写实际只落了一半键——吞吐数字"变好"、正确性已经错了。
**跑性能前先跑正确性测试。**

---

## 6. 什么能比、什么不能比

| 场景 | 可比性 | 说明 |
|---|---|---|
| ebony vs RocksDB，同参数同机器 | ✅ | §3.1 就是这种 |
| ebony vs rusty-leveldb（纯 Rust） | ✅ | 零 FFI 同语言对照：写 2.8~3.3×、读 9.6~77×、写放大 0.52× vs 1.97×，见 [](../bench/2026-12-09-vs-rusty-leveldb.md) |
| ebony(Rust) vs ebony(Go cgo) | ✅ | 差值就是绑定开销（100B 约 33~40 ns/次） |
| ebony vs Pebble（4KB 命中读） | ✅ 但要注明 | 两者 value 放置策略不同，差距是结构性的（§4.2） |
| ebony vs bbolt / badger，同机同口径 | ✅ 但要注明 | §3.4；bbolt 的 `scan` 是 mmap 零拷贝、`drop_*` 是逐键删除模拟，必须用 `scan_copy` 口径或加脚注 |
| 跨机器/跨轮次的绝对数字 | ❌ | 同一份代码在忙机器上 p99 可差 3 倍 |
| 拿本页数字当 SLA | ❌ | 你的盘、你的 key 分布、你的并发度都会改变结果 |
| `sync=off` 的写吞吐 vs 线上 `sync=on` | ❌ | 差一个数量级，必须同口径 |

**建议**：把这份文档当作"量级参考 + 方法论"，而不是"性能承诺"。真正要决策时，
用 §2 的命令在你的硬件上跑一遍。
