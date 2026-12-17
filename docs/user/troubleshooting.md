# 故障排查与运维

按"现象 → 先查什么 → 常见原因 → 怎么办"组织。运维动作（备份/恢复/升级）在 §5。

---

## 1. 错误码速查

错误码**只增不改、永不复用**（DD-080），可以安全地写进你的监控告警规则。

| 码 | 名称 | 含义 | 可重试 | 典型处置 |
|---|---|---|---|---|
| 1 | `Io` | IO 层失败（ENOSPC / EIO / 权限） | 视情况 | 查磁盘空间、权限、dmesg |
| 2 | `Manifest` | manifest 编解码或提交失败 | 否 | 查磁盘损坏；必要时从备份恢复 |
| 3 | `Wal` | WAL 读写或校验失败 | 否 | 见 §3.1 |
| 4 | `Sst` | SST 读写或校验失败 | 否 | 见 §3.2 |
| 5 | `Vlog` | vLog 读写或校验失败 | 否 | 见 §3.3 |
| 6 | `Compaction` | compaction 失败 | 否 | 看 `last_stall_event()`；多为 IO 错 |
| 7 | `Corrupt` | 结构性不一致（引用的文件缺失等） | 否 | 立即 `ebony-inspect verify` |
| 8 | `InvalidOptions` | 参数非法 | 否 | 按错误消息改参数 |
| 9 | `ReadOnly` | 库已转只读（不可恢复写故障） | 否 | 读仍可用；重建库或修盘 |
| 10 | `Stalled` | 写入被水位拒绝 | **是** | 退避重试，见 §2.1 |
| 11 | `InternalPanic` | **只在 C ABI 边界**：Rust panic 被兜住 | **否** | 记录日志并上报，这是 bug |

> 码 11 是跨语言专用：引擎自身的错误永远不会映射到它。看到它说明"有 bug，
> 但没让宿主进程崩"——**不要重试**，重试只会重复触发。

---

## 2. 写入变慢 / 写入报错

### 2.1 报 `Stalled`（码 10）

**含义**：L0 文件数超过 `l0_stop_files`（默认 36），引擎主动拒绝写入以保护自己。

**这不是故障，是背压。** 处置顺序：

1. **先退避重试**（指数退避 + 抖动），绝大多数情况几秒内恢复；
2. 持续不恢复 → 说明 compaction 跟不上写入。查：
   ```rust
   let m = db.metrics();
   println!("写放大 = {}", m.compaction_write_amp());
   println!("stall 次数 = {:?}", db.last_stall_event());
   ```
3. 根因通常是：**写入速率 > compaction 吞吐**，或**写放大异常高**。
   降写放大的手段见 [`tuning.md`](tuning.md) §2.1（开 vLog）、§3.1（Tiered 层）。

### 2.2 写入变慢但不报错

| 可能原因 | 怎么确认 | 怎么办 |
|---|---|---|
| compaction 抢 IO | `metrics()` 的 compaction 字节数持续增长 | 调低 `io_rate_limit_bytes_per_sec` 让前台优先；或换更快的盘 |
| 写放大变高 | `compaction_write_amp()` > 5 | 开 vLog / 调大 `level_multiplier` |
| L0 文件多 | `db.l0_file_count()` 接近 20 | 同上 |
| `sync_writes=true` 且盘慢 | 单条写延迟接近 fsync 延迟 | 批量写（`write_batch`）摊薄 fsync；或确认能否关 sync |
| 单批太大 | 批次接近 `max_batch_bytes` | 拆批，建议 100~1000 条/批 |

**批量写是最容易被忽略的优化**：`sync_writes=true` 时，一批 N 条只 fsync 一次，
吞吐能差一个数量级。

### 2.3 报 `InvalidOptions`（码 8）

启动时统一校验，错误消息会直接说清冲突。常见几条：

| 消息片段 | 原因 |
|---|---|
| `inline_max_bytes` 超过 `block_bytes/4` | KV 分离的内联阈值不能超过块大小的 1/4 |
| 写缓冲应至少容纳 4 个 block | `write_buffer_bytes < 4 × block_bytes` |
| `block_bytes` 必须是 4KB 的倍数 | 对齐要求 |
| WAL 上限小于 2×写缓冲 | `wal_file_bytes` 手设太小（DD-085） |
| `Fifo` 只能配在 L0 | 见 DD-037 |

---

## 3. 数据校验失败

这三种错误的共同点：**引擎检测到了数据损坏，并且只影响出问题的那个 key/文件，
不会传染全库**。先别慌，按顺序查。

### 3.1 `Wal`（码 3）

- 单条记录 CRC 不符 → 通常是**掉电时的半截写**，正常恢复流程会截断到最后一个
  完整记录，不该报错；
- 报错说明 WAL 头部/长度字段本身坏了 → 磁盘层面问题，查 `dmesg`；
- **处置**：从备份恢复；没有备份时，`ebony-inspect verify` 看能救回多少。

### 3.2 `Sst`（码 4）

- 块 CRC 不符、footer 解析失败、索引与数据不一致；
- **先跑** `ebony-inspect sst /path <sst_id>` 看是哪一块坏了；
- **处置**：单文件损坏可以尝试删掉该 SST 并重建（会丢这个文件里的数据）；
  多文件损坏基本只能从备份恢复。

### 3.3 `Vlog`（码 5）

- vLog 段里的 entry CRC 不符，或 `ValueRef.len` 与 entry 里的 `vlen` 不一致；
- 后者曾经是一个真 bug 的表现（段 id 复用后读到旧内容，DD-087），现已修复；
  如果在新版本上仍出现，请连同 `ebony-inspect segments` 的输出一起上报；
- **处置**：该 key 读失败但其他 key 正常；GC 会把坏段回收掉。

### 3.4 `Corrupt`（码 7）

结构性不一致，**最严重**。立即：

```bash
ebony-inspect verify /data/mydb   # 10 项检查，1=有问题
ebony-inspect manifest /data/mydb # 看 manifest 编辑序列是否自洽
```

常见原因：手删了目录里的文件、从别的库拷了部分文件、磁盘写丢失。
**处置**：从备份恢复，不要试图手工编辑 manifest。

---

## 4. 读变慢 / 内存异常

### 4.1 命中读变慢

先分清是**引擎慢**还是**缓存不够**：

```rust
println!("块缓存命中率 = {:.1}%", db.block_cache_hit_ratio() * 100.0);
println!("块缓存 = {:?}", db.block_cache_stats());
```

| 命中率 | 判断 |
|---|---|
| > 90% | 缓存够，慢在读路径本身（4KB 大 value 的已知短板，见 [`performance.md`](performance.md) §4.2） |
| 60~90% | 缓存偏小，调大 `block_cache_bytes` |
| < 60% | 工作集远大于缓存，或访问模式极度随机 |

### 4.2 内存持续增长

| 可能原因 | 怎么确认 |
|---|---|
| memtable 未 flush | `db.memtable_bytes()` 接近 `write_buffer_bytes` |
| 块缓存吃满 | `block_cache_stats().bytes_used` 接近 `block_cache_bytes`（这是**预期行为**） |
| table cache 开太多 fd | `db.table_cache_stats()`；查 `lsof` 的 fd 数 |
| 长扫描一次拿全量 | 改用 `ScanCursor` 分批（峰值内存与批大小成正比） |

**块缓存吃满是正常的**——它是缓存，不是泄漏。要限制就调小
`block_cache_bytes`。

### 4.3 长扫描把写入卡住

扫描持读锁，写入要等所有读者退出。大区间扫描会让写入长时间拿不到锁。

**改用游标分批**：

```rust
let mut cur = db.scan_cursor(lo, hi);
while let Ok(b) = cur.next_batch(1000) {
    if b.is_empty() { break; }
    // 每批之间释放读锁
}
```

---

## 5. 运维动作

### 5.1 备份

**不能直接 `cp -r` 正在使用的库**（会拷到半截 WAL / 正在写的 SST）。三种可行方式：

| 方式 | 做法 | 特点 |
|---|---|---|
| 停机拷贝 | `db.close()` 后 `cp -a` | 最简单、最可靠，需要停机 |
| 快照 | 文件系统/LVM 快照 | 秒级、不停机，依赖底层支持 |
| 逐文件拷贝 | 按 manifest 列出的文件清单拷，最后拷 MANIFEST/CURRENT | 可在线做，需要自己实现顺序 |

**恢复**：整目录拷回即可，不需要额外命令。

### 5.2 一致性检查（定期跑）

```bash
ebony-inspect verify /data/mydb
# 0 = 健康  1 = 有问题  2 = 用法错误
```

建议做成定时任务（每天一次），退出码非 0 就告警。10 项检查覆盖：manifest 可解析、
CURRENT 指向有效 manifest、引用的 SST 都存在、footer/索引/bloom 可解析、
SST 内 key 有序、vLog 段引用有效、无孤儿 `.tmp`、seqno 单调。

### 5.3 监控指标

```rust
let m = db.metrics();
println!("{}", m.render_prometheus());  // 直接喂给 Prometheus
```

21 个 counter + 7 个 gauge。**最该盯的四个**：

| 指标 | 阈值建议 | 含义 |
|---|---|---|
| `compaction_write_amp()` | > 10 告警 | 写放大异常，磁盘会被写爆 |
| `last_stall_event()` 非空 | 持续出现告警 | 写入在背压 |
| `block_cache_hit_ratio()` | < 70% 关注 | 缓存不够或访问太随机 |
| `vlog_garbage_bytes / vlog_live_bytes` | > 1.0 关注 | vLog 垃圾过多，GC 可能跟不上 |

### 5.4 磁盘快满

按优先级：

1. **vLog GC 是否在跑**：`db.vlog_stats()` 看垃圾率；必要时手动
   `db.gc_once()` 触发一轮；
2. **空间放大是否失控**：`du -sb` 与 `metrics()` 里的 live 字节对比；
3. **Fifo 层兜底**：日志型负载用 `LevelKind::Fifo` + `fifo_max_bytes` 硬限流；
4. **最后手段**：`compact_range` 全量压一遍（耗时且吃 IO，避开高峰）。

### 5.5 升级

1. 读 `FORMAT_VERSION`（`ebony::FORMAT_VERSION`）：**格式版本不同不能直接打开**；
2. 先备份；
3. 用新版本打开旧库——同版本内向前兼容；跨版本升级路径见 release notes；
4. 升级后跑 `ebony-inspect verify` 与一轮完整压测。

---

## 6. 跨语言特有的坑

| 现象 | 原因 | 处置 |
|---|---|---|
| 崩溃/错读，且只在 Linux 上 | 绑定层把 Go/Python 堆内存交给 C 写 | 用最新绑定；见 DD-089/DD-090 |
| `InternalPanic`（码 11） | Rust 侧 panic 被兜住 | 记录日志上报，**不要重试** |
| 内存泄漏 | 没调用对应的 `*_free` | 每条返回的指针都要 free，见 [`multilang.md`](multilang.md) §2.1 |
| Go 测试单轮过、多轮崩 | GC 时序相关的 cgo 违规 | 必须用 `go test -count=3` 以上验证 |

**Go 用户请注意**：绑定测试默认应该带 `-count=3` 跑。单轮通过完全可能是
GC 时序碰巧——我们就是这么漏掉过两个真 bug（DD-089/DD-090）。

---

## 7. 上报问题请带上这些

1. `ebony::VERSION` 与 `FORMAT_VERSION`；
2. `ebony-inspect stats` 与 `verify` 的输出；
3. `db.metrics()` 的 Prometheus 快照；
4. 出错操作的完整错误码与消息（不是"报错了"）；
5. 能否稳定复现、操作系统与文件系统类型。

---

## 8. 相关文档

- [`performance.md`](performance.md)：性能口径与实测数据
- [`tuning.md`](tuning.md)：参数怎么调
- [`multilang.md`](multilang.md)：跨语言接入与内存所有权规则
- `../design/detailed/README.md`：DD 编号（错误码、默认值、已知偏离的来龙去脉）
