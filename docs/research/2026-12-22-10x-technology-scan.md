# 能带来 10× 收益的技术扫描（KV 引擎，2026-12）

- 日期：2026-12-22
- 基线：`docs/bench/2026-12-19-kpi-round.md` §9（HEAD `29b3248`）
- 目标：找出可移植到本引擎（LSM + KV 分离 vLog）的先进技术，**只保留能论证 10× 的**，
  并明确区分"真 10×""2–8× 的 10× 组件""不到 2× 的噪声"。

## 1. 结论先行

先说判断：**在你现在这台机器、现在这套口径（tmpfs、单线程、4 KB mixed 值）下，
没有任何单一技术能实测出 10×。** 10× 只在这四个维度里出现，且都需要改数据面或换硬件：

| # | 技术 | 10× 出现在哪个维度 | 公开数据 | 证据强度 | 与 ebony 的结合点 |
|---|---|---|---|---|---|
| A1 | **CXL 内存池 + DSA 卸载** | 点查吞吐 / 内存容量 | Intel 白皮书：RocksDB 随机读 **+1126%**、顺序读 +256% | `[SINGLE-SOURCE]` 厂商口径 | 把 bloom + 块索引 + 热块整体搬出 DRAM，直接补 `readrandom 0.63×` 的短板 |
| A2 | **内容感知编码**（去重 / delta / 列式 / succinct 全局值压缩） | 存储成本 | PA-Zip 全局值压缩，单线程解压 500 MB/s、峰值 7 GB/s；同类方案对文本/版本化数据 2–5× 于 zstd | `[MAJORITY]` 但有厂商成分 | 我们 zstd 只到 **2.124×**（随机混合值），10× 只能来自"值之间有冗余"这一前提 |
| A3 | **FDP / ZNS 设备协同放置** | 尾延迟 / 寿命（不是吞吐） | WAF `1.91 → 1.20`（−37%）；p99.99 延迟 **降低 20.7–23.7×**（TorFS 直连 vs XFS）；Kioxia 插件 RAID5 吞吐 8.22× | `[CONFIRMED]` 多组独立测量 | vLog 段 / SST / WAL 三条写入流按寿命分 handle，消掉设备侧 GC 干扰 |
| B1 | 无 WAL / 无 memtable + shared-nothing + 批量 IO（KVell 式） | 写吞吐 5.8–8×、读 2.2–2.7× | YCSB A 上比 RocksDB 快 8×，生产负载 4× | `[CONFIRMED]` 顶会论文 | 我们已经是 KV 分离形态，可直接借"批量 pread"，不必推翻 LSM |
| B2 | **IAA / QAT 压缩卸载** | 压缩 CPU 成本几乎归零 | RocksDB IAA 插件 +103% 吞吐、p99 −64%；DuckDB 解压 3.15× | `[CONFIRMED]` 厂商 + 学术复现 | 正好命中"开压缩后写掉 71%"这个代价 |
| B3 | 学习型索引 / 学习型布隆 | 索引内存 15–2000× 更小 | ALEX 索引小 2000×、比 B+tree 快 4.1×；学习型布隆每层内存 −70~80% | `[CONFIRMED]` | 只对"索引占内存大头"的大库有意义 |
| C1 | Ribbon filter | 过滤器空间 −27~30% | RocksDB 实测 100 M key 省 27% | `[CONFIRMED]` | 收益确定但远不到 10×，属常规优化 |
| C2 | io_uring / SPDK 用户态 IO | 设备带宽利用率 | 在 tmpfs / 单线程口径下收益≈0 | `[CONFIRMED]` 原理 | 不上真 NVMe 就没有意义，暂缓 |

一句话选型：**要 10× 存储成本 → 只有 A2（内容感知编码）；要 10× 点查 → 只有 A1（新内存层）；
要 10× 寿命/尾延迟 → A3；其余都是 2–8× 的拼装件。**

## 2. 三条真 10× 路径

### A1 CXL 内存池 + DSA 卸载（点查吞吐、内存容量维度）

机制：CXL 3.x 让内存从"每台机器独占"变成"机架级池化"，容量可到 10 TB 级；
配合 DSA（Data Streaming Accelerator）把 memcpy/memmove 从 CPU 卸走。
Intel 的白皮书里 `Optimized-RocksDB-9.2.0` 相对原生 RocksDB 随机读 **+1126%**、顺序读 **+256%**，
这是目前唯一一个"点查 10×"的公开数字，但它是厂商口径、且同时改了内存层与拷贝路径，
不能当成"换个内存就 10×"。

对我们更有意义的两个数字：
- 阿里 PolarCXLMem（SIGMOD 最佳论文工程化）：10 TB 池化、百纳秒级、**比 RDMA 池化高 2.1×**；
- ReCXL（2026）：DRAM 只剩 9.5 GB 时吞吐只掉 2.9–5.1%，而朴素分层掉 11.7–14%，
  **"掉得少 2.3–5.3×"**。

对 ebony 的判定：`readrandom` 我们 `360,563 vs 572,885（0.63×）`、命中 p99 `14.7 vs 8.71 µs`，
瓶颈是**每 op 一次 `pread` + 索引/布隆的内存访问**，不是磁盘带宽。CXL 把索引与热块放在
更大更近的内存层，理论上能把这条路直接抹平；10× 需要"索引全内存 + 数据大半内存"，
即内存容量 ≥ 数据量 × 0.6，属于换硬件的钱，而不是写代码的钱。

落地成本：高（要 CXL 机型 + Linux 6.x CXL 驱动 + 我们的 cache 层接 DAX/mmap）。
**建议：作为"硬件路线"立项，不作为近期代码任务。**

### A2 内容感知编码（存储成本维度，唯一不换硬件就能 10× 的方向）

先看我们已经到哪了：`mixed` 值上 zstd `-1` 实测 **2.124×**，`--fast=3` **1.832×**，
与 db_bench 数据在 zstd 下的 `2.10×` 完全对齐 —— 说明**通用压缩这条路已经到顶**，
再换 LZ4/brotli 只会在 1.8–2.6× 之间来回。

10× 只能来自"值之间存在冗余"这一前提，四种手段：

1. **内容定义分块去重（CDC）**：vLog 里存的是 value 字节流，若同一批数据的值有大量
   公共片段（JSON 同构、日志模板、版本化文档），按 8–64 KB 内容定义分块 + 指纹去重，
   重复片段只存一次。收益 = `1 / (1 - 重复率)`，重复率 90% 就是 10×。
2. **前缀/增量编码**：`(key, value)` 版本化场景只存 delta（Gorilla/ALP 对数值，
   对结构化字段做列式拆解）。时序型值普遍 5–20×。
3. **字段级列存 + 字典**：值是 JSON/结构化行时，键名、枚举、时间戳分别编码，
   实测同类系统（Terark PA-Zip 一类全局 value 压缩）在文本数据上是 zstd 的 2–5×，
   叠加后相对原始数据 4–10×。
4. **全局值压缩（succinct / PA-Zip 思路）**：不做块内压缩，而是把所有 value 拼成一条
   全局压缩流 + 偏移索引，"按 ID 读单条"即解压。代价是随机读要解一段，
   但单线程解压 500 MB/s 起，足够覆盖 4 KB 点查。

**这一步的前置动作是数据画像，不是写代码**（见 §5）：先统计值重复率、公共前缀率、
字段结构率。如果重复率 < 30%，A2 直接放弃，报告里也不要再提 10×。

### A3 FDP / ZNS 设备协同放置（尾延迟、寿命维度）

2025–2026 的 FDP（Flexible Data Placement）已经取代 ZNS 成为主流方案：应用只需把
"短命数据 / 长命数据"写到不同 Reclaim Unit，SSD 内部 GC 不再把两者混在一起。
公开实测：

- WAF 在 70–80% 利用率区间 `1.91 → 1.28/1.20`（−33%/−37%）；YCSB-A 从 `1.39 → ~1.0`；
- p99.99 延迟 `2,529,279 µs → 106,623 µs`（**−23.7×**，TorFS 直连）；
- FDP-Rocks 随机写吞吐 `+18~23%`；Kioxia 插件在 4 盘 RAID5 上吞吐 **8.22×**、WAF −46%。

对 ebony 的判定：我们的写入流天然有三条 —— WAL、SST（compaction 产物）、vLog 段
（新写入 / GC 搬迁）。把这三条按寿命分到不同 FDP handle，是**结构上最贴 FDP 的形态**，
比 RocksDB 更容易吃到收益。但 10× 只出现在**尾延迟与盘寿命**，吞吐是 1.2–1.3×；
在 tmpfs 口径下完全测不出来，必须换真盘、并打开设备侧统计。

落地成本：中（要 FDP 盘 + 内核 ≥ 6.9/6.10 的 fdp 支持 + 我们的 `io` 层按流打 hint）。
**建议：`io` 层的 placement hint 先留接口，等有 FDP 机器再开。**

## 3. 2–8× 的"10× 组件"

这些单用不到 10×，但组合起来能逼近。按与 ebony 的相关度排序：

| 技术 | 公开收益 | 为什么对我们有意义 |
|---|---|---|
| **批量 pread / 批量提交（KVell 思路）** | 写密集 5.8–8×，读密集 2.2–2.7×（vs RocksDB） | 我们 `seekrandom 3,552 ops/s`（≈280 µs/op）说明单 op 的 syscall/寻址成本很重；KVell 的核心结论是"每 op 一次 read 就是 CPU bound"，改成 batch 后能吃满设备 |
| **IAA / QAT 压缩卸载** | RocksDB 插件 +103% 吞吐、p99 −64%；DuckDB 解压 3.15× | 直接消掉"开 zstd 写掉 71%"这笔账；限制：IAA 只支持 Deflate，QAT 的 Zstd 只有压缩侧 |
| **学习型索引 / 学习型布隆** | 索引小 15–2000×；每层过滤器内存 −70~80%，GET −2.28× | 只有"索引占内存 > 30%"的库才有意义；我们 SST 索引 + bloom 目前不是瓶颈 |
| **FDP-Rocks 式分级 handle** | 写吞吐 +18~23%，WAF −33~37% | 见 A3 |
| **Deflate 动态 Huffman（IAA 上）** | 比静态 Huffman 压缩率好 25–28%，解压只慢 ≤10% | 若走 IAA 路线，格式选型要跟着变（我们现在的格式是 zstd，得加 codec 分支） |

## 4. 明确劝退（< 2×，别再投入）

- **Ribbon filter 替换 Bloom**：省 27–30% 过滤器空间，查询延迟基本持平（大 n 时略慢）。
- **ZNS 常规 zone 分配优化**：CAZA 相对 ZenFS 的 LIZA 只降 7.4% WAF。
- **io_uring 替换同步 pread**：在 tmpfs 上 0 收益；在真 NVMe 上主要是减少 syscall，
  量级 1.2–1.5×，不是 10×。
- **换压缩算法（LZ4 / brotli / zstd 长窗口）**：我们已有 `2.124×`，算法间差异 < 1.3×。
- **更大的 block cache / 更激进 prefetch**：我们 `MADV_RANDOM` 已经把读放大从
  37.3 KB 压到 7.7 KB，剩余空间有限。

## 5. 建议的执行顺序（含"值不值得做"的判定门）

1. **P0 数据画像（先做，成本最低）** —— 采样 10 万个真实值，统计：
   - 值重复率（完全相同的值占比）、分块重复率（8 KB CDC）；
   - 公共前缀率（相邻值前 64 B 相同比例）、结构化率（可解析为 JSON/定长行）；
   - 判定门：**重复率 ≥ 60%（或分块重复 ≥ 80%）→ A2 立项，目标 10×；
     30–60% → 目标 3–5×；< 30% → 关掉这条线，不要承诺 10×。**
2. **P1 批量 IO 改造（不换硬件）** —— `seekrandom` / 连续点查走批量 pread + 批量提交，
   判定门：`seekrandom ≥ 2×`（3,552 → 7,000+）、`readrandom ≥ 1.3×`。这条是唯一
   能在现有机器上验证的"结构级"收益。
3. **P2 压缩卸载（要新 CPU）** —— 有 Sapphire Rapids+ 机器时接 IAA（Deflate codec +
   `vlog_format` 加分支），判定门：开压缩后 `fillseq ≥ 350k`（当前 `-1` 档 157k）。
4. **P3 FDP 放置（要 FDP 盘）** —— WAL / SST / vLog 分 handle，判定门：WAF ≤ 1.1、
   p99.99 ≤ 1/10 现状。
5. **P4 CXL 内存层（要机型）** —— 索引与热块下沉，判定门：`readrandom ≥ 1× rocks`
   的同时内存成本不超 DRAM 方案。

## 6. 反证与风险

- **A1 的 1126% 是"优化版 RocksDB + CXL + DSA"的整体结果**，拆不开单因素贡献；
  同类学术工作（ReCXL）量级是"损失小 2.3–5.3×"，不是"吞吐高 10×"。**不要对外承诺 10×。**
- **A2 的 10× 强依赖数据分布**。我们的基准值是 50% 随机 + 50% 重复的 `mixed`，
  这类数据 zstd 只有 2.12×；换成去重也到不了 10×（重复率不足）。
  **10× 的承诺必须绑定"真实业务数据画像"。**
- **A3 的 10× 是尾延迟不是吞吐**，且依赖 TorFS 这类内核旁路；只上 FDP、不做旁路，
  公开数据是 WAF −33~37%、吞吐 +18~23%。
- **B1（KVell 式）与 LSM 有序性是取舍关系**：KVell 扫描靠内存里部分排序，
  数据不落有序盘；我们是 LSM + 有序 SST，扫描优势来自有序性，不能整体照搬。
- **B2 的 IAA 只支持 Deflate**（压缩率低于 zstd），换过去要在"空间"和"吞吐"之间重选点。

## 7. 来源

- [A Hot Take on the Intel Analytics Accelerator for Database Management Systems (ADMS 2025)](https://www.pdl.cmu.edu/PDL-FTP/Database/laspias-adms2025.pdf)
- [Intel IAA Plugin for RocksDB (Intel 白皮书)](https://cdrdv2-public.intel.com/788607/357191EN-Intel-IAA-Plugin-RocksDB.pdf)
- [The Free Lunch Has a Queue: Characterizing On-chip Compression Accelerators (VLDB ADMS 2026)](https://www.vldb.org/2026/Workshops/VLDB-Workshops-2026/ADMS/ADMS26_7.pdf)
- [FDP: The Data Placement Promise of Modern NVMe SSDs (2026)](https://arxiv.org/pdf/2610.02676v2)
- [FDP-Rocks: An Effective Use Case of FDP in RocksDB](https://dl.acm.org/doi/pdf/10.1145/3828523.3857126)
- [KIOXIA RocksDB 插件（WAF −46%、RAID5 吞吐 8.22×）](https://kr.kioxia.com/ko-kr/business/news/2025/20251010-1.html)
- [SilentZNS: Eliminating the Hidden Cost of Zone Management in ZNS SSDs (2025)](https://web3.arxiv.org/pdf/2511.04687)
- [Compaction-Aware Zone Allocation for LSM based KV Store on ZNS SSDs](https://www.hotstorage.org/2022/camera-ready/hotstorage22-12/pdf/hotstorage22-12.pdf)
- [Efficient Key-Value Data Placement for ZNS SSD（空间效率 +75%）](https://mdpi-res.com/d_attachment/applsci/applsci-11-11842/article_deploy/applsci-11-11842.pdf)
- [KVell: the Design and Implementation of a Fast Persistent Key-Value Store (SOSP'19)](https://dl.acm.org/doi/pdf/10.1145/3341301.3359628)
- [ALEX: An Updatable Adaptive Learned Index (Microsoft Research)](https://www.microsoft.com/en-us/research/publication/msr-alex-techreport/)
- [Learned LSM-trees: Two Approaches Using Learned Bloom Filters (2025)](https://arxiv.org/html/2508.00882v1)
- [TieredKV: A Tiered LSM-Learned Index Design (2025)](https://dl.acm.org/doi/pdf/10.1145/3757347.3759135)
- [Ribbon filter (RocksDB blog)](https://rocksdb.org/blog/2021/12/29/ribbon-filter.html)
- [Ribbon filter: practically smaller than Bloom and Xor](https://arxiv.org/pdf/2103.02515)
- [数据库压缩技术探索：PA-Zip 全局值压缩](https://www.talkwithtrend.com/Article/178783)
- [PolarDB PolarCXLMem 获 SIGMOD 最佳论文（2.1× vs RDMA 池化）](https://www.alibabacloud.com/blog/602713)
- [Where Should Your Keys Live? Metadata-Aware Placement for Redis on CXL Memory (2026)](https://arxiv.org/pdf/2612.04788)
- [Intel DSA + CXL 优化 RocksDB 白皮书（随机读 +1126%）](https://www.intel.cn/content/dam/www/central-libraries/cn/zh/documents/2024-07/24-cmf365-5th-gen-xeon-processor-dsa-technology-empowers-cxl-memory-optimization-rocksdb-performance-enhancement-solution-white-paper.pdf)
- [ASIC-based Compression Accelerators for Storage Systems (2025)](https://arxiv.org/html/2509.23693)