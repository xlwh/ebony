# Ebony 一页纸

**嵌入式 KV 引擎：LSM 管键、vLog 管大 value（WiscKey 式 KV 分离）。Rust 内核，
一份 C ABI 带 Go / Python / Java 绑定。默认配置即生产值。**

目标负载是"半读半写、value 4KB"：这个区间里不再需要调参，也不需要在
"写放大"和"读延迟"之间二选一。

---

## 1. 它解决什么问题

| 常见困境 | Ebony 的做法 |
|---|---|
| 大 value 跟着 LSM 层层重写，写放大随层数线性上升 | 超过 `inline_max_bytes`（默认 512B）的 value 落 vLog，LSM 只搬 16B 引用 |
| 引擎只服务一种语言，其他语言靠不完整的绑定 | 一份 C ABI + 一份跨语言一致性场景，四个绑定跑同一组断言 |
| 写一批数据，读就被卡住几秒 | `write_mu` 串行化写者，SST 落盘与 compaction 重写都在 `core` 写锁**之外** |
| TTL / 订阅 / 备份各缺一角，只能在上层补 | 逐条 TTL、前缀订阅、在线热备、范围删除都是引擎内建 |

---

## 2. 五条差异化

**① KV 分离是真的按大小自动分流。**
≤ 512B 内联（点查一次 IO），更大的进 vLog（Rust / C 默认开；Go 的 `Options{}`
零值需显式 `VlogEnabled: true`）。同机实测 4KB × 10 万键：
常驻内存 **904MB → 64MB**，磁盘省 12%；代价是 `sync_writes=true` 时批写
44k → 27k ops/s（vLog 与 WAL 各一次 fsync）。要写吞吐就关同步，要内存就开分离。

**② 读写解耦，而不是"读等写"。**
写路径拆成 `prepare（短锁）→ run（锁外 IO）→ commit（短锁）`。回归守卫
`concurrency.rs::slow_flush_does_not_block_reads` 给 SST `rename` 注入 150ms
延迟，窗口内点查最坏延迟仍 **< 50ms**；把落盘放回写锁里，最坏延迟立刻 ≥150ms。
代价：flush 仍在调用方的写线程上执行；compaction 由后台 worker 接手（DD-127），
写者只在 L0 触及 Stop 水位时才等它 —— 大 compaction 不会再让**下一次写**变慢。

**③ 读路径是 mmap + 块级惰性解码 + 复用缓冲。**
SST 整文件 mmap，块内只解需要的 entry；`get_into` / `scan_visit` 复用调用方缓冲。
第四轮架构改造后 `scan` / `seek` 四格 **+34%~+129%**（100B `scan` 3.77M → 7.97M
ops/s、`seek256` 3.76M → 7.77M），点查 / 写 / 混合全在 ±3% 内。

**④ 能力面按"生产会用到"补齐，而不是照着 RocksDB 抄。**
逐条 TTL（读时不可见、compaction 回收）、范围删除（物理重写，不是插墓碑）、
前缀订阅（过滤下沉到引擎，`dropped` 只算与你相关的丢批）、在线备份/恢复
（目录式与单文件流式，恢复"要么全成、要么不可见"）、只读打开（WAL 只在内存重放，
目录字节不变）、目录锁（抢不到锁立即报 `LOCKED`，不静默卡住）。

**⑤ 多语言是一等公民。**
`capi/ebony.h` + `conformance/scenarios.json`：C（ASAN/LSAN）、Go、Python、
Java（Panama FFM）跑同一组断言。内存所有权规则只有一条：**跨边界的内存一律
Rust 分配、Rust 释放**。ABI 只增不改，老绑定在新库上照常工作。

---

## 3. 实测数据（同机、同口径）

机器：i7-10750H / 31GB / Linux 6.17，**共享机器**（有旁路负载）。
完整表格、每格 CV 与逐条解释见
[`../bench/2026-12-16-ebony-vs-bbolt-badger-m1m6.md`](../bench/2026-12-16-ebony-vs-bbolt-badger-m1m6.md)。

| 负载 | vs bbolt | vs badger |
|---|---|---|
| 100B 写 | **1.34×** | **1.75×** |
| 100B 点查 | 0.95× | **1.59×** |
| 100B 未命中查询 | **1.43×** | **2.07×** |
| 100B 混合 | **1.63×** | **1.75×** |
| 100B 并发读 | **1.53×** | **2.49×** |
| 4KB 内联写 | 0.84× | 0.49× |
| 4KB 开 vLog 写 | **2.0×** | **1.17×** |
| 100B 顺序 scan（改造后 7.97M ops/s） | 0.17× | **4.09×** |
| 100B seek256（7.77M ops/s） | 0.20× | **6.46×** |
| TTL 写 | — | **3.3–3.8×** |
| 自增序列 | — | **7–10×** |
| 备份吞吐 | — | 0.32 GB/s（badger 0.13 / 0.60） |
| 恢复吞吐 | — | 1.1–1.2 GB/s |

**必须一起读的口径**：

- `scan` / `seek` 对 bbolt 仍慢约 **5–6×**，这是**架构差异**：bbolt 是 mmap B+ 树，
  扫描一个字节都不拷、连 key 都借映射；ebony 是 LSM，跨层归并要去重、要算 TTL。
  含拷贝的变体（`scan_copy` / `seek_copy`）已到 **0.54× / 0.63×**，接近但未追平。
  要"扫描吞吐绝对第一"就选 bbolt。
- bbolt 的备份是整文件拷贝，与我们的"只备仍被引用的文件"不是一个口径，别直接比。
- 4KB 内联写 0.84× / 0.49× 是**关掉 KV 分离**时的数字；4KB 场景的正确配置是开 vLog。
- 功能正确性：四引擎 × 14 条用例 `failures=0`；不可比的格子是能力差异
  （bbolt 无 TTL，badger 无区间删除），不是失败。

**vs RocksDB 8.11.4**（2026-12-18，本机 NVMe 24 线程，单线程 4KB value；完整表格与
根因见 [`../user/performance.md`](../user/performance.md) §3.1）：

| 口径 | 写 | 未命中读 | 命中点查 | 范围扫描 |
|---|---|---|---|---|
| 引擎口径（tmpfs，不落盘） | **1.82× / 1.68×** | **1.80×** | 0.63× | 1.02× |
| 真实盘冷读（丢页缓存） | — | — | **1.46×** | **5.16×** |
| 真实盘写（默认持久化语义） | **0.13×** | — | — | — |

引擎本身写快 1.8×、未命中读快 1.8×；端到端写只有 0.13×，是**持久化语义差**：
ebony 每次 flush 都 `fdatasync` SST + manifest、关库同步 vLog 段，而 RocksDB 8.11.4
默认对 flush 输出不做 fsync。这个倍数由"已 flush 的数据掉电后还在不在"决定，
不是引擎优劣数字——需要更弱持久化换写吞吐的场景，目前请把这条算进来。

---

## 4. 什么时候别选它

| 你的需求 | 更适合的选择 |
|---|---|
| 跨进程发布订阅 | 用消息队列；ebony 的订阅是进程内的 |
| SSI 事务 / MVCC 时间点读 | badger（MVCC）或关系库；ebony 只保证单批原子可见 |
| 多写者并发写 | ebony 写者串行；写吞吐靠批而不是靠线程数 |
| 顺序扫描吞吐绝对优先 | bbolt（mmap B+ 树零拷贝） |
| 超小 value、纯写日志、能丢数据 | 直接追加文件或 Kafka 更省事 |

---

## 5. 五分钟接入

Rust：

```rust
let db = ebony::DB::open(ebony::Options::new("/data/mydb"))?;
db.put(b"k", b"v")?;
db.put_with_ttl(b"sess:1", b"...", std::time::Duration::from_secs(1800))?;
for (k, v) in db.scan_range(b"user:", b"user;")? { /* ... */ }
```

Go（cgo，封装已处理内存所有权）：

```go
db, err := ebony.Open("/tmp/mydb", ebony.Options{})
defer db.Close()
err = db.PutTTL([]byte("sess:1"), val, 30*time.Minute)
cur, err := db.NewCursorKeyOnly([]byte("idx:"), []byte("idx;"))
```

C：链接 `libebony` 后调 `ebony_db_open` / `ebony_write_batch` / `ebony_cursor_new`。
完整签名与编译参数见 [`../user/multilang.md`](../user/multilang.md)。

---

## 6. 文档索引

| 你是 | 看 |
|---|---|
| 第一次接入 | [`../user/README.md`](../user/README.md)：快速开始、默认值表、已知边界 |
| 评估性能 | [`../user/performance.md`](../user/performance.md)：口径、实测、七个"测错"的坑 |
| 要上生产 | [`../user/tuning.md`](../user/tuning.md) + [`../user/troubleshooting.md`](../user/troubleshooting.md) |
| 非 Rust 语言 | [`../user/multilang.md`](../user/multilang.md)：C ABI、四个绑定、内存所有权 |
| 要改引擎 | [`../dev/README.md`](../dev/README.md)：模块地图、读写路径、锁模型、门禁 |
| 看设计取舍 | [`../design/`](../design/) 与 [`../design/detailed/`](../design/detailed/)（含 DD 登记） |