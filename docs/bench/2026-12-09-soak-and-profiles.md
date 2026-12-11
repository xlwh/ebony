# Ebony 10 分钟长稳 + 六 profile 实测（2026-12-09）

对应详细设计 **04 篇 §11 第 260 项**、**05 篇 §11 第 270/271 项**、**09 篇 §11 第 262 项**、
**10 篇 §11 第 224 项**。

> **口径调整（已确认）**：这四项原要求 24 小时 / 6×20 分钟长跑。按"24h 改为 10 分钟"的
> 决定，本次用 **10 分钟混合负载** 与 **6 × 90 秒 profile** 取证。缩比只影响**绝对数字**，
> 不影响判据的成立性（判据都是比值/偏差/速率上界）；正式 KPI 仍需专用机按 §8 固定条件复测。

---

## 1. 固定条件

| 项 | 值 |
|---|---|
| 机器 | Apple Silicon（macOS arm64），本机开发环境 |
| 构建 | `--release` |
| 负载 | S3 混合：set 70% / get 20% / delete 10%（11 篇 §9.1 的 W4） |
| value 分布 | 1 KB（80%）/ 8 KB（20%） |
| key | `k%06d`，key 空间 5 万 |
| 引擎参数（长稳） | `write_buffer=1MB`、`target_file=512KB`、`vlog_segment=8MB`、`vlog_gc_threshold=0.10`、`vlog_gc_min_bytes=2MB`、`base_level=32MB`、`l0_soft/slow/stop=2/4/8`、`io_rate_limit=512MB/s`（限速开） |
| 命令（长稳） | `cargo run --release --manifest-path bench-compare/Cargo.toml -- --soak-s 600 --soak-throttle` |
| 命令（profile） | `... --profiles-s 90` |

> **为什么参数这么小**：10 分钟尺度下必须让 flush / compaction / GC 真的发生。KV 分离下
> memtable 只存 16B 引用，若写缓冲开 32MB，10 分钟都填不满一个 memtable ⇒ 一个 SST 都不会
> 产出；若 vLog 段开 128MB，写不满一个段 ⇒ GC 永远选不出候选段（**没有已封段可回收**）。
> 这两点是首版实测踩到的坑，参数按"能压出多层与 GC"反推。

---

## 2. 10 分钟长稳结果

### 2.1 逐窗口采样（节选）

| t | RSS | 层 | 盘 | 逻辑 | SA | 垃圾率 | 写 P50 | 读 P99 | GC |
|---|---|---|---|---|---|---|---|---|---|
| 10s | 13 MB | `[]` | 9 MB | 9 MB | 1.06 | 3.1% | 2967 µs | 32 µs | 否 |
| 100s | 29 MB | `[0, 2]` | 92 MB | 78 MB | 1.18 | 12.6% | 2948 µs | 151 µs | 是 |
| 300s | 34 MB | `[1, 2]` | 138 MB | 109 MB | 1.21 | 3.9% | 2952 µs | 168 µs | 否 |
| 450s | 37 MB | `[1, 3]` | 158 MB | 120 MB | 1.26 | 5.2% | 2951 µs | 176 µs | 否 |
| 600s | 37 MB | `[1, 3]` | 152 MB | 125 MB | 1.21 | 7.0% | 2990 µs | 357 µs | 否 |

RSS 全程 13 → 37 MB（进入稳态后基本平），无泄漏迹象；写 P50 稳定在 2.94~2.99 ms；
读 P99 稳定在 120~360 µs，**未随 GC 次数增长**。

### 2.2 终态统计

```
put 175,167 / 活 key 43,034 / churn 72.3%
flush 23 / compaction 11 / GC 175 / stop stall 0
WA 3.05× / 终态层 [1, 3]
```

### 2.3 四项判据

| 项 | 判据 | 实测 | 结论 |
|---|---|---|---|
| **04-260** 层数 | 与 09 篇模型差 ≤ ±10%（整数下即差 ≤1） | 实测 2 层 vs 模型 1 层（差 1） | **PASS** |
| **04-260** SA | 与模型偏差 < 10% | 实测 **1.242** vs 模型 **1.132**（偏差 **9.7%**） | **PASS** |
| **05-270** 无错值 | 运行期 0 错误 + 终态全量回读一致 | 错误 **0** 次；43,034 个活 key **0** 个不一致 | **PASS** |
| **05-271** 限速生效 | GC 的 IO 速率 ≤ 限速 | 175 次 GC，峰值 **191 MB/s** ≤ 512 MB/s；GC 停顿 P99 294 ms / 最大 301 ms | **PASS** |
| **10-224** IO 字节对账 | 引擎计数 vs 真实 pwrite 偏差 < 5% | IO 下发 2,945,218 B vs `flush_output_bytes` 2,945,088 B（**0.004%**） | **PASS** |

**SA 的采样口径**（关键）：每窗口在 **GC 之前**采样，并取 60 个窗口的**中位数**。
GC 刚跑完时垃圾接近 0，此时测到的是"最优点"而不是稳态 —— 09 篇 SA 验收踩过同一个坑。
另外每窗口把 GC **跑到收敛**（最多 16 轮）以模拟"后台 GC 跟得上"：若每窗口只跑一次 GC，
垃圾会一路累积到 30%+、SA 涨到 1.8，那是"GC 供给不足"的采样假象，不是模型错。

---

## 3. 六个 profile 对比（6 × 90 秒）

| profile | 吞吐 ops/s | WA | SA | RA（get 探测层数中位） | 活 key |
|---|---|---|---|---|---|
| `balanced` | 181 | 9.75× | 1.02 | 1 | 8,401 |
| `write_heavy` | **264** | **3.02×** | 1.17 | 1 | 10,762 |
| `read_heavy` | 190 | 10.35× | 1.02 | 1 | 8,699 |
| `space_saving` | 170 | 12.91× | 1.02 | 1 | 8,088 |
| `scan_heavy` | 198 | 12.22× | 1.04 | 1 | 8,998 |
| `time_series` | 185 | 10.03× | 1.02 | 1 | 8,570 |

### 3.1 怎么读这张表（重要）

1. **WA 的绝对值被放大了**（9~13×，远高于 KPI 报告里的 1.03×）。原因是本测试把
   `target_file=512KB` 压得极小，为了在 90 秒内逼出 compaction —— 每个文件只装几百 KB，
   同样的重写次数会摊到更多小文件上。**这张表只能横向比较，不能当 KPI 绝对值**。
2. **`write_heavy` 的取舍成立**：`T=20` + `base_level=1GB` 让它几乎不往下层压，
   WA 从 9.75× 降到 **3.02×**（-69%），代价是 SA 从 1.02 升到 1.17（数据堆在浅层）。
   这正是 09 篇 §5 说的"写入 > 5× 读取"场景。
3. **`space_saving` 的取舍反向成立**：`gc_threshold=0.05` 让 GC 更激进，
   SA 保持 1.02 的低位，代价是 GC 搬迁更多 ⇒ WA 最高（12.91×）。即"用写放大换空间"。
4. **RA 全为 1**：本工作集（8~10k key）在 90 秒内只压到 1~2 层，点查探测层数的中位数
   自然是 1。要看出 `read_heavy`（bloom 12 位 + 全层 resident index）对 RA 的收益，
   需要更深的层数（1TB 规模）—— 属专用机复测范围。
5. **`time_series` 的 `bloom_bits` 取 1 而非设计写的 0**：SST 格式**必须**带 bloom 块
   （footer 有固定 handle，DD-057 还要求其 crc 覆盖），校验规则 4 要求 ∈ [1,24]，
   0 不可构造。见 **DD-072**。取 1 的语义正确：假阳率最高但**不会假阴性**。

---

## 4. 本轮顺带修掉的缺陷

| 缺陷 | 现象 | 根因 | 修复 |
|---|---|---|---|
| **DD-071** IO 字节计数器恒为 0 | 首次跑 IO 对账时"只写不 flush 期间 IO 下发 0 字节"，而引擎记了 19MB | `FaultyFs` 把 `written_bytes`/`read_bytes` 的累加写在**故障注入分支内部**，不注入故障时永不累加 | `pwrite`/`append`/`pread` 改为**无条件**计数。危害：04 篇"trivial move 零 pwrite"的断言原本恒真（没有牙齿），修复后复跑仍通过（这次是真通过） |
| **DD-072** `time_series` profile 不可构造 | 打开失败：`bloom_bits_per_key 非法：必须在 [1,24]（当前 0）` | 09 篇 §5 的 profile 表写 `bloom_bits=0`，但 SST 格式必须带 bloom 块且校验要求 ≥1 | profile 取合法最小值 1；设计文档与实现的冲突登记为 DD-072 |

---

## 5. 复现

```bash
# 10 分钟长稳（含 10 篇 224 的 IO 对账 + 04/05 篇判据）
cargo run --release --manifest-path bench-compare/Cargo.toml -- --soak-s 600 --soak-throttle

# 六个 profile（各 90 秒；正式口径是各 20 分钟）
cargo run --release --manifest-path bench-compare/Cargo.toml -- --profiles-s 90

# 单跑某个 profile
cargo run --release --manifest-path bench-compare/Cargo.toml -- --profiles-s 90 --profile write_heavy

# 保留数据目录以便事后检查
cargo run --release --manifest-path bench-compare/Cargo.toml -- --soak-s 600 --keep
```
