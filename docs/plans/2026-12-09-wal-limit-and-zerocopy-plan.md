# WAL 上限缺陷修复 + 零拷贝读接口（排期）

> 版本：v1.0（2026-12-09）
> 起因：多语言性能对比（`bench/go-native-vs-cgo/`）时，4KB × 5 万键的批量写
> 直接失败：`wal: WAL 超过上限: 134370466 > 134217728`。

## 1. 缺陷（DD-085）

**默认参数不自洽**：

| 参数 | 默认值 | 位置 |
|---|---|---|
| `write_buffer_bytes`（memtable 阈值） | **256 MB** | `Options::default` |
| `WAL_FILE_BYTES`（WAL 单文件硬上限） | **128 MB**（硬编码 `const`） | `src/lsm/wal/mod.rs` |

**后果**：memtable 到 256MB 才触发 flush，但 WAL 在 128MB 就拒绝追加 ⇒
**memtable 永远填不满、WAL 先爆**。默认配置下任何累计写入超过 128MB 的负载
都会失败，除非调用方自己周期性 `flush()`。

**为什么一直没暴露**：单元/集成测试的写入量都远小于 128MB；Rust 侧基准用
`dbcmp` 时也是每轮重建库且总量受控。是"4KB × 5 万键"这种真实批量场景把它
顶出来的。

**根因不在常量本身，而在缺一条不变量**：

> 一个 WAL 文件只需要容纳**尚未 flush 的数据**，而 memtable 在
> `write_buffer_bytes` 处就会触发 flush ⇒ 必须满足
> **WAL 上限 ≥ 2 × write_buffer_bytes**。

## 2. 修复方案（本次迭代）✅ **2026-12-09 已完成**

### 2.1 把不变量写成代码

```rust
// src/lsm/wal/mod.rs
pub const WAL_FILE_BYTES_MIN: u64 = 128 << 20;

/// 由写缓冲推导 WAL 上限，保证 `WAL ≥ 2 × write_buffer`。
pub fn wal_limit_for(write_buffer_bytes: usize) -> u64 {
    (write_buffer_bytes as u64).saturating_mul(2).max(WAL_FILE_BYTES_MIN)
}
```

- `Options.wal_file_bytes: usize`（默认 **0 = 自动推导**）；显式设置时不低于
  `WAL_FILE_BYTES_MIN`。
- `WalWriter` 增加 `limit` 字段 + `create_with_limit(...)`；
  `create(...)` 保留原签名委托给默认上限（避免改 ~10 处测试调用点）。

### 2.2 补一道"追加前"的防御性 flush

**关键**：容量水位检查在**WAL 追加之后**（`write_inner` 步骤 4），所以单靠
调整默认值不够 —— 用户仍可能把 `write_buffer_bytes` 设成任意值。必须在
**追加之前**判断：

```rust
// 步骤 2 之前
if self.wal.offset() >= self.opts.wal_limit() * 9 / 10 {
    self.flush()?;   // flush 会轮转 WAL（SetLogNumber(new_log)）
}
```

留 10% 余量是给"一个批次"腾空间：单批超过上限的极端情况仍会返回
`TooLarge`，但错误消息要**说清是单批过大**，而不是让调用方以为是总量问题。

### 2.3 验收（实际结果）

| 验收项 | 结果 |
|---|---|
| 默认 Options 写 200MB | ✅ 修复前**失败**（`WAL 超过上限: 134370466 > 134217728`），修复后通过并抽样校验全部 key |
| 显式 256MB 写缓冲仍成功 | ✅ 防御性 flush 生效 |
| 单批过大明确拒绝 | ✅ 新增 `WalError::BatchTooLarge`，消息指明"flush 无济于事，请减小批次" |
| 全量测试不回归 | ✅ **610 通过 / 0 失败**（原 607 + 3 新增），clippy 0、fmt 干净 |
| Go 4KB 基准去掉 workaround | ✅ `bench/go-native-vs-cgo` 改回默认 Options 即可跑通 |
| 1M × 4KB Rust 基准 | ✅ 未受影响 |

**副作用（正面，但暴露了此前对比的不公平）**：修复前为绕开缺陷，Go 基准把写缓冲
压到 32MB，导致数据频繁离开 memtable；修复后用默认 256MB，4KB 命中读从
**3.739µs → 0.785~1.334µs**。因此早先"bbolt 比我们快 6.85×"的数字**被 workaround
抬高了**，重测后是 **2.36×**（见 `docs/bench/2026-12-09-go-native-vs-cgo.md`）。

### 2.4 原始验收清单

1. **回归测试**（必须先在修复前失败）：
   `ebony/tests/wal_limit.rs::default_options_survive_writes_beyond_wal_file_bytes`
   —— 用默认 Options 写入 > 200MB（4KB × 5 万键），必须成功且能读回全部数据。
2. 显式设 `write_buffer_bytes = 256MB` 同样必须成功（验证防御性 flush）。
3. 单批超过上限时返回 `TooLarge` 且消息指明"单批过大"。
4. 全量 607+ 测试不回归；`dbcmp` 的 1M × 4KB 基准仍能跑完。
5. `bench/go-native-vs-cgo` 的 4KB 用例不再需要手工设小写缓冲。

## 3. N0~N3 执行结果（DD-087）

### 3.1 剖析结果（`ebony/examples/profile_read.rs`，可复现）

4KB value × 5 万条，flush 后随机读 2 万次，p50（单位 ns）：

| 阶段 | 内联（默认） | vLog |
|---|---|---|
| **完整 get** | **5167** | **2917** |
| ├ lookup（不取 value） | 1708（33%） | 541（19%） |
| └ 取 value | 3459（67%） | 2376（81%） |
| 　├ 块 CRC / 值 CRC | 1417（16KB 块） | 333（4KB） |
| 　├ 裸 pread | —（走块缓存） | 333 |
| 　└ **分配 + 拷出** | **2042** | **1710** |
| 单次 4KB memcpy 基线 | 42 | 42 |

**关键读数**：
- **零拷贝的可省上限 = 1.7–2.0µs，占完整读的 33%–59%** —— 值得做。
- 但**不是 memcpy 的锅**：4KB memcpy 只要 42ns。那 1.7–2.0µs 是**分配（4KB Vec）+
  缓冲区管理 + 从读缓冲拷出**。所以零拷贝的收益来自"**不分配、不中转**"，
  而不是"memcpy 更快"。
- 对**memtable 命中**（多语言基准量的就是这条），值本来就在内存里，
  零拷贝只省一次 4KB memcpy + 分配 ≈ 100–200ns，**收益远小于 flushed 路径**。
  ⇒ 目标必须按"flush 后的 SST/vLog 读"来定，不能拿 memtable 数字糊在一起。

### 3.1b 命中读为什么慢（2026-12-09 追加调查）

**结论：瓶颈是 skiplist 遍历的访存延迟，不是拷贝、也不是封装。**

证据（`ebony/examples/profile_hit.rs`、`profile_ws.rs`、macOS `sample`）：

1. **采样剖析**（4KB 命中，8s）：`_platform_memcmp` 占 **53%** 的样本，调用链是
   `DB::get → Core::lookup → SkipList::seek_user_key_ge → find_ge → memcmp`。
   memcmp 慢**不是因为它长**（只比 ~13 字节），而是每次比较都踩一条**冷 cache line**。
2. **工作集扫描**（决定性）：lookup 时间随工作集线性增长 ——

   | 100B 工作集 | lookup | 4KB 工作集 | lookup |
   |---|---|---|---|
   | 0.3 MB（L2 内） | **125 ns** | 2.0 MB | **333 ns** |
   | 2.7 MB | 375 ns | 19.7 MB | 833 ns |
   | 26.7 MB | 917 ns | 197 MB | **1625 ns** |

   0.3MB → 197MB 慢 **13×**，典型的 cache/TLB miss 主导。
3. **内联 4KB 值是放大器**：`vlog_enabled=false`（默认）时值被塞进 skiplist 节点，
   节点间距变成 ~4KB ⇒ 一次 seek 的 ~32 次比较几乎全落在**不同页**上（cache + TLB 双 miss）。
   同样 50k 键：4KB 的 lookup 比 100B 慢 **1.9×**。
4. **vLog 把 lookup 修好但把取值弄坏**：

   | 配置（4KB） | lookup | get |
   |---|---|---|
   | 内联（默认） | 1375 ns | 1584 ns |
   | vLog | **209 ns**（快 6.6×） | 2375 ns（慢 1.5×） |

   vLog 让节点恢复紧凑（只存 16B `ValueRef`），lookup 掉到 209ns；但取值要走
   `mutex + HashMap 查段 + pread + CRC + 分配 + 拷贝` ≈ 2166ns，净值反而更差。
5. **即使 100B 我们也比 Pebble 慢约 2×**（917 vs 403 ns）⇒ 还有一层**通用**的
   节点密度/访存问题，不只与 value 大小有关。

**因此路线要改**：零拷贝不是"给内联路径锦上添花"，而是**让 vLog 路径可用**的前提 ——
vLog 的 lookup 已经很快（209ns），只要把取值从"pread+CRC+分配+拷贝"换成
"mmap 直读 / 借用"，4KB 读就能到 ~400–500ns，**与 Pebble 持平或更好**。

### 3.2 修订后的 N5 目标

| 路径 | 当前 | N5 目标 | 依据 |
|---|---|---|---|
| **vLog 命中读（4KB）** | 2375 ns | **≤600 ns** | lookup 已 209ns；取值 2166ns 是唯一障碍 |
| 内联命中读（4KB） | 1584 ns | 不设目标 | lookup 1375ns 是访存问题，零拷贝救不了 |
| vLog 读（flush 后） | 2917 ns | ≤1500 ns | 同上，去掉分配+拷出 |

> 原草案写"≤1.5µs"，那是把 memtable 命中与 flushed 路径混在一起的错误目标 ——
> 作废。

### 3.3 两条路径的难度**不对称**（重要）

- **内联值**：零拷贝实现最容易（块缓存里已是 `Arc<CachedBlock>`，把 Arc 一起返回即可，
  引用计数天然就是 pin）—— **但收益最小**：lookup 1375ns 是访存问题，省掉取值那
  209ns 后仍是 1375ns，比 Pebble 慢 2.8×。**不优先做**。
- **vLog 值**：lookup 已经很好（209ns），取值 2166ns 才是瓶颈。这里做零拷贝
  （mmap 段文件，返回映射内存视图）能把取值压到几百 ns ⇒ **总时间到 ~400–500ns，
  与 Pebble 持平或更好**。**这才是优先项**，但复杂度高（段级 pin + 跨语言 release）。
- **另有一条独立线索**：100B 时我们也慢 2×（917 vs 403ns），说明节点密度/访存布局
  还有通用优化空间（例如把 klen 与 next 指针同放首行、或降低节点跨度）。这条与
  value 大小无关，收益对所有负载都成立。

### 3.4 vLog 路径必须先想清楚的三个问题

1. **生命周期安全**：pin 期间不能让段被 GC 回收/复用（需段级引用计数）。
2. **跨语言释放**：Go/Java/Python 的 GC 不知道 C 侧 pin，必须**显式** release；
   忘记释放会阻止段回收。要不要加"超时自动解 pin"兜底？
3. **只有"读后立刻用完"才有收益**：调用方若要保存 value，仍得拷贝。

### 3.5 执行结果（2026-12-09）

**N0 ✅ 单次 pread + 原子统计**

`VlogReader::get` 原来每次读要：**2 次 pread**（先读 11B 头拿 klen、再读整条）
+ 2 把 mutex + 3 次分配。因为 `vlen` 本来就从 `ValueRef` 已知，只需多读 64B 的 key
前缀就能**一次读完**；统计改用 `AtomicU64`。

| 4KB 命中读 | 修复前 | N0 后 |
|---|---|---|
| vLog get | 2375 ns | **1916 ns**（-19%） |

**N1 ✅ mmap + MADV_WILLNEED**

按后端能力加 `UnifiedFile::map_readonly()`（默认 `None`，`FaultyFs`/`uring` 自动回退
pread，**不绕过故障注入与限速**）；`VlogReader` 用并行缓存持有映射。

| 4KB 命中读 | N0 后 | N1 后 |
|---|---|---|
| vLog get | 1916 ns | 1625 ns |
| + `MADV_WILLNEED` 预取页表 | — | **~980–1290 ns** |

**累计 2375 → ~1000 ns（-58%）**。

**踩坑（真 bug）**：`drop_segment` 只清了文件缓存、没清映射 ⇒ 段 id 被 GC 归还复用后，
新段读到**旧文件内容**，表现为 `ValueRef.len 与 entry vlen 不一致`（vlen 是垃圾值）。
被 `kv_separation::mixed_workload_matches_model_with_vlog` 抓到。修法：`drop_segment`
里一并清映射。

**N2 ❌ 建议不做（数据不支持）**

精确拆分（`ebony/examples/profile_vlogget.rs`）：

| 组件 | 成本 | 能否省 |
|---|---|---|
| lookup | 209 ns | 否（已优化） |
| **pread(4KB 随机位)** | **959 ns** | 能 → **已由 N1 的 mmap 解决** |
| `to_vec`(4KB) | **42 ns**（热）/ ~250 ns（冷） | 能 → 零拷贝，**但只值这点** |
| CRC32C(4KB) | 375 ns | 否（完整性校验） |

**零拷贝只值 42–250 ns，而 mmap 值 959 ns** —— 之前把"取值 1710ns"归给拷贝是错的，
绝大部分是 pread 系统调用。**N2 的 API 复杂度（pin 生命周期 + 跨语言 release +
三套绑定）与收益不成比例，建议不做。**

**N3 ❌ 目标未达（≤600ns），且结构上到不了**

第一版判断：当前 ~980 ns 已贴结构下界，`lookup 209 + CRC 375 + 拷出 250 + 映射读 ~100
≈ 934 ns`，唯一障碍是"每次读都验一次 CRC"，于是按**方案 1（验一次、缓存已验结果）**
去做（DD-088）。做完之后的实测把结论钉得更死：

| 配置 | 4KB 命中读 p50 | 内存 |
|---|---|---|
| 关闭跳过 CRC（默认） | **1333 ns** | — |
| 已验证集合 64K 条（覆盖 5 万 key） | **1083 ns（1.23×）** | 约 1 MB |
| 已验证集合 4K 条（装不下） | 1333 ns（无收益） | 约 64 KB |

**下界重算**：`lookup 541 + 拷出 ~300 + 映射/集合开销 ~100 ≈ 940 ns` —— `lookup`
一项就吃掉 90% 预算，**≤600ns 不可能达到**，除非改动 skiplist 访存结构（那是另一个课题）。

**方案 1 的第一版是错的，且错得有价值**：最初把已校验的 **value 字节**整块缓存起来，
实测**零收益**（1250ns vs 1250ns）。原因不是缓存没命中（装得下时命中率 100%），而是
缓存副本是 5 万块独立 4KB 堆分配，散落在 195MB 里 —— 从**连续 mmap** 拷出只要 291ns，
从散落堆块拷要 375~417ns，局部性惩罚抵消了 CRC 的收益，还多占 195MB。

**正确形态**：CRC 的结果是**布尔值**，不是数据。只记 `(seg_id, offset)`（约 16 字节/条）
就能省掉同样的 375ns —— `vlog/verified.rs` 的 `VerifiedSet`。

**完整性代价（所以默认关闭）**：开启后一条 entry 只在**首次读**校验，之后进程生命周期
内不再校验 ⇒ 首次读之后发生的位翻转不会被发现。`Options.vlog_verify_entries` 默认
**0（关闭）**，保持"每次读都验 CRC"的原有语义。是否用 23% 换这个折衷由调用方决定。

**过程中挖出两个既有缺陷（都影响 SST 读，与 vLog 无关）**：

1. `BlockCache::shard_of` 是弱哈希 `sst_id*K + idx`，低 4 位只由 `idx % 16` 决定。
   SST 的 `idx` 是连续块号碰巧均匀，但任何**对齐/大跨步**的 idx 都会塌缩 ⇒ vLog 场景下
   只用上 4/16 分片，**申请 256MB 实际只有 64MB 有效**（195MB 数据装得下却 5 万次淘汰）。
   修成 splitmix64 finalizer。
2. `BlockCache::get` 命中时 `lru.iter().position()` 是 **O(n) 线性扫描**：每片 3125 条时
   扫 50KB，单次命中 **1000 ns**；默认 2GB/16 片（3.2 万条/片）时要扫 512KB。
   改成**惰性 LRU**（命中只 `push_front` 带序号的记录，淘汰时校验 `seq` 跳过过期副本）
   ⇒ **1000 ns → 125 ns（8×）**。

这两条是独立于本轮目标的真实收益，已单独登记为 DD-088 的一部分。

**端到端反转（重要）**：`bench/go-native-vs-cgo`（4KB，数据尚未 flush ⇒ 全在 memtable）：

| 配置 | 写 | 命中读 | 磁盘 |
|---|---|---|---|
| 内联（默认） | 405,806 | 1,335,140（0.749µs） | 260.5 MB |
| vLog | 156,281 | 841,937（1.188µs） | 197.6 MB |

**vLog 端到端反而更差**：写慢 2.6×（每写要追加 vLog + WAL 两处），读慢 1.6×
（memtable 命中时内联值就在节点里，vLog 还要绕一次段读取）。vLog 的优势要等数据
**落到 SST 之后**才体现 —— 本轮的基准恰好是最不利于 vLog 的场景。

**顺带修的缺口**：C ABI 的 `ebony_db_open` **没有 `vlog_enabled` 参数** ⇒ 所有非 Rust
语言都用不了 KV 分离。已按 ABI 纪律新增 `ebony_db_open_v2`（老符号保留），
Go 绑定暴露 `Options.VlogEnabled` / `InlineMaxBytes`。

### 3.6 原里程碑清单（存档）

- **N0（新增，最低成本）**：vLog 读路径去掉每读一次的 `mutex + HashMap 查段`，
  改为段句柄直取（或每线程缓存）。目标是先看取值那 2166ns 里有多少是这层固定开销
  —— 如果占大头，可能不用 mmap 就能拿到大部分收益。
- **N1**：vLog 路径 mmap（段文件映射，读走内存而非 pread+CRC+拷贝）+ 段级 pin。
- **N2**：`DB::get_pinned` + C ABI `ebony_get_pinned` / `ebony_pin_release` + 四语言绑定。
- **N3**：基准验证 —— vLog 命中读 ≤600ns（当前 2375），pin 泄漏 0，崩溃/GC 测试全过。
- **N4（可选）**：内联节点密度优化（针对 100B 那 2× 的通用差距）。

## 4. 变更记录

| 日期 | 版本 | 说明 |
|---|---|---|
| 2026-12-09 | v1.0 | 初版：WAL 上限缺陷（DD-085）+ 零拷贝读接口排期（DD-086） |
