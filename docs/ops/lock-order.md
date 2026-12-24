# Ebony 锁序（12 篇 §11 第 6 项）

## 并发模型（M0 多语言改造后）

`DB` 是**读侧并发 + 写侧单写者**，且写者有两把锁（DD-125），另有后台 compaction
worker（DD-127）：

```text
DB { bg: Option<Worker>,
     core: Arc<RwLock<Core>>, dir: PathBuf, write_mu: Mutex<()>, compact_mu: Arc<Mutex<()>> }
     ├── 读（get / multi_get / scan / scan_range / 各类统计）→ core.read()  ⇒ 多读并发
     ├── 写（put / delete / write / flush / compact_range / gc_once）
     │     → write_mu.lock() 串行化写者
     │     → core.write() 只在"追加 WAL + 写 memtable + 提交 bookkeeping"短持
     │     → flush / compaction 的 SST 落盘与重写在两段短锁**之间**执行
     └── 后台 worker（ebony-compaction 线程）
           → 不取 write_mu（写者可以持 write_mu 等它做完）
           → 每轮持 compact_mu → 短持 core.write()（prepare / commit）→ 锁外 compact_run
```

`write_mu` 存在的唯一目的：把 flush / compaction 的长 IO 移出 `core` 写锁，
让读者只在毫秒级以下的短临界区里等待。它**不影响**读路径，因此读路径永远只碰
`core` 读锁。`compact_mu` 存在的唯一目的：**版本只能有一个推进者** —— 后台
worker 与手动维护（`compact_range` / `drop_range` / `drop_prefix` / `backup_to*` /
`recount_vlog` / `gc_once` / 显式 `flush` 的同步兜底）若交叉提交，会拿着 prepare
时的过期计划重复删文件。

**为什么不用一把全局 `Mutex`**：那会把读也串起来，`scan` 持锁期间所有读阻塞。
`ebony/tests/concurrency.rs::long_scan_does_not_block_point_reads` 就是这条的守卫
—— 把 `DB::r()` 改成也取写锁，该用例立刻失败（已验证过）。

流式迭代器（F4 `StreamIter`）同样只碰 `core` 读锁：`next()` 每行取一次读锁
（只为读 vLog 与判 TTL，持锁时长与单行同量级），行与行之间不持锁、也不嵌套
其它锁 —— 归并器本身在锁外前进，因此长区间迭代不阻塞写，**不需要新增锁层**。

写锁是**短临界区**（写入 12.8µs 级，见 `docs/bench/2026-12-09-rocksdb-comparison.md`）。
`Core` 内部还有若干**局部锁**（缓存、限速器、缓冲池），都只包住一次容器访问。

即便如此，仍显式规定层级：**只允许从低层号向高层号获取**，反向获取即死锁风险。
每个真实加锁调用都在上一行用 `// LOCK-ORDER: L<n> <名字>` 标注，
`ebony/tests/api_contract.rs::lock_order_is_annotated_and_monotonic` 会校验
「标注完整」+「同一函数内层号非递减」。

> **注意**：该扫描器按字面量识别加锁调用。因此注释与文档里不要写出该调用的字面
> 形式，否则会被误判为未标注站点（这个坑已经踩过一次）。需要提到它时用
> "加锁调用"指代，或把加锁收拢到一个改名后的辅助函数里
> （`TableCache::acquire` 就是这么做的：全文件只剩一处真实加锁站点）。

| 层号 | 名字 | 位置 | 说明 |
|---|---|---|---|
| L0 | `faulty-config` | `ebony/src/io/faulty.rs` | 故障注入配置/文件表（仅测试构建启用） |
| L1 | `db-write-mu` | `ebony/src/db.rs` | `DB` 的写者串行锁（DD-125）；持它做 staged flush / compaction，内部只短暂取 L3 `db-core` |
| L2 | `buf-pool` | `ebony/src/io/buf_pool.rs` | 对齐缓冲池的分桶空闲表 |
| L2 | `db-compact-mu` | `ebony/src/db.rs` | compaction 串行化（DD-127）：后台 worker 一整轮与手动维护操作互斥。与 `bg-state`、`buf-pool` 同层但**互不嵌套** |
| L2 | `bg-state` | `ebony/src/db.rs` | 后台 worker 的标志位 + 条件等待（DD-127）。只在等待/唤醒的瞬间持有，**不持它做 IO、不持它取 `db-compact-mu`** |
| L3 | `db-core` | `ebony/src/db.rs` | `DB` 的 `CoreLock<Core>`（P1-1b 大读者读写锁：读锁共享、写锁串行） |
| L4 | `table-cache` | `ebony/src/lsm/cache.rs` | `TableCache` 内部句柄表（`Mutex<TableCacheInner>`）与**同级快照锁** `snapshot: CoreLock<Vec<Arc<Entry>>>`：读路径只取快照读守卫并二分借用；写路径在持内部 `Mutex` 时取快照写锁重建（固定 L4 inner → L4 snapshot，同层不反向） |
| L5 | `block-cache` | `ebony/src/lsm/cache.rs` | `BlockCache` 的分片 LRU |
| L6 | `vlog-read` | `ebony/src/vlog/reader.rs` | vLog 段句柄缓存（`Mutex<FastHashMap>`）与段映射表（`CoreLock<FastHashMap>`，读路径取读守卫借用映射）；读计数为线程本地槽位原子量，不加锁 |
| L7 | `rate-limit` | `ebony/src/io/rate_limit.rs` | 令牌桶 |
| L8 | `uring` | `ebony/src/io/uring.rs` | io_uring 提交/完成队列 |
| L9 | `read-watermark` | `ebony/src/watermark.rs` | 快照/watch 的读水位注册表（DD-130/DD-131）：`db-core` 内只做一次计数表的增删查，临界区为纳秒级。与 `watch` 同层但**互不嵌套**；它不反向取 `db-core` |
| L9 | `watch` | `ebony/src/watch.rs` | 订阅注册表 L9a（`Registry::lock`）与每订阅队列 L9b（`Inner::push`）：写路径持 `db-core` 时只做非阻塞入队。**固定先 L9a 后 L9b** —— `subscribe` / `publish` / `Subscription::drop` 都是"先拿注册表再拿队列"，反过来（drop 先 `close()` 再摘注册表）会与它们形成 ABBA |
| L10 | `test-sink` | `*/mod tests` 内的计数器 | 测试专用，不参与生产路径 |
| L11 | `wal-sync-mu` | `ebony/src/commit.rs` | 组提交 leader 门（DD-132）：同一时刻只有一个写者做 WAL fsync；轮转 / checkpoint / 关闭经它排空（`draining`）。**fsync 本身不持它** —— leader 置标志后放锁刷盘，再回来收尾 |
| L12 | `wal-sync-mark` | `ebony/src/commit.rs` | 最新 WAL 同步标记（`seqno` / `offset` / 日志号 / 文件句柄 / vLog 同步目标）。追加路径在 `db-write-mu` 内登记一次（短临界区），leader 在 L11 临界区内快照它 |
| L13 | `core-wait` | `ebony/src/core_lock.rs` | `CoreLock` 的读者回退等待 / 写者进出互斥与条件变量（P1-1b）。只在读者回退等待与写者进出时短持，**不包业务临界区**，也不在持它时取其它锁 |
| L14 | `mem-shard` | `ebony/src/db.rs` | P2 多分片 memtable 的每分片写锁（`Mutex<()>`）：同 key 顺序与跨分片并发写入的边界。只在 `db-core` 读守卫（快路径）或写锁（慢路径独占，不取它）内获取 |
| L15 | `vlog-writer` | `ebony/src/vlog/writer.rs` | P2 多活跃段的**每分片**自旋锁（`SpinMutex<Option<Active>>`，按 key 哈希条带）：快路径只锁自己命中的分片做偏移预留（`reserved` 唯一推进），随后**锁外**直接 pwrite 本条字节到该分片段文件，无 leader/follower 等待；慢路径持 `db-core` 写守卫经 `get_mut()` 独占访问，不实际取锁。**全局 `VlogWriter` 锁已移除** |
| L16 | `vlog-stats` | `ebony/src/db.rs` | P2 把 `VlogStats` 从 `Core` 写锁里拆出的计量结构；P2-3 起为 `ShardedVlogStats`（16 个分片各带一把 `SpinMutex<VlogStats>`，按线程条带取片）：垃圾/总量计量。每次只锁一个分片且**不嵌套其它锁**（快路径在 L14/L15/L17 之外单独调用；慢路径持 `db-core` 写锁时也只短暂取对应分片）。旧全局 `Mutex<VlogStats>` 已删除 |
| L17 | `wal-writer` | `ebony/src/db.rs` | P2 把 `WalWriter` 从 `Core` 写锁里拆出的独立 `Mutex`：WAL 追加/轮转检查/页缓存 flush 都在它内完成。快路径**先**单独持 L17 追加 WAL（不出现在 L14/L15 临界区内，避免锁雪崩），释放后再进入 L14 → L15 → L16；分配 seqno 与登记 L12 `wal-sync-mark` 均在它内完成（跨函数固定顺序 L17 → L12） |
| L18 | `vlog-sleep` | 预留（当前未使用） | 已随「快路径 vLog 改为分片锁内预留 + 锁外直接 pwrite」删除组写等待与兜底睡眠锁；编号保留不复用，避免旧引用歧义 |

嵌套关系（低 → 高）：`db-write-mu` → `db-core` → `table-cache` → `block-cache`；
`db-core` → `vlog-read`；`db-core` → `rate-limit`；`db-core` → `watch`
（订阅投递只做非阻塞入队；注册表与队列同级，且不反向获取 `db-core`）；
`db-write-mu` → `wal-sync-mu` → `wal-sync-mark`（组提交，DD-132）。
单条写快路径（`write_memtables >= 1` 均启用；wm=1 时 memtable 与 vLog 均为单分片，
取的是分片数组的下标 0）在 `db-core` **读守卫**内按下列顺序短暂取锁，
各锁互不嵌套：先 `vlog-writer`（L15，只锁命中的条带做偏移预留，pwrite 在锁外）、再
`wal-writer`（L17，在其内分配 seqno、追加 WAL 并登记 L12 `wal-sync-mark`，跨函数固定
顺序 L17 → L12）；随后在**锁外**对 `mem-shard` 做只读乐观检索，再取 `mem-shard`（L14）
做位置校验与挂链（校验失败在同锁内回退完整搜索插入）；vLog 分片统计（L16）与容量提示
均在上述锁释放后单独取/**免锁**完成。
慢路径持 `db-core` 写锁独占（与快路径读守卫天然互斥，不需要暂停协议），
同样只短暂取 L15 / L17、并通过 L16 的分片短暂计量（不嵌套）。
vLog 快路径不再有组写 leader/follower 等待与条件变量（L18 `vlog-sleep` 已删除）。
vLog fsync 与 WAL fsync 都在释放
`db-core` 之后交给组提交。
跨函数的固定顺序是 `db-write-mu` → `db-compact-mu` → `db-core`：手动维护先取
写者锁、再取 compaction 锁、最后短持 `db-core`；后台 worker 只走后两段（它从不取
`db-write-mu`），因此写者持 `db-write-mu` 等 worker 不会形成环。
`buf-pool`（L2）只在 `db-core` 内部被获取，`db-write-mu` 持锁期间允许经
`db-core` 间接取到它。三个 L2 锁（`buf-pool` / `db-compact-mu` / `bg-state`）
彼此**不嵌套**：worker 读 `pending` 用原子量而不是 `bg-state` 锁，正是为了让
它在持 `db-compact-mu` 时不必再取同层锁。

## 临界区纪律

- 临界区内**不得做 IO、不得调用外部闭包**。典型正例：`TableCache::get` 未命中时
  **先放锁做 open**，再重新加锁双检插入（否则会出现"持锁 fsync"这类长临界区）。
- **L4 内部同层嵌套**：`TableCache::publish_snapshot` 在持 `table-cache` 内部锁时取
  `snapshot` 写锁重建快照（L4 → L4，固定先 inner 后 snapshot；读路径只取 snapshot 读守卫，
  从不取 inner）。
- **L4 与 L5 不嵌套**：`TableCache::remove` 先放掉 `table-cache` 锁（连同快照重建），
  再拿 `block-cache` 锁清块 —— 严格分离，因此不存在 L4 → L5 的实际嵌套路径。
- **长 IO 不持 `db-core`**（DD-125）：`DB` 的全部写入口都经 `write_staged`，
  flush / compaction 的 SST 写入与重写在 `core` 写锁之外执行。持 `db-write-mu`
  可以跑长 IO（那正是它的用途），但**永远不持 `db-core` 跑长 IO**。
- 锁中毒不 `unwrap`：`DB` 用 `into_inner()` 继续服务（数据在磁盘上，重启可恢复；
  把库变成"永久不可用"比继续服务更糟），`TableCache` 返回 `Corrupt` 错误。
- **WAL fsync 不持任何写路径锁**（DD-132）：同步写的 fsync 在 `db-write-mu` 与
  `db-core` **都释放之后**执行（`DB::write_staged_mode` 的第 3 步），追加路径只
  做页缓存 flush + 登记标记；leader 的 fsync 同样在 `wal-sync-mu` 之外。
  例外只有两处，且都在写路径之外的维护动作里：轮转 / checkpoint / 关闭持
  `db-core` 时取 `wal-sync-mu` 做排空（L3 → L11），以及 `Inline`（直接调
  `Core::write` 的测试 / 维护路径）与内存模式下的 vLog 段 fsync。`DB` 门面的
  同步写（`Deferred` / `Async`）的 vLog fsync 已移出 `db-core`（P1-3），与 WAL
  同走锁外组提交：leader 先刷 vLog，再刷 WAL，中间触发
  `AfterVlogSyncBeforeWalSync` 崩溃点。

## 变更纪律

新增加锁必须：① 在本文档登记层级；② 在站点上一行加 `// LOCK-ORDER: L<n> <名字>`；
③ 临界区内不得做 IO 或调用外部闭包；④ 优先收拢到单一辅助函数（减少站点数）。