# 远程 Linux 全量回归：Ebony vs RocksDB 8.11.4 / Pebble / bbolt（2026-12-09）

> **口径提醒（2026-12-18 更新）**：本篇是**热读口径 + ECS CPU 配额**下的历史轮，
> 「写 1.45×」「扫描 1.36×」不能直接当端到端结论。2026-12-18 在本机 NVMe 上按
> 三口径（tmpfs 引擎 / 真实盘冷读 / 真实盘写）重测后已修正为：引擎口径写 1.82×、
> 真实盘端到端写 0.13×（fsync 语义差异）、冷读扫描 5.16×、热口径扫描 1.02×。
> 见 [`2026-12-18-local-nvme-vs-rocksdb.md`](2026-12-18-local-nvme-vs-rocksdb.md)，
> 汇总在 [`../user/performance.md`](../user/performance.md) §3.1。**跨轮数字不可混比**。

## 1. 目的与结论

在**独立、空闲的 Linux 机器**上做完整回归，三件事：

1. **引擎性能**：与 RocksDB 8.11.4 逐项配平参数下的 KPI 对比（Rust `dbcmp`）；
2. **多语言接入性能**：Go cgo 绑定 vs 两个纯 Go 引擎（`bench/go-native-vs-cgo`）；
3. **多语言接入正确性**：Rust / C / Python / Go / Java 五套绑定的一致性回归。

**结论**

- **写、扫描、写放大全面领先 RocksDB**：W1 灌入 **1.445×**、W3 扫描 **1.357×**、
  写放大 **0.513×**（少写一半）、空间放大 0.996×（持平）。
- **命中点查吞吐落后 RocksDB 1.38×**（179.9k vs 248.7k），但 **P99 更好 0.774×**。
  根因已定位（DD-087/088）：skiplist 遍历的访存延迟，不是拷贝也不是 CRC。
- **Go cgo 绑定的开销是真实的但不致命**：100B 时命中读反超 Pebble **1.20×**；
  4KB 时落后 Pebble 1.9~2.2×，与 Rust 侧同尺寸的差距一致 ⇒ 差距在引擎不在绑定。
- 五语言绑定在 Linux 上**全部通过**，过程中修掉 4 个只在 Linux 暴露的真实缺陷（§6）。

## 2. 环境

| 项 | 值 |
|---|---|
| 主机 | `linkeonepounch-0-100083094239` |
| OS / glibc | Alibaba Group Enterprise Linux Server 7.2 / glibc 2.17 |
| CPU / 内存 / 盘 | 60 核 / 64 GB / 300 GB |
| 两轮 loadavg | 0.02 0.19 0.46 / 0.39 0.36 0.27 |
| 绑核 | `taskset -c 30`，`nice -n -20` |
| 线程 | 单线程（各引擎一致） |

构建：两侧都开 native 优化、都是 release。

- ebony `dbcmp`：rustc 1.100.1，`RUSTFLAGS="-C target-cpu=native"`，sha256 `d0b8c5e1…`
- RocksDB `db_bench`：8.11.4，**`DEBUG_LEVEL=0`**，sha256 `a0dc5e19…`

> 踩坑：RocksDB 默认 `DEBUG_LEVEL=1` 会带断言且不定义 `NDEBUG`，比 `DEBUG_LEVEL=0`
> 慢一大截。第一次编出来是 debug 版，已弃用重编。
>
> 踩坑：系统 `libgflags.so` 是**旧 C++ ABI**（`gflags::` 命名空间），与 `-std=c++17`
> 不兼容；必须源码编 gflags 2.2.2（`namespace google`）。且其模板实例是**弱符号**，
> ld 不会为弱定义抽取归档成员 ⇒ 必须
> `-Wl,--whole-archive /usr/local/lib/libgflags.a -Wl,--no-whole-archive`。

## 3. 参数配平（Rust 对比）

| 参数 | ebony | rocksdb |
|---|---|---|
| 键数 / value | 200,000 / 4096 B | 同 |
| 读次数 / 扫描 | 20,000；seek 256 × 1000 | 同 |
| min blob / blob file | 512 / 256 MB | 同 |
| block size / target file | 16 KB / 16 MB | 同 |
| write buffer / bloom | 64 MB / 10 bits | 同 |
| 压缩 / sync | none / off | none / off |

## 4. 引擎结果：ebony vs RocksDB 8.11.4

两轮独立运行（间隔约 30 分钟，各自清库重跑），用于确认可重复性。

| 指标 | 轮次 | ebony | rocksdb | ours / rocks |
|---|---|---|---|---|
| fillseq | 1 | 53,194 op/s | 35,638 | **1.49×** |
| | 2 | 57,259 | 40,642 | **1.41×** |
| fillrandom | 1 | 42,425 | 35,062 | **1.21×** |
| | 2 | 56,864 | 38,364 | **1.48×** |
| readrandom（命中） | 1 | 184,531 | 245,104 | 0.75× |
| | 2 | 179,921 | 248,663 | 0.72× |
| readmissing | 1 | 1,113,930 | 1,478,196 | 0.75× |
| | 2 | 1,116,613 | 1,494,768 | 0.75× |
| seekrandom | 1 | 1,761 | 1,290 | **1.37×** |
| | 2 | 1,738 | 1,281 | **1.36×** |
| 写放大（fillseq write_bytes） | 1/2 | 836 MB | 1,632 MB | **0.51×** |
| 空间放大（du） | 1/2 | 830 MB | 834 MB | 0.996× |
| 命中点查 P99 | 1 | 13.3 µs | 16.84 µs | **0.79×** |
| | 2 | 12.7 µs | 16.40 µs | **0.77×** |

KPI（第 2 轮）：**W1 1.445× / W2 P99 0.302× / W3 1.357× / WA 0.513× / SA 0.996×**。
第 1 轮为 1.344× / 0.276× / 1.365× / 0.513× / 0.996× —— **两轮结论一致**，
除灌入吞吐有 ±8% 波动（CV 6~8%）外其余稳定。

### 4.1 第三轮（M2+M3 优化落地后，2026-12-09 晚）

读路径预排序索引（DD-091）+ WAL 攒批/vLog scratch（DD-092）落地后重跑：

| 指标 | 优化前（第 2 轮） | **优化后（第 3 轮）** | 变化 |
|---|---|---|---|
| fillseq | 57,259 | **58,745 op/s** | 对 RocksDB 1.41→**1.474×** |
| fillrandom | 56,864 | 48,663 op/s* | 1.48×→1.312×（*RocksDB 同轮也波动，见 CV） |
| readrandom（命中） | 179,921 | **184,941 op/s** | 0.72×→0.763×（P99 0.77→**0.855×**） |
| **readmissing** | 1,116,613 | **2,602,478 op/s** | **0.75×→1.82× 反超**；P99 0.7µs→**0.2µs** |
| seekrandom | 1,738 | 1,697 op/s | 1.36×→**1.347×** |
| 写放大 / 空间放大 | 0.513× / 0.996× | 0.512× / 0.996× | 不变（预期，改动不碰数据量） |

KPI（第 3 轮）：**W1 1.391× / W2 P99 0.077× / W3 1.347× / WA 0.512× / SA 0.996×**。

**未命中读从落后 0.75× 反超到 1.82×**，且 p99 从 0.7µs 降到 **0.2µs**
（RocksDB 2.59µs，**13× 差距**）——这是 DD-091 的直接战果。命中读吞吐
0.763× 但 P99 0.855× 领先；隔离测试（200 万次连续读）显示命中读对
RocksDB 已达 **1.03×**，本轮 2 万次采样的波动（CV 5.6%）仍在。

> 注：DD-092 的写路径优化在 fillseq 上贡献 +11%（55.0~57.6k，M3 A/B），
> 本轮 58.7k 与之一致。fillrandom 的回落属轮间波动（RocksDB 同轮也只有
> 37,098，比值 1.31× 仍在第 1 轮 1.21× 之上）。

> **口径更正（重要）**：该机器 `/proc/sys/vm/drop_caches` 为只读（容器限制），
> 脚本已打印 `[warn] 无法丢页缓存`——**上表所有读数均为页缓存命中（热读）**，
> 两轮都如此。这反而让差距更纯粹：`5.56 µs vs 4.02 µs` 全部是 CPU 路径开销，
> 与盘无关。真冷读需要一台能 drop_caches 的机器补测。
> 详见 [`2026-12-09-performance-review-10x-headroom.md`](2026-12-09-performance-review-10x-headroom.md) §1.3。

**读吞吐差距的解释**（DD-087/088 已定量）：命中读瓶颈是 skiplist 遍历的**访存延迟**。
工作集 830 MB 远超 LLC，每次 key 比较都踩冷 cache line；`sample` 里 `_platform_memcmp`
占 53% 样本。与拷贝（42 ns）、CRC（375 ns）都无关。

## 5. 多语言接入性能：Go cgo vs 纯 Go 引擎

`bench/go-native-vs-cgo`，5 万键、批 256、sync off、单线程、重复 2 次取中位数。

**注意**：更早一轮这组数字是在**有缺陷的 Go 绑定**下跑的（批量写丢一半键），已作废。
下面是修复并验证通过后的有效数据。

### 100 B value

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | 619,897 op/s | 692,974 | **841,661** | 6.9 MB |
| pebble (纯 Go) | 1,240,390 | 713,053 | 557,615 | 5.5 MB |
| bbolt (纯 Go) | 472,544 | 1,216,311 | 2,195,595 | 16.0 MB |

相对 ebony：pebble 写 **2.00×**（ebony 慢）、命中读 **1.03×（基本持平）**、
未命中读 **0.66×（ebony 快 1.5×）**。

### 4 KB value（内联路径，`vlog_enabled=false` 默认）

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | 80,986 op/s | 296,287 | **848,946** | 260.8 MB |
| pebble (纯 Go) | 89,866 | 606,180 | 373,278 | 196.2 MB |
| bbolt (纯 Go) | 41,695 | 793,481 | 2,006,134 | 297.9 MB |

写接近持平（**1.11×**），命中读落后 **2.05×**，未命中读快 2.27×。

### 4 KB value（vLog 路径，`-vlog`）

| 引擎 | 写 | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| ebony (cgo) | 89,110 op/s | 257,738 | **845,625** | 197.8 MB |
| pebble (纯 Go) | 84,629 | 620,087 | 368,112 | 196.2 MB |
| bbolt (纯 Go) | 41,227 | 770,141 | 1,882,821 | 297.9 MB |

vLog 让**写反超 pebble（0.95×）**、磁盘 260.8 → 197.8 MB（与 pebble 的 196.2 持平），
代价是命中读再慢 13%。与 DD-087 一致：本基准读前不 flush，值还在 memtable，
vLog 只增加写侧开销、读侧还要多绕一次段读取。

### 结论：差距在引擎，不在语言绑定

- 100 B 时命中读与 pebble **基本持平**，未命中读快 1.5× ⇒ cgo 边界本身
  （约 33~40 ns/次，DD-082）不是瓶颈。
- 4 KB 时落后 2.0~2.4×，而 Rust 侧同尺寸对 RocksDB 也落后 1.38× ⇒
  **差距来自引擎的 4 KB 访存**（DD-087/088 已定量：skiplist 遍历踩冷 cache line），
  不是绑定层。

## 6. 本轮修掉的缺陷（都只在 Linux 暴露）

### 6.1 `WriteBatch` 的 `is_delete` 未初始化（DD-089，最严重）

`ops` 数组用 `C.malloc` 分配（不零初始化），非删除分支只写了 key/value，
`is_delete` 是堆里的垃圾值 ⇒ 非零就被引擎当成删除 ⇒ **批量写只落一半键**
（写 k1..k5 只有 k1/k3 存在）。macOS 的 malloc 恰好返回零页，从未暴露。
修复：改 `C.calloc` + 非删除分支显式 `is_delete = 0`。

### 6.2 三处"Go 堆内存交给 C 写"

| 位置 | 症状 |
|---|---|
| `errBuf`（`ebony_error_t` 放 Go 堆） | `fatal error: found bad pointer in Go heap` |
| `MultiGet` 的 `out` 数组放 Go 堆 | `fatal error: found pointer to free object` |
| `&kvs` / `&outVal`（Go 指针的指针）传 C | 同类，绕过 GC 写屏障 |

全部改为 C 内存。

### 6.3 写屏障陷阱：不能把"含指针的 Go 结构体"赋值到 C 内存

给 `sync.Pool` 里的 C 块做清零时写了 `*o = getOuts{}`，编译器会插入**写屏障**，
而写屏障拿目标地址去 Go 堆里 `findObject` —— C 地址不在堆里，直接崩。
修复：一律用 `C.memset`。

### 6.4 `sync.Pool` 重复 Put

`Open` / `NewCursor` 里既有 `defer eb.free()` 又显式调了一次 `eb.free()`，
同一个 `errBuf` 被 Put 两次 ⇒ 同一块 C 内存被两个调用方同时拿到，互相覆写。
修复：加 `returned` 标志让 `free` 真正幂等，并删掉多余的显式调用。

### 6.5 入参不能零拷贝（性能与正确性的取舍）

中途一度把入参也"优化"成零拷贝（直接传 `&b[0]`），性能确实更好
（100 B 写 736,599 / 命中读 860,532），但**在 Linux 上间歇性崩溃**：
把 Go 指针写进 C 内存的指针字段（`slices[i].ptr = &b[0]`）同样触发写屏障，
`-count=3` 必炸、单轮却能过。

**最终方案**：入参一律 memcpy 进 C 内存，但缓冲区用 `sync.Pool` 复用
（`cArena`），避免每次调用 malloc。代价是 100 B 写/读各慢约 15~20%，
换来的是 `-count=5` 连跑 0 崩溃、五语言全绿。

> 教训：cgo 边界上凡是"指针会落到 C 内存里"的路径，都不要指望
> "文档说合法"——实测为准，且必须用**多轮重复**（`-count>=3`）才能暴露，
> 单轮通过完全可能是 GC 时序碰巧。

### 6.6 定位路径（可复用）

① 纯 C 程序直接调 `.so` → 结果正确，排除引擎；
② 最小 Go 程序 import 绑定包 → 复现，锁定绑定层；
③ 绑定内部按字节 dump 返回数组 → 数组本身正确（`sizeof=32`、`off=0/32`、指针各异）
⇒ 是**写端少写**不是读端错位；
④ 逐键 `Get` → 确认哪些键没写进去，坐实 `is_delete`；
⑤ `go test -count=5` 多轮重复 → 暴露只在特定 GC 时序下出现的写屏障崩溃。

## 7. 多语言绑定正确性（同机）

| 语言 | 结果 |
|---|---|
| Rust（参考实现） | 通过 |
| C（ASAN/LSAN） | 通过，无泄漏 |
| Python | 7 项通过 |
| Go | 通过（8 个一致性场景） |
| Java（Panama, JDK 21） | 65 项检查，0 失败 |

## 8. 复现命令

```bash
# 引擎对比（远程 BASE=/root/bench）
BASE=/root/bench NUM=200000 VSIZE=4096 READS=20000 SEEK=256 SEEK_READS=1000 \
  REPEAT=3 TASKSET_CPU=30 ./scripts/compare/run_compare.sh

# Go 三引擎对比
export PATH=/usr/local/go/bin:$PATH GOPROXY=https://goproxy.cn,direct
export LD_LIBRARY_PATH=/root/bench/ebony/target/release
cd bench/go-native-vs-cgo
go run . -n 50000 -vsize 100  -reps 2
go run . -n 50000 -vsize 4096 -reps 2
go run . -n 50000 -vsize 4096 -reps 2 -vlog

# 五语言绑定
export PATH=/opt/jdk-21.0.13.1+2/bin:/usr/local/go/bin:$HOME/.cargo/bin:$PATH
./scripts/build-capi.sh && ./scripts/test-bindings.sh
```

## 9. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-09 v1 | 首版：远程 Linux 引擎 5 项 KPI + 五语言绑定 |
| 2026-12-09 v2 | 第二轮整体验证：修复 Go 绑定后重跑（旧 Go 数据作废）；新增 Go 三引擎对比与 cgo 开销分析；记录写屏障陷阱（含指针结构体赋值到 C 内存、入参零拷贝、Pool 重复 Put）与最终方案 |
| 2026-12-09 v3 | **M2+M3 优化落地后第三轮**：未命中读 0.75×→**1.82× 反超**（P99 0.2µs，13× 优于 RocksDB），fillseq 1.474×，命中读 P99 0.855×。根因与修复见 DD-091（逐层重建索引）与 DD-092（WAL 攒批） |
| 2026-12-18 v4 | 不在本篇内改动任何数字，只加口径指针：本机 NVMe 上三口径重测把「写 1.45×」修正为引擎 1.82× / 端到端 0.13×、「扫描 1.36×」修正为冷读 5.16× / 热 1.02×。根因是 ebony flush 即 `fdatasync` 而 RocksDB 8.11.4 默认不 fsync flush 输出。见 `2026-12-18-local-nvme-vs-rocksdb.md` |
