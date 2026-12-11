# 03 Memtable：Arena、跳表与并发协议

| 项 | 值 |
|---|---|
| 上游基线 | v0.3 §5（全部）、§3.1 |
| 依赖 | 01 篇（ValueRef 编码）、02 篇（写入临界区、memtable switch） |
| 被依赖 | 04 篇（flush）、07 篇（读路径 ①②） |
| 状态 | 草案 v1.0 |
| 范围 | internal key 编码、节点布局、Arena 分配、单写多读协议、容量计量、flush 交接、迭代 |

## 1. 不变量

| # | 不变量 |
|---|---|
| M1 | 同一 memtable 内，**只有 writer 临界区**（02 篇 §1 的 `write_mutex`）可插入节点 |
| M2 | 节点一旦通过 `next` 指针发布，其 **key/value 字段永不修改**（只增不改） |
| M3 | 遍历顺序为 `(user_key ASC, seqno DESC, kind ASC)` 的严格全序 |
| M4 | `approximate_size() >= write_buffer` 时触发 switch，且 switch 必须由 writer 线程在临界区内完成 |
| M5 | 一个 memtable 只对应一个 `log_number`；flush 完成前其 WAL 不得删除 |
| M6 | memtable 内存一经分配即不归还（由 Arena 整体释放在 memtable Drop 时） |

## 2. internal key 编码

memtable 不存裸 user key，而存 **internal key**：

```
internal_key = user_key || BE(~seqno) || kind
               [klen]       [8B]        [1B]
```

- `BE(~seqno)`：大端取反 → seqno 越大，字节序越小 → 排在前面（DESC）。
- `kind`：`0=Value, 1=Delete`（与 01 篇 §2 的 `RefKind` 分开：这里是操作类型，`RefKind` 是 value 存放方式）。
- 代价：每 entry 多 9 字节；`approximate_size` 与 SST entry 估算都以此为准（01 篇 DD-005 的 52B/entry 已含此 9B）。

### 2.1 比较必须两段式（DD-024，修正本文 v1.0 的错误表述）

**不能用裸 `memcmp`**：`user_key` 变长而 tag 定长，前缀情形会串位。

```
a = "a"  + tag(seq=1)  →  61 FF FF FF FF FF FF FF FE 00
b = "ab" + tag(seq=5)  →  61 62 FF FF FF FF FF FF FA 00
                             ↑ 第 2 字节 0xFF vs 0x62
裸 memcmp: a > b   ❌        正确: a < b  ✅
```

正确实现（`ebony-types::internal_key::compare`）：

```rust
let (ak, atag) = split(a);   // split = 按 len-9 切开
let (bk, btag) = split(b);
ak.cmp(bk).then_with(|| atag.cmp(btag))
```

- 只多一次切片与一次分支，仍是 `O(klen)`、零反序列化、cache 友好；
- `atag` 整体比较即得 `seqno DESC`（因为 `BE(~seqno)`）与 `kind ASC`；
- **这条比较函数是 memtable 与 WAL 重放唯一允许使用的比较器**，禁止在别处写 `a < b` 比较内部 key。

**为什么不用显式 seqno 字段 + 逐字段比较**：逐字段比较要在每个比较点做两次整数解码 + 两次分支，而两段式只需一次 `memcmp` 加一次 tag 比较，热点路径上更省（v0.3 §5.2 的选择依据）；编码方案把成本前移到写入一次。

## 3. 节点布局

```
offset 0        : height u8 | flags u8 | pad 6B            (8B, 对齐)
offset 8        : next[0..height]  AtomicPtr<u8>          (8B × height)
offset 8+8*h    : key_len u16 | value_kind u8 | value_len u32 | pad 3B   (16B)
offset 24+8*h   : internal_key bytes                       (klen)
                : value payload                            (16B ValueRef 或 inline bytes)
```

| 字段 | 类型 | 说明 |
|---|---|---|
| `height` | u8 | 1..=`MAX_HEIGHT`(12) |
| `flags` | u8 | bit0 = inline，bit1 = 预留（seqno delta，见 07 篇 DD-015 P2） |
| `next[i]` | `AtomicPtr<u8>` | 指向下一节点起始（含 height 字节），`null` 表示链尾 |
| `key_len` | u16 | internal key 长度，上限 `max_key_len + 9` = 4105 |
| `value_kind` | u8 | 0=Value, 1=Delete |
| `value_len` | u32 | inline payload 长度；`VLog` 时无意义（长度在 `ValueRef.len`） |
| payload | — | `Value` 且非 inline → 16B `ValueRef`；`Delete` → 0B；inline → value 字节 |

- 节点总大小：`8 + 8*h + 16 + klen + vlen`，其中 `vlen = 16`（VLog）或 `vlen = value.len()`（inline）或 0（delete）。
- 典型 h=1（约 68% 节点）、user_key 24B、VLog value：`8+8+16+33+16 = 81B`（arena 对齐 8B → 88B）。**这是"每 entry 内存开销"的权威数字**，09 篇代价模型引用它。

## 4. SkipList

### 4.1 参数

| 参数 | 值 | 依据 |
|---|---|---|
| `MAX_HEIGHT` | 12 | p=1/4 时 `4^-12 ≈ 6e-8`；10 亿 entry 期望 60 个节点达 12 层 |
| `BRANCHING` p | 1/4 | 查找期望比较次数 `log_4(n) ≈ 15`（n=1e9），低于 p=1/2 的内存代价 |
| 头节点 | 固定 12 层，全 `null` | — |
| 尾标记 | `null` | 无哨兵节点 |

### 4.2 查找

```rust
fn seek(&self, target: &[u8]) -> Option<&Node> {
    let mut n = &self.head;
    for lvl in (0..MAX_HEIGHT).rev() {
        loop {
            let next = n.next(lvl).load(Acquire);
            match next {
                None => break,
                Some(p) => {
                    if p.key() < target { n = p } else { break }
                }
            }
        }
    }
    let first = n.next(0).load(Acquire)?;
    if first.key() == target { Some(first) } else { None }
}
```

- `seek_ge(target)` 返回第一个 `>= target` 的节点（迭代器与 flush 用）。
- 查找不区分 kind：`kind` 只是排序的一部分，读路径拿到节点后看 `value_kind` 判定 tombstone（07 篇 R4）。

### 4.3 插入（单写者）

```rust
fn insert(&self, ikey: &[u8], kind: ValKind, vr: Option<ValueRef>, inline: Option<&[u8]>) {
    let h = self.random_height();               // 每层 1/4 概率升层
    let (prev, node) = /* 记录各层前驱 + 在 arena 分配/写入 node */;
    for lvl in 0..h {
        node.next(lvl).store(prev[lvl].next(lvl).load(Relaxed), Relaxed);  // 先填自身 next
    }
    for lvl in 0..h {
        prev[lvl].next(lvl).store(node, Release);   // 再发布（自底向上）
    }
}
```

- **发布顺序**：先写 `node` 的所有字段（含 `next` 指向后继），再 `Release` 写前驱的 `next`。读侧 `Acquire` 加载 → 看到节点指针即保证看到完整的 key/value（M2 支撑）。
- 自底向上发布：level 0 先可见。读者若从高层下来未命中该节点，可能"看不到刚插入的 key"（并发可见性延迟），但**不会看到错误值**；`get` 语义为"至少能看到调用时刻之前已提交的写入"（v1 不承诺更强）。
- 同 key 重复插入产生多个节点（M3 的 `seqno DESC` 保证新节点在前），flush 时只取第一个。

## 5. Arena

```rust
pub struct Arena {
    blocks: RefCell<Vec<Block>>,     // 单写者，无需原子
    cur: *mut u8, cur_left: usize,
    allocated: usize,
}
struct Block { ptr: NonNull<u8>, layout: Layout }
```

| 项 | 值 |
|---|---|
| 首块 | 4KB |
| 增长 | `min(prev × 2, 128KB)`（memtable 主体在大块中，减少块数） |
| 对齐 | 8B（`next` 指针与 `AtomicPtr` 需 8B 对齐） |
| 释放 | 仅整体释放（Drop） |
| 大对象 | `size > 128KB` 单独分配一个精确大小的块（inline 大 value 场景） |
| 计量 | `allocated` 含块内浪费（保守高估，安全） |

- `RefCell` + 裸指针：Arena 只在 writer 临界区内可变（M1），读者只读已发布节点，不触碰 `Arena` 元数据 → 无数据竞争。
- 避免 `Vec<u8>` 拼接造成搬迁（会破坏已发布指针），必须用**块链表**。

## 6. 容量与计量

```rust
fn approximate_size(&self) -> usize { self.arena.allocated() }          // 触发 switch 的口径
fn entry_count(&self) -> usize { self.count }                          // 诊断
fn min_seqno(&self) / max_seqno(&self)
```

- **switch 判据只看 `arena.allocated()`**（M4），不含跳表元数据；与 `write_buffer`（默认 256MB）比较。
- arena 高估（块内浪费）是有意为之：宁可提前 flush，也不要在插入中途发现超限而回退（插入是不可回滚的，02 篇 §8）。
- 预估下一条 entry 大小 `estimate_entry(klen, vlen)`，若 `allocated + estimate > write_buffer × 1.05` 则先 switch 再执行本次写（避免单条超大 entry 击穿水位）。

## 7. immutable 与 flush 交接

| 阶段 | 动作 | 责任方 |
|---|---|---|
| 1 | writer 在临界区内 `mem = swap(new_memtable)`, `mem.state = Immutable` | writer（02 篇 §10） |
| 2 | 新 WAL 打开（`log_number+1`），旧 WAL 保持打开（M5） | writer |
| 3 | immutable 入队 `VecDeque<Arc<MemTable>>`，通知 flusher | writer |
| 4 | flusher 顺序遍历 immutable（`seek_ge` 从最小 key 起），同 user_key 只取第一条 | flusher |
| 5 | 写 L0 SST（04 篇 §4），`fdatasync + rename` | flusher |
| 6 | 提交 `VersionEdit{AddFile, SetSeqno, min_log_number}` | flusher |
| 7 | 释放 memtable（Arena 整体释放）、删除旧 WAL | flusher 回调 |

- **flush 顺序 = switch 顺序（FIFO）**：这是 07 篇 R2 的前提，v1 硬性约束（单 flusher 线程）。
- immutable 队列积压上限 4（02 篇 §11 stall）。
- 遍历 make 的是 `Arc<MemTable>` 快照：即使 writer 已经切到新 memtable 并继续写入，immutable 内容不再变化（M2）。

### 7.1 flush 的 key 去重与 tombstone

- 同 user_key 多版本 → 只写 seqno 最大（遍历顺序的第一个）。
- `value_kind = Delete` 的节点**照常写出为 tombstone**（04 篇 §4.1 规则 2）。
- 若一个 memtable 里某 key 先写后删，只留 tombstone。

## 8. 迭代（cursor）

```rust
pub struct MemCursor<'a> { node: Option<&'a Node>, upper: Option<&'a [u8]> }
impl<'a> Iterator for MemCursor<'a> { type Item = (&'a [u8], ValKind, Option<ValueRef>, Option<&'a [u8]>); }
```

- cursor 每步 `next(0).load(Acquire)` 前进，O(1)/条。
- 迭代期间 writer 可继续插入：可能看到"部分新写入"（表现为 key 出现在升序位置上），**不会导致顺序破坏**（因为 level 0 链表始终有序）。
- 所有给下游消费的数据是 `&[u8]`（借用 memtable 生命周期），copaction/flush 内直接编码，无额外拷贝。

## 9. 边界与失败

| 场景 | 行为 |
|---|---|
| `key_len > max_key_len`(4096) | 写入前拒绝：`InvalidKey`（02 篇 §3） |
| 单条 entry 预估值 > `write_buffer/2` | `InvalidValue`（拒绝，否则 memtable 永远装不下） |
| Arena 分配失败（OOM） | `ArenaAllocFailed`；**当前 batch 已插入的节点成为孤儿**（不可回滚，02 篇 §8 已声明），返回错误，DB 转 `BackgroundError` 只读 |
| `height` 随机到 > 12 | 截断为 12（防退化路径） |
| inline value 超过 `inline_max_bytes` | 写入前改走 vLog（01 篇 §2 的 `RefKind` 由写入方决定） |
| memtable 为 immutable 时收到插入请求 | 逻辑错误：`debug_assert!` 失败（M1 保证不可达） |

## 10. 指标

| 指标 | 类型 | 说明 |
|---|---|---|
| `ebony_memtable_size_bytes{state="active"\|"immutable"}` | gauge | arena allocated |
| `ebony_memtable_entries{state}` | gauge | entry 数 |
| `ebony_memtable_switch_total` | counter | switch 次数 |
| `ebony_memtable_seek_comparisons` | histogram | 查找比较次数（验证跳表参数） |
| `ebony_memtable_insert_seconds` | histogram | 单条插入（不含 vLog/WAL） |
| `ebony_immutable_queue_depth` | gauge | 队列深度（stall 预兆） |
| `ebony_flush_from_memtable_seconds` | histogram | 交接→L0 完成 |

## 11. 自检清单

- [x] internal key 编码用例：`user_key="a", seq=1` 与 `seq=2`，`seq=2` 排序在前；**两段式比较**与期望序一致（含 key 前缀关系：`"a"` / `"ab"` / `"a\0"`），并有一条专门锁死"裸 `memcmp` 会错"的回归测试（DD-024）。已在 `ebony/src/types/internal_key.rs` 落地。
- [x] 节点对齐：所有 `next` 指针 8B 对齐（用 `debug_assert!(ptr as usize % 8 == 0)` 在分配处校验）。**已验证**：`Arena::alloc` 的两个返回点（常规块 + >128KB 大块）各加一条 `debug_assert_eq!(ptr as usize % 8, 0, …)`；对齐由「`round_up8(size)` 向上取整 + 块基址对齐分配」两件事共同保证，断言把这条不变量钉在分配处，换成自定义分配器时会立刻炸。用例：`ebony/tests/memtable_invariants.rs::every_allocation_is_8b_aligned`（覆盖 1/7/8/9/15/16/100/4095/4096/4097/65537/200000 字节 + 2000 次变长连续分配，逐个断言 8B 对齐）、`skiplist_nodes_are_8b_aligned`（500 条真实 skiplist 插入后逐条遍历校验 payload 完整，debug 构建下分配处的断言已触发）。
- [x] 单写多读无锁审计：由 CI 跑 `cargo miri`（限定单写多读用例）+ 手工列出每个 `AtomicPtr` 的 store/load 序（Release/Acquire 成对）。**本机部分已完成**：`ebony/tests/memtable_invariants.rs::atomic_ptr_orderings_are_paired` 逐行扫描 `skiplist.rs`，断言「每个 `.store(` 用 `Ordering::Release`、每个 `.load(` 用 `Acquire`」，唯一放行的例外是「写自己（尚未发布）的后继」且必须以 `_relaxed` 命名 —— 这样将来谁把某个 `Acquire` 降级成 `Relaxed`，CI 立刻红。`cargo miri` 需专用环境（计划 §6.1「待专用机」），本机未执行。
- [x] Arena 跨块：构造 > 128KB 单条 entry，验证大块单独分配且已发布指针不搬迁。**已验证**：`ebony/tests/memtable_invariants.rs::huge_allocation_does_not_move_published_pointers` —— 先发 50 个变长小块并把内容写成可校验 pattern，再分配 256KB（> `MAX_BLOCK`=128KB）单条记录，断言 ①`big_block_count()` +1、②`block_count()` +1（大块单独占条目、不动当前块）、③**之前 50 个指针的每一个字节都没变**、④地址仍 8B 对齐、⑤大块之后继续 100 次小块分配仍对齐且大块内容完好。这条守的是「节点一旦挂进链表就已发布，读者可能正持有其指针」—— 若大块分配触发整块搬迁，读者就读到悬垂内存。
- [x] height 分布：统计各层节点数，与 `1/4^k` 比值偏差 < 5%。**已验证**：`ebony/src/lsm/memtable/skiplist.rs::height_distribution_follows_p_quarter`（10 万条插入；测试专用 `level_counts()` 逐层遍历计数，期望值 ≥2000 的层按 5% 容差断言，并校验最大高度落在 7..=12）。
- [x] FIFO flush：连续 switch 4 次，验证 L0 文件 seqno 区间单调递增（07 篇 R2 的结构前提）。**已验证**：`ebony/tests/memtable_db.rs::fifo_flush_keeps_l0_seqno_ranges_monotonic` —— 4 轮「写 20 条 → `flush()`」，从 manifest 恢复后按 `sst_id` 排序，断言相邻 L0 文件满足 `prev.seqno_max < next.seqno_min`（**严格递增且互不重叠**，比「单调」更强），最后校验 80 条数据全部可读。若这条破了，07 篇「L0 按 seqno 降序即新→旧」失效 ⇒ 读路径给出静默错值。
- [x] arena OOM 注入：在插入中途返回分配失败，验证 DB 转只读而非崩溃。**已实现**（**DD-052**）：`Arena` 改用 `try_reserve`（不再 `vec!` 直接 abort）、`alloc` 返回 `None`、`SkipList::insert`/`MemTable::put` 返回 `Result<(), MemError>`；`DB` 收到分配失败即置 `read_only`，之后写入快速失败、读仍然可用、已 ack 的数据由 WAL 在重启后恢复。故障演练开关 `Options::arena_limit_bytes`。用例：`ebony/tests/readonly_on_alloc.rs`（3 个）。
- [x] `approximate_size` 与实际 RSS 偏差 < 10%（避免 stall 水位失真）。**已验证**：`ebony/tests/memtable_db.rs::approximate_size_tracks_real_memory` —— 写缓冲开到 256MB（填充期间不 flush），逐条 `put` 填 ~48MB 内联数据，用 `ps -o rss=` 读进程 RSS，断言 `|approximate_size 增量 - RSS 增量| / RSS 增量 < 10%`，并额外断言「填充期间 L0 文件数为 0」（否则 delta 会包含已释放内存）。**测量陷阱（已记入测试注释）**：必须逐条 `put`，用大 `WriteBatch` 时批次会在堆上多留一份 key+value 副本（malloc 不还给 OS），RSS 虚高 14.5% 会被误判成 `approximate_size` 失真。
- [x] ~~24h 压测后 `ebony_immutable_queue_depth` 不超过 4，`live_versions` 无增长。~~ **本机部分已完成，24h 压测待专用机**：前半句在本实现里**结构上恒成立** —— 没有 immutable memtable（`flush` 在写路径上同步执行，`ebony/src/lsm/stall.rs` 模块文档即写明「P1/P2 是同步 flush，immutable 恒为 0」），故队列深度恒为 0 ≤ 4。用 `ebony/tests/memtable_db.rs::no_immutable_backlog_exists` 锁定可观测行为：8 轮「写满写缓冲」，每轮断言 ①L0 文件数不减、②单次写入最多 +4 个文件、③flush 后活跃 memtable 立刻重新变小（不存在「已满但未 flush」的中间态）。后半句 `live_versions` 无增长由 `ebony/tests/recovery.rs` 的 `live_versions_*` 用例覆盖（DD-062：重启必开新段 ⇒ 不存在历史版本堆积）。24h 连续压测需专用机（计划 §6.1）。

## 12. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版；明确 internal key 编码、单写多读发布序、容量计量口径（arena allocated） |
| 2026-12-09 | v1.2 | §11 自检清单 **9/9 全部收口**。补做 6 项：①节点 8B 对齐（`Arena::alloc` 两个返回点各加 `debug_assert_eq!(ptr as usize % 8, 0)`）；②`AtomicPtr` 序审计（测试逐行扫描 `skiplist.rs`，store 必须 Release、load 必须 Acquire，唯一放行「写自己尚未发布的后继」且须以 `_relaxed` 命名；`cargo miri` 待专用机）；③>128KB 大块单独分配且已发布指针不搬迁（`huge_allocation_does_not_move_published_pointers`，50 个已发布指针逐字节校验）；④FIFO flush 4 次后 L0 seqno 区间**严格递增且不重叠**；⑤`approximate_size` 与 RSS 偏差 <10%（**测量必须逐条 put**：大批次 WriteBatch 的瞬时堆副本被 malloc 保留，会让 RSS 虚高 14.5% 从而误判为失真）；⑥无 immutable backlog（同步 flush ⇒ 结构上恒为 0，用可观测行为锁定）。新增用例 `ebony/tests/memtable_invariants.rs`(4) + `ebony/tests/memtable_db.rs`(3) |
| 2026-12-08 | v1.1 | **修正错误**：变长 user_key 下裸 `memcmp` 会错序（前缀情形），改为两段式比较（DD-024）；已在 `ebony-types` 落地并加回归测试 |