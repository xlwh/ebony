# vLog 段内去重（内容感知编码）方案与实现

> 背景：`docs/research/2026-12-22-10x-technology-scan.md` §2/A2 判定，通用压缩已到顶
> （`mixed` 值 zstd `-1` 实测 2.124×，`--fast=3` 1.832×，换算法最多 1.3× 差异）。
> 存储成本维度要拿到 10×，只能来自**值之间存在冗余**这条前提。
>
> 本文记录落地的那一刀：**段内完全重复值只存一份，其余条目写 8 字节引用**。

## 0. 收益适用面（先摆判定门，再看数字）

去重的收益是 `1 / (1 - 段内重复率)`：重复率 90% → 10×，95% → 20×，98.7% → 77×。
所以**这不是"打开就快 10×"的开关，而是"重复率越高越赚"的 codec**。典型分布：

| 场景 | 段内重复率 | 预期空间收益 |
|---|---|---|
| 同构小数据集反复覆盖写（db_bench `mixed`：1 MB 池 × 256 个 4 KB 值） | ≈98.7% | 30× 以上 |
| 版本化文档 / 指标快照（同一份内容多版本） | 60–95% | 2.5–20× |
| 唯一随机值（真随机 4 KB） | 0 | **0×**（只有每值 8 字节的台账开销，不开就不付） |
| 值本身可压但互不相同 | 0 | 0×（这条线归 zstd 压缩，与去重正交） |

默认 **关闭**（`vlog_dedup = 0`）。不画像就开，最坏情况是白花一次指纹计算
（hash64 + CRC32C，4 KB 值上约数百纳秒以内），空间收益为零。

## 1. 格式：复用现有 entry 头，新增引用值区

vLog entry 头 11 B 不变（`[crc32c:u32][meta:u8][klen:u16][vlen:u32]`），只在 `meta` 上
加一位、在值区上加一种布局：

| meta 位 | 含义 |
|---|---|
| bit0 | GC 拷贝 |
| bit1 | 已压缩 |
| bit2..3 | codec（0 = zstd） |
| **bit4** | **`VLOG_META_DEDUP_REF`：值区是段内引用** |

| 值区形态 | 布局 | 长度 |
|---|---|---|
| 裸值 | `value` | vlen |
| 压缩值 | `[logical_len:u32][zstd payload]` | 4 + payload |
| **引用值** | `[logical_len:u32][target_off:u32]` | **固定 8** |

- `logical_len` = 被引用值的逻辑长度，读路径用它做一次长度校验；
- `target_off` = **本段内**目标 entry 的起始偏移（头开始），`u32` 足够
  （段大小上限 256 MB）；
- 指纹 `fingerprint(v) = (hash64(v) << 32) | crc32c(v)`，128 位。第二分量用 CRC32C
  是为了走硬件指令，同时把"hash64 碰巧相同"的概率再压一层。

段格式（`SegmentMeta.vlog_format`）从枚举改成**位掩码**：

| 值 | 含义 | 兼容性 |
|---|---|---|
| 0 | RAW | 老版本可读 |
| 1 | ENTRY_ZSTD | 老版本可读 |
| **2** | **ENTRY_DEDUP** | 老版本显式报错 |
| **3** | **ENTRY_ZSTD_DEDUP** | 老版本显式报错 |
| > 3 | 未知 | 新版本 `BadPadding` |

老版本的判定是 `vlog_format > 1` 即报错，所以含去重的段在老版本上是**显式拒绝打开**，
不会出现"读出一堆 8 字节假值"的静默数据错乱。

## 2. 写入路径

`VlogWriter::append` 变成三步：

1. `fingerprint(value)`；
2. 若 `dedup.enabled && value.len() >= dedup.min_len`，查当前活跃段的
   `HashMap<u128, u32>`（值指纹 → 段内偏移）；
   - **命中**且 `reserved + 8 ≤ seg_size` → 写引用条目（8 B 值区）；
   - 命中但当前段装不下 → 退回整值路径（**不写引用**，因为换段后 `u32` 段内偏移会失效）；
3. 未命中 → 走原 `append_plain`（压缩/裸值），成功后把 `(fp → 偏移)` 记进表。

约束：

- 表是**每段一份**，`rotate` 时新建空表 —— 引用永远指向同段，天然不跨段；
- 目标必然在引用**之前**（先写入才登记），所以不可能自环、不可能有引用链；
- 表上限 `DEDUP_MAX_ENTRIES = 1 << 21`（≈2 M 项 × 20 B ≈ 40 MB 最坏情况）；超限不再登记，
  只影响后续命中率，不影响正确性；
- `append_raw`（GC 原样搬运）遇到 `bit4` **显式报错**：引用不能原样搬，必须先解引用。

## 3. 读路径

`VlogReader` 新增 `materialize_into`，替换全部 6 处 `decode_value_into` 调用点
（`get_into`、`read_mapped_into`、`get_entry`、`scan_segment`、`scan_segment_streaming`、
`read_entry_raw`）：

- 普通条目 → 原逻辑（压缩则解压，失败 `note_decode_err`）；
- 引用条目 → 校验三件事，任一不满足即 `VlogError::Corrupt`：
  1. `target_off < 当前 offset`（只能向前引用）；
  2. 目标条目本身**不是**引用（不做链式跟随）；
  3. 目标条目的逻辑长度 == 引用里的 `logical_len`；
- 目标条目整条读取：mmap 可用时直接切片，否则 `pread` 头 + `pread_all` 整条；
- 单条解码器 `decode_value_into` 遇到引用直接返回 `DecodeError::RefNeedsReader`：
  8 字节引用值**不允许**被当成值交出去，避免任何旁路调用点静默读错。

## 4. GC 语义

GC 不能 `append_raw` 搬引用（目标偏移会变），所以 `db.rs` 的 GC 扫描改成两种 payload：

| payload | 来源 | 搬迁方式 |
|---|---|---|
| `Raw(entry bytes)` | 普通条目 | `append_raw` 原样搬（保留压缩） |
| `Value(logical value)` | 引用条目（`is_dedup_ref_raw`） | 先 `read_entry_raw` 解引用取逻辑值，再 `append` 重写 |

`Value` 走 `append` ⇒ 目标段里的重复值会自动再落成引用，**GC 后空间收益保持**。
写放大口径上，引用条目在 GC 时变成"读一次 + 写一次整值"，但同一段内的重复值只写一份，
整体仍小于搬迁原始整值。

已验证：`tests/vlog_dedup.rs::refs_survive_gc`（8 轮 × 40 个 4 KB 值覆盖写 →
`gc_once()` → 全部 key 读回一致）。

## 5. 配置面

| 层 | 项 | 说明 |
|---|---|---|
| `Options` | `vlog_dedup: u8` | 0 = 关（默认），1 = 开 |
| `Options` | `vlog_dedup_min_len: u32` | 默认 1024；小于该长度不参与去重（短值不值得 8 B 引用 + 一次哈希） |
| builder | `vlog_dedup()` / `vlog_dedup_min_len()` | `validate()` 限制：`vlog_dedup ∈ {0,1}`、`min_len ∈ [64, 65536]` |
| C API | `EBONY_OPT_VLOG_DEDUP = 34`、`EBONY_OPT_VLOG_DEDUP_MIN_LEN = 35` | 见 `capi/ebony.h` |
| `dbcmp` | `--vlog_dedup` / `--vlog_dedup_min_len` | 跑分口径 |
| `run_compare.sh` | `VDEDUP` / `VDEDUP_MIN_LEN` | 默认 0/1024，并写进 `env.txt` |
| 统计 | `DbStats::vlog_dedup_refs` / `vlog_dedup_saved_bytes` | 落了多少引用、省了多少字节 |

## 6. 实测

### 6.1 远端 `192.168.1.93`（tmpfs、单线程、`num=200000 value=4096 value_pattern=mixed`、
`REPEAT=3` 中位数；完整表格见 `docs/bench/2026-12-19-kpi-round.md` §10）

| 口径（不绑核） | 库大小 | fillseq | readrandom | seekrandom |
|---|---|---|---|---|
| 无压缩 · 关去重 | 831 MB | 535,491 | 415,862 | 3,623 |
| 无压缩 · **开去重** | **14.5 MB（57.3×）** | **616,780（+15.2%）** | **907,994（2.18×）** | **8,942（2.47×）** |
| zstd `-1` · 关去重 | 394 MB | 154,129 | 255,524 | 1,846 |
| zstd `-1` · **开去重** | **9.17 MB（43.0×）** | **570,075（3.70×）** | 345,739 | 2,188 |

`# vlog_dedup refs 199744 saved_bytes 816,553,472`：值字节 819.2 MB → 1 MB（256 个不同值）。
`c1d1` 口径下 `# vlog_compression ratio 2.124 compressed 493,625 uncompressed 1,048,576`
—— 压缩器只处理了那 256 个不同值，证明顺序是**先去重后压缩**。

> **口径声明**：`mixed` 只有 256 个不同值（重复率 99.87%），是去重的**最好情况**。
> 57.3× 是"1/(1−0.9987)"的必然结果，不能外推到真实业务；重复率 60% 时对应 2.5×，
> 90% 时对应 10×。

### 6.2 macOS 本机（仅功能与量级自证，`num=20000`）

| 口径 | 库体积 | `ops_per_s` | `refs` | `saved_bytes` |
|---|---|---|---|---|
| `--vlog_dedup 0` | 81,188 KB | 68,273 | 0 | 0 |
| `--vlog_dedup 1` | **2,368 KB** | **101,955** | 19,744 | 80,713,472 |

同一库上 `readrandom` 命中 20000/20000、`seekrandom` 正常，说明读路径解引用无误。

## 7. 判定门（2026-12-22 已在 `192.168.1.93` 上跑完）

| # | 判定门 | 结果 |
|---|---|---|
| 1 | 功能：读/扫/GC 与关去重一致 | ✅ `tests/vlog_dedup.rs` 6 例；远端 `readrandom` / `readmissing` / `seekrandom` 全通；全量 `cargo test -p ebony --features fault-inject` 绿 |
| 2 | 空间：`SA(去重)/SA(关去重)` | ✅ 57.3×（无压缩 831 MB → 14.5 MB）、43.0×（zstd 394 MB → 9.17 MB） |
| 3 | 写吞吐不回退 | ✅ +15.2%（无压缩）、3.70×（zstd） |
| 4 | 点查不回退 | ✅ 命中 +118%、p99 −17%；未命中 −5.1%（0.05 µs 级） |
| 5 | 不承诺 10× | ⚠️ 仅当真实值画像重复率 ≥ 60% 才写 10×；本轮 99.87% 是合成负载 |

口径复核说明：实现里的顺序是**先去重、再压缩**（`append` 先查指纹表，命中直接写引用），
所以压缩增益不会打折，反而因为压缩输入从 200,000 条值降到 256 条而大幅变快。
`c1d1` 口径实测 `compressed 493,625 / uncompressed 1,048,576` 就是这个顺序的直接证据。

## 8. 遗留与已知限制

> 跨段引用与 CDC 分块已在 `docs/plans/2026-12-22-vlog-dedup-cross-seg-cdc-plan.md` 落地，
> 下面第 1、3 条保留为当时的决策记录，最新口径以那份文档为准。

- **只做段内**（已升级）：跨段重复（同一值在 256 MB 段的多处出现）不收益。跨段引用要引入
  `(seg_id, off)` 与"段不可回收"的引用计数，复杂度与外键失效风险都上一个台阶，
  待画像证明"重复跨段分布"后再议；
- **不做引用链**：目标必须是普通条目，避免环检测与解引用递归（跨段版仍不做链，但允许
  整值引用指向分块表条目）；
- **不做 CDC 分块**（已升级）：当前粒度是"整值完全相等"。分块去重（8–64 KB）能吃到"同构 JSON
  前缀相同"那类收益，但要在值区上加一层 chunk 索引，属下一步；
- **指纹表按值长度门槛**（`min_len`）：小值 8 B 引用占比太高，收益为负，默认 1024；
- **旁路工具**：已核过 `ebony/src/bin/` 与全仓 `decode_value_into` 的调用点，除
  `VlogReader` 外无人直接解码 entry，`ebony-inspect` 只读 manifest/stats，不需要适配。

## 9. 待办

- [x] writer/reader/entry/version_edit/options/capi/db(GC+stats) 实现
- [x] 集成测试 6 个 + 单测（引用值区 roundtrip、坏长度、`vlog_format` 2/3/4）
- [x] `dbcmp` / `run_compare.sh` 口径开关与统计打印
- [x] 远端复测（`c0d0` / `c0d1` / `c1d0` / `c1d1` × 不绑核/绑核 18），回填
      `docs/bench/2026-12-19-kpi-round.md` §10
- [x] 旁路工具核对（无需适配）