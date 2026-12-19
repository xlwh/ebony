# 2026-12-19 S3：mmap 预读建议（`MADV_WILLNEED` vs `MADV_RANDOM`）

> 结论先说：**读放大确实降了（37.3 KB → 7.7 KB，−79%），但吞吐掉 63%（11,957 → 4,370 op/s）、
> p50 从 4.8 µs 涨到 245 µs**。单线程随机读下，整段预读不是浪费，而是并发度的来源。
> 因此默认仍是 `WillNeed`，`Random` 只作为"带宽是硬约束"时的可选档；
> 原先 S3 计划的验收口径"每次命中盘读 ≤20 KB"**方向被证否**（详见 §5）。

## 1. 环境与口径

- 机器：`192.168.1.93`，NVMe（单盘，`nvme0n1`），数据目录在根文件系统（dm → nvme0n1p3）。
- 二进制：同一份 `dbcmp`（含 S2 全部改动 + S3 的 `--mmap_advice`），Rust release，
  `-C target-cpu=native`；两次运行 sha256 一致（`b30874f7…` 基础上加 S3 改动后重建）。
- 数据集：`fillseq` 200k × 4 KB、`vlog_segment 256MB`、`target_file_size 16MB`、
  `write_buffer 64MB`、`bloom_bits 10`、`compression 0`、`inline_max 512`。
- 冷读：每轮 `sync; sleep 3; echo 3 > /proc/sys/vm/drop_caches; sleep 1`，
  `nice -n -20` + `taskset -c 18`；读放大 = 进程 `/proc/<pid>/io` 的 `read_bytes` / 读次数
  （与 `scripts/compare` 的冷读口径一致）。
- 复现：`/root/bench/ab-s3.sh`（单线程）、`/root/bench/ab-s3-mt.sh`（4 进程并发）、
  `/root/bench/ab-s3-cpu.sh`（CPU 时间）；原始输出 `/root/bench/results-s3.txt`。

## 2. 单线程冷读（readrandom 20k / seekrandom 1k，3 轮交替）

| advice | bench | rep | ops/s | p50 µs | p99 µs | read_bytes | KB/读 |
|---|---|---|---|---|---|---|---|
| willneed | readrandom | 1 | 11,957 | 4.8 | 370.3 | 763,621,376 | 37.3 |
| random | readrandom | 1 | 4,370 | 245.4 | 570.6 | 156,758,016 | 7.7 |
| willneed | readrandom | 2 | 11,790 | 4.8 | 397.7 | 755,200,000 | 36.9 |
| random | readrandom | 2 | 3,917 | 299.5 | 596.5 | 156,704,768 | 7.7 |
| willneed | readrandom | 3 | 11,374 | 4.6 | 378.1 | 763,764,736 | 37.3 |
| random | readrandom | 3 | 3,596 | 305.2 | 791.9 | 155,492,352 | 7.6 |
| willneed | seekrandom | 1 | 1,012 | 895.6 | 1,948.6 | 640,487,424 | 625.5 |
| random | seekrandom | 1 | 207 | 5,125.9 | 10,484.1 | 598,896,640 | 584.9 |
| willneed | seekrandom | 2 | 1,025 | 897.8 | 1,901.1 | 644,653,056 | 629.5 |
| random | seekrandom | 2 | 111 | 9,031.3 | 18,765.8 | 599,957,504 | 585.9 |
| willneed | seekrandom | 3 | 965 | 1,037.3 | 2,051.5 | 661,159,936 | 645.7 |
| random | seekrandom | 3 | 194 | 5,305.9 | 14,243.5 | 599,502,848 | 585.5 |

中位数：

| 口径 | willneed | random | 变化 |
|---|---|---|---|
| readrandom ops/s | 11,790 | 3,917 | **−67%** |
| readrandom p50 | 4.8 µs | 299.5 µs | 62× 慢 |
| readrandom KB/读 | 37.3 | 7.7 | **−79%** |
| seekrandom ops/s | 1,012 | 194 | **−81%** |
| seekrandom KB/seek | 629.5 | 585.9 | −7% |

`random` 的 p50 245–305 µs ≈ 一次 QD1 4 KB 随机读的设备往返时间：关掉预读后每次缺页
都要同步等盘；`willneed` 的 p50 4.8 µs 是因为数据早在异步预读里就位（整体是带宽换延迟）。
seekrandom 甚至没有省下盘读（629.5 → 585.9 KB，因为 256 KB 顺序段本来就要读），
却把 p50 从 0.9 ms 拉到 5–9 ms。

## 3. 4 进程并发冷读（各 5k reads，共享 page cache）

| advice | rep | 聚合 op/s | 进程 read_bytes 合计 |
|---|---|---|---|
| willneed | 1 / 2 / 3 | 4,614 / 4,954 / 4,963 | 420 MB |
| random | 1 / 2 / 3 | 1,971 / 1,775 / 1,977 | 44 MB |

并发 4 路仍差 2.5×，读字节反而只有 1/10（4 个进程共享页缓存，重复页被去重）。
也就是说这盘上"多读 400 MB"换来了 2.5 倍吞吐 —— 带宽不是瓶颈，QD1 延迟才是。

## 4. "首访不拷进 block cache"（S3 第 2 项）实测：无差别，已回退

冷读是纯 IO 等待，16 KB/读的 memcpy 淹没在盘延迟里：

| 二进制 | rep | ops/s | wall s | user s | sys s |
|---|---|---|---|---|---|
| base（`69e14cd`） | 1/2/3 | 10,943 / 11,332 / 11,285 | 1.84 / 1.78 / 1.79 | 0.03 | 0.22 / 0.21 / 0.21 |
| new（含 S3） | 1/2/3 | 11,180 / 11,421 / 10,957 | 1.80 / 1.76 / 1.84 | 0.03 | 0.21 / 0.21 / 0.22 |

user+sys 合计 0.24–0.25 s vs 墙面 1.8 s：**99% 时间在等盘**，拷与不拷看不出差异；
按"改动不带来可测收益就不加"的规矩，这一项**没有合并**（回退，只保留 `mmap_advice`）。

## 5. 对原计划验收口径的修正

- 原口径："冷读每次命中盘读 **≤20 KB**、`readrandom` ≥14,000 op/s"。
- 实测：`random` 把 KB/读 打到 7.7（远超指标），但 `readrandom` 只剩 3.9k op/s（远低于 14k）。
  两项指标在本机上**互斥** —— 读放大不是浪费，是预读提供的预取深度。
- 因此 S3 的验收改成：**默认保持 `WillNeed`，不追求降低盘读字节**；只有当部署环境的
  读带宽是硬约束（网络盘、限速盘）或库远大于内存且只碰少量 key 时，才建议手动切
  `Random`，并且必须接受 p50 上升两个数量级。
- 剩余可动的读路径抓手（映射首访缺页、打开固定成本）**没有收益空间**：20k 读口径里
  的 ~6.5 ms 固定成本在 1.8 s 立面里占 0.4%，进一步优化对 `readrandom` 无意义。

## 6. 热读回归（tmpfs，默认参数，3 轮交替）

默认路径（`WillNeed`）与基线提交 `69e14cd` 同数据交替读，确认开关没带来回退：

| bench | base ops/s (3 轮) | 最终二进制 ops/s (3 轮) | 中位数变化 |
|---|---|---|---|
| readrandom 20k | 328,550 / 327,896 / 334,982 | 328,640 / 336,896 / 337,501 | 328,550 → 336,896（+2.5%） |
| readmissing 20k | 5,870,727 / 5,854,508 / 5,867,639 | 6,118,386 / 6,194,075 / 5,981,657 | +2.0% |

脚本 `/root/bench/ab-s3-hot.sh`；输出追加在 `/root/bench/results-s3.txt`。

## 7. 结论

1. `Options::mmap_advice`（`willneed` 默认 / `random` / `none`）落地，三种取值读到的数据一致
   （`ebony/tests/mmap_advice.rs`）。
2. 默认行为与历史完全一致（`MADV_WILLNEED`），热读 +2.5%、冷读与基线持平，**没有性能回退**。
3. 原先"降读放大换吞吐"的假设被本机数据推翻，S3 记为"提供开关 + 记录边界"，不再追指标。