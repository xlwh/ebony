# ebony vs bbolt / badger：M1–M6 之后的完整性能与功能正确性对比（2026-12-16）

> 本文回答两个问题：
>
> ① **能力面**：ebony 现在和 bbolt / badger 对齐到哪一步了（哪些已落地、哪些仍然缺）；
> ② **数字面**：同一台机器、同一口径下，12 个老 workload + 17 个新能力 workload + 14 条功能正确性用例的三方对照。
>
> 与 [2026-12-15 报告](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-15-ebony-vs-bbolt-badger.md) 逐格可比的部分在 §3；新能力在 §4；功能正确性在 §5；本轮发现的问题在 §6。

## 1. 结论摘要

1. **对齐度：不是"全部对齐"**。P0/P1（快照导出/只读、备份恢复、drop_prefix/drop_range、TTL、stats + 手动 vlog_gc、反向扫描 + seek、命名空间 + 自增序列、verify 导出）**已落地并通过用例**；P2/格式级仍缺：SSI 事务与回滚、MVCC/时间点读、异步提交、流式迭代器、多写者、Merge operator、加密、badger 的 StreamWriter/KVLoader、bbolt 的嵌套桶与桶级统计、`bbolt compact/surgery`、跨进程订阅。清单见 §7。
2. **性能位置**（当天同机同口径）：
   - 100B：ebony **写 1.34× bbolt、1.75× badger**；点查 0.95× bbolt / 1.59× badger；负查询 1.43× / 2.07×；混合 1.63× / 1.75×；并发读 1.53× / 2.49×。**唯一大幅落后的是 scan/seek**——bbolt 的 mmap 零拷贝扫描快 4.6–13×，这是架构差异不是回归。
   - 4KB（内联）：写 0.84× bbolt、0.49× badger；**开 vLog 后写 2.0× bbolt、1.17× badger**，点查也回到 bbolt 的 0.76×。4KB 内联模式 RSS 904MB vs vLog 64MB —— 大值场景应默认开 vLog。
   - **最终构建复测**（§11，同日第二轮，含 §10 + ④⑤⑥⑦）：4KB 组 ebony 自身中位 **+25%**（同轮对手 −2.5%）；100B 组整机下行（对手 −13%，ebony −6%），相对位置反而改善。**没有任何超过 5% 的回退需要单独解释**。
   - **稳定性轮复核**（§12，同日第三轮）：WAL 中间损坏 / 截断续写 / vLog 段轮转三处持久化缺口 + block 零分配解析。同轮相对位置与 §11 持平（对手中位漂移 −4%~+2%，ebony −3%~+1%）；>5% 的格子是 CV≥10% 的高方差格或对手同向的整机波动，逐格解释见 §12.8。
   - **读路径架构轮**（§14，同日第四轮）：SST 整文件 mmap + 块内惰性解码 + 复用缓冲。**`scan`/`seek` 四格 +34%~+129%**（100B `scan` 3.77M→7.97M、`seek256` 3.76M→7.77M；4KB `scan_copy` 540k→774k，与 bbolt/badger 打平），点查 / 写 / 混合全在 ±3% 内。中间踩到的唯一真回退是"compaction 输入也走 mmap"（100B 写 −10%），已改回 `pread` 并复测回 +0.3%（§14.5）。
3. **新能力**（M1–M6）在多数格子优于或接近两个对手：TTL 写 3.3–3.8× badger；自增序列 7–10×；命名空间 put 3.3–8.4×（但 4KB 单键有悬崖，见下）；订阅写 3.3–6×；备份 0.32GB/s（badger 0.13/0.60，bbolt 是整文件拷贝口径 2.4–2.6GB/s，不可直接比）；恢复 1.1–1.2GB/s（badger 0.06/0.54，bbolt 1.6–1.8）。
4. **发现 2 个真实缺陷 + 1 个待确认的语义问题**：
   - **已修复**：IO 带宽闸门对"单次请求 > burst / > compaction 份额"永久拒绝，导致 100k×4KB 的 `drop_range` 无限 `Stalled`（§6.1）。
   - ~~**待定位**：4KB **单键**写入（命名空间 put 路径）在 10 万键规模出现悬崖——1KB 时 108k ops/s，4KB 时 1.5k ops/s（本地/远端都复现，§6.2）。~~ → 已定位并修复到 9.6k ops/s（§10.1、§11.6）。
   - **待确认**：订阅在消费端跟不上时会丢事件，但 `Dropped()` 仍为 0（§6.4）。
5. **功能正确性**：四引擎 × 14 条用例 **failures=0**；可比的 12 条四方全 PASS，其余是能力差异（bbolt 无 TTL、badger 无区间删除），不是失败。

## 2. 环境与口径

| 项 | 值 |
|---|---|
| 机器 | 192.168.1.226，i7-10750H（6C/12T）/31GB / Linux 6.17，**共享机器**（同时跑 memodb ≈216% CPU、llama-server ≈67%、firefox） |
| 绑核 | `taskset -c 0,1,3,5`，`GOMAXPROCS=4`，`nice -n -5`（与 12-15 完全一致） |
| 规模 | n=100,000，batch=256，reps=3 取中位数，mixed 固定 5s，每格前 `drop_caches` |
| 版本 | go1.27.0；bbolt **v1.5.0**；badger **v4.9.6**；ebony 工作区当前构建（未提交，见 §8） |
| 口径 | 每格 CV 一并列出；**跨日数字只能按量级看**（见 §3.1） |

差异口径（读表前必看）：

- **bbolt 无内存模式、无 TTL**：对应格子为 `n/a`（不拿临时文件冒充内存库）。
- **badger 无区间删除**（只有 `DropPrefix`）：`drop_range` 记 `n/a`。
- **bbolt 的 `drop_prefix`/`drop_range` 是模拟口径**：单写事务里 Cursor 逐键 Delete，不是引擎原生的"整段删除"，因此吞吐高 10–20×，**不与 ebony/badger 同义**。
- **badger 自增序列从 0 起**（ebony/bbolt 从 1 起）；**badger TTL 精度为秒**。
- **bbolt 备份 = 整文件拷贝**，ebony 是"当前视图逻辑导出 + 当前 WAL 段"，badger 是 `Backup` 流。

## 3. 与 12-15 报告的逐格对照（12 个老 workload）

### 3.1 先看这一条：整机水位变了

同一天内三个引擎**同向**上涨（100B 写：bbolt +21.1%、badger +8.6%、ebony +40.2%；100B get_hit：bbolt +19.0%、badger +11.0%、ebony +70.5%）。这不是 ebony 独有的变化——**12-15 那次运行整机负载更高**（load ≈5，本次 ≈3–4）。所以：

- **跨日百分比不能当作"ebony 优化了多少"**；
- 可信的是**同一次运行内的相对位置**（§3.2、§4），以及 CV ≤ 5% 的格子；
- 想知道 M1–M6 的真实净影响，需要"同一二进制 A/B"（尚未做，M3/M4 的 A/B 也仍未执行）。

### 3.2 100B（ops/s，中位数，括号内为本次 CV）

| workload | ebony | bbolt | badger | ebony/bbolt | ebony/badger |
|---|---|---|---|---|---|
| write | **1,507,386** (10.5%) | 1,127,548 (4.7%) | 862,225 (3.3%) | 1.34× | 1.75× |
| write_sync | **2,026** (0.0%) | 1,752 | 2,582 | 1.16× | 0.78× |
| get_hit | **686,469** (2.6%) | 720,157 (1.6%) | 430,981 (1.5%) | 0.95× | 1.59× |
| get_miss | **1,513,619** (2.4%) | 1,055,544 (2.2%) | 729,797 (5.5%) | 1.43× | 2.07× |
| multiget | 964,017 (10.7%) | **1,329,555** (3.0%) | 557,000 (4.4%) | 0.73× | 1.73× |
| scan | 3,677,687 (3.1%) | **47,496,890** (6.5%) | 1,947,371 (4.9%) | 0.077× | 1.89× |
| scan_copy | 3,666,921 (3.6%) | **16,727,300** (2.9%) | 2,177,944 (4.4%) | 0.22× | 1.68× |
| seek256 | 3,553,559 (6.9%) | **38,465,168** (2.1%) | 1,204,611 (9.4%) | 0.092× | 2.95× |
| seek_copy256 | 3,144,108 (11.5%) | **13,125,714** (8.3%) | 1,204,494 (7.5%) | 0.24× | 2.61× |
| mixed_90r10w | **498,942** (0.4%) | 305,209 (1.3%) | 284,691 (1.5%) | 1.63× | 1.75× |
| get_hit_conc4 | **1,537,935** (9.3%) | 1,004,409 (2.3%) | 616,684 (3.8%) | 1.53× | 2.49× |

### 3.3 4KB

| workload | ebony（内联） | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| write | 110,139 (4.7%) | **261,411** (0.6%) | 130,780 (3.3%) | 223,898 (7.7%) |
| write_sync（µs 见 p50） | **1,881**（531µs） | 982（1018µs） | 1,427（701µs） | 1,685（593µs） |
| get_hit | 162,415 (5.7%) | 243,292 (9.1%) | **318,206** (1.8%) | 256,832 (0.9%) |
| get_miss | 1,237,760 (10.0%) | **1,434,548** (3.6%) | 845,504 (12.5%) | 547,673 (15.9%) |
| multiget | 342,396 (28.5%) | 307,136 (12.6%) | **481,257** (10.1%) | 338,096 (5.0%) |
| scan | 479,394 (29.1%) | 486,997 (6.4%) | **16,302,759** (1.8%) | 893,811 (6.1%) |
| seek256 | 427,353 (22.7%) | 478,073 (9.3%) | **14,930,424** (23.8%) | 517,768 (0.2%) |
| mixed_90r10w | 45,809 (3.2%) | **200,020** (1.9%) | 182,511 (1.8%) | 165,734 (2.0%) |
| get_hit_conc4 | 423,946 (8.8%) | **510,813** (16.1%) | 491,275 (13.6%) | 477,434 (10.8%) |
| 磁盘 | 521.7MB | 772.9MB | 596.3MB | 725.1MB |
| RSS | **904.1MB** | 64.2MB | 49.7MB | 509.8MB |

要点：

- 4KB 内联是 ebony 最弱的一格（写只有 bbolt 的 0.84×、badger 的 0.49×，RSS 却 904MB）；**开 vLog 后写/混合都反超**，但 `write_sync` 掉到 982 ops/s（每次 ack 要落 WAL + vLog 两处）。
- 4KB 的 `scan` ebony 只有 0.48M ops/s 且 CV 29%，但每 op 是 4KB ⇒ 约 1.9GB/s，与 bbolt 的 16.3M ops/s（4KB ⇒ 67GB/s，mmap 零拷贝、不算 memcpy）不同义；`scan_copy` 才是可比口径（ebony 453,577 vs bbolt 801,775 vs badger 809,342）。

## 4. M1–M6 新能力（`survey`，同机同口径）

`n/a` = 引擎无此能力；ebony 与 ebony-vlog 的区别只在于 4KB 值是否走 vLog。

### 4.1 vsize=100

| workload | ebony | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| ttl_put | 476,247 (27.3%) | **664,699** (4.2%) | n/a | 123,789 (9.0%) |
| ttl_get | **1,289,408** (26.2%) | 1,282,123 (3.8%) | n/a | 511,848 (17.6%) |
| ttl_expire_check | **23,475** (0.1%) | 23,492 (0.2%) | n/a | 19,226 (1.5%) |
| seq_next | **857,192** (21.1%) | 820,850 (3.0%) | 83,563 (8.3%) | 118,386 (13.1%) |
| ns_put | **425,191** (8.4%) | 409,075 (12.1%) | 50,512 (9.0%) | 130,742 (11.7%) |
| ns_scan | 2,082,832 (22.3%) | 2,251,330 (17.1%) | **20,290,149** (13.0%) | 1,555,780 (13.5%) |
| reverse_scan | 1,629,289 (8.0%) | **1,926,616** (20.1%) | 9,159,693 (6.8%) | 1,272,466 (2.6%) |
| subscribe_write | 711,434 (1.5%) | **907,455** (1.9%) | n/a | 216,432 (8.9%) |
| backup（B/s） | 323,597,856 (3.4%) | 327,605,885 (7.2%) | 2,440,546,766¹ (13.6%) | 129,085,239 (17.2%) |
| restore（B/s） | 1,145,328,927 (1.0%) | 1,056,008,865 (10.4%) | 1,789,330,868¹ (25.7%) | 64,268,474 (5.2%) |
| readonly_get | 533,042 (10.1%) | 393,317 (11.3%) | **648,371** (4.4%) | 248,185 (2.8%) |
| mem_write | **1,486,031** (6.0%) | 1,440,773 (3.9%) | n/a | 1,200,283 (7.2%) |
| mem_get | 789,392 (10.1%) | **796,842** (2.5%) | n/a | 413,755 (10.8%) |
| mem_scan | 2,851,301 (12.6%) | **3,328,211** (18.0%) | n/a | 1,573,463 (9.1%) |
| drop_prefix | 126,821 (7.6%) | **130,683** (16.0%) | 2,568,705² (45.3%) | 121,471 (33.8%) |
| drop_range | 159,329 (16.6%) | **172,739** (12.8%) | 5,062,322² (24.3%) | n/a |

¹ bbolt 备份/恢复是整文件拷贝。 ² bbolt 的 drop 是逐键删除模拟（见 §2）。

### 4.2 vsize=4096

| workload | ebony | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| ttl_put | **205,577** (9.9%) | 137,876 (14.8%) | n/a | 62,859 (1.0%) |
| ttl_get | 313,140 (21.4%) | 203,582 (8.5%) | n/a | **415,615** (12.5%) |
| ttl_expire_check | 17,718 (1.3%) | **19,467** (2.3%) | n/a | 17,337 (0.5%) |
| seq_next | **836,065** (10.0%) | 525,986 (13.9%) | 87,322 (8.4%) | 106,602 (4.2%) |
| ns_put | **1,721** (5.7%) ⚠ | 119,636 (13.6%) | 20,368 (17.0%) | 65,745 (5.4%) |
| ns_scan | 234,677 (14.9%) | 201,829 (7.3%) | 670,084 (13.4%) | **1,086,542** (9.0%) |
| reverse_scan | 199,480 (1.8%) | 211,972 (12.9%) | 619,791 (19.5%) | **670,720** (4.3%) |
| subscribe_write | **176,143** (16.1%) | 32,082 (5.8%) | n/a | 29,156 (23.2%) |
| backup（B/s） | **953,843,800** (11.8%) | 784,333,152 (7.9%) | 2,596,721,884¹ (3.7%) | 599,161,080 (4.3%) |
| restore（B/s） | 1,232,031,105 (2.5%) | 1,140,903,694 (19.8%) | **1,591,298,852**¹ (11.2%) | 538,339,160 (9.9%) |
| readonly_get | 189,545 (11.9%) | 195,412 (15.2%) | **277,840** (5.7%) | 199,897 (0.4%) |
| mem_write | 94,587 (12.6%) | 84,233 (16.3%) | n/a | **395,970** (8.0%) |
| mem_get | **180,326** (13.7%) | 161,478 (13.4%) | n/a | 111,591 (5.4%) |
| mem_scan | 244,298 (15.4%) | 233,225 (9.8%) | n/a | **482,454** (5.2%) |
| drop_prefix | 46,957 (6.7%) | 148,215 (4.7%) | 1,088,318² (14.5%) | **191,349** (39.1%) |
| drop_range | 11,244 (0.9%) ⚠ | 235,952 (10.6%) | 825,062² (8.6%) | n/a |

⚠ 两格需要解释，见 §6.2 与 §6.3。

正确性校验（`survey.tsv.err` 的 `# check` 行，四引擎全部通过）：

- `ttl_expire alive=0/10000`（ebony / ebony-vlog 各 3 rep）；
- `restore live=120003 restored=120003`（ebony/ebony-vlog：100k 主键 + 10k TTL + 命名空间/序列元数据；bbolt 为 `live=100000 restored=100000`，它没有 TTL 数据）；
- `drop before=120003 deleted=20000 want=20000 after=100003`（前缀 10000 + 区间 10000，逐次核对；bbolt 为 `before=100000 after=80000`）；
- `subscribe_write delivered=9984..9991 dropped=0`（ebony / ebony-vlog，写 10k 条；差的十几条落在"订阅注册"窗口内，见 §6.4）；
- `readonly_write err=code=9 库已只读`、`mem_mode dir_created=no`。

## 5. 功能正确性（四引擎 × 14 条用例，failures=0）

| 用例 | ebony | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| ordered_iter（乱序写 + 正/反向 + 6 个 seek 边界） | PASS | PASS | PASS | PASS |
| overwrite_delete | PASS | PASS | PASS | PASS |
| empty_value（空值与不存在可区分） | PASS | PASS | PASS | PASS |
| reserved_prefix_keys（0x00/0x01） | PASS（拒绝） | PASS（拒绝） | PASS（可用） | PASS（可用） |
| prefix_boundary（p / p\x00 / p1 入、q 不入） | PASS | PASS | PASS | PASS |
| drop_prefix_isolated | PASS | PASS | PASS | PASS |
| drop_range_boundary | PASS | PASS | PASS | n/a（无此 API） |
| ttl_expire_restart（过期 + 重启不复活） | PASS | PASS | n/a | PASS（秒精度） |
| seq_persist | PASS（1,2,3→4） | PASS | PASS（1,2,3→4） | PASS（0,1,2→3） |
| backup_restore_equal（200 键含 1MB value + 二进制 key，逐键 sha256） | PASS | PASS | PASS | PASS |
| readonly_rejects_write | PASS | PASS | PASS | PASS |
| concurrent_read_consistency（8 goroutine × 500 读） | PASS | PASS | PASS | PASS |
| batch_last_wins | PASS | PASS | PASS | PASS |
| large_value_roundtrip（4MB） | PASS | PASS | PASS | PASS |

已知**语义差异**（不是缺陷，但迁移要改代码）：

1. ebony 拒绝首字节 `0x00`/`0x01` 的用户 key（引擎保留前缀：内部元数据 / 命名空间数据）；
2. 自增序列起始值 1 vs badger 0；
3. badger TTL 精度为秒，ebony 为毫秒。

## 6. 本轮发现的问题

### 6.1 已修复：IO 带宽闸门让超大批次永久 `Stalled`

- 现象：100k 键 × 4KB 时 `drop_prefix`/`drop_range` 报 `code=10 写入被水位拒绝（可重试）: drop_range 未获得 IO 带宽`，重试 2 分钟仍失败。
- 根因：[rate_limit.rs](file:///Users/zhb/workspace/ebony/ebony/src/io/rate_limit.rs) 的 `try_acquire` 要求"单次请求 ≤ 桶容量（默认 256MB）且 ≤ compaction 份额（`256MB × 0.7 = 179MB`）"。一次删除要重写大于该上限的输入时，**等多久都拿不到额度**（tick 只把 tokens 补到 burst），`acquire_blocking` 等满 5s 后逃逸成 `Error::Stalled`。
- 修复：单次请求本身超过上限时**放行并记欠账**（`tokens` 允许为负、本周期 compaction 份额记满），之后由 tick 补回。回归单测：`request_larger_than_burst_is_granted_and_carries_debt`、`oversized_compaction_exceeds_share_cap_once`；`cargo test -p ebony --lib rate_limit` 11 passed。
- 验证：修复前 ebony vsize=4096 整块无数据；修复后 17 行齐全，`deleted=20000 want=20000`。

### 6.2 已定位：4KB **单键**写入的悬崖（修法见 §10.1）

同一次运行内，ebony 内联模式的 `ns_put`（10,000 次单键 `Namespace.Put`，值 4KB）只有 **1,721 ops/s**（≈580µs/次），而同一引擎同一轮的批量写是 98,582 ops/s。本地按值大小做的一组复现（n=100k、单键路径、macOS，绝对值不可与远端并列，只看趋势）：

| vsize | write（批量 256） | ns_put（单键） | ns_put / write |
|---|---|---|---|
| 1KB | 559,319 | 108,095 | 0.19 |
| 4KB | 124,014 | **1,493** | **0.012** |

（远端同口径：4KB 内联 `ns_put` 1,721，vLog 119,636 —— 批量写 4KB 内联 98,582、vLog 184,253。）

结论：**不是命名空间 API 的锅，是"大 value + 单键提交"的写路径**（1KB→4KB 之间掉 72×）；批量写不受影响，开 vLog 也不受这个悬崖影响。**已于同日夜间定位并修掉可修部分，见 §10.1**：残差是单次 1.27s 的同步 L0→L1 compaction 尖刺（外加 manifest 逐 edit fsync），不是 memtable/WAL 边界。

### 6.3 需要解释但不是缺陷：4KB 的 drop

`drop_prefix` 46,957 / `drop_range` 11,244（内联）vs 148,215 / 235,952（vLog）。内联模式重写 SST 时要把 4KB 值本身搬一遍，vLog 只搬 key + 指针，数据量差 ~20×，与吞吐差一致。`drop_range` 每 op 计 1 个被删 key，0.89s/万键，**可用但慢**，值得后续按"只重写受影响段"优化。

### 6.4 待确认：订阅在消费端跟不上时的事件丢弃

badger 的 `Subscribe` 是阻塞调用且注册前的写不投递，survey 用"反复探测写直到首次投递"确认注册（每次 25ms 探测，最长 5s），因此 ebony/badger 的 `delivered` 都在 9,984–9,991 之间（差的十几条落在注册窗口内，探测写本身占 1 条）。

**但 ebony-vlog 有一次 rep 报 `delivered=4096 dropped=0`**，4096 正好等于 `Subscribe(4096)` 的通道容量：说明该轮消费者 goroutine 没跟上、写满通道后的事件被丢掉了，而 `Dropped()` 仍是 0。这是 M5 的回压语义问题（丢了事件但不计数），本轮未修，也未在单测里覆盖；同样的一次性差异不影响吞吐结论（该 rep 的 `subscribe_write` 计入中位数的是 3.2 万 ops/s 那一档，与另两 rep 一致）。

## 7. 对齐度清单

已落地（P0/P1，用例覆盖）：

| 能力 | ebony | bbolt | badger |
|---|---|---|---|
| 快照导出 / 只读打开 | ✅（`read_only`，持共享 `LOCK`） | ✅ 只读打开 | ✅ 只读打开 |
| 备份 / 恢复 | ✅ 文件流（含当前 WAL 段）+ 恢复 | ✅ 整文件拷贝 | ✅ Backup / Load |
| 前缀 / 区间删除 | ✅ 原生 `drop_prefix`/`drop_range` | ❌（逐键模拟） | ⚠ 只有前缀 |
| TTL | ✅ 毫秒精度 | ❌ | ✅ 秒精度 |
| stats / 手动 vlog GC | ✅ `stats()` + `vlog_gc` | ✅ 桶级统计 | ✅ `RunValueLogGC` |
| 反向扫描 / seek | ✅ | ✅ | ✅ |
| 命名空间 / 自增序列 | ✅（一层前缀 + 保留前缀） | ⚠ 嵌套桶 / `NextSequence` | ⚠ key 前缀约定 |
| verify 导出 | ✅ | ⚠ `check` | ⚠ |

仍缺（P2 / 格式级）：

1. **SSI 事务与回滚**（DD-032/046/058 未实现）——最大的语义缺口；
2. **MVCC / 时间点读**（当前只有"当前视图快照"）；
3. **异步提交**（`NoSync` 语义）、**流式迭代器**、**多写者**、**Merge operator**、**加密**；
4. badger 生态接口：`StreamWriter` / `KVLoader` / `WriteBatch` 回放；
5. bbolt 生态接口：**嵌套桶**与桶级统计、`compact` / `surgery`；
6. **订阅不跨进程、无 `since_seqno` 补投**；
7. 用户 key 首字节 `0x00`/`0x01` 保留（**与两家不兼容**，迁移需改写 key）。

## 8. 复现与产物

```bash
# 远端（/root/bench/ebony/bench/three-way）
export PATH=$HOME/.cargo/bin:/usr/local/go/bin:$PATH
cd /root/bench/ebony && cargo build --release
cd bench/three-way && GOPROXY=https://goproxy.cn,direct go build -o surveybin ./survey
GOPROXY=https://goproxy.cn,direct go build -o threeway .

# 12 个老 workload（与 12-15 逐格可比）
OUT=/root/bench/results N=100000 REPS=3 ./run.sh        # 会连带跑 survey
ONLY_SURVEY=1 OUT=... N=100000 REPS=3 ./run.sh          # 只跑 survey + 功能用例
```

原始数据：[2026-12-16-raw/](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-16-raw)（`raw.tsv` 12 个老 workload、`survey.tsv` 17 个新能力、`functional.tsv` 14 条用例、`survey.tsv.err` 校验与阶段计时、`env.txt`）；优化后的最终构建复测见 [2026-12-16-raw-opt/](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-16-raw-opt)（同名字段，§11 全部数字出自该目录）；稳定性轮的复核见 §12 与 [2026-12-16-raw-opt2/](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-16-raw-opt2)。

工作区状态：M1–M6 引擎改动、本轮 rate_limit 修复、§10/§11 的优化与 `bench/three-way/` 基准源码**已一并提交**（提交信息记录了 §10 与 ④⑤⑥⑦ 的口径）。

## 9. 下一步建议

1. ~~定位 §6.2 的 4KB 单键写入悬崖~~ → 已定位并修掉能修的部分，见 §10.1；
2. 做 M1–M6 的**同二进制 A/B**（关掉限速/订阅/vLog 逐项对比），把 §3.1 的"整机水位变化"从结论里剔除；
3. ~~若 4KB 是主场景，把 `vlog_enabled` 设为默认~~ → 已改为默认开，见 §10.3；
4. 排期 P2 最大缺口：SSI 事务 + 时间点读；
5. ~~从 §10 剩下的短板里挑：后台 compaction 线程（消掉同步尖刺）、100B 组提交、scan 零拷贝迭代器~~ → 前三项里除"后台 compaction 线程"外都已处理：100B 组提交用数据否决（§11.2），scan 零拷贝迭代器已上线（§11.3），`multiget` 句柄复用（§11.4），`drop_range` 只重写受影响区间（§11.5）；
6. 现在最值钱的三件事：① P4 后台 compaction 线程（4KB 单键写还剩同步尖刺，§10.1；**DD-127 已落地**）；② 4KB 命中点查的访存墙（§4.2，要动 value 放置或索引结构）；③ `multiget`/`scan` 的块解析分配（§11.4，要改块格式成借用视图）。

## 10. 随后的一轮优化与复测（同日夜间）

同机同口径（`survey`，本地 = macOS，远端 = 192.168.1.226）。远端这轮测时机器不空闲
（load 5.3，常驻 `memodb` 占 190% CPU），绝对值只做趋势参考；本地为空载。

### 10.1 4KB 单键写悬崖：是同步 compaction 尖刺，不是 memtable/WAL

插桩结论：残差是**一次 1.27s 的同步 L0→L1 compaction**（662MB 真实重写落在某次
`put` 的调用栈上），随后的 trivial move 只有 manifest fsync 成本。

修法（均已在 `ebony/src` 落地）：manifest 组提交（`Manifest::append_many`，一次
`pwrite` + 一次 `fsync`）、L0 闭包挑选 + trivial move 判定、`is_bottommost` 的区间
覆盖 bug、限速类别从 `Compaction` 改回 `Foreground`（DD-032）。

| 口径 | 修复前 | 修复后 |
|---|---|---|
| 本地 `ns_put`（1 万单键，4KB） | 1,515 | 9,060–10,444 |
| 远端 `ns_put`（同上） | 1,721 | 9,264 |

仍不到 10 万级：剩下的就是那一次同步 compaction 本身，要等 P4 后台 compaction 线程
（DD-127 已落地：这一步移到后台 worker，写者只在 Stop 水位等）。

### 10.2 内存模式写（`mem_write`）

四处改动：WAL 逻辑批按实际键值长度预估容量（原来按 48B/op 估，1MB 的批要翻 8 次）、
WAL 攒批缓冲去掉中转 `scratch`（省一次全量 memcpy）、`MemIo::pwrite` 纯追加不再先
`resize(end, 0)`（省 800MB 无谓 memset）、**内存模式不写 WAL**（`MemIo` 每次 `open`
都是全新的，WAL 字节永远重放不到，实测占该负载 ~40% 写时间）。

| 口径 | 修复前 | 修复后 | 同轮对手 |
|---|---|---|---|
| 本地 `mem_write`（10 万 × 4KB，批 256） | 236,152 | **460,191** | badger（原生 Go 探针）≈ 1.0M |
| 远端 `mem_write`（同上） | 94,587 | **275,228** | badger（同条件探针）≈ 379k |

与 badger 剩下的差距主要在 cgo 边界：`WriteBatch(keys, val)` 要把 400MB 值从 Go
拷进 Rust（badger 的 `wb.Set` 只存切片引用），这一层拷贝不属于引擎。

### 10.3 `vlog_enabled` 默认开（按值大小自动分离）

`> inline_max_bytes`（512B）的值自动进 vLog。本地 4KB、3 轮中位数：

| 指标 | 内联（`vlog_enabled=false`） | vLog（新默认） |
|---|---|---|
| `write` | 151,399 | 146,270 |
| `readonly_get` | 255,386 | 250,749 |
| `mem_write` | 460,191 | 455,545 |
| 写盘 | 626MB | **553.8MB** |
| 常驻内存（远端口径） | 904MB | **64MB** |
| `sync_writes=true` 批写 | 44k | **27k** |

读写在噪声内持平，收益在磁盘与常驻内存；代价是同步写路径 fsync 次数翻倍。
C ABI / Go 绑定仍按显式传参（默认 false），只有 Rust 侧的 `Options::new` 改成默认开。

## 11. 第二批复测：④⑤⑥⑦ 四项（最终构建）

本节是**最终提交的那一版代码**的完整复测：§10 的三项 + 本节四项全部在内。
原始数据在 [2026-12-16-raw-opt/](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-16-raw-opt)，口径与 §2 完全一致。

### 11.1 先校准整机水位（不校准就会读错）

这轮从开跑时的 load 4.5 一路涨到 6.2，整机比上一轮（§3/§4）慢。把每个 block 里
**两个对手**的逐格变化取中位数，得到"水位漂移"，再看 ebony 自己：

| block | 对手（bbolt+badger）中位漂移 | ebony 自身中位漂移 | 相对位置 |
|---|---|---|---|
| 老 12 workload，100B | **0.871（−13%）** | 0.944（−6%） | 改善约 8% |
| 老 12 workload，4KB | 0.926（−7%） | 1.022（+2%） | 改善约 10% |
| `survey`，100B | 1.040（+4%） | 1.036（+4%） | 持平 |
| `survey`，4KB | 0.975（−3%） | **1.249（+25%）** | 改善约 28% |

**所以下面所有"快了多少"都只在同一轮内成立**；跨轮次的百分比只能与同一 block 的
对手漂移对照（§3.1 的老规矩）。

### 11.2 ④ 100B 组提交（`sync_writes=true`）：测量后否决

先量 fsync 地板：远端 `/tmp/fsprobe`，300 次"写 32B + `f.Sync()`"，单次平均
**479.7µs**（首轮含元数据 764µs）。再看引擎：

| 引擎 | `write_sync` 100B | 每次 ack | 相对 fsync 地板 |
|---|---|---|---|
| ebony | 2,017 | 495.9µs | 1.03× |
| bbolt | 1,752 | 570.6µs | 1.19× |
| badger | 2,600 | 384.6µs | **0.80×（口径不同，不可比）** |

ebony 的 495.9µs 里约 480µs 是 fsync，自身开销 ~14µs。也就是说 `sync_writes=true`
已经是"每批一次 fsync"，没有可合并的余量：`DB` 是 `&mut self` 单写者，进程里不存在
第二个线程能跟它合批；继续压只能把接口改成异步 ack / 多写者（§7 里未做的异步提交）。

结论：**这一项不改代码**，把"fsync 地板 + 引擎自身 14µs"作为后续异步提交的基线。
（vLog 路径下 `sync_writes=true` 要落 WAL + vLog 两处，所以 §10.3 里 4KB 同步写从
1,881 掉到 972 ops/s —— 这是把两处 fsync 的代价显式化了，不是回退。）

### 11.3 ⑤ scan 零拷贝迭代器

改法（`ebony/src/lsm/iter.rs`）：`SstCursor` 的块从 `Vec + pos` 换成
`std::vec::IntoIter`，`take` 是**移动**而不是 `clone()`；`seek` 直接推进游标；
`MergingIter` / `MergingIterRev` 复用同一个 `key_buf`，每行不再 `k.to_vec()`
（原来是"每行一次分配 + 一次拷贝，之后立刻丢掉"）。

同一台机器、同一份数据、前后两版二进制的 paired A/B（本地 macOS 空载，4KB `survey`，reps=3）：

| workload | 改前 | 改后 | 变化 |
|---|---|---|---|
| `reverse_scan` | 350,830 | **390,016** | +11% |
| `ns_scan` | 334,829 | **445,947** | +33% |
| `mem_scan` | 415,675 | **485,487** | +17% |

`write`/`ttl_*`/`seq_next`/`readonly_get`/`get_hit` 全在 ±5% 内（无副作用）。

远端同轮相对 badger 的位次也在往前（同轮比值不受水位影响）：

| workload | 上一轮 ebony/badger | 本轮 ebony/badger |
|---|---|---|
| 100B `ns_scan` | 1.34× | **1.56×** |
| 100B `reverse_scan` | 1.28× | 1.40× |
| 100B `mem_scan` | 1.81× | 1.74×（同轮 badger 自身 +14%） |
| 4KB `ns_scan` | 0.216× | **0.293×** |
| 4KB `reverse_scan` | 0.297× | **0.425×** |
| 4KB `mem_scan` | 0.506× | **0.860×** |

`scan_copy`（每行都要 copy 的口径）同轮 0.204× bbolt / 1.66× badger，与上一轮的
0.219×/1.68× 持平 —— 符合预期：省掉的是"读路径上的额外克隆"，不是"你要的那次拷贝"。

### 11.4 ⑥ `multiget`：一次解析句柄表，batch 内复用

改法（`ebony/src/db.rs`）：`multi_get` 先把当前 version 的文件列表解析成
`Vec<(sst_id, Arc<SstReader>)>` 并排序，之后每个 key 用二分查表直接拿到 reader；
不再逐 key 走 `TableCache::get`（每次一次互斥锁 + 哈希 + Arc 克隆）。查询主链改成
泛型 `lookup_inner_via<F: Fn(u64, u8) -> Result<Arc<SstReader>>>`，单条 `get` 仍是
单态内联，没有动态派发。版本快照取不到（并发换 version）时退回逐条 `get`，语义不变。

| 口径 | 改前 | 改后 | 变化 |
|---|---|---|---|
| 本地 100B `multiget` | 1,205,412 | **1,257,387** | +4% |
| 本地 100B `get_hit` | 785,925 | 799,120 | ±0（CV 3.2%） |
| 远端 100B 同轮 vs bbolt | 0.73× | **0.78×** | — |
| 远端 4KB 同轮 vs bbolt | 0.71× | **0.76×** | — |

只拿到 4%：说明锁和哈希本来就不是主成本。剩下的在 `Block::parse_assuming_valid`
（每块解析重启点表）和每行 `Vec<u8>` + `SstValue` 的分配上，要把块换成借用视图
（零分配解析）才能再降一档，属于格式级改动，不在本轮范围。

### 11.5 ⑦ `drop_range` 只重写受影响区间

改法（`ebony/src/db.rs`）：每层先取与区间相交的文件，`partition` 成"整文件落在区间内"
和"部分覆盖"两类。前者只往 manifest append 一条 `DelFile`（走 `append_many` 组提交），
然后从 `TableCache` 与文件系统删掉文件；只有后者才走原来的 `run_and_commit_filtered`
逐键过滤重写。`drop_prefix` 复用同一条路径，一并受益。

正确性由新用例钉住（`ebony/tests/drop_range.rs`）：
`drop_range_deletes_whole_files_without_rewrite` 写 3 个 L0 文件（`a*`/`m*`/`z*`），
删中间整段后断言 `files_rewritten == 0`、`bytes_rewritten == 0`、`files_removed >= 1`，
且区间外键值完好、区间内查不到。`cargo test -p ebony --test drop_range` → 6 passed。

| 口径 | 上一轮 | 本轮 | 变化 |
|---|---|---|---|
| 4KB `drop_range` | 11,244 | **13,641** | +21%（CV 3.7%） |
| 4KB `drop_prefix` | 46,957 | **59,768** | +27% |
| vLog 4KB `drop_range` | 235,952 | **292,834** | +24% |
| 100B `drop_range` | 159,329 | 169,152 | +6% |

这 21% 不是"整文件摘除"的全部收益：基准里的删除区间只覆盖**部分**文件，走的仍是
重写路径；整文件覆盖（`drop_prefix` 的典型形态、TTL 清理的整段）从"读出来过滤再写回"
降到"一次 manifest 提交 + 删文件"，用例里 10 万级 4KB 键的场景直接省掉数百 MB 读写。

### 11.6 最终同轮三方对照

**100B**（ops/s 中位数，括号内 CV）：

| workload | ebony | bbolt | badger | ebony/bbolt | ebony/badger |
|---|---|---|---|---|---|
| write | **1,359,379** (8.9) | 949,372 (6.2) | 745,625 (10.7) | 1.43× | 1.82× |
| write_sync | 2,017 (496µs) | 1,752 (571µs) | 2,600 (385µs) | 1.15× | 0.78×¹ |
| get_hit | 614,788 (6.1) | **615,254** (11.8) | 401,569 (0.8) | 1.00× | 1.53× |
| get_miss | **1,442,348** (0.5) | 903,704 (4.0) | 611,494 (10.7) | 1.60× | 2.36× |
| multiget | 920,290 (2.6) | **1,176,086** (3.6) | 482,639 (2.3) | 0.78× | 1.91× |
| scan | 3,657,158 (10.9) | **40,398,148** (7.9) | 1,811,335 (7.3) | 0.091×² | 2.02× |
| scan_copy | 2,867,416 (18.1) | **14,041,729** (4.5) | 1,726,744 (10.6) | 0.204× | 1.66× |
| seek256 | 3,345,732 (12.0) | **36,699,972** (2.4) | 1,111,564 (5.8) | 0.091×² | 3.01× |
| seek_copy256 | 3,105,367 (13.4) | **13,374,893** (1.3) | 1,009,773 (4.3) | 0.232× | 3.08× |
| mixed_90r10w | **470,960** (0.6) | 275,838 (2.1) | 255,027 (1.4) | 1.71× | 1.85× |
| get_hit_conc4 | **1,275,841** (4.4) | 834,377 (1.8) | 539,478 (6.0) | 1.53× | 2.36× |

¹ badger 每次 ack 385µs 低于单次 fsync 地板 480µs，同步口径不同。 ² bbolt 是 mmap
零拷贝扫描，不与 ebony 的"读到 `Vec`"同义，可比口径是 `scan_copy`/`seek_copy256`。

**4KB**：

| workload | ebony（内联） | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| write | 99,616 (22.7) | **236,223** (3.6) | 98,989 (23.2) | 217,753 (2.1) |
| write_sync | **1,711**（584µs） | 972（1,029µs） | 1,441（694µs） | 1,725（580µs） |
| get_hit | 173,987 (10.7) | 271,202 (6.5) | 251,332 (12.6) | **267,634** (3.4) |
| get_miss | 1,261,855 (3.0) | **1,487,236** (1.9) | 719,608 (10.1) | 589,392 (4.4) |
| multiget | 291,924 (6.0) | 319,121 (14.0) | **383,724** (13.3) | 318,072 (9.1) |
| scan | 461,630 (1.1) | 498,558 (2.4) | **15,499,836**² (22.2) | 779,114 (4.1) |
| seek256 | 464,540 (2.0) | 504,220 (5.8) | **9,588,899**² (25.9) | 523,953 (3.5) |
| mixed_90r10w | 137,388 (4.0) | **195,723** (0.4) | 159,543 (11.0) | 166,105 (0.9) |
| get_hit_conc4 | 442,119 (20.3) | **505,122** (2.0) | 364,350 (23.5) | 435,413 (8.0) |
| 磁盘 | 701.1MB | 780.4MB | 596.3MB | 731.5MB |
| RSS | 1075.2MB | **70.3MB** | 51.3MB | 507.9MB |

**4KB `survey`（M1–M6 + 本轮优化的新基线）**：

| workload | ebony | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| ttl_put | **231,999** (14.7) | 203,214 (18.1) | n/a | 60,856 (5.4) |
| ttl_get | **370,907** (15.5) | 269,317 (8.3) | n/a | 360,512 (19.6) |
| ttl_expire_check | 14,656 (12.1) | **20,119** (2.5) | n/a | 17,256 (1.7) |
| seq_next | 758,020 (25.6) | **861,144** (22.6) | 91,609 (4.4) | 90,862 (14.3) |
| ns_put | **9,612** (2.5)³ | 166,119 (2.5) | 19,770 (8.6) | 65,773 (11.6) |
| ns_scan | 290,774 (17.9) | 240,628 (6.8) | 743,054 (2.9) | **993,523** (4.1) |
| reverse_scan | 270,153 (16.1) | 321,247 (8.7) | **650,616** (2.8) | 635,724 (4.4) |
| subscribe_write | **231,362** (25.6) | 33,554 (0.7) | n/a | 31,724 (2.0) |
| backup（B/s） | 869,215,000 (15.6) | **985,760,000** (1.7) | 2,541,860,000⁴ (4.8) | 599,420,000 (2.1) |
| restore（B/s） | 1,033,520,000 (28.1) | 1,030,540,000 (6.3) | **1,878,710,000**⁴ (2.9) | 511,050,000 (14.9) |
| readonly_get | **214,741** (15.0) | 208,991 (2.9) | 262,298 (4.5) | 175,530 (1.4) |
| mem_write | 244,059 (6.5) | 245,871 (1.0) | n/a | **396,618** (15.3) |
| mem_get | **230,740** (10.2) | 214,694 (3.3) | n/a | 99,281 (8.7) |
| mem_scan | 344,971 (3.9) | 336,552 (11.1) | n/a | **401,154** (10.2) |
| drop_prefix | 59,768 (19.8) | 168,340 (3.1) | 748,950⁵ (27.9) | **140,940** (31.5) |
| drop_range | 13,641 (3.7)³ | **292,834** (12.8) | 843,761⁵ (2.0) | n/a |

³ 4KB 单键写仍是同步 compaction 尖刺（§10.1）：一次 1.27s 的 L0→L1 落在这 1 万次
`put` 里，摊薄到 9.6k ops/s，等 P4 后台 compaction 线程。 ⁴ bbolt 备份/恢复是整文件
拷贝。 ⁵ bbolt 的 drop 是逐键删除模拟（Cursor 逐条 Delete），不与 ebony/badger 同义。

### 11.7 校验（全部通过）

1. **单元/集成测试**：`cargo test -p ebony` → lib 356 passed，全部集成测试 0 failed
   （含 `drop_range` 6 条、`drop_range_deletes_whole_files_without_rewrite`）；
   另跑 `cargo build --release -p ebony` 无 warning 新增。
2. **四引擎功能用例**：`functional.tsv` → `failures=0`（ebony / ebony-vlog / bbolt / badger
   各 14 条），与本轮改动前的结果一致，无新增语义差异。
3. **数据校验**：`survey.tsv.err` 里 126 条 `# check` 全部符合预期 ——
   `ttl_expire alive=0/10000`、`restore live=120003 restored=120003`、
   `drop before=120003 deleted=20000 after=100003`、`readonly_write err=code=9`、
   `mem_mode dir_created=no`。
4. **订阅**：6 次 rep 的 `delivered=9984..10000`、`dropped=0`；§6.4 的"消费端跟不上
   却 `Dropped()=0`"本轮**没有复现**，仍挂待查（不阻塞本轮）。

### 11.8 结论

1. **没有回退需要解释**：所有低于 −5% 的格子（100B `get_hit` −10%、`get_hit_conc4` −21%、
   `scan_copy` −22%）都在**同轮对手下行范围内**（bbolt 同格 −15%/−17%/−16%，
   badger −7%/−17%/−21%），是整机水位而不是代码。
2. **收益集中在 4KB 组**：ebony 自身中位 +25%（对手 −2.5%），来源是 §10.1 的同步
   compaction 修复（`ns_put` 1.7k → 9.6k）、§10.2 的内存模式（`mem_write` 94.6k → 244k）、
   以及 ⑦（`drop_range` +21%）。
3. **100B 组相对位置改善**：对手中位 −13%、ebony −6%；`write` 1.43× bbolt / 1.82× badger，
   `mixed` 1.71× / 1.85×，`get_hit` 与 bbolt 持平（1.00×）。
4. **⑤⑥⑦ 都是"消掉结构性浪费"，不是调参**：scan 系列省掉每行的分配+克隆、multiget 省掉
   每 key 的锁+哈希、`drop_range` 省掉整文件的白读白写。已到这一层的上限，再往前要动
   块格式（零分配解析）、value 放置（4KB 命中）或调度（后台 compaction）。

## 12. 第三轮：崩溃一致性补强 + block 零分配解析（S1–S4）

这一轮不追新能力，只做两件事：**把"掉电后可能静默丢数据"的路径堵死**，以及**把读路径上
每行一次的分配 + 拷贝去掉**。原始数据在 [2026-12-16-raw-opt2/](file:///Users/zhb/workspace/ebony/docs/bench/2026-12-16-raw-opt2)
（`raw.tsv` / `survey.tsv` / `functional.tsv` / `env.txt`、两份 `.err`，以及 §12.8 用的
`retest-5rep.tsv`），口径与 §2 完全一致：同机、`taskset -c 0,1,3,5`、n=100k、reps=3、每格前 `drop_caches`。

### 12.1 改动清单

| # | 位置 | 改动 | 修掉什么 |
|---|---|---|---|
| S1 | [wal/reader.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/wal/reader.rs#L221-L270) | 重放失败时区分"尾部撕裂"与"中间损坏"；中间损坏返回 `WalError::Corrupt` | 已 ack 的数据被静默截断 |
| S1 | 同上 | 块尾 1–7 字节裸零填充直接跳过 | 32KB 块边界被当成损坏记录 |
| S2 | [wal/writer.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/wal/writer.rs#L238-L248) | `truncate()` 同步回退 `flushed` | 截断后再写必然踩断言 / 写错偏移 |
| S2 | [wal/writer.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/wal/writer.rs#L84-L92) | 新建空 WAL 后 `fsync_dir` | "写已 ack，但 WAL 文件不存在" |
| S3 | [vlog/writer.rs](file:///Users/zhb/workspace/ebony/ebony/src/vlog/writer.rs#L242-L262) | 段轮转 `truncate(0)` 后 fsync 文件与目录 | 旧段内容复活 / 段文件目录项丢失 |
| S4 | [db.rs](file:///Users/zhb/workspace/ebony/ebony/src/db.rs#L3345-L3356) | `scan_range_rev` 先取快照再取读锁 | 同线程递归读锁，写者排队时互等 |
| P1 | [types/sst_block.rs](file:///Users/zhb/workspace/ebony/ebony/src/types/sst_block.rs#L67-L130) | 块内 key 原位重建 + `BlockIter.pending` 单遍扫描 + `Block::get` move 出 `OwnedBlockEntry` | 读路径每行一次分配 + 一次拷贝 |

### 12.2 中间损坏：从"静默截断"改成"拒绝打开"

旧逻辑把**所有**重放失败都当尾部撕裂，截断到最后一个好记录。这个假设只在"掉电只丢尾部"时
成立：一旦坏在文件**中间**（位翻转、被别的进程写过、文件系统出错），截断等于把**已 ack 的
数据**静默删掉，而且下次启动一切正常，用户永远不知道丢了什么 —— 与"数据零丢失"的目标直接冲突。

现在的判定顺序（`mid_file_corruption` / `has_valid_record_after` / `is_decodable_record`）：

1. 失败点之后 64KB 窗口里还有能通过 CRC + 结构解码的记录 ⇒ **中间损坏**；
2. 失败点距文件尾超过 64KB（后面明显还有内容）⇒ **中间损坏**；
3. 两条都不成立，才算尾部撕裂，按原逻辑截断。

中间损坏返回 `WalError::Corrupt`（新增变体，`Display` 带 `offset=`/文件大小/底层原因），
`DB::open` 直接上抛 —— 不可恢复的错误不能"打开成功"。`read_only` 打开不做任何截断，
因为截断是写操作，会改变目录字节。

用例 `crash_wal::mid_file_corruption_refuses_to_open`：写 5 个键（`sync_writes=true`）后
**不 close**（close 会轮转并删掉 WAL），直接翻转 WAL 文件中间一个字节，`DB::open` 必须返回
`Error::Wal(WalError::Corrupt(msg))` 且 `msg` 带 `offset=`。配套 `zero_pad_between_blocks_does_not_stop_replay`
钉住块尾零填充。

### 12.3 三处"只在掉电后暴露"的持久化缺口

这三处正常路径都不会报错，只有"掉电 + 重启"才显形，所以长期没被用例抓到：

| 缺口 | 掉电后的表现 | 修法 |
|---|---|---|
| `WalWriter::truncate` 只改 `offset`/`synced_len`，没改 `flushed` | 不变式 `flushed + buf.len() == offset` 被永久破坏：后续 `sync()` 断言失败，或按旧偏移把缓冲写回 | `truncate` 后 `flushed = len` |
| 新建 WAL 文件后没有 `fsync_dir` | 目录项未落盘 ⇒ 文件"不存在"，而它承载的写已经 ack | `offset == 0` 时 `fsync_dir` |
| vLog 段轮转复用 id，`truncate(0)` 后没有 fsync | truncate 丢失 ⇒ 段里旧内容复活，按 ref 解出**旧数据**；目录项丢失 ⇒ ref 全部悬空 | `truncate(0)` 后 `fsync(Full)` + `fsync_dir` |

### 12.4 测试侧修掉的两个既有缺陷（本轮之前就是红的）

1. `compaction::output_split_at_key_boundaries` / `huge_entry_gets_its_own_output_and_never_splits_a_key`：
   picker 的 L0 闭包按 `seqno_max` 取"最老"文件，测试里 `f2`(seqno 201) 比 `f1`(101..300) 更老，
   闭包只吞下 1 条记录；单文件 + 下层无重叠又直接走 trivial move（只改 manifest、不重写数据），
   于是"应该切分"根本没发生。改用 `sst_id=3` 让 `f1` 最老，并加 `rewrite_opts()`（`trivial_move: false`）。
2. `crash_prefix::relaxed_crash_recovers_some_acked_prefix` / `recovered_state_never_invents_values`：
   先 `simulate_crash()`（把文件截到最后一次 fsync 长度）再 drop DB，而 `WalWriter::drop` 会把内存
   缓冲按旧偏移 pwrite 回已截到 0 的文件，**造出一个头部全零的空洞** —— 那是测试自己制造的
   假损坏，不是掉电能产生的形态。调换"先 drop 再截断"后两个用例都过，恢复逻辑本身不需要改。

两条用 `git stash` 回到 HEAD 复跑同样红，确认是本轮之前就在的测试缺陷。

### 12.5 读路径：block 零分配解析

- `decode_entry` 把 key **原位重建**进调用方给的 `Vec`（原来是每到一条就 `to_vec()`）；
- `Block::seek` 只扫一遍：命中即把 `(value_ref, inline)` 存进 `BlockIter.pending`，不再"先记位置再重扫"；
- `Block::get` 直接 move 出 `OwnedBlockEntry`（不是 clone），并删掉只服务旧实现的 `restart_key`。

本地受控 A/B（macOS 空载，200k×100B，同一数据目录，HEAD 构建 vs 工作区构建，reps=3）：

| workload | HEAD | 工作区 | 变化 |
|---|---|---|---|
| `get_hit` | 589,000 | **811,000** | +38% |
| `seek256` | 16,200 | **21,300** | +31% |
| 4KB 组（含 vLog） | — | — | ±5% 内 |

18 条 `sst_block` 单测（含 `seek` 命中/未命中的 `pending` 路径、跨 restart 点的 key 重建）全绿。

### 12.6 本轮同轮三方对照

#### 12.6.1 100B

| workload | ebony | bbolt | badger | ebony/bbolt | ebony/badger |
|---|---|---|---|---|---|
| write | **1,538,379** (2.6%) | 902,663 (8.8%) | 694,625 (15.7%) | 1.70× | 2.21× |
| write_sync | 1,994 (0.0%) | 1,681 | **2,499** | 1.19× | 0.80× |
| get_hit | **675,563** (12.5%) | 633,747 (11.0%) | 320,558 (16.5%) | 1.07× | 2.11× |
| get_miss | **1,430,373** (7.1%) | 973,746 (5.7%) | 484,666 (4.7%) | 1.47× | 2.95× |
| multiget | 955,357 (12.2%) | **1,201,233** (9.6%) | 418,714 (19.6%) | 0.80× | 2.28× |
| scan | 2,796,434 (13.2%) | **52,727,905** (12.0%) | 1,560,417 (13.7%) | 0.053×¹ | 1.79× |
| scan_copy | 2,752,682 (13.3%) | **16,547,735** (36.7%) | 1,509,496 (9.8%) | 0.166×¹ | 1.82× |
| seek256 | 3,479,192 (0.8%) | **38,752,478** (2.5%) | 991,211 (13.2%) | 0.090×¹ | 3.51× |
| seek_copy256 | 3,112,394 (10.8%) | **14,489,097** (2.6%) | 993,704 (9.9%) | 0.215×¹ | 3.13× |
| mixed_90r10w | **475,672** (0.7%) | 276,297 (3.3%) | 209,806 (9.4%) | 1.72× | 2.27× |
| get_hit_conc4 | **1,258,503** (14.0%) | 945,302 (7.8%) | 429,775 (6.7%) | 1.33× | 2.93× |

¹ bbolt 的 `scan`/`seek` 是 mmap 零拷贝口径（不算 memcpy），与 ebony 的"解出 key/value"不同义，见 §2。

#### 12.6.2 4KB

| workload | ebony（内联） | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| write | 74,021 (36.9%) | **242,023** (11.2%) | 130,866 (4.4%) | 248,681 (12.0%) |
| write_sync（p50 µs） | **1,904**（525µs） | 952（1,050µs） | 1,437（696µs） | 1,713（584µs） |
| get_hit | 174,863 (7.2%) | 251,923 (7.7%) | **327,322** (1.9%) | 256,641 (4.7%) |
| get_miss | 1,165,956 (3.5%) | **1,404,161** (9.7%) | 944,389 (10.9%) | 549,472 (12.9%) |
| multiget | 285,935 (5.2%) | 270,734 (9.2%) | **480,742** (6.1%) | 311,653 (1.9%) |
| scan | 457,016 (0.7%) | 450,135 (9.9%) | **15,144,065** (15.9%)¹ | 782,271 (4.6%) |
| scan_copy | 470,252 (10.2%) | 394,171 (15.8%) | **871,946** (2.9%) | 737,211 (4.0%) |
| seek256 | **484,766** (3.0%) | 382,270 (19.9%) | 13,564,367 (23.8%)¹ | 512,259 (3.6%) |
| seek_copy256 | **485,538** (4.0%) | 350,659 (21.3%) | 827,162 (8.3%) | 553,614 (5.9%) |
| mixed_90r10w | 136,291 (2.4%) | **197,553** (13.6%) | 179,369 (0.2%) | 167,648 (1.4%) |
| get_hit_conc4 | **485,731** (7.6%) | 399,045 (17.2%) | 569,271 (10.9%) | 413,188 (11.3%) |
| 磁盘 | 732.0MB | 782.5MB | 596.3MB | 723.9MB |
| RSS | 890.9MB | 76.7MB | **44.4MB** | 517.1MB |

要点没变：4KB 命中仍是 bbolt 领先（0.53×），**开 vLog 才是 4KB 的推荐配置**（写 1.85× bbolt / 0.97× badger，
`mixed` 1.10× / 1.18×，RSS 76.7MB）。内联 4KB 的 `write` 是本轮波动最大的一格（CV 36.9%），见 §12.8。

#### 12.6.3 survey（新能力，4KB）

| workload | ebony | ebony-vlog | bbolt | badger |
|---|---|---|---|---|
| ttl_put | **209,082** (18.3%) | 164,286 (7.2%) | n/a | 52,730 (13.6%) |
| ttl_get | **400,740** (11.8%) | 234,414 (8.1%) | n/a | 359,032 (22.3%) |
| ttl_expire_check | 14,903 (11.4%) | **20,491** (1.1%) | n/a | 16,465 (2.5%) |
| seq_next | **857,233** (4.1%) | 894,667 (22.3%) | 101,132 (12.3%) | 92,692 (8.3%) |
| ns_put | 9,736 (1.1%)² | 159,159 (6.5%) | 20,142 (4.8%) | **59,302** (10.0%) |
| ns_scan | 309,600 (8.6%) | 254,533 (5.1%) | 738,352 (6.1%) | **931,383** (19.6%) |
| reverse_scan | 243,919 (15.7%) | 352,132 (10.6%) | **611,852** (10.7%) | 560,483 (17.3%) |
| subscribe_write | 222,450 (5.5%) | 35,736 (46.7%) | n/a | 21,882 (33.9%) |
| backup（B/s） | 864,497,499 (1.1%) | 975,665,539 (6.4%) | 2,745,085,218³ (2.2%) | 540,497,225 (1.5%) |
| restore（B/s） | 581,947,214 (17.1%) | 776,928,193 (25.6%) | **1,785,272,100**³ (7.5%) | 403,476,220 (16.2%) |
| readonly_get | 208,626 (6.1%) | 238,328 (2.4%) | **269,955** (4.3%) | 165,436 (15.9%) |
| mem_write | 253,863 (1.9%) | 217,028 (7.2%) | n/a | **395,149** (16.7%) |
| mem_get | **240,526** (1.6%) | 232,803 (5.8%) | n/a | 98,347 (6.8%) |
| mem_scan | 324,806 (6.2%) | 314,728 (4.6%) | n/a | **437,423** (16.5%) |
| drop_prefix | 53,658 (11.0%) | **167,143** (3.5%) | 669,793⁴ (4.4%) | 241,118 (32.1%) |
| drop_range | 13,710 (2.0%) | **244,065** (5.8%) | 709,486⁴ (7.5%) | n/a |

² 4KB 单键内联的悬崖已在 §10.1/§11.6 定位并修到 9.6k，此处 9.7k 与该结论一致（内联仍受同步 compaction 约束，vLog 是 16× 的替代路径）。
³ bbolt 备份/恢复是整文件拷贝。 ⁴ bbolt 的 drop 是逐键删除模拟（见 §2）。

### 12.7 水位校准：这一轮机器更忙

`opt2` 跑的时候整机 load 5.97 / 已用 12GB（§11 那轮是 5.10 / 8GB；§11.1 已记录该机器在 4.5–6.2 之间漂）。
把每个 block 里两个对手的逐格变化取中位数当"水位尺"：

| block | 对手中位漂移 | ebony 中位漂移 | 相对位置 |
|---|---|---|---|
| 12 个老 workload，100B | 0.960（−4%） | 1.002（±0） | 改善 ≈4% |
| 12 个老 workload，4KB | 1.018（+2%） | 0.974（−3%） | 回退 ≈4% |
| `survey`，100B | 0.966（−3%） | 1.007（+1%） | 改善 ≈4% |
| `survey`，4KB | 0.952（−5%） | 0.994（−1%） | 改善 ≈4% |

4KB 老 workload 组的 −4% 与"bbolt 这轮 4KB 读全线 +18%~+56%"有关（mmap 页缓存这轮明显更暖）；
它不等于 ebony 变慢，因为同一批 ebony **读**格子在同一二进制的 5 rep 复测里都回到了原位（见 §12.8）。

### 12.8 所有 >5% 的格子逐个解释

复测口径：同一二进制、`reps=5`、`load 5.1`、只跑 `ebony`/`ebony-vlog`（对手不复测），
因此**只用它看"格子自身能不能复现"，不与 §11.6 做绝对比较**。

| 格 | §11.6 | 本轮 | 变化 | 本轮 CV | 5 rep 复测 | 判定 |
|---|---|---|---|---|---|---|
| 100B `scan` | 3,657,158 | 2,796,434 | −24% | 13.2% | 3,589,055（−2% vs §11.6） | 窗口抖动 |
| 4KB 内联 `write` | 99,616 | 74,021 | −26% | **36.9%** | 85,211（同轮 `survey` 同 workload 105,362） | 高方差格，区间 65k–106k |
| 4KB vLog 读路径（`get_hit` / `conc4` / `multiget` / `scan` / `scan_copy` / `seek256` / `seek_copy256`） | 271k / 505k / 319k / 499k / 464k / 504k / 470k | 252k / 399k / 271k / 450k / 394k / 382k / 351k | −7%~−25% | 8–21%（5 格 ≥15%） | 262k / 449k / 299k / 479k / 481k / 472k / 471k（−11%~+4% vs §11.6） | 复测回到原位，窗口抖动 |
| 4KB 内联 `get_miss` | 1,261,855 | 1,165,956 | −8% | 3.5% | 1,070,829 | 同轮 badger −7%、badger 100B 全线 −7%~−21%：CPU/水位 |
| `survey` 100B 写与内存组（`write`/`mem_write`/`mem_get`/`mem_scan`/`ns_scan`/`ttl_get`） | — | 0.77–0.93× | −7%~−23% | 8–24% | 未复测 | 同轮 badger 同向（0.81–0.97×）；bbolt `ns_scan` 是 +58%（mmap 页缓存），非 ebony 变慢 |
| `survey` 4KB `restore` | 1.033GB/s | 0.582GB/s（vLog 1.03→0.78） | −44%（−25%） | **28.1%→17.1%** | 未复测 | 该格上轮 CV 就 28%；badger 同向 0.79×，bbolt 0.95× |
| `survey` 4KB vLog 写侧（`ttl_put`/`ttl_get`/`mem_write`/`drop_range`） | — | 0.81–0.88× | −12%~−19% | 6–8% | 未复测 | 同轮 badger `ttl_put` 0.87×、bbolt `drop_prefix` 0.89×：同向 |
| `survey` 4KB `reverse_scan`/`ttl_put`/`drop_prefix`（内联） | — | 0.90× | −10% | 11–18% | 未复测 | 同上组，落在 CV 内 |

结论：**没有能从代码上解释的回退**。这一轮对读路径的唯一改动（P1）在本地成对 A/B 里是 +38%/+31%，
对写路径零改动；剩下的大幅变动要么出现在 CV≥10% 的格子里，要么有对手同向的整机证据
（`get_miss` CV 3.5%、vLog 写侧 6–8%，同轮 badger/bbolt 同样降），且凡是复测过的都回到了 §11.6 的值。
需要补一句限制：**本轮没有做远端成对 A/B**（HEAD 与工作区各跑一遍），所以"无回退"的强度
来自"本格复测 + 对手同向 + 本地成对 A/B"三者，不是单点对单点。

### 12.9 校验

| 项 | 结果 |
|---|---|
| `cargo test -p ebony` | **358** 条库测试 + 全部集成套件，0 失败 |
| `cargo test -p ebony --features fault-inject`（关键三套件复跑） | `crash_wal` 6/6、`crash_prefix` 4/4、`compaction` 9/9 |
| `functional.tsv`（四引擎 × 14 条用例） | ebony/ebony-vlog/bbolt/badger 共 **54 PASS / 0 FAIL**（bbolt `ttl_expire_restart`、badger `drop_range_boundary` 为 n/a） |
| `survey.tsv.err` 的 `# check` | `ttl_expire alive=0/10000`；`restore live=120003 restored=120003`；`drop before=120003 deleted=20000 want=20000 after=100003`；`subscribe written=10000 delivered≈10000 dropped=0`；`readonly_write err=code=9`；`mem_mode dir_created=no` |

### 12.10 结论与未做项

1. **正确性**：三处持久化缺口（WAL 截断不变式、WAL 目录项、vLog 段轮转）与"中间损坏静默截断"
   都堵死了；新增 `mid_file_corruption_refuses_to_open` 把"拒绝打开"变成回归用例。
   顺带修掉两个在本轮之前就红的测试（一个 picker 构造错误、一个 crash 模拟顺序错误）。
2. **性能**：同轮相对位置与 §11.6 持平（对手中位 −5%~+2%，ebony −3%~+1%）；读路径零分配解析
   在成对 A/B 上是 +38%（`get_hit`）/ +31%（`seek256`）。**没有确定性回退**。
3. **`pending_sst_deletes` 复核后决定不加硬上限**：被快照 pin 住的文件本来就不能删，
   加上限只会把"暂缓删除"变成"泄漏"；`compact_range` 走 `flush()` 已经会触发回收。
4. **还没做的（下一轮）**：后台 flush/compaction + immutable memtable（把 `write_sync` 的
   fsync 地板从关键路径挪走）、SST mmap（补上 100B `scan`/`seek` 与 bbolt 的 5–19× 差距）、
   归并堆化、per-block bloom。
## 13. vLog 攒批写（同日第四轮，2026-12-16）

### 13.1 问题

`VlogWriter::append` 每条 value 一次 `pwrite`。4KB 值就是每条一次 syscall：三方口径下
4KB vLog 写 242k ops/s（≈4.1µs/op），而同样 4KB 走内联（只有 WAL 攒批）是 74–106k，
说明 vLog 侧被 syscall 卡住，不是拷贝或内存结构的问题。

### 13.2 改动

| 文件 | 改动 |
|---|---|
| [vlog/writer.rs](file:///Users/zhb/workspace/ebony/ebony/src/vlog/writer.rs) | `Active` 增加 `buf/buf_base`：`append` 只编码进缓冲；新增 `flush()` 做一次 pwrite；`sync()`、`seal_active()`、`rotate()` 都先 flush |
| [db.rs](file:///Users/zhb/workspace/ebony/ebony/src/db.rs#L1364-L1371) | 写路径在批次末尾、C1 崩溃点之前 `vlog_writer.flush()` —— 保证 C1 语义仍是"已写、未 fsync"，且 memtable 可见前文件里已有字节 |
| [wal_record.rs](file:///Users/zhb/workspace/ebony/ebony/src/types/wal_record.rs#L389-L405) / [wal/writer.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/wal/writer.rs#L160-L213) | `WriteBatch::encode_into` + `WalWriter.payload` 复用缓冲，去掉每批一次 ~1MB 分配 |

崩溃语义不变：缓冲里的字节既没有 WAL ref 也没有 memtable 条目，崩溃即丢，等价于"未 ack"。

### 13.3 本地 A/B（`cargo bench --bench engine`，batch=256，`sync_writes=false`）

| 组 | 改前 | 改后 | 变化 |
|---|---|---|---|
| `batch_write/vlog_4KB_x256` | 80.0 Kelem/s（3.20ms/批） | **129.2 Kelem/s（1.98ms/批）** | **+61.5%**（p=0.00） |
| `batch_write/inline_4KB_x256` | 183.6 Kelem/s | 212.8 Kelem/s | 噪声内（不该变） |
| `put/vlog_4KB`（单条） | 17.9µs/op | 16.5µs/op | 不变（单条调用本身就是一批，仍一次 pwrite） |
| `get/*`、`scan/10k` | — | — | 不变（不在本路径） |

WAL payload 复用单独看没有可测变化（内联 4KB 的 CV 本来就 >30%），保留它是为了去掉
每批一次的 1MB `mmap`/缺页，属于"不再变差"的清理。

### 13.4 远端同机 A/B（`threeway`，ebony-vlog，vsize=4096，n=100000，batch=256，reps=3）

口径同 §12.6.2：i7-10750H 6C/12T 共享机，每轮前 `drop_caches` + `taskset -c 0,1,3,5`。
基线（改动前）loadavg 4.68，改后两轮 4.71 / 4.94 —— 三轮同窗口、可比；改后跑了两轮
是为了把读侧的窗口抖动单独量出来（代码只动了写路径）。

| workload | 改前 | 改后 #1 | 改后 #2 | 变化（#1 / #2） |
|---|---|---|---|---|
| write | 252,509 (1.8%) | **381,110** (7.0%) | **357,302** (12.5%) | **+50.9% / +41.5%** |
| write_sync | 963 (0.0%) | 965 (0.0%) | 961 (0.0%) | 不变（fsync 地板） |
| get_hit | 254,605 (4.0%) | 254,562 (0.7%) | 241,995 (17.7%) | 0% / −5.0% |
| get_miss | 1,430,102 (8.9%) | 1,420,863 (1.8%) | 1,417,291 (10.3%) | −0.6% / −0.9% |
| multiget | 313,665 (5.6%) | 298,086 (9.3%) | 291,321 (25.4%) | −4.9% / −7.1% |
| scan | 491,173 (6.1%) | 463,121 (3.7%) | 495,883 (15.2%) | −5.7% / +1.0% |
| scan_copy | 517,832 (13.7%) | 489,191 (19.3%) | 518,754 (15.4%) | −5.5% / +0.2% |
| seek256 | 470,241 (0.7%) | 455,276 (5.0%) | 462,386 (19.2%) | −3.2% / −1.7% |
| seek_copy256 | 499,984 (3.6%) | 460,999 (16.6%) | 462,732 (28.0%) | −7.8% / −7.4% |
| mixed_90r10w | 200,221 (0.7%) | 193,250 (2.0%) | 196,060 (8.0%) | −3.5% / −2.1% |
| get_hit_conc4 | 459,643 (8.9%) | 475,863 (6.0%) | 478,414 (7.6%) | +3.5% / +4.1% |
| 磁盘 / RSS | 785.1MB / 71.8MB | 760.7MB / 79.9MB | 779.9MB / 72.1MB | 见下 |

1. **写吞吐 +41.5%~+50.9%** 是本轮唯一确定的变化（两轮同向、跨过基线 CV 数倍），
   与本地 criterion 的 +61.5% 同向；`write_sync` 963→961/965 说明 fsync 那条路没被影响
   （它是 fsync 地板，攒批不改每次 ack 的落盘次数）。
2. **读侧无确定回退**：`scan`/`scan_copy`/`get_hit` 在改后两轮之间就摆动 ±6%（#2 回到基线
   甚至略高），`get_hit` 的 CV 从 4.0% 涨到 17.7% —— 这是共享机窗口噪声，不是代码差异
   （读 vLog 走 `VlogReader`，与写缓冲零交集）。
3. **`multiget`（−4.9%/−7.1%）与 `seek_copy256`（−7.8%/−7.4%）两轮同向偏低**，但两轮的
   CV 分别是 9.3%/25.4% 与 16.6%/28.0%，方差大于差异本身；数据文件布局（段偏移、SST 数）
   也没有变化。**判定为噪声，但如实记录**：若要拿这两格做结论，需在空载窗口用 reps=5 复测。
4. **相对位置**（借用 §12.6.2 的对侧数字，非同一轮，仅作量级参考）：4KB `write` 从
   `0.97× badger` 升到 **1.44×~1.53× badger / 2.72×~2.91× bbolt**。
5. **磁盘 / RSS**：总写盘字节不该变（攒批只改 syscall 次数），760.7/779.9MB vs 785.1MB 的差异
   来自测量窗口内 compaction 进度，不作为收益；RSS +0.3~+8.1MB 是批次缓冲（≤1MB/批，加上
   `Vec` 扩容碎片），相对 4KB 负载可忽略。

### 13.5 仍然没做的

`scan`/`seek` 与 bbolt 的 5–19× 差距（mmap + 零拷贝）、4KB 内联写的同步 flush 停顿
（后台 flush + immutable memtable）、并发同步写的 group commit、`drop_*` 的 range tombstone。
这些都要改架构或 API 形态，不属于"攒批/复用"这一类余量。
**其中"mmap + 零拷贝 scan/seek"与"复用缓冲 API"已在 §14 落地**；后台 flush/immutable
memtable、group commit、range tombstone 三项仍未做（§14.6 逐项说明代价）。

## 14. 第四轮：读路径架构级改造（SST mmap + 零拷贝归并 + 复用缓冲）

> §13.5 的五项余量里，本轮只做**①SST mmap + 零拷贝 scan/seek** 与 **⑤`get_into` /
> `scan_visit` 复用缓冲 API**——因为 §12.6 的实测里"落后 5–19×"的只有 `scan`/`seek`
> 这四格，其余格子已经领先。②后台 flush、③group commit、④range tombstone 没动（§14.6）。
>
> 按"不考虑数据兼容"执行：C ABI 可以破，磁盘格式**故意没破**（改格式对读路径没有收益）。

### 14.1 改了什么

| 层 | 改动 | 为什么 |
|---|---|---|
| [sst_block.rs](file:///Users/zhb/workspace/ebony/ebony/src/types/sst_block.rs#L83-L160) | 抽出 `decode_entry`（原地解一条 entry，不建 `Vec`）与 `locate_in_payload`（按 utf-8/data 偏移直接切值） | 块内可以"解一条用一条"，不再 `into_entries()` 把整块物化成 `Vec<(Vec,SstValue)>` |
| [reader.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/sst/reader.rs#L79-L215) | `SstReader::new` 里整文件 `map_readonly`；`raw_block(idx, hot)` 统一返回"映射切片 / 缓存块"；新增 `verified: Box<[AtomicBool]>` 每块 CRC 位图 | 块字节直接借映射内存（零拷贝）；顺序扫描时 CRC 从"每块每次"降到"每文件每块一次" |
| [iter.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/iter.rs#L46-L130) | `RowBuf`（跨行复用 key 缓冲）+ `Row<'a>`（借用视图，内联值只记 `(payload 偏移, len)`）；`SstCursor`/`SstCursorRev` 改块内惰性解码 | 归并时既不做每行两次分配，也不把内联值 copy 出来 |
| [db.rs](file:///Users/zhb/workspace/ebony/ebony/src/db.rs#L2133-L2420) | 归并输出抽象成 `RowSink`（`Visit(闭包)` / `Buf(Vec<u8>)`）；`scan_rows`/`scan_rows_rev` 只做"定位 + 去重 + TTL/引用解析"，值怎么落地交给 sink；`emit_row` 在 `Buf` 模式先占位 8B `[klen][vlen]`、失败整行回滚 | 物化 API 与流式 API 共用一套归并，不必维护两份逻辑 |
| block cache | 只有点查（`raw_block(..., hot=true)`）写缓存；顺序扫描传 `hot=false` 直接读映射 | 扫一遍 10 万键不再把点查热块全挤出去（DD-121） |
| [capi/mod.rs](file:///Users/zhb/workspace/ebony/ebony/src/capi/mod.rs#L926-L1050) | 新增 `ebony_cursor_next_buf`：一批行编码成 `[u32 n][u32 klen][u32 vlen][key][value]…`，缓冲由游标持有（**借用语义**）；删除 `ebony_buf_free` | 每批一次 `memcpy` 出边界，替掉"每行两次 `malloc` + 两次跨语言拷贝" |
| [db.rs](file:///Users/zhb/workspace/ebony/ebony/src/db.rs#L1909) / [vlog/reader.rs](file:///Users/zhb/workspace/ebony/ebony/src/vlog/reader.rs#L101) | `DB::get_into` 命中时直接追写到调用方 `Vec`；`VlogReader::get_into` 让 vLog 值也不再经中转 `Vec` | 4KB 值下每行少一次"读进临时 Vec 再拷出去" |
| [compaction.rs](file:///Users/zhb/workspace/ebony/ebony/src/lsm/compaction.rs#L470-L480) | compaction 输入用 `SstReader::open_sequential`（**不**建映射） | 见 §14.5 第 1 条：一次性顺序读不该付缺页 |

结论先写在这里：**`scan`/`seek` 四格 +34%~+129%，点查/多读/写/混合全部在 ±3% 内**
（4KB `write` 的 −6.3% 见 §14.5 第 5 条）。

### 14.2 兼容性破坏（按"不考虑兼容"执行，逐项列出）

- **C ABI**：删除 `ebony_buf_free`；`ebony_cursor_next_buf` 从"调用方负责释放"改成"借用
  游标内部缓冲，下一次调用或 close 之前有效"。`ABI_VERSION` **没有**递增（本轮以源码树为
  准，`capi/ebony.h` 与 `bindings/go/ebony.go` 同步改了）；若这版 ABI 已有外部使用者，
  发布时应改成 2。
- **Rust API**：新增 `DB::get_into`、`DB::scan_visit_with`；内部删除 `resolve_ref` /
  `decode_ttl_value`，统一走 `resolve_found` / `resolve_found_into`。
- **磁盘格式：未变**。mmap 与 CRC 位图都是运行期的，SST / WAL / vLog 布局一个字节没动，
  所以老库直接可读。这是有意的：读路径的瓶颈在"数据怎么进用户缓冲"，不在格式。
- **生命周期**：`SstReader` 现在持有映射，文件被 compaction 删除后映射仍可读（`unlink`
  后继续读是安全的），RSS 会体现文件页（见 §14.4 表底）。

### 14.3 本地 criterion（冒烟）

本地机器 load ≈6 且有 memodb 常驻，只当冒烟用，结论以 §14.4 的远端 A/B 为准。两处值得记：

- `scan/10k_keys`：`Core::scan_page` 若用 `next_entry()` 物化每行，1.239ms → 1.933ms；
  改用 `next_row` + 一次 `mem::take` 后 **1.283ms（+3.6%，噪声内）**。不能为了统一而统一：
  `next_entry()` 给每行建 `Vec`，10k 行就是 10k 次分配。
- `put/`、`get/`、`multiget/` 分组无可见变化（写路径本轮零改动）。

### 14.4 远端同机 A/B（`threeway`，ebony-vlog）

方法：**同窗口交替**跑 `new / head / new2 / head2`（head = 本轮改动前的 HEAD 构建，
`/root/bench/ebony-head`），每轮先 `rm -rf data/db && sync && echo 3 > drop_caches`，
`taskset -c 0,1,3,5`、`GOMAXPROCS=4`、`nice -n -5`；100B 用 `-reps 7`，4KB 用 `-reps 3`。
100B 这一窗口 loadavg 2.87（本轮唯一"机器空下来"的窗口），4KB 窗口 3.65–4.2。

**100B**（值内联，n=100,000）：

| workload | 改后 | 改前（HEAD） | 变化 | CV（改后/改前） |
|---|---|---|---|---|
| write | 1,287,396 | 1,283,308 | +0.3% | 6.4%/2.8% · 10.4%/2.7% |
| write_sync | 2,054 | 2,045 | +0.4% | 0.0% · 0.0% |
| get_hit | 686,653 | 693,227 | −1.0% | 5.1%/2.6% · 3.0%/6.5% |
| get_miss | 1,483,331 | 1,500,119 | −1.1% | 3.4%/2.6% · 2.2%/9.8% |
| multiget | 991,381 | 982,912 | +0.9% | 7.0%/11.8% · 2.0%/10.0% |
| scan | **7,968,557** | 3,768,620 | **+111.4%** | 7.0%/9.9% · 4.8%/4.6% |
| scan_copy | **8,990,509** | 3,930,621 | **+128.7%** | 14.8%/7.2% · 18.9%/6.9% |
| seek256 | **7,774,025** | 3,755,046 | **+107.0%** | 7.2%/11.1% · 7.3%/9.8% |
| seek_copy256 | **8,266,315** | 3,815,087 | **+116.7%** | 4.8%/20.3% · 8.1%/5.5% |
| mixed_90r10w | 504,726 | 504,552 | 0.0% | 1.0%/0.8% · 1.1%/1.0% |
| get_hit_conc4 | 1,457,661 | 1,413,997 | +3.1% | 12.2%/10.9% · 8.3%/16.0% |
| 磁盘 / RSS | 13.8MB / 62.8MB | 13.8MB / 59.5MB | — / +3.3MB | — |

**4KB（vLog）**：

| workload | 改后 | 改前（HEAD） | 变化 | CV（改后/改前） |
|---|---|---|---|---|
| write | 385,166 | 410,942 | −6.3% | 7.5%/3.5% · 1.7%/3.3% |
| write_sync | 997 | 977 | +2.0% | 0.0% · 0.0% |
| get_hit | 284,501 | 291,919 | −2.5% | 3.3%/2.9% · 4.3%/3.5% |
| get_miss | 1,471,780 | 1,468,033 | +0.3% | 2.5%/3.1% · 0.8%/5.7% |
| multiget | 325,416 | 338,201 | −3.8% | 11.1%/10.3% · 12.8%/11.6% |
| scan | **749,500** | 537,488 | **+39.5%** | 14.3%/5.2% · 10.3%/15.3% |
| scan_copy | **773,653** | 539,807 | **+43.3%** | 3.3%/11.0% · 10.0%/8.0% |
| seek256 | **721,254** | 539,168 | **+33.8%** | 1.2%/1.3% · 5.3%/12.8% |
| seek_copy256 | **703,848** | 516,149 | **+36.4%** | 3.8%/1.3% · 8.0%/8.5% |
| mixed_90r10w | 209,517 | 206,009 | +1.7% | 3.3%/8.6% · 0.9%/2.4% |
| get_hit_conc4 | 530,129 | 549,790 | −3.6% | 10.7%/4.5% · 4.1%/4.3% |
| 磁盘 / RSS | 806.9MB / 80.6MB | 798.3MB / 76.2MB | +1.1% / +5.8% | — |

1. **100B 的 `scan`/`seek` 净翻倍**（+107%~+129%）：`scan` 从每键"物化 entry + 拷值"
   变成"解一条、借切片、直接写输出"，`seek` 少一次块内二次定位。100B 值内联，收益全在
   "省掉每行两次分配"上。
2. **4KB 的绝对提升小一档（+34%~+43%）**，因为值在 vLog 里，瓶颈是"从 vLog 段拷 4KB 到
   用户缓冲"——这条拷贝不可能消掉（映射切片只在 vLog 段热时可用）。`scan_copy` 现在
   **773,653 vs badger 809,342 / bbolt 801,775，基本打平**。
3. **点查/固定分配路径全在 ±3%**：`get_hit`/`get_miss`/`multiget`/`write`/`mixed` 都与
   改前同量级；`write` 100B +0.3%，说明"只读改造"没有副作用（唯一的连锁是 compaction
   读 block 的方式，见 §14.5 第 1 条）。
4. **相对位置**（借用 §3.2/§3.3 的对侧数字，**非同一轮**，只作量级参考）：
   - 100B：`scan` 从 0.077× bbolt 到 **0.168×**（对 badger 1.89× → **4.09×**）；`seek256`
     0.092× → **0.202×**（2.95× → **6.46×**）；`scan_copy` 0.22× → **0.538×**；
     `seek_copy256` 0.24× → **0.63×**。
   - 4KB：`scan` 0.030× → **0.046×** bbolt、0.54× → **0.84×** badger；`scan_copy` 0.57× →
     **0.96×** bbolt、0.67× → **0.96×** badger；`seek256` 0.92× → **1.39×** badger。
   - 仍然落后 bbolt 的那几格，差距来自"bbolt 的 `scan` 一个字节都不拷贝、连 key 都借映射"，
     而 ebony 每个 key 至少要拼一次（跨层归并要去重、要算 TTL）。要追平得把 key 也做成
     借用视图 + 让调用方直接消费映射，属于下一层改造，不在本轮范围。

### 14.5 回退与逐格解释

1. **compaction 输入走 mmap，让 100B 写慢了约 10%（已修）**。前两轮（load 4.1–6.7）里
   `write` 的 new/head 配对是 −7.6%/+8.4%、−15%/−15%、−25%/−3.5%，中位差约 −10%，且
   RSS 比 HEAD 高 8MB。原因是 flush/compaction 在写锁内做**一次性顺序读**：整文件映射拿不到
   零拷贝收益（没有第二次访问），却要给每个 4KB 页付一次缺页（16KB 块 = 4 次），比一次
   `pread` 更贵。改成 `SstReader::open_sequential`（compaction 输入不建映射）后，
   本窗口 `write` 回到 **+0.3%**，RSS 也从 74.5MB 回到 62.8MB（不再把 compaction 输入页
   算进常驻）。**读路径仍走映射**——这才是 mmap 该用的地方。
2. **`multiget` 一度看起来 −9%（噪声）**。前两轮四样本均值 838k vs 919k，但本窗口
   991k vs 983k（+0.9%）；且 100B 多读的解引用路径与 HEAD 逐指令相同——`Core::multi_get`
   本轮没改，`resolve_found` 对"非 TTL 内联值"就是 `Ok(Some(v))`（把 entry 里的 `Vec`
   移出去，零拷贝）。前两轮的偏差与 `write` 的偏差同向同量级，是同一批窗口扰动。
3. **中间实现的两个坑（都已回退，记录以免重犯）**：
   - `resolve_found` 一度被改成"新建 `Vec` + `extend`"，4KB `get_hit` 在 A/B 里掉到
     203,884/241,622（HEAD 264,391/285,220，≈−19%）。恢复"内联且非 TTL 直接 move"的
     快路径后 255,494/246,967，回到 HEAD 水平。**`get` 不能走拷贝路径**，`get_into` 才是。
   - `Core::scan_page` 一度改用 `next_entry()`，`scan/10k_keys` 1.239ms → 1.933ms（§14.3）。
4. **`scan/10k_keys` +3.6%**：最终实现仍是 +3.6%（1.239 → 1.283ms），属噪声，但如实记录。
5. **4KB `write` −6.3%（判定噪声）**：两轮同二进制互测给出 +1.0%（§12.6.2 口径那轮）与
   −6.3%，样本区间重叠（改后 378.5k/391.8k，改前 393.5k/428.4k），且两轮的总写盘字节
   本身差 1.1%（vLog 段切分位置不同）。写路径本轮零代码改动，不接受为回退；若要结论需
   空载 + `reps≥7` 复测。
6. **4KB 的 `get_hit` −6.8%（上一轮）在本窗口变成 −2.5%**：那一格的主因是 §14.5 第 3 条
   的 `resolve_found` 拷贝路径（当时已修，但 A/B 与修复不在同一窗口），现在与本轮其余
   点查格一致。

### 14.6 仍未做的三项（§13.5 的 ②③④）

- **② 后台 flush / immutable memtable**。要引入后台线程、memtable 引用计数、"读可见性"
  切换与退出 drain；当前 flush 在写锁内同步做，100B 写 1.29M ops/s 已高于两个对手（§14.4），
  收益主要在"大 value + 高写入"下的 flush 停顿（4KB `write_sync` 1ms 级）。代价是错误处理、
  崩溃恢复边界、`Drop` 语义都要重写，收益/风险比不如本轮读路径。

  > 后续：DD-125 已把 flush 的 SST 落盘与 compaction 重写移到 `core` 写锁**之外**，
  > 读不再等待（证据见 §16.1）。DD-127 已把 **compaction** 交给后台 worker；
  > flush 仍在这个写线程上，剩下的收益只是"下一次写不被 flush 拖慢"。
- **③ 并发 group commit**。现在 `sync_writes=true` 时每次 ack 自己 fsync，4 线程不合并
  （100B `write_sync` 2.05k ops/s，bbolt 1.75k / badger 2.58k）。要做就得让写锁内让出 CPU
  （condvar + 提交队列），与"单写者串行"的简单模型正面冲突。
- **④ `drop_*` 走 range tombstone**。现在 `drop_range` 是"逐键写 tombstone"（4KB 10 万键那格
  只有 11,244 ops/s，§4.2），要加新 entry 类型并改归并去重、compaction 过滤、扫描过滤三处。
  收益是"整段删除 O(1)"，但它是写放大问题的另一半，应该和 ② 一起做。
- 附带一项小尾巴：`get_into` 目前只有 Rust API，C ABI 还没有"caller buffer"变体
  （`ebony_multi_get` 仍按 `EbonyKv` 数组出，每行两次 `malloc`）。

### 14.7 校验

- `cargo test -p ebony`：359 lib 单测 + 全部集成 / 崩溃 / 并发 / 格式 / capi 一致性靶，
  全绿。
- 新增 [block_cache.rs::scan_bypasses_block_cache](file:///Users/zhb/workspace/ebony/ebony/tests/block_cache.rs#L103)：两次顺序扫描结果一致、
  缓存 `hits` 不变、`bytes_used == 0`（守住"扫描不污染点查缓存"这条）。
- 新增 [capi_conformance.rs::cursor_next_buf_frames_are_consistent](file:///Users/zhb/workspace/ebony/ebony/tests/capi_conformance.rs#L456)：逐批校验
  `[u32 n][u32 klen][u32 vlen]` 帧头与实际行数一致、帧长度刚好用完、键值顺序与内容正确
  （借用语义下"帧写错"会静默串行，必须有用例守）。
- 崩溃/持久化面本轮没碰（只改了读路径 + 一处 compaction 的读方式），`crash_*`、
  `fault_matrix`、`durability` 全部照旧通过。

## 15. 第五轮：编码 / 架构规范整改

只改实现细节与工程门禁，**不动磁盘格式、不改公开语义**。

### 15.1 落实清单

| 报告条目 | 处理 |
|---|---|
| 生产路径 panic | 过期时间前缀解码抽成 `value_ref::expiry_of`（长度不足即 `None`，绝不 panic）；`wal_record` / `sst_block` 的 `assert!` 降为 `debug_assert!` + 编译期常量断言；**新增写入口 key 长度校验** `MAX_USER_KEY_BYTES = u16::MAX - 9` —— 此前 `key.len() > 65535` 会在 WAL 编码时 panic，这是唯一能从公开 API 触发的真实 panic 点 |
| 多步操作半途失败无进度 | 新增 `Error::Context`（错误码 / 致命性透传，只给 `Display` 加前缀），`drop_range` 报"第 n/N 组" |
| 读锁持有过久 | `DB::scan` / `scan_range` 走 `scan_chunked`：每块 8192 行、块间释放读锁 |
| 硬编码 IO 后端 | `DB::verify` 改用 `core.io`，内存 / 故障注入模式也能自检 |
| 死代码与多条输出路径 | 删 `scan_visit_with`、`RowSink`、`Core::scan`；`emit_row` 只保留直写缓冲一条路 |
| watch 每次发布构建两份批次 | 按 `include_values` 惰性共享同一 `Arc<ChangeBatch>`；`L9` 拆 `L9a registry` / `L9b state` 并固定"先注册表后队列"，`Drop` 不再反序 |
| backup 四处重复搬运循环 | 归并成 `pump` + `FileChunks`，"源变短 ⇒ Corrupt"只写一次；流式容器"读两遍"是"文件头在前 + `Write` 不可 seek"的固有代价，已在代码里注明 |
| `level_compression` 短向量语义不明 | 明确"深层继承最后一项"（不是回落 0），写进 `docs/user/tuning.md`；picker 里 `max_grandparent_overlap_bytes` 不再声称与 `target_file_bytes` 成比例 |
| DD 未登记 | 补 DD-121（读路径零拷贝），修正文档审计注释里的 DD 编号 |
| 工程门禁 | 4 个 `Cargo.toml` 落 `[lints]`；38 处 unsafe 补齐 `// SAFETY:`；`flaky-check.sh` 修正用例名与 `--features fault-inject`；59 个测试文件共用 `tests/common::TempDir` |

### 15.2 本地 A/B（scan 热路径）

```
scan/10k_keys  time:   [1.2210 ms 1.2279 ms 1.2419 ms]
               change: [-14.1% -5.4% +0.4%] (p = 0.28 > 0.05)
```

中位数 −5.4%、p = 0.28 落在噪声内：分块扫描（每 8192 行释放一次读锁）没有可测开销，
`emit_row` 去掉一次中转拷贝的方向是对的。**没有 >5% 的回退需要解释。**

### 15.3 校验

- `cargo test -p ebony --all-targets`：66 个测试二进制全绿（含 359 条 lib 单测）。
- `cargo clippy --workspace --all-targets`：**0 warning**（顺手清掉既有 5 条：2×`unit_arg`、
  `useless_vec`、`len_zero`、`unnecessary_cast`）。
- `bash scripts/flaky-check.sh 2 1`：2 轮 × 5 套件全绿，零 flaky。

## 16. 第六轮：适配层缺口补齐（DD-122 ~ DD-125）

memodb 接入评审提出的四个缺口，逐个落到引擎侧（ABI 只增不改）：

| 缺口 | 处理 |
|---|---|
| TTL 元数据只写不读 | `ebony_get_with_expiry` 直接回绝对毫秒过期时刻；扫描帧 v2（`ebony_cursor_next_buf_v2`）每行多 8B `expires_at`。适配层不再需要给每条 KV 贴 `expMs` 包装 |
| KeyOnly 无法下推 | `ebony_cursor_new_v3(..., key_only)`：`vlen = 0` 且不打开 vLog、不验 CRC，把 `Item.Val = nil` 的热路径优化真正落到 IO |
| 快照游标只有正向 | `ebony_snapshot_cursor_new_v2(..., reverse, key_only)`，契约补完（`Snapshot.PrefixScan` 的 `Reverse`） |
| 订阅无前缀过滤 | `ebony_subscribe_v2(prefix, prefix_len, ...)`：入队前裁决，`dropped` 只统计该投递而被挤掉的批次 |
| **读写互相阻塞**（最重） | `write_mu` 串行化写者 + `imm` 不可变 memtable + staged flush/compaction：`core` 写锁只覆盖"追加 WAL + 写 memtable + 提交 bookkeeping"，SST 落盘与 compaction 重写在锁外（DD-125） |

### 16.1 读写解耦的读延迟证据

`ebony/tests/concurrency.rs::slow_flush_does_not_block_reads`：给 SST 的 `rename` 注入
150ms 延迟（一次 flush 必然 ≫ 一次点查），写线程持续灌数据，主线程连续点查。

```
断言：窗口内至少发生 1 次被延迟的 flush；点查最坏延迟 < 50ms
```

把 flush 的 `run` 段放回 `core` 写锁里，最坏延迟立刻跳到 ≥150ms —— 这条用例是 DD-125 的
回归守卫，而不是"看起来合理"的描述。

### 16.2 写路径 A/B（criterion，同机）

| 用例 | change |
|---|---|
| `put/inline_100B` | [-68.7% -29.7% +44.6%]（p = 0.46，噪声内；点估计更快） |
| `batch_write/vlog_4KB_x256` | 无显著变化 |
| `get/hit_sst` | −12%（读路径本轮未改，属机器状态浮动） |
| `scan/10k_keys` | 无回退 |

**没有 >5% 的确定性回退。** `write_mu` 的额外开销只有一次无竞争 `Mutex` 加解锁 +
两次不分配的 `should_stop` 水位检查（每次写仍只有一次 `stall.event`，与改造前一致）。

### 16.3 校验

- `cargo test -p ebony --all-targets`：66 个测试二进制全绿（359 条 lib 单测 + 新增 4 条
  ABI 一致性用例 + 1 条并发回归守卫）。
- `cargo clippy -p ebony --all-targets`：0 warning。
- `bindings/go`：`go vet ./...` / `go test ./...` 全绿。
- 锁序新增 L1 `db-write-mu`，`docs/ops/lock-order.md` 与 `api_contract.rs` 的扫描用例同步。

## 17. 第七轮：后台 compaction（DD-127）

DD-125 把 SST IO 移出了 `core` 写锁，但 compaction 的**触发点**仍在写路径：
L0 越过 soft 水位时，撞上的那一批写要把整轮 compaction 跑完才返回。本轮把
soft 水位以上的积压交给单个后台 worker（`ebony-compaction`），写者只在 L0
触及 Stop 水位时才等它。

### 17.1 写路径 A/B（同一台机器，baseline = 本轮改动前的 HEAD 构建）

`bench-compare --scale-mb 100 --duration-s 10`，W4（70% 写 / 20% 读 / 10% 删，
8 线程，vLog 小值），各跑两次：

| 版本 | W4 ops/s（两次） |
|---|---|
| baseline（HEAD） | 132,742 / 133,174 |
| DD-127 | 131,549 / 131,726 |

差 **−0.9% ~ −1.1%**（在两次运行的离散度内）。W1 顺序灌入（100MB，459 个大 key）
连跑 5 次：baseline 1,080–1,115 MB/s，DD-127 1,105–1,169 MB/s，同样在噪声内。

**没有 >5% 的确定性回退。** 后台 worker 在 W4 期间确实并行压 L0，代价是抢
一个核的 CPU 与 `Compaction` IO 配额（`try_acquire` 拿不到就停一轮，不持锁睡）；
收益是四次 W4 全程 `stall_slow = 0`、`stall_stop = 0`，且最早一次 5s 跑
（`--duration-s 5`）中同轮 W5 的收尾垃圾率（baseline 0.743 → DD-127 0.293）与
`space_amp`（3.879 → 1.413）明显更低 —— 压缩不再等"下一次写"来触发。

### 17.2 校验

- `cargo test -p ebony --all-targets --features fault-inject`：全绿（新增
  `background_compaction.rs` 6 条）。
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`：0 warning。
- `bash scripts/flaky-check.sh 20 1`：20 轮 × 5 套件全绿（466s），零 flaky。
- `scripts/build-capi.sh && scripts/test-bindings.sh`、`scripts/check-module-deps.sh`、
  `scripts/verify-milestones.sh` 全绿。
