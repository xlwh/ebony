# vLog 压缩方案（消除压缩口径 1.85× 空间放大）

> 背景：`docs/bench/2026-12-19-kpi-round.md` 里唯一实打实的短板是**压缩口径空间放大
> 1.85×**（ebony 827 MB vs BlobDB 447 MB）。根因明确：`level_compression` 只压 SST 块，
> 而 4 KB 值全在 vLog、逐字节裸存。
>
> 本文给方案，并先把一个**比压缩本身更重要的口径问题**摆出来。

> **P0 已执行（2026-12-19 晚）**，结论见 §0.3：`1.85×` 与测试数据无关，是"vLog 不压缩"这一条造成
> 的真实差距；口径缺陷同样真实存在，已修。**P1 继续。**

## 0. 先决条件：KPI 两侧的数据内容不是一回事

跑数时顺手验了一下测试数据的可压缩性，结果不小：

| 侧 | 值生成方式 | 实测压缩率 |
|---|---|---|
| `dbcmp`（旧口径 `z`） | `vec![0x5A; value_size]`，全 `'Z'` | 一个 268 MB vLog 段压到 **0.9 MB（≈300×）** |
| `db_bench` | 内置伪随机（约 2× 可压） | 83.5 MB → 39.7 MB（**2.10×**） |

两条推论：

1. 修口径之前，**无法排除 1.85× 里含"两侧数据不同"的成分**（P0 复测证明不含，见 §0.3）；
2. 反过来更要命：**任何一方在这种数据上测出的压缩比都不可外推**。ebony 若照现在的数据
   做 vLog 压缩，会得到"467× 空间收益"这种假结论，而真实随机 4 KB 值只值 1.0~1.2×。

所以本方案的第一件事不是写压缩，是**先把口径修好**：

- `dbcmp` 增加 `--value_pattern {z|random|mixed}`，默认 `mixed`（半随机 + 可压段，逼近
  db_bench 的 2.1×），保留 `z` 供历史数据对齐；
- 与之配套，`run_compare.sh` 的口径文案改成"数据可压缩性 2.1×"，并在报告里记录实测值；
- 重跑口径 C/D，拿到**可比**的 SA 基线；如果修完口径后差距缩到 1.2× 以内，本方案优先级
  下调（只做 §2 的格式预留，不默认开）。

> 这一条单独可交付，且成本很低。**建议先做 P0，再决定压缩要不要大投入。**

### 0.3 P0 执行结果（2026-12-19 晚）

已落地：`dbcmp --value_pattern`（默认 `mixed`，逐字节复刻 db_bench 的 MINSTD seed 301 +
1 MB 池 + 顺序切片/回卷）、每次运行打印 `value_zstd_ratio` 并由 `run_compare.sh` 写入
`env.txt`、压缩开关改 `COMP`/`RCOMP` 直传。实测三种口径单条 4 KB 压缩比：`z` **215.6×**、
`mixed` **2.13×**（db_bench 数据同参数下 2.10×，吻合）、`random` **1.00×**。

复测（`mixed`，`REPEAT=3`，不绑核 / 绑核 18）：

| 项 | 结果 |
|---|---|
| 空间放大 | **1.852×**（827,467,087 / 446,793,223 B；绑核口径同值） |
| ebony 库大小 vs 旧口径 | **一分不差**（`z` 数据下也是 827,467,087 B） |
| rocks 库大小 vs 旧口径 | 446.81 → 446.79 MB |
| 吞吐 | 与旧口径差异都在噪声内 |

**结论：`1.85×` 不是数据造的，是"值全在 vLog、`level_compression` 不碰 vLog"这一条造成的
真实差距；口径缺陷也真实存在（旧口径下做压缩会量出"省 200×"的假收益）。** 因此本方案按原
优先级推进，压缩的真实预期收益是 **2.1× 左右**（同 codec 同数据）。详见
`docs/bench/2026-12-19-kpi-round.md` §7。

## 1. 方案选型

| 方案 | 空间收益 | 写路径成本 | 读路径成本 | 复杂度 | 结论 |
|---|---|---|---|---|---|
| **A. 逐条压缩**（BlobDB 同构） | 与 BlobDB 同档（同 codec 同数据） | +1.5~2.5 µs/4KB（压） | +1~3 µs/命中（解） | 中（格式 + 读写 + 兼容） | **推荐** |
| B. 段级整段压缩 | 略好（跨条共享字典） | 0（封段后离线压） | 点查要读整段/块索引，读放大 10×+ | 高 | 否，伤点查 |
| C. 只压 GC 冷段 | 只覆盖被搬迁过的数据，稳态 ~60% | 0 | 冷段点查同样要块索引 | 高 | 否，收益不确定 |
| D. 提高 `inline_max` 让大值进 SST | 复用现有块压缩 | 写放大与 compaction 成本上升 | 命中要经 SST 解压（A 批已优化但仍贵） | 低 | 否，破坏 KV 分离初衷 |
| E. 不做 | 0 | 0 | 0 | 0 | 仅在 P0 修口径后差距消失时选 |

选 A 的理由：与 BlobDB 语义对齐（它也是逐条压），读放大仍是 1 条值，且**现有单次
`pread` 读整条 entry 的结构不用改**。

## 2. 方案 A 设计

### 2.1 落盘格式：用 `meta` 位 + 保持 11 B 头

不动 `VLOG_HEADER_SIZE`（11 B）、不动 `encoded_len`/`padding_for` 的推导方式 —— 这是让改动
收敛的关键。

```text
[0..4]   crc32c        覆盖 [4 .. 4+body_len]（含 pad），语义不变
[4..5]   meta          bit0 = GC 拷贝产物（既有）
                       bit1 = 1 → value 区是压缩载荷
                       bit2..3 = codec（0 = zstd，1 保留 lz4）
[5..7]   klen: u16
[7..11]  vlen: u32     = value 区**物理**字节数（压缩时 = 4 + 载荷长度）
[11..]   key bytes
[..]     value 区
         未压缩：原样值，长度 = vlen
         压缩：  [0..4] logical_len: u32   ← 解压后的长度
                 [4..]  payload（zstd frame）
[..]     pad 0x00 补齐到 4B
```

要点：

- **`ValueRef::len` 语义确定为"该值在磁盘上占的字节数"**。未压缩时与原语义完全一致，
  所以 `sst_block`、`compaction.rs:763` 的 live-bytes 估算、`gc.rs:122` 全部自动正确
  （空间计量本来要的就是物理字节）。
- 逻辑长度只对"要还给用户"的地方有意义，从 value 区前 4 B 现取，读路径顺手校验。
- 因此读路径的**单次 `pread` 覆盖整条**这条优化（`reader.rs:135-162` 的 `KEY_PREFIX`
  逻辑）完全不需要改 —— `want = HEADER + KEY_PREFIX + len + PAD_MAX` 里的 `len` 就是物理长度。
- 只在这个值**确实变小**时才置压缩位：条件 `4 + payload < value_len`（即净省 ≥ 5 B），
  否则按原样存、bit1 保持 0 ⇒ 不可压数据零损失。

### 2.2 读路径改动（三处）

| 位置 | 改动 |
|---|---|
| `reader.rs:218 read_mapped_into` / `reader.rs:104 get_into` | 末尾 `out.extend_from_slice(parsed.value)` 前先判 `meta & COMPRESSED`：拿 `logical_len`，`out.reserve`，`zstd::bulk::decompress_to` 追加；校验 `logical_len` 与解出长度一致。 |
| `reader.rs:254 get_entry`（GC 用） | 返回**解压后**的 value（GC 语义是重写逻辑值），保持现有签名不变。 |
| `reader.rs:274 scan_segment` | 同上，逐条解压；GC 统计按物理字节走 `total_len`，不受影响。 |

CRC 仍覆盖**落盘的物理字节**（含压缩载荷），所以 `VerifiedSet` 的"跳过 CRC"和
`vlog_verify_entries` 的校验语义都不变；额外在 verify 模式下试解一次，把"能过 CRC 但解不开"
当作 corrupt 报出来。

### 2.3 写路径改动（只有 `VlogWriter::append`）

```text
append(key, value):
  if compression 关 或 value.len() < min_len:
      encode 原样（现状）
  else:
      用线程局部 scratch 复用 zstd encoder，压进 scratch（不新分配）
      若 4+payload < value.len():  置 bit1|codec，vlen = 4+payload
      否则:                        按原样 encode
```

- 写路径本来就是"攒批到 `buf`，批次末尾一次 `pwrite`"（`writer.rs:137-139`），压缩只是
  在 memo 编码前多一步，**不引入额外 syscall**。
- 必须用 `zstd::bulk::Compressor` 复用实例（每次 `new` 会重建 dictionary，4 KB 上纯开销）；
  放在 `thread_local!` 里。
- 预测/失败一律降级为不压缩，绝不让压缩失败挡住写。

### 2.4 GC：先保正确，再做原样拷贝

- P2 先走"读逻辑值 → 重新 append"（现有路径），压缩在 append 里自然发生，正确性零风险；
- P3 加 `append_raw(entry_bytes)` 快路径：GC 搬迁时**整条 entry 原样拷贝**（含 codec），
  省掉"解压再压"的双倍 CPU。前提是段内 entry 边界对齐、key 不用改 —— GC 搬迁不改 key，
  成立。`moved_bytes` 按物理字节统计。

### 2.5 统计与 GC 触发

- `segment.live_bytes / total_bytes / discardable_bytes` 全部已是物理字节，语义天然正确；
- `vlog_gc_threshold` 是"可丢弃比例"，压缩后仍成立（分子分母同为物理字节）；
- 新增指标：`vlog_compressed_bytes`、`vlog_uncompressed_bytes`（用于算实测压缩比）、
  `vlog_decompress_errors`；`stats()` 里补 `vlog_compression_ratio`。
- 注意：`compaction.rs:763` 用 `encoded_len(key_len, ref.len())` 估 live 字节，因为
  `ref.len` 已是物理值，此处**不用改**（这点是选 2.1 格式的直接好处）。

### 2.6 配置项与兼容

```rust
// Options 新增
pub vlog_compression: u8,          // 0 = 关（默认），1 = zstd
pub vlog_compression_level: i32,   // 默认 1；负数走 zstd fast 档
pub vlog_compression_min_len: u32, // 默认 1024，小值不值当
```

- builder、`validate`（`compression ∈ {0,1}`、`level ∈ -7..=19`、`min_len ≤ 64KB`）、C ABI 字段、
  `dbcmp --vlog_compression` 一起加。
- **降级安全**：把 `vlog_format(1) + codec` 写进 `SegmentMeta` 的 7 B reserved
  （`version_edit.rs:243-273`）。老版本 decode 时 reserved 非零会直接报错 ⇒
  **老二进制打开新库是显式失败，而不是把压缩字节当值静默返回**。新版本放宽该校验：
  前 2 B 解释为 format/codec，其余必须为 0。旧段 `format=1` 与新段 `format=2` 混存可读。
- 无 manifest 版本号变更，不影响 `2026-12-15-format-v2-mvcc-plan.md` 里"vLog entry 不变"的
  前提（它是新增字段，不改既有字段语义）。

### 2.7 默认值

**默认关**。理由：写路径是 ebony 的强项（不压缩时写领先 1.07~1.22×），压缩会把这块直接
砍掉 40~60%；空间换吞吐应当由调用方按场景选。

P3 实测后的定档（数据见 `docs/bench/2026-12-19-kpi-round.md` §8）：

| 参数 | 默认 | 建议 |
|---|---|---|
| `vlog_compression` | `0`（关） | 空间敏感场景开；与 BlobDB 同日径对比时必须开 |
| `vlog_compression_level` | `1` | **写密集场景建议 `-3`（fast 档）**：4 KB mixed 值下 `-1` 写掉 71%、`-3` 只掉 46%（相对不压缩），而读几乎不掉（−3%），空间 1.83× vs 2.12× |
| `vlog_compression_min_len` | `1024` | 不动：4 KB 值全额命中，1 KB 以下压缩收益不足以覆盖 4 B 前缀 + frame 头 |

## 3. 成本与收益（预估，须在 P2 后标定）

编码器在本机、约 2.8× 可压数据（128 MB 二进制）上的实测：

| codec/level | 压缩比 | 压缩吞吐 | 折合每 4 KB | 解压吞吐 |
|---|---|---|---|---|
| zstd `-1` | 2.83× | ≈1.6 GB/s | ≈2.5 µs | ≈1.4 GB/s（含进程启动，偏低） |
| zstd `--fast=5` | 2.02× | ≈2.6 GB/s | ≈1.6 µs | 同上 |
| zstd `-3` | 3.43× | ≈1.0 GB/s | ≈4.1 µs | 同上 |

按此推算（4 KB 值，`min_len` 不生效）：

| 指标 | 现在 | 预估（zstd-1） | 说明 |
|---|---|---|---|
| fillrandom（不绑核） | 405k ops/s | **≈160~200k** | 每 op +2.5 µs，与 BlobDB 开 zstd 后的跌幅（379k→129k）同量级 |
| readrandom（命中） | 413k ops/s | **≈300~350k** | 每命中 +1~3 µs |
| 空间放大 | 1.85×（口径待修） | **≈1.0~1.1×** | 前提是 §0 修完口径；同 codec 同数据下应与 BlobDB 打平 |

结论要提前说清：**vLog 压缩不是"又快又省"，是拿 40% 写吞吐换一半空间**。如果 §0 修完
口径后差距缩小，这笔交易大概率不值；如果差距仍是 1.8×，则必须做，且要提供 `--fast=5`
这一档给"要空间也舍不得写"的用户。

## 4. 落地顺序（4 个可独立回滚的 PR）

| 阶段 | 内容 | 完成判据 |
|---|---|---|
| **P0 口径** | `dbcmp --value_pattern`、`run_compare.sh` 记录实测压缩率、重跑口径 C/D | ✅ 已完成：`mixed` 实测 2.13×（对齐 db_bench 2.10×），SA 仍 1.852×（§0.3） |
| **P1 格式** | meta 位 + 物理/逻辑长度约定 + `SegmentMeta.reserved` 写 format/codec；**只实现读**，写仍不压 | ✅ 已完成：`decode_value_into` 覆盖 4 条读路径（`get_into`/`read_mapped_into`/`get_entry`/`scan_*`）；单测 10 条（压缩 entry 能读、混段能读、老 reserved 非零被拒、`logical_len` 不符报 corrupt）；`cargo test -p ebony --features fault-inject` 全绿（389 lib + 全部集成） |
| **P2 写路径** | `append` 压缩 + 三个新选项 + C ABI + `dbcmp` 开关 + 指标 | ✅ 已完成：线程局部 `zstd::bulk::Compressor` 复用（`writer.rs` 的 `with_compressed_zone`）；净收益判定 `4 + payload < value.len()`，否则原文；`ValueRef.len` 全链路改为物理口径（含 GC 判活/计量）；C ABI `31/32/33`；`dbcmp --vlog_compression*`；指标 `vlog_compressed_bytes`/`vlog_uncompressed_bytes`/`vlog_compression_ratio`/`vlog_decompress_errors`；单测 6 条（压缩回读、物理 len、随机回退、短值跳过、`min_len`、段 `vlog_format`） |
| **P3 GC 与调优** | `append_raw` 原样拷贝、`--fast` 档位、`min_len` 默认值定档、报告 | ✅ 已完成：GC 第三遍改读**原始字节**（`read_entry_bytes`，验 CRC 不解压）+ `VlogWriter::append_raw` 逐字节搬运，codec 不变；实测 `--fast=3` 比 `-1` 写 +82%、读 +37%、空间仅差 13%；默认值定档见 §2.7；KPI 六口径见 `docs/bench/2026-12-19-kpi-round.md` §8 |

## 5. 验证清单

- 单测：压缩/不可压自适应（payload ≥ 原值时回退）、`len` 与 `logical_len` 不一致报 corrupt、
  截断 payload 报 corrupt、混段（v1/v2）扫描与 GC。
  ✅ `writer.rs` 6 条 + `reader.rs` 2 条（混段、截断报 corrupt）全绿。
- 回归：`read_path`、`block_cache`、`scan`、`snapshot`（快照读压缩前的老 entry）、
  `vlog_verify_entries=1`、`backup/restore` 往返。
  ✅ `cargo test -p ebony --features fault-inject` 全绿（392 lib + 全部集成）；新增
  `kv_separation::compressed_vlog_survives_gc_and_reopen`（跨 GC + 重开逐键一致）、
  `backup::dir_backup_and_restore_roundtrip_with_compressed_vlog`（备份只读校验 + 还原校验）。
- 兼容矩阵：新写→新读 ✅；老库（v1 段）→新读 ✅；新库（压缩段）→老读 **显式报错** ✅
  （`SegmentMeta` 解码遇 `vlog_format > 1` 报 `BadPadding`）。
- KPI：四口径（绑核/不绑核 × 无压缩/压缩）重跑；压缩口径下 SA 与 BlobDB 同档，
  写吞吐跌幅落在预估区间内。
  ✅ 六口径已跑（多一组 `--fast=3`），SA `0.88×` 优于 BlobDB；写跌幅 `-46%~-71%`，
  `-1` 档略低于预估下沿，已归因（4 KB 小块 frame 固定开销），见 §7。

## 6. 风险与不做的项

| 风险 | 处置 |
|---|---|
| 每条 zstd frame 有 9~13 B 头，小值压缩后变大 | `min_len` 默认 1 KB + 净收益判定 |
| 4 KB 值压缩后读要付解压，命中 P99 恶化 | 实测标定；必要时给 `--fast` 档；不做值缓存（收益/复杂度不划算） |
| 降到老版本会读到脏值 | `SegmentMeta.reserved` 里写 format，老版本显式失败 |
| 压缩后 GC 搬迁 CPU 翻倍 | P3 原样拷贝 |
| 单线程引擎无法并行压缩 | 不做线程池；靠 codec 档位与阈值控制 |

不做：段级压缩、块索引、跨条字典、值缓存、压缩进 compaction 线程（vLog 是值的主存储，
压缩必须在写路径完成，这也是本方案无法像 RocksDB 那样把 CPU 藏到后台线程的根本原因）。
## 7. 实测（P2/P3 标定，2026-12-19）

口径：`192.168.1.93`、tmpfs、单线程、`num=200000 value=4096`、`value_pattern=mixed`、
`REPEAT=3` 取中位数、每轮清库 + `drop_caches`、两侧逐轮交替。完整表见
`docs/bench/2026-12-19-kpi-round.md` §8。

| 配置 | fillseq | readrandom | seekrandom | 库大小 | 实测压缩比 |
|---|---|---|---|---|---|
| ebony 不压缩 | 535,303 | 364,676 | 3,702 | 831 MB | — |
| ebony zstd `-1` | 157,316 (−71%) | 258,206 (−29%) | 1,789 (−52%) | 394 MB (−53%) | **2.124×** |
| ebony zstd `--fast=3` | 285,985 (−46%) | 354,086 (−3%) | 3,176 (−14%) | 455 MB (−45%) | 1.832× |
| rocksdb 开 zstd | 129,341 | 296,160 | 1,331 | 447 MB | — |

三条落地结论：

1. **空间目标达成**：`mixed` 数据下 2.12× 压缩比与 db_bench 的 2.10× 对齐，库从 831 MB
   降到 394 MB，**反超 BlobDB**（447 MB，`0.88×`）；§1 里"空间放大 1.85×"的短板消失。
2. **写路径代价比预估更重**：预估 405k→160~200k，实测 157k（低于区间下沿）。
   原因是 §3 的编码器吞吐是按 128 MB 大块标的，4 KB 小块上 frame 头 + 上下文初始化
   摊不掉；线程局部 `Compressor` 已经复用，剩下的是 zstd 本身的固定开销。
3. **`--fast` 档位是必须给的**：`-1 → -3` 用 13% 的空间（2.12×→1.83×）换回 82% 的写吞吐
   和 37% 的命中读吞吐，且仍比 BlobDB 省 2%。
