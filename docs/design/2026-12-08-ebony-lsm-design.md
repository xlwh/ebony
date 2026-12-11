# Ebony 设计文档 — 极致读写性能与极致存储成本的 KV 存储引擎

| 项 | 值 |
|---|---|
| 状态 | 草案 v0.3（结构、一致性细节与笔误修订） |
| 日期 | 2026-12-08 |
| 项目名 | ebony |
| 定位 | 单机嵌入式 KV 存储引擎库（Rust） |
| 文档位置 | 本仓库 `docs/design/`，实现落地独立 crate（目录后续建） |

---

## 1. 背景与目标

### 1.1 目标

在一个统一引擎上同时追求三轴的工程极限：

- **读**：点查全程内存级路径（bloom → 稀疏 index → block cache → mmap vLog），P99 由基准驱动打磨。
- **写**：写路径全 append-only（memtable + vLog），compaction 只重排 key/指针，不在 compaction 里复制大 value。
- **存储成本**：value 物理唯一 + 冷数据深压缩；空间放大（SA）与写放大（WA）双低。

用户选定目标：**均衡 + 可调**——核心交付物是"每个部件可开关/可换策略"加"一套默认均衡参数"，用户按负载反复调优。

### 1.2 规模画像

- 数据规模：10TB ~ PB 级单库（多机/多库切分由上层负责，本引擎不做分布式）。
- value 分布 1KB ~ MB 级 → **KV 分离 + vLog GC 是核心**。
- 介质假设 NVMe SSD（开发环境可降级 SATA/本地盘）。

### 1.3 非目标（明确不做）

- 不做分布式、复制、一致性协议。
- v1 不做 MVCC / 事务（见 §20 未决项；默认采纳"v1 纯 KV"）。
- 不做列族：多命名空间由上层开多个 DB 实例（每实例独立目录）。
- 不做 Merge 操作符、二级索引、列式 OLAP 格式。

### 1.4 设计取材

| 来源 | 取什么 | 不取什么 |
|---|---|---|
| WiscKey（FAST'16） | KV 分离总体结构、vLog 布局与段回收思路 | "无 LSM 索引"方案（我们保留 LSM 作 key 索引） |
| TitanDB | 小 value 不分离（min blob size）、GC discardable 阈值治理 | Titan 惰性 GC（列为 P2 备选，见 §9.3） |
| Dostoevsky（NSDI'18） | tiered/leveled 三轴代价模型 → Tuning 理论骨架 | 不直接搬其 Lazy-Levelling 实现细节 |
| RocksDB | block-based SST、group commit、write stall 分级 | 不继承其海量 feature 表面积 |
| Pebble | manifest 版本管理、trivial move 判据 | 不做 leveldb 格式兼容 |

---

## 2. 核心设计决策一览

| # | 决策 | 选择 | 理由 |
|---|---|---|---|
| D1 | 大 value 长期结构 | KV 分离 + vLog，LSM 内只存 16B valueRef | leveled compaction 对大 value 的重写降到"指针级"（§3.4 数值示例） |
| D2 | LSM 分层策略 | per-level 可选 Leveled / Tiered / FIFO，默认全 Leveled（T=10） | KV 分离后 entry 为 key+16B，leveled 空间优的代价可控；tiered 留作低层写密集可选项 |
| D3 | 小 value | 低于阈值（默认 4KB）直存 SST block，不分离 | 双跳读延迟对小 value 不划算 |
| D4 | SST 格式 | 自定义 block-based：data / bloom / index / footer，per-block crc32c + zstd | 格式简单可控，不继承历史包袱 |
| D5 | IO | 统一 `UnifiedIo` trait：Linux io_uring + O_DIRECT，其余平台 pread/pwrite + mmap | macOS 可开发、Linux 上线不降级 |
| D6 | vLog GC | per-segment 垃圾率（discardable）阈值触发，live 拷入 active 段，token bucket 限速 | 纯 append、无原地更新；GC 代价可调可测 |
| D7 | 崩溃一致性 | WAL replay + manifest 原子替换 + vLog 尾部 truncate；未引用 entry 归为垃圾 | 写路径只有 append，恢复语义简单 |
| D8 | Tuning | Builder per-level 策略参数 + 三轴代价模型 + 默认参数表 | 用户"均衡 + 可调"需求的核心 |
| D9 | v1 事务 | 不做 MVCC；迭代器为时点读（manifest 引用计数） | MVP 收敛 |

---

## 3. 数据模型与编码

### 3.1 语义

- key / value 均为 `&[u8]`，不约束编码。单 key ≤ 4KB、单 value ≤ 4GB（u32 长度上限）。
- 四个原语：`set(k, v)`、`delete(k)`（写 tombstone）、`get(k)`、`scan(range)`。
- 同 key 多版本在 memtable / 各层暂存，读取永远命中"最新时点"；compaction 合并时只保留最新版本（v1 无 MVCC）。迭代器打开瞬间基于 manifest 引用计数形成**时点读**：compaction 照常运行，老文件延迟到迭代器关闭后再删除。

### 3.2 seqno

即使无 MVCC，仍维护单调递增 u64 seqno：同 key 多版本排序、tombstone 语义、WAL 与恢复的对账都依赖它。不暴露给用户。

### 3.3 LSM 内 value 引用 valueRef（16B 定长）

| 字段 | 大小 | 说明 |
|---|---|---|
| kind:u8 | 1 | Inline / VLog / Tombstone |
| seg_id:u32 | 4 | vLog segment id（仅 kind=VLog） |
| offset:u48 | 6 | 段内偏移；单段 512MB 远低于 u48 上限（256TB），字段余量充足 |
| len:u32 | 4 | value 长度 |
| pad | 1 | 4 字段合计 15B，补齐到 16B |

- kind=Inline：value 本体直接编进 data block。
- kind=VLog：vLog entry 自带 crc32c（§9.1），valueRef 不重复存校验。
- Tombstone：不带 ref。

### 3.4 KV 分离收益的数值直觉（工程口径）

设 LSM entry ≈ key(~32B) + valueRef(16B) ≈ **48B/条**；leveled T=10、活跃层 4 → 键侧写放大 ≈ 1 + T·L ≈ **40 倍**（与 RocksDB 实测量级一致）。

- **不分离**：4KB value 实际写入 ≈ 4KB×40 = **160KB**；1MB value ≈ **40MB**。
- **分离后**：value 在 vLog 只写 1 次；LSM 侧写入 48B×40 ≈ **2KB**。
  - 批量灌入（低翻新率，垃圾 ≈ 0）：4KB value 总写入 ≈ 2KB + 4KB ≈ **6KB（约 1.5 倍）**；1MB value ≈ **1.02MB（≈1 倍）**。
  - 稳态高翻新：vLog 侧 WA ≈ 1 + (1−r)/r（r=GC 阈值 0.2 → 上界约 5 倍，翻新率越高越接近上界）：4KB value 总写入 ≈ (4KB×5 + 2KB)/4KB ≈ **5.5 倍**，仍远低于不分离的 40 倍；1MB value 从 40MB 降到 5MB（高翻新）/1MB（低翻新）。
- **结论**：低翻新场景逼近零重写；高翻新场景 GC 阈值 r 就是显式、可控的代价旋钮。这份三轴分解正是 §14 Tuning 的理论骨架。

---

## 4. 总体架构

```mermaid
flowchart TB
  API[数据 API - set get delete scan]
  WB[WriteBatch 串行化 + seqno 分配] --> WAL[WAL buffer - group commit fdatasync]
  WAL --> MT[MemTable - skiplist + arena]
  MT -- immutable 满 --> FLU[Flusher] --> L0[L0 SST run]
  WR[写路径 - value 写入 vLog buffer] --> SEG[(vLog segments - 512MB 段滚动)]
  G[get 或 scan] --> MT2[MemTable 查找]
  G --> IDX[bloom + 稀疏 index 逐层过滤]
  IDX --> BC[block cache]
  BC --> SSTF[(SST 文件 - O_DIRECT io_uring)]
  IDX --> REF[valueRef 解析 - inline 或 vlog]
  REF --> RD[vLog mmap 窗口读取]
  CMP[Compaction 线程池 - per-level 策略] --> SSTF
  GC[vLog GC - token bucket 限速] --> COPY[拷贝 live entry]
  COPY --> RE[ref 批量回写 - 走标准写路径]
  COPY --> FRE[旧段 truncate 或 unlink]
  MAN[manifest - ArcSwap 版本 + 引用计数]
```

### 4.1 线程模型

| 线程 | 职责 | 并发度 |
|---|---|---|
| writer | 锁内纯内存操作：seqno / vLog offset 分配 + WAL & vLog buffer append + memtable 写入 | 1 |
| committer | WAL / vLog buffer 批量落盘 + fdatasync（顺序见 §6.2） | 1 |
| flusher | immutable memtable → L0 SST | 1 |
| compactor | level-to-level compaction（不同 key range 并行、重叠范围串行） | min(4, cores) |
| gc | vLog 拷贝 + ref 回写 + 段回收 | 1（限速） |

manifest 版本用 `ArcSwap` 发布：读路径无锁，后台变更无阻塞交接。

---

## 5. MemTable

- 结构：跳表（最大高度 12、每层晋升概率 1/4）+ arena bump 分配存储 key/value；无运行时 GC 开销。
- mutable 一个，flush 触发后转 immutable；immutable 逐个积累，交 flusher 顺序转 L0。
- 点查直接走跳表（内存探测足够便宜，不做 memtable bloom）。

---

## 6. WAL 与写路径

### 6.1 WAL record 格式

```
[总长 u32 | header crc32c | seq u64 | klen u16 | vlen u32 | key | value 或 valueRef | 尾 pad → 4K 对齐]
```

- 单 WAL 文件 128MB 滚动；记录按 4KB 扇区对齐填充（与 O_DIRECT 统一）。
- value > `inline_max_bytes`（默认 4KB）时：value 写入 vLog buffer 得到 valueRef，WAL 中只写 valueRef（16B），**WAL 不重复存分离 value**——vLog append 是幂等性写，崩溃后未提交尾部的孤立 entry 由恢复/GC 处理（§9.4）。

### 6.2 group commit 与 fsync 顺序（崩溃一致性关键）

- 写线程**锁内只做内存操作**：WAL 与 vLog 各自 buffer append；IO 全部由 committer 完成（writer 不会持锁等磁盘）。
- **commit 顺序固定：先 vLog flush + fsync，再 WAL flush + fsync**。原因：WAL 记录中的 valueRef 已引用 vLog 数据，vLog 必须先持久，否则 WAL 先落盘、崩溃后引用了不存在的 value。
- 崩溃收口：vLog 各段截断到 `committed_len`（§9.2），WAL 依已提交 seqno 重放，两侧交叉对齐（§13.2）。
- `sync = Always`（默认）：caller 收到确认时数据已持久（组队批量落盘，只省 syscall 次数，无语义损失）。
- `sync = Group{window_ms}`：写入立即返回、落盘异步；崩溃时最近窗口内未 fsync 的批次作废，但**所有拿到过确认的批次永不丢**。以持久延迟窗口换吞吐，可选。

### 6.3 写路径全流程

```
set(k,v) —— writer 锁内只做内存操作
  1. 分配 seqno
  2. len > inline_max_bytes → 在 vLog buffer 分配 entry 位置，获得 valueRef（offset 预分配）
  3. WAL buffer append（valueRef 或 inline value + CRC）
  4. memtable（跳表）插入
  5. committer 线程：vLog flush+fsync → WAL flush+fsync → 唤醒等待者（顺序见 §6.2）
```

---

## 7. LSM 分层与 Compaction

### 7.1 level / run 抽象

- L0：memtable flush 产生的重叠 run，上限 max_runs（默认 4，满了触发 L0→L1）。
- L1..Ln：单 run（leveled）或 ≤s 个 run（tiered）。
- 相邻层 size ratio T（leveled，默认 10）。
- 并发纪律：不同 key range 的 compaction 可并行；同一 range 的多个 compaction 串行。

### 7.2 LevelPolicy

```rust
enum LevelStrategy { Leveled, Tiered, Fifo }

struct LevelPolicy {
    strategy: LevelStrategy,
    ratio_or_runs: usize,      // leveled: size ratio T；tiered: 层内最多 run 数 s；fifo: 容量
    bloom_bits_per_key: u8,
    zstd_level: u8,            // 0 = 不压缩
    block_size: u32,           // data block 目标大小，默认 16KB
    inline_max_bytes: u32,     // 本层 inline 阈值（深层可放宽，冷数据更聚簇）
    resident_index: bool,      // 本层 index/bloom 常驻内存
    intra_level_merge: bool,   // leveled 层内合并（深层收益）
}
```

Builder 生成：全局 options + per-level 覆盖数组。默认全 `Leveled / T=10 / bloom 10 bits / zstd L≤1=0、L2+=3 / block 16KB / intra=true`。

### 7.3 compaction picker

评分（每 100ms 重新估计，状态记入 manifest 可恢复）：

```
score_i = size_of(level i) / target_size(i)   # leveled
score_i = runs_of(level i) / s                # tiered
```

选最高分 level，与其下层按 key range 重叠组织 compaction。加速器：

- **trivial move**：与下层 key range 无重叠 → 整文件直接改名移交下层，零重写。
- **intra-level merge**：深层（L3+）在层内合并相邻 run，减少上下层双向重写。
- 输出文件按该层 target 大小切分，避免单个 compaction 输出过大，保持下层文件粒度均匀。

### 7.4 KV 分离下的 compaction

- compaction 只重排 key + valueRef，不搬 value 本体：大 value 与小 value 的 compaction 成本一致。
- 搬运 valueRef 时，对 kind=VLog 条目做 **per-seg live_bytes 计数**（垃圾率的分子分母），实时喂给 GC（§9.3）。
- inline 阈值逐层可配：深层放宽 `inline_max_bytes` 可改善冷数据聚簇；v1 仅在写入该层时生效。

### 7.5 write stall（写停顿）

| 水位 | 条件（默认） | 动作 |
|---|---|---|
| soft | immutable memtable ≥ 3 | writer 逐次退避：起 1ms，指数抬升至 10ms |
| hard | immutable memtable = 4 | writer 阻塞，直到 flush 释放名额 |

compaction / GC / flush 全程不阻塞正常读写流（token bucket 限速互让）；所有 stall 事件入 metrics（§15）。

---

## 8. SST 文件格式

### 8.1 文件布局

```
[header 8B]      : magic u32 / version u16 / flags u16
[data block 0..n]: 顺序 key 区 + inline 或 valueRef + per-block crc32c
[bloom block]    : bitarray + bits_per_key + hash 个数 k + seed
[index block]    : 每个 data block 一条 first_key(delta) + offset/len
[footer 64B 定长]: 各 block 的 offset/len/crc + min/max key + level + entry 数
```

### 8.2 data block 与 key 编码

- entry：`[shared_len u16 | unshared_len u16 | key 增量 | kind u8 | inline value 或 valueRef]`。
- **每 16 个 entry 设一个 restart 点**（该 entry 的 key 完整编码、不做前缀压缩），block 末尾写 restart 偏移数组（u32 × n）。块内查找 = restart 二分 + 区间内线性扫描，无需按 key 的全量索引。
- block size 按本层 policy（默认 16KB），写满即封。

### 8.3 index / bloom / footer

- index block：每个 data block 一条 `first_key` + `offset/len`（delta 编码）；按本层 `resident_index` 决定常驻还是走缓存（§12.2）。
- bloom block：整 SST 一个 bloom（对 user key），bits per key 按本层 policy。
- footer：定长 64B，文件末尾固定偏移；打开文件先做 1 次 4KB 对齐读。

### 8.4 写出语义

写 `.tmp` → fdatasync 文件 + fsync 目录 → rename `.sst` → manifest 记 add file。启动时未被 manifest 引用的 `.tmp` 直接删除（flush 重做幂等，数据可从 WAL 重放）。

---

## 9. vLog 与 GC

### 9.1 segment 布局

```
segment file：4B 对齐的 entry 顺序排列
entry：[crc32c u32 | meta u8 | klen u16 | vlen u32 | key | value | 尾 pad → 4B]
```

- 单 segment 默认 **512MB**，`seg_id` 单调递增；GC 回收后 id 可复用；文件名 `%08u32.vlog`。
- 读取：mmap（`PROT_READ`）热窗口滑动；value > 1MB 直接 O_DIRECT pread（bypass mmap）。
- entry 级 CRC：每次读取必验（含 mmap 读），防御位翻转。

### 9.2 写路径与垃圾来源

- 永远 append active segment；写满滚动。
- **每段维护 committed_len**（已经过 commit 顺序确认的段长，§6.2）；崩溃后 truncate 至 committed_len，丢弃未提交尾部。
- 垃圾来源：同 key 覆盖/删除后，旧 valueRef 不再存活 → 其原段 offset 与长度计入该段 discardable。

### 9.3 GC 流程

1. **触发与选段**：按"段垃圾率 = discardable/total"维护小顶堆；触发条件：`全局 discardable 总量 > gc_min_bytes（默认 512MB）` 或 `任一段垃圾率 > gc_threshold_ratio（默认 0.20）`。选垃圾率最高段；**active segment 不参与候选**。
2. **收集 live offsets**：对选中段做全 LSM 扫描（按 key range 分批推进 + seg_id 过滤），得到该段存活的 valueRef offset 集合。v1 采用按需扫描（GC 触发频度低，代价可接受）；P2：compaction 顺手维护 per-seg live bitmap，免扫描。
3. **拷贝**：live entries 依序写进 vLog buffer / active segment（复用写路径缓冲，批刷 + fdatasync）。此写不经 WAL（GC 内部数据的正确性不依赖 WAL，理由同 ref 回写）。
4. **ref 批量回写**：新 offset 走**标准写路径**批量回写 LSM（batch ≤ 10 万条，每条 key + 16B ref）。读侧无论看到新旧 ref 均有效（旧段在回写固化前不回收），无需内部专用协议：
   - ref 回写**不新增 WAL**（正确性与 WAL 无关）；
   - 该批 ref 以 memtable 生效，最终经 flush + manifest commit 固化；**旧段 unlink 必须等 manifest commit**；
   - 崩溃使某批回写丢失：旧段仍在、数据可读，下轮 GC 重做，天然幂等。
5. **回收**：旧段 unlink、seg_id 复用；段堆重估。整段无 live 时直接 unlink，最省。
6. **限速**：token bucket（默认 256MB/s），与 compaction 共享全局带宽闸门（互让比例可配）。

> 与 TitanDB 惰性 GC（等 compaction 顺路更新 ref）相比：主动拷贝 + 及时回写换来垃圾统计真实、空间不虚涨；代价是每轮 GC 引入一批 48B/条的 LSM 小写（相对拷贝量占比小）。Titan 惰性方案列为 P2 备选。

### 9.4 崩溃恢复语义

| 场景 | 后果与处理 |
|---|---|
| vLog append 完成但未过 commit/manifest | 孤立 entry：恢复时 truncate 至 committed_len，直接丢弃；无害 |
| LSM 引用有效、vLog entry 损坏 | 点读 crc32c 失败 → 单键错误 `Err(ValueCorrupt)`，不影响全库 |
| vLog tail 撕裂 | truncate 至 committed_len；残余孤立 entry 归垃圾 |
| segment 文件头损坏不可读 | 该段读访问报错并告警，需人工处理；设计上不让其传染全库 |

---

## 10. 读路径

### 10.1 点查流水线

```
get(k)
  ① memtable：skiplist 查找，命中即返回
  ② 依层 L1 → Ln（新数据优先）：bloom(k) 过滤，假阳性才进层
  ③ 命中层各文件：index 二分定位 data block；block cache 未命中则 O_DIRECT 对齐读
  ④ block 内 restart 二分 + 线性扫描 → valueRef
  ⑤ Inline：直接返回；VLog：mmap 窗口读 entry，验证 crc32c 后返回
```

- 逐层 first-hit：新版本数据在更高层，天然满足"最新时点"语义。
- bloom / index 驻留策略见 §12.2；block cache 只存 SST block，分离 value 不进 cache（由 mmap + page cache 承担）。

### 10.2 scan

- MergingIterator：memtable + L0 各 run + L1..Ln（leveled 每层 1 run / tiered ≤s run）。
- 解 valueRef：inline 就地读；vLog 顺序读并做 readahead（`scan_prefetch`，默认 32MB）。
- **已知短板（诚实声明）**：KV 分离对 scan-heavy 负载不利（WiscKey 原文结论）。以点读写为主、scan 为辅的场景由 readahead 补偿；纯 scan 用户请调参（§14.4）。

---

## 11. IO 栈

### 11.1 UnifiedIo trait（示意）

```rust
pub trait UnifiedFile: Send + Sync {
    fn pread(&self, off: u64, len: usize, direct: bool) -> Result<Bytes>; // O_DIRECT 走对齐缓冲池
    fn pwrite(&mut self, off: u64, buf: &[u8]) -> Result<()>;             // 4KB 对齐
    fn sync(&self) -> Result<()>;
    fn size(&self) -> Result<u64>;
    fn mmap_window(&self, off: u64, len: usize) -> Result<Option<&[u8]>>; // vLog 热窗口专用
}
```

### 11.2 实现分派

- **Linux（feature `io_uring`，kernel ≥ 5.15）**：flush / compaction 输出与冷读走 O_DIRECT + io_uring（queue depth 64、并发度 4）；写入路径按 4KB 对齐。
- **其他平台 / 开发环境**：pread/pwrite + `fdatasync`；vLog 热路径用 mmap。
- 4KB 对齐全链路：SST block、WAL、vLog entry 三处强制；内存侧统一对齐缓冲池。

---

## 12. 内存与缓存

### 12.1 block cache

- sharded LRU（shards = min(64, cores×2)），默认总容量 2GB；按容量 LRU 淘汰。
- key = {sst_id, block_off}；value = `Bytes`（Arc 引用，不重拷贝）。

### 12.2 index / bloom 驻留（预算示例）

- **index**：per-block 稀疏条目（~40B / 16KB block，约为数据体量的 **0.25%**）→ 1TB 数据约 2.5GB，全常驻偏大。
- **bloom**：10 bits/key ≈ **1.25B/key**：1 亿 keys ≈ 125MB；100 亿 keys ≈ 12.5GB（不可全常驻）。
- **默认驻留策略**：L0~L2 的 index/bloom 常驻；更深层的进入**专用 index/bloom LRU**（默认 512MB，深层 8 bits/key），miss 时从文件即时载入，由 LRU 兜底。全常驻作为 Options 可开。

### 12.3 write buffer

- `write_buffer`：mutable memtable 上限（默认 256MB；immutable 轮转受 §7.5 停顿约束）。

---

## 13. Manifest 与崩溃恢复

### 13.1 manifest

- append-only 二进制 edits：level 变更 / add_file / del_file / vLog segment 增删 / vLog truncate checkpoint / seqno / compaction 状态。
- 每 compaction 一批：`fdatasync` + rename `MANIFEST.tmp → MANIFEST`；每 1024 条 edits 生成 snapshot，启动回放 ≤1024 条。

### 13.2 启动恢复序（严格串行）

1. 读 manifest snapshot + 回放 edits → 全景：levels、SST 列表、vLog segments、seqno、各段 committed_len。
2. 按需打开 SST（footer 校验惰性，读时校）。
3. WAL replay（从 manifest 记录的已提交 seqno 起）→ 重建 memtable → flush 成新 L0。
4. vLog 各段 truncate 至 committed_len；孤立 entry 归垃圾（§9.4）。

---

## 14. Tuning 体系（用户核心需求）

### 14.1 Builder API（示意）

```rust
let db = DB::open("/nvme01/ebony1", Options::builder()
    .write_buffer(256 * MB)
    .value(ValuePolicy::default().inline_max_bytes(4 * KB))
    .vlog(LogPolicy::default()
        .seg_size(512 * MB)
        .gc_threshold_ratio(0.20)
        .gc_bandwidth_mib_s(256))
    .levels(vec![
        LevelPolicy::leveled().ratio(10).bloom(16).zstd(0),
        LevelPolicy::leveled().ratio(10).bloom(10).zstd(3),
        LevelPolicy::tiered().runs(4).bloom(8).zstd(5),
        LevelPolicy::leveled().ratio(12).bloom(10).zstd(7),
    ])
    .cache(2 * GB)
    .sync(SyncMode::Always)   // 或 SyncMode::Group { window_ms: 8 }
    .build()?);
```

- v1 只做启动配置；运行时改参归 P2（metrics 齐备后进"建议模式"，不在线生效）。

### 14.2 三轴代价模型（Dostoevsky 框架 + KV 分离修正）

| 项 | 公式（工程近似） | 说明 |
|---|---|---|
| WA_LSM | Leveled ≈ 1 + T·L_act；Tiered ≈ L | 只作用于 key + 16B，键体量小 |
| WA_value | ≈ 1 + (1−r)/r · churn_share（上界 1/r） | r = GC 阈值；churn = 实际翻新率 |
| SA | leveled 稳态 ≈ 1 + 1/(T−1)（T=10 → ≈1.11）；tiered 与层内 run 数相关 | zstd 压缩后整体 SA 可低于 1 |
| RA | leveled ≈ L + L0；tiered ≈ L·s | memtable 不做 bloom，逐层过滤 |
| 压缩比 | zstd(3) 预期 2~3×（key 前缀 delta 贡献大头；ref/offset 高熵部分压不动） | 深层 zstd 可加深 |

各项以基准实测为准，模型是**调参的启发式骨架**，不是承诺。

### 14.3 默认参数表（v0.1 基线）

| 参数 | 默认 | 说明 |
|---|---|---|
| write_buffer | 256MB | 单 mutable memtable 上限 |
| immutable 上限 | 4 | hard stall 点（§7.5） |
| sync | Always | group 窗口 8ms / 256KB |
| inline_max_bytes | 4KB | 小 value 直存 |
| vLog seg size | 512MB | — |
| leveled T | 10 | 相邻层 size ratio |
| L0 max_runs | 4 | — |
| bloom bits | Builder 默认全层 10；推荐 L0~L1 提到 16 | 高频层用高精度 |
| zstd | L≤1=0；L2+=3 | — |
| block size | 16KB | — |
| block cache | 2GB sharded LRU | — |
| index/bloom 缓存 | L0~L2 常驻；深层 LRU 512MB | PB 级预算见 §12.2 |
| GC threshold r | 0.20 | per-seg 垃圾率 |
| GC min bytes | 512MB | 全局触发底线 |
| GC bandwidth | 256MB/s | token bucket（与 compaction 共享） |
| compaction threads | min(4, cores) | — |
| IO 对齐 | 4KB 全链路 | O_DIRECT 兼容 |

### 14.4 调参 recipes（速查）

| 症状 | 旋钮 |
|---|---|
| 写吞吐不足 | 低层改 tiered（runs=4）；GC bandwidth↑；compaction 并发↑ |
| 点读 P99 高 | bloom bits↑；深层 index 改常驻；inline_max_bytes↑（更多小 value 直存） |
| 空间占用高 | 深层 zstd↑；gc_threshold_ratio↓（0.10）；leveled T↑ |
| scan 弱 | scan_prefetch↑；少用 tiered；block_size↑ |
| write stall 频发 | write_buffer↑ / compaction threads↑ / 单个 compaction 输出切更小 |

---

## 15. Metrics

- `MetricsCollector` trait；默认 in-memory registry；不内置 exporter（由上层接 Prometheus 等）。
- 采集项（v1 全量）：flush 延迟 / compaction 速度与队列深度 / GC 限速命中与 copy 字节 / block cache 命中率 / per-level bloom 假阳率实测 / stall 事件分级计数 / vLog 各段 discardable 分布 / 进程峰值 RSS。
- **所有 stall 事件必带上下文**（触发原因 + 当时各线程水位）→ Tuning 的一手证据。

---

## 16. Rust 工程结构

```
ebony/
  Cargo.toml        # 单 crate；feature: io_uring, bench
  src/
    lib.rs          # DB / Options / WriteBatch / Iter 对外 API
    memtable/
    wal.rs
    manifest.rs
    lsm/  levels.rs picker.rs flusher.rs
    sst/  block.rs encode.rs bloom.rs index.rs footer.rs
    vlog/ seg.rs gc.rs
    io/   unified.rs pread.rs uring.rs
    cache/
    cost.rs         # 代价模型 + 调参建议
    metrics.rs
    err.rs
  tests/            # 集成测试（含 FaultyFs crash 注入）
  benches/          # criterion micro 基准
```

- 依赖：`bytes, crossbeam-channel, parking_lot, crc32c, zstd, arc-swap`；可选 `io-uring`（Linux feature）；dev：`criterion, proptest, tempfile, rand, rocksdb`（对比基准）。
- 实现纪律：**core 同步**（不绑 async runtime）；后台线程软停（cancel flag + join）；arena 内 compaction 快路零中间分配；持久化结构统一小端、4K 对齐、保留 forward-compat 字段位。

---

## 17. 测试策略

| 类别 | 手段 |
|---|---|
| 单元 | 各格式 encode/decode、bloom 假阳率实测、跳表并发压测 |
| property | proptest：随机操作序列 vs 内存 BTreeMap 模型（差分测试） |
| crash 注入 | `FaultyFs` 实现 `UnifiedIo`：半写、丢 fdatasync、rename 丢失、位翻转模拟——测试标准通路 |
| 崩溃恢复 | 在每个 IO 边界 kill -9，重启恢复后与差分模型断言一致 |
| 长稳 | 1TB 合成混合负载 24h：RSS 平稳、GC 与 compaction 速率不衰减（头尾窗口对比） |
| 基准 | criterion micro + RocksDB 对比（§18） |

---

## 18. 基准方案与 KPI

### 18.1 口径（公平性硬约束）

- 同一块 NVMe、CPU pinning；每组测试前 drop page cache；先灌 100GB 暖机。
- WA 实测：`/proc/diskstats` 写扇区累计 / 逻辑写入字节。
- SA 实测：`du` 真实占用 / 逻辑数据量。

### 18.2 对照组

对照引擎：RocksDB（`rocksdb` rust 绑定），开启等价 KV 分离（`enable_blob_files=true`，即 BlobDB），其余参数对齐。Titan rust 绑定不成熟，以 BlobDB 替代并在基准报告中注明。

### 18.3 工作负载

| 负载 | 定义 |
|---|---|
| W1 顺序灌 | 1TB，value 分布 4KB 50% / 64KB 30% / 1MB 20% |
| W2 均匀点查 | 灌完 1TB 后热读 |
| W3 范围扫描 | 1MB ~ 1GB range |
| W4 稳态混合 | set 70% / get 20% / delete 10%，24h |
| W5 GC 压力 | 大 value 高翻新（写入后覆盖/删除 90%），验证 GC 收敛与内存稳定 |

### 18.4 KPI（验收线，非营销承诺）

| 指标 | 相对 RocksDB+BlobDB 基线 |
|---|---|
| W1 批灌吞吐 | ≥ 1.2× |
| W2 点查 P99 | ≤ 1.2× |
| WA（W1/W4） | ≤ 0.7× |
| SA（W1/W5） | ≤ 0.9× |
| W3 scan | ≥ 0.8×（KV 分离天然短板，readahead 补偿） |

初版只承诺正确性与功能完备；KPI 是 M5 验收线，不是 v0.1 即达承诺。

---

## 19. 里程碑计划

| 里程碑 | 范围 | 验收标准 |
|---|---|---|
| M0 骨架 | UnifiedIo trait + pread/pwrite 实现、memtable、全部编码格式（valueRef / vlog entry / SST block / restart 编码）、错误类型 | proptest 差分 3000+ case 全绿；criterion micro 基线记录 |
| M1 WAL + 单层读写 | group commit（§6.2 双侧顺序 fsync）、flush→L0、L0+L1 leveled 读、manifest 基础 | FaultyFs 崩溃注入恢复全对；单机灌 100GB 无 panic；点查流水线首次跑通（基准 log） |
| M2 vLog + GC | vLog 布局、committed_len、GC 全流程（选段/扫描/拷贝/ref 回写/回收）、§9.4 全表恢复语义 | per-seg live_bytes 与实际差 ≤0.1%；10 万次同 key 覆盖/删除压力后 discardable 全部回收清零 |
| M3 全分层 compaction | tiered/leveled、trivial move、intra-level、write stall、write buffer manager | 1TB 混合负载稳定运行；SA 与 §14.2 模型估计偏差 ±10%；stall 事件 metrics 完整 |
| M4 Tuning 全家桶 | Builder API + LevelPolicy 全参数 + 代价模型报表 + 参数扫描脚本 | 参数边界扫描无 panic、非法配置有清晰错误；recipes 表可实测复现 |
| M5 基准与打磨 | RocksDB 对比全流程 + 深调 + README | §18.4 五项 KPI 达线且多次复测稳定 |

里程碑按序串行推进；每项验收以"实际跑测试/基准"为证；证据回写计划文档（`[x]`/`[ ]`），计划文档为唯一进度事实源。

---

## 20. 风险与未决项

| 类别 | 项 | 处理 |
|---|---|---|
| 未决 | v1 是否做 MVCC | 默认"v1 不做"；如变更：涉及 seqno 语义、compaction 多版本保留与 manifest，须先回写本文档 |
| 风险 | 亿级 keys 时 GC 全 LSM 扫描耗时高 | v1 以 key range 分批扫；P2：compaction 顺手维护 per-seg live bitmap |
| 风险 | tiered 稳态 SA 偏高 | 调参（降低 runs 数）或改用 leveled |
| 风险 | zstd 深层 CPU 瓶颈 | 仅深层开高压缩；flush 层不压 |
| 风险 | PB 级 mmap VMA 数量失控 | 只 mmap 热段滑动窗口（默认 ≤64 个，LRU 替换），冷段走 pread |
| 风险 | io_uring kernel 兼容 | feature gate + pread fallback（本设计原生支持） |
| 限制 | 单 value 上限 4GB | u32 vlen |
| 限制 | scan-heavy 性能 | 声明为非优先（用户场景点读为主）；WiscKey 原文同结论 |

---

## 21. 参考资料

- WiscKey: Separating Keys from Values in SSD-Conscious Storage, FAST'16
- Dostoevsky: Better Space-Time Trade-Offs for LSM-Tree Based Key-Value Stores, NSDI'18
- LEGO-LSM, PVLDB
- TitanDB 与 RocksDB BlobDB 设计文档（value log GC / blob 管理）
- RocksDB wiki：write stall、write buffer manager、tuning guide
- Pebble（CockroachDB）manifest / compaction 源码

*（文中所有成本公式均为工程近似与设计启发，最终以 §18 基准实测为准。）*
