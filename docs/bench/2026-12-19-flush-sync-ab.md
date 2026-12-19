# S1 `flush_sync` A/B：真实盘实测（2026-12-19）

## 1. 结论

| 问题 | 答案 |
|---|---|
| `flush_sync=false` 是否生效？ | **是**。flush 频繁的配置下同步调用 278 → 137（−51%），吞吐 +14.8%，P99 27 µs → 4.6 µs |
| 默认配置（vLog 分离 + 64 MB memtable）的 `fillseq` 是否变快？ | **没有**。中位 18,792 → 18,666 op/s（−0.7%，在噪声内） |
| 0.13× 的根因是不是"每 flush 一次 fsync"？ | **不是**。默认配置下全库只有 1 个 SST、13 次 fdatasync，fsync 总计 96 ms，占 8.75 s 的 **1.1%** |
| 计划里 `fillseq` 中位 ≥0.8× RocksDB 的验收 | **未达到**（0.12×）。按计划"达不到就如实记录上限"，不放宽语义 |

默认配置的瓶颈不在持久化，而在 **vLog 顺序追加在这块盘上的写入速率**：进程 CPU 只花
0.67 s，墙面 7.63 s，其余睡眠发生在内核脏页限流里（4,262 次主动换出 ≈ 830 MB / 195 KB），
即写多少字节就要等盘写多少字节。RocksDB 那侧的 160k op/s 是"写进 page cache 就返回"，
写回发生在测量窗口之外——这与 2026-12-18 报告的判断一致，但**"ebony 慢在 fsync"这一条被本轮
数据推翻**：把 fsync 全关掉，时间几乎不变。

## 2. 环境与方法

- 机器：`192.168.1.93`，Ryzen AI 9 HX 370 / 27 GB / WD SN540 NVMe / ext4（LVM，`noatime`）
- 同二进制（sha256 `34460d2d39d7f651144335719bb0141e76d4652dbb40ef9a1077da70d19a2c58`），
  `taskset -c 18` + `nice -n -20`，单线程
- 每轮前：`rm -rf` 库目录 → `sync` → `echo 3 > /proc/sys/vm/drop_caches`
- 两侧交替跑（`fs=1` 先，`fs=0` 后），5 轮取中位
- 公共参数：`--num 200000 --value_size 4096 --inline_max 512 --block_size 16384
  --target_file_size 16777216 --write_buffer 67108864 --bloom_bits 10
  --vlog_segment 268435456 --gc_threshold 0.2 --compression 0 --sync 0`

## 3. 默认配置（与 2026-12-18 基线同参数）

| bench | `flush_sync=1`（5 轮） | 中位 | `flush_sync=0`（5 轮） | 中位 | 比值 |
|---|---|---|---|---|---|
| fillseq | 26221 / 18792 / 18286 / 18366 / 26623 | **18,792** | 26434 / 18526 / 26023 / 18435 / 18666 | **18,666** | 0.99× |
| fillrandom | 18664 / 18519 / 18513 / 18696 / 18652 | **18,652** | 18608 / 18437 / 18608 / 26060 / 18422 | **18,608** | 1.00× |

分布是双峰的（fast 26k / slow 18.3k，与 2026-12-18 的 18.5k~58k 同型），CV 不可用于
判定显著性；但**每一对相邻轮次的方向都不稳定**，不存在一致的改善。

`strace -c`（`flush_sync=0`，fillseq）：

```
% time     seconds  usecs/call     calls    syscall
 67.47    1.023105       48719        21         2 futex        # 后台线程等待
 26.64    0.404004           2    200307           pwrite64     # 每 key 一次 4KB 追加
  5.70    0.086476        6652        13           fdatasync    # 全部同步调用的耗时
```

`/usr/bin/time -v`：user 0.28 s + sys 0.39 s，wall 7.63 s，主动换出 4,262 次
→ 6.9 s 花在等盘。同期 `iostat` 侧设备实写 811 MB、库目录 830 MB，
即**数据只写了一份，慢的是这一份的落盘速率**，与 fsync 次数无关。

### 为什么默认配置只有 1 个 SST

`value_size 4096 > inline_max 512`，值全部进 vLog，memtable 里每条只剩 key + ValueRef
（约 50 B），200k 键 ≈ 10 MB，64 MB memtable 装得下 → 整个 fillseq 只有收尾一次 flush。
所以本口径下"SST/manifest 的 fsync 次数"本来就接近零，关掉它们自然没有收益。

## 4. flush 频繁时的收益（`flush_sync` 真正起作用的地方）

改成 `value_size 2048 --inline_max 4096 --write_buffer 8388608`（值全内联、8 MB memtable，
200k 键 ≈ 50 次 flush）：

| 指标 | `flush_sync=1` | `flush_sync=0` | 变化 |
|---|---|---|---|
| fillseq 中位（5 轮） | 183,248 op/s | **210,385 op/s** | **+14.8%** |
| 5 轮范围 | 180,922 ~ 185,697 | 206,890 ~ 213,832 | CV 均 <1.5% |
| P99 | 26.6 ~ 27.1 µs | **4.5 ~ 4.6 µs** | **−83%** |
| 同步调用总数（strace） | 278 | **137** | −51% |

同步调用 278 → 137 说明开关确实生效（SST 与 manifest 的 fsync 被跳过，只剩 compaction
仍按设计立即提交）；P99 的 6 倍差来自"写线程不再等 fdatasync"。

## 5. 对后续排期的含义

1. `flush_sync` 保留：它是**flush 频繁 / 大量小文件 / 导入建库**场景的实打实收益
   （+15% 吞吐、P99 降 6 倍），默认值仍是 `true`，对既有语义零影响。
2. **真实盘 fillseq 的 0.12× 不能靠持久化开关解决**。要缩小它只有两条路：
   - 减少"必须等盘"的字节数（写放大已经 0.58×，空间不大）；
   - 让写路径不再被内核按设备速率限流 —— 即 RocksDB 那种"返回即 page cache"的语义，
     等价于把持久化责任挪给 OS 的 writeback（`flush_sync` 已经做到了不 fsync，但没有
     改变"脏页超阈值就必须等"的部分）。
   这属于 `fillrandom`/写路径的独立课题，不在 S1 范围，已记入
   [迭代计划](../plans/2026-12-19-perf-func-iteration.md) §2.6 的遗留项。
3. 本轮的 0.8× 目标作废（记为 0.12×，口径不变）；S1 的验收改为上表的两条可复现事实。

## 6. 复现

```bash
# .93 上
/root/bench/ab-flushsync.sh    # 默认配置 5 轮交替，fillseq + fillrandom
/root/bench/ab-fs-inline.sh    # flush 频繁配置 5 轮交替
/root/bench/verify-fs.sh       # strace 统计同步调用次数（278 vs 137）
```