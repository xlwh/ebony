# Ebony 用户手册

Ebony 是一个 Rust 嵌入式 KV 引擎：LSM 树管键、vLog 管大 value（WiscKey 式
KV 分离），目标是在"半读半写、value 4KB"的负载下用**默认配置**就落到 KPI 区间。

本文是**使用**手册。设计与实现细节见 [`../design/`](../design/)（总体设计）与
[`../design/detailed/`](../design/detailed/)（12 篇详细设计 + DD 偏离登记）。

## 文档索引

| 文档 | 内容 | 什么时候看 |
|---|---|---|
| **本文** | 快速开始、默认值表、KV 分离与层级选择、运维工具 | 第一次接入 |
| [`performance.md`](performance.md) | **性能口径与实测数据**、怎么自己测、七个"测错"的坑 | 评估性能、写基准、做容量规划 |
| [`tuning.md`](tuning.md) | 调优指南：决策树、关键参数、按场景的配置、并发模型 | 负载偏离默认目标时 |
| [`troubleshooting.md`](troubleshooting.md) | 错误码速查、故障排查、备份/监控/升级 | 出问题、上生产 |
| [`multilang.md`](multilang.md) | C ABI 与 Go/Python/Java 接入、内存所有权、一致性测试 | 非 Rust 语言接入 |
| [`../dev/README.md`](../dev/README.md) | **开发文档**：模块地图、读写路径、锁模型、测试门禁、扩展流程 | 改引擎代码 |
| [`../marketing/README.md`](../marketing/README.md) | **推广一页纸**：定位、差异化、实测数据、适用/不适用场景 | 选型、对外介绍 |

**建议阅读顺序**：先本文 → 要评估性能看 `performance.md` → 要上生产看
`tuning.md` 与 `troubleshooting.md`。

---

## 0. 安装

```toml
# Cargo.toml
[dependencies]
ebony = "0.1"
```

要求 **Rust 1.80+**（`__crc32cd` 等 aarch64 内建函数自 1.80 稳定）。
支持 Linux 与 macOS；Linux 上可选 `io-uring` 后端（初始化失败自动降级）。

---

## 1. 快速开始

```rust
use ebony::{Options, WriteBatch, DB};

let mut db = DB::open(Options::new("/data/mydb"))?;

// 写（单条）
db.put(b"user:1001", b"alice")?;
db.delete(b"user:1002")?;

// 写（批量，同一批共享一个 seqno，崩溃恢复时原子可见）
db.write(&[
    (b"user:1003".to_vec(), Some(b"carol".to_vec())),
    (b"user:1004".to_vec(), None), // None = 删除
])?;

// 批量写：整批一个 WAL 记录（崩溃恢复时要么全在、要么全不在）
let mut batch = WriteBatch::new();
batch.put(b"user:1005", b"dave").delete(b"user:1002");
db.write_batch(&batch)?;

// 读
assert_eq!(db.get(b"user:1001")?.as_deref(), Some(b"alice".as_slice()));

// 批量读：逐 key 返回，单个 key 出错不影响其余
let got = db.multi_get(&[b"user:1001", b"user:1002", b"user:1005"]);
assert_eq!(got[0].as_ref().unwrap().as_deref(), Some(b"alice".as_slice()));
assert_eq!(got[1].as_ref().unwrap(), &None); // 已删除

// 运维：看层级/缓存状态，强制压某个区间
let st = db.stats();
println!("L0 文件数 = {}", st.level_files[0]);
db.compact_range(b"user:1000", b"user:2000")?;

// 有序扫描（半开区间 [lo, hi)）；不传区间时用 db.scan() 扫全库
for (k, v) in db.scan_range(b"user:", b"user;")? {
    println!("{} = {}", String::from_utf8_lossy(&k), v.len());
}

// 刷盘 + 关闭（drop 也会关，但显式 close 能拿到错误）
db.flush()?;
db.close()?;
```

最小可用配置就是 `Options::new(path)`——**默认值即生产值**，不需要调参。

---

## 2. 默认值表（09 篇 §2，实现即事实源）

`Options::new()` 的默认值由 `ebony/tests/options_defaults.rs` 逐项锁定，
任何无意改动都会让测试变红。

### 2.1 基础

| 字段 | 默认 | 说明 |
|---|---|---|
| `create_if_missing` | `true` | 目录里没有库时自动创建（**DD-038**：与 09 篇原表不同） |
| `error_if_exists` | `false` | 已有库时不报错，直接打开（**DD-038**） |
| `max_batch_bytes` | 64MB | 单次 `write` 的键值总字节上限，超限直接拒绝 |
| `write_buffer_bytes` | 64MB | memtable 上限（Arena 块容量之和；多 writer 分片时是总量预算） |
| `sync_writes` | `true` | 每次写都 `fdatasync`（DD-008） |
| `block_bytes` | 16KB | SST 数据块大小，必须是 4KB 倍数 |
| `bloom_bits_per_key` | 10 | bloom 位数/键（约 1% 假阳率） |
| `inline_max_bytes` | 512 | 不超过该长度的 value 内联进 LSM，超过走 vLog |
| `vlog_enabled` | `true` | 按值大小自动分离：> `inline_max_bytes` 的 value 走 vLog（见 §3） |
| `target_file_bytes` | 32MB | 输出文件目标大小，超过在 key 边界切分 |
| `compaction_enabled` | `true` | 是否允许 compaction（DD-032）：`false` 时不做任何重写，L0 到 Stop 水位就**拒绝写入**并报错 |
| `background_compaction` | `true` | L0 到 soft 水位后交给后台 worker（DD-127）；`false` 退回"只在 Stop 水位由写者同步压"。需要确定性的故障注入测试可关掉 |
| `table_cache_open_files` | 1024 | table cache 的 fd 上限（DD-016） |
| `resident_max_level` | 2 | 该层及更浅层的 reader 常驻不淘汰 |
| `vlog_mmap_advice` | `None` | vLog 段映射预读建议；`None` = 跟随 `mmap_advice` |
| `vlog_open_segments_max` | 256 | vLog reader 段句柄/mmap 缓存上限（0 = 不限） |
| `write_memtables` | 1 | 活跃 memtable 分片数（1/2/4/8/16；0 = 自动按核数） |
| `io_rate_limit_bytes_per_sec` | 256MB/s | 后台 IO 带宽上限，0 = 不限速 |

### 2.2 层级（`options.levels`）

| 字段 | 默认 | 说明 |
|---|---|---|
| `max_level` | 7 | 层数上限 |
| `level_multiplier` | 10 | 每层容量倍数 T |
| `base_level_bytes` | 256MB | L1 目标容量 |
| `l0_soft_files` | 8 | picker 立即响应水位 |
| `l0_slow_files` | 20 | 写减速水位 |
| `l0_stop_files` | 36 | 写阻塞水位 |
| `max_compaction_bytes` | 4GB | 单次 compaction 输入上限 |
| `level_kinds` | `[]` | 每层组织方式，空 = 全部 `Leveled`（见 §4） |
| `tiered_runs` | 4 | tiered 层允许的 run 数 |
| `fifo_max_bytes` | 0 | fifo 层容量上限，0 = 不限 |
| `trivial_move` | `true` | 单文件 + 下层无重叠时零字节下推 |

### 2.3 vLog（KV 分离）

| 字段 | 默认 | 说明 |
|---|---|---|
| `vlog_segment_bytes` | 512MB | 单段大小；段满滚动新段（只要求 ≥ 2 个 block，小段 16/32MB 可用） |
| `vlog_gc_threshold` | 0.20 | 单段垃圾率超过它就进入 GC 候选（也参与自动 GC/活跃段早封） |
| `vlog_gc_min_bytes` | 512MB | 全局垃圾量底线，低于它不启动 GC |
| `vlog_gc_auto` | `false` | 常驻后台自动 GC（按垃圾率/空间放大触发，不要求静默空闲） |
| `vlog_gc_idle_ms` | 3000 | 空闲快路径判据 + 后台 GC 轮询周期（ms） |
| `vlog_compression` | 0 | 逐条写压缩（0 关 / 1 zstd），默认关 |
| `vlog_cold_compression` | 1（带 zstd 构建） | GC 冷搬迁时压缩（热写路径零成本）；无 zstd 构建为 0 |
| `vlog_dedup` / `vlog_cdc` / `vlog_delta` | 0 | 内容感知编码，默认关（由负载决定，见 tuning §2.13） |

### 2.4 按层压缩与 bloom

| 字段 | 默认 | 说明 |
|---|---|---|
| `level_compression` | `[0,0,3,3,3,3,3,3]` | 每层 zstd 级别，0 = 不压缩（L0/L1 不压，延迟敏感） |
| `level_bloom_bits` | `[]` | 每层 bloom 位数，空 = 全部沿用 `bloom_bits_per_key` |

---

## 3. KV 分离（`vlog_enabled`，默认开）

**默认就是按值大小自动选择**：`≤ inline_max_bytes`（512B）的值内联，超过的落到 vLog
段、LSM 里只留 16B `ValueRef`。所以只有"值在 512B~1KB 之间、又想内联"这类场景才需要动它：
调大 `inline_max_bytes` 即可，不必整个关掉。

> 语言差异：Rust `Options::new()` 与 C 的 `ebony_db_open` / `ebony_options_new()`
> 默认 `vlog_enabled = true`。**Go 的 `ebony.Options{}` 零值会把 `VlogEnabled=false`
> 显式传给引擎**，需要 `ebony.Options{VlogEnabled: true}` 才与 Rust 默认一致
> （C 的 `ebony_db_open_v2` 同样按传入的 `vlog_enabled` 取值）。

| 负载 | 建议 | 理由 |
|---|---|---|
| value < 512B | 默认（自动内联） | 分离对它们不生效 |
| value 512B ~ 1KB | 调大 `inline_max_bytes`，或 `vlog_enabled=false` | 内联省一次随机读 |
| value 4KB 左右 | 默认 | 写放大显著下降（LSM 只搬 16B 引用） |
| value > 64KB | 默认 | 不分离会把 SST 撑爆、compaction 巨慢 |
| `sync_writes=true` 且写入密集 | 按需关 | vLog 要先 fsync 段、再 fsync WAL，fsync 次数翻倍（4KB 批写 44k → 27k ops/s） |

开启后：

- 超过 `inline_max_bytes` 的 value 落到 vLog 段，LSM 里只存 16B `ValueRef`；
- 旧 value 变成垃圾，由 GC 按 `vlog_gc_threshold` / `vlog_gc_min_bytes` 回收；
- 读一个分离的 value 需要一次额外的随机读（`db.get` 内部已处理）。

> 注意：`inline_max_bytes` 必须 ≤ `block_bytes / 4`，否则启动校验直接失败。

---

## 4. 层级组织方式（`level_kinds`）

| 取值 | 适用 | 行为 |
|---|---|---|
| `Leveled`（默认） | 通用 | 按 key 区间分层，读放大低（RA ≈ 层数） |
| `Tiered` | 写密集、读少 | 层内合并全部 run，写放大低、读放大高 |
| `Fifo` | TTL / 日志型 | 按写入时间淘汰最老文件（**会丢数据，这是语义**） |

```rust
use ebony::options::LevelKind;

let mut o = Options::new("/data/logdb");
o.levels.level_kinds = vec![LevelKind::Fifo];
o.levels.fifo_max_bytes = 8 * 1024 * 1024 * 1024; // 8GB 上限
```

**Fifo 只能配在 L0**（DD-037）：L0 的文件按时间有序；更深层文件按 key 区间
切分，按时间淘汰会整段删掉某个 key 区间（连同其中最新的值）。配在 L0 以外
启动即报错。Fifo 淘汰时**至少保留最新一个文件**，不会把库删空。

---

## 5. 常用能力：TTL、过期时刻、订阅、快照、备份

### 5.1 逐条 TTL 与"读过期时刻"

```rust
use std::time::Duration;

db.put_with_ttl(b"session:abc", b"...", Duration::from_secs(1800))?;
// 也可直接给绝对时刻（unix 毫秒）：
db.expire_at(b"session:abc", ebony::now_unix_ms() + 60_000)?;

// 拿 value + 绝对过期时刻（None = 永不过期）：
if let Some((v, expires_at)) = db.get_with_expiry(b"session:abc")? {
    // expires_at: Option<u64>，unix 毫秒
}
```

- 过期是**读时不可见**：已过期的 key 与不存在等价（`get` 返回 `None`），
  数据由 compaction 回收（DD-095）。
- 过期时刻**不额外占空间**：它编码在 value 的前 8 字节里，`get` 会剥掉。
- 批量写用 `WriteBatch::put_with_ttl`（相对 TTL，提交时折算成绝对时刻）。

### 5.2 变更订阅

```rust
let sub = db.subscribe_prefix(4096, true, b"order:")?;  // 队列 4096，带 value
loop {
    let Some(batch) = sub.recv_timeout(Duration::from_secs(1)) else {
        if !sub.is_active() { break; }   // 超时则继续等，close 后退出
        continue;
    };
    for ch in &batch.changes {
        // ch.key / ch.kind / ch.value（include_values=false 时为 None）
    }
}
```

`subscribe(buffer, include_values)` 订阅全量；`subscribe_prefix` 在**引擎内**按 key
前缀过滤，所以 `dropped_events()` 只统计"该投递却被队列挤掉"的批次（DD-124）。
生产上务必把它接进监控：非零说明消费跟不上。

### 5.3 快照扫描与反向遍历

```rust
// 正向：游标内部持快照，扫描期间写入不影响结果
let mut cur = db.scan_cursor(b"user:", b"user;");
loop {
    let batch = cur.next_batch(1000)?;
    if batch.is_empty() { break; }
}

// 反向：按键降序（M3）
let mut rev = db.scan_cursor_rev(b"user:", b"user;");
loop {
    let batch = rev.next_batch(1000)?;
    if batch.is_empty() { break; }
}

// 只取 key 不取 value（DD-123）：引擎不读 vLog、不验 CRC
let snap = db.scan_snapshot();
let (rows, _more) = db.scan_page_key_only_with(
    &snap, Some(b"user:"), None, Some(b"user;"), 1000, /*key_only=*/true,
)?;
```

`ScanCursor` / `RevScanCursor` 每批之间释放读锁，写线程能插进来；峰值内存与批大小
成正比，与区间大小无关。C ABI / Go 侧的快照游标同样支持反向与 key-only（见
[`multilang.md`](multilang.md) §3.12）。

### 5.4 备份与恢复

```rust
db.backup_to(Path::new("/backup/ebony-2026-12-17"))?;      // 在线热备
DB::restore_from_dir(src, dst)?;                          // 恢复到新目录
```

备份是"manifest + 仍被引用的 SST/vLog 段"的一致快照（M2），可以在写入进行中执行。

---

## 6. 运维工具

### 6.1 `ebony-inspect`

```bash
ebony-inspect verify   /data/mydb   # 10 项一致性检查，0=健康 1=有问题 2=用法错
ebony-inspect stats    /data/mydb   # 层级/文件数/字节数/段统计
ebony-inspect manifest /data/mydb   # 打印当前 manifest 的编辑序列
ebony-inspect segments /data/mydb   # vLog 段状态与垃圾率
ebony-inspect sst      /data/mydb <sst_id>   # 单文件块级详情
```

`verify` 检查项：manifest 可解析、CURRENT 指向有效 manifest、引用的 SST 都存在、
SST footer/索引/bloom 可解析、SST 内 key 有序、vLog 段引用有效、无孤儿 `.tmp`、
seqno 单调。

### 6.2 指标

```rust
let m = db.metrics();
println!("{}", m.render_prometheus()); // Prometheus 文本格式
```

21 个 counter + 7 个 gauge，含 `compaction_write_amp()` 等派生量。
关键指标：写放大（`sst_bytes_written / user_bytes_written`）、stall 次数、
vLog 活/垃圾字节。

### 6.3 代价模型与建议器

```rust
let report = ebony::cost::estimate(&opts, workload);
for s in ebony::cost::suggest(&opts, &report) {
    println!("{}", s); // 例如"WA 偏高：考虑开 vLog 或调大 level_multiplier"
}
```

事前算 WA/SA/RA，避免"上线后才发现写放大 30 倍"。

---

## 7. 已知边界

| 边界 | 说明 |
|---|---|
| 单写者 | **读可并发、写要串行**：`DB` 用一把独立写锁（`write_mu`）串行化写者，`get`/`scan` 等只碰读锁，**多线程读没问题**；多线程写请由调用方串行化。详见 [`tuning.md`](tuning.md) §6 与 DD-125 |
| 读不被写阻塞 | flush 的 SST 落盘、compaction 的重写都在 `core` 写锁**之外**执行，读者只在"提交 bookkeeping"的短临界区等待（DD-125）。大批次写入不会把读延迟拖到秒级 |
| 单 flusher | 同一时刻只有一个 memtable 在 flush（DD-015 的新鲜度模型依赖它） |
| 一个压缩 worker | compaction 由引擎自己的 `ebony-compaction` 线程做（DD-127）；flush 仍在**调用方的写线程**上执行。`db.flush()` 会等后台把积压压完才返回，所以它的语义仍是"返回即落盘、L0 已处理" |
| TTL | 支持逐条 TTL（`put_with_ttl` / `expire_at`，DD-095）：过期条目读时不可见、compaction 回收。**没有**"整库/整层过期策略"，日志型负载仍可配合 `Fifo` 层 |
| io_uring | Linux 专属；初始化失败自动降级 `pread`/`pwrite`（08 篇 §3），用 `cargo run -p ebony-io --features io-uring --example backend` 查看实际生效后端 |
| 无事务 | 只保证单批 `write` 的原子可见性（WAL 一条记录），没有跨批事务、没有 SSI 回滚 |

---

## 7.1 出问题了去哪查

错误码速查、写入被 `Stalled` 拒绝怎么退避、数据校验失败怎么处置、备份/监控/升级，
都在 [`troubleshooting.md`](troubleshooting.md)。

---

## 8. 参数校验

`Options` 在 `DB::open` 时**统一校验**，非法组合立刻失败并说清原因，不会
让你运行几小时后才以"性能莫名其妙地差"的形式发现。

```text
参数 write_buffer_bytes 与 block_bytes 冲突：写缓冲（16384）应至少容纳 4 个 block（65536）
```

完整规则表见 [`../design/detailed/09-options-tuning-cost.md`](../design/detailed/)。