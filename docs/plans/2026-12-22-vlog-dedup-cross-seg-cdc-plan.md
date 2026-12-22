# vLog 去重升级：跨段引用 + CDC 分块去重

> 前置方案：`docs/plans/2026-12-22-vlog-dedup-plan.md`（段内整值去重，已落地）。
> 本文记录该方案 §8 遗留的两条：**引用跨段** 与 **CDC 分块**。
> 两者共用一套 writer 级去重索引与 `(seg_id, off)` 目标定位，一起设计比分开做省一轮格式翻修。

## 0. 为什么不分开做

段内去重只能吃到"同一段内完全相同"的重复值。实测 `mixed` 口径下值总字节 819 MB、
段长 256 MB，跨段复现的正是在"每段重新存一份唯一值"上浪费：

- 跨段引用把索引从 `Segment` 级搬到 `VlogWriter` 级，目标从 `off` 变成 `(seg_id, off)`；
- CDC 分块的表项天然就是 `(seg_id, off)`，与跨段引用是同一套目标格式；
- 段 pin（防目标段被 GC 回收）只有跨段引用才需要，CDC 块表也依赖它。

## 1. 格式

### 1.1 meta 位

| meta 位 | 含义 |
|---|---|
| bit0 | GC 拷贝 |
| bit1 | 已压缩 |
| bit2..3 | codec（0 = zstd） |
| bit4 | `VLOG_META_DEDUP_REF`：整值引用 |
| bit5 | `VLOG_META_DEDUP_CHUNKS`：CDC 分块表 |
| bit6 | `VLOG_META_DEDUP_BLOCK`：CDC 去重块（**key 恒为空**） |
| bit7 | `VLOG_META_DELTA`：前缀增量编码（P2-②，见 §7） |

`VLOG_META_DEDUP_MASK = bit4 | bit5 | bit6`：三条都不能 `append_raw` 原样搬运。
`VLOG_META_READER_MASK = VLOG_META_DEDUP_MASK | VLOG_META_DELTA`：凡需 reader 解引用/
还原的条目都归它管（`is_dedup_ref_raw`、GC pin 精化、冷段重写判定统一用该掩码）。

### 1.2 值区布局

| 形态 | 布局 | 长度 |
|---|---|---|
| 整值引用 | `[logical_len:u32][seg_id:u32][off:u32]` | 固定 12 B (`VLOG_REF_ZONE_LEN`) |
| 分块表 | `[logical_len:u32][count:u16]` + count × `[len:u32][seg_id:u32][off:u32]` | 6 + 12·count (`VLOG_CHUNK_HDR_LEN` / `VLOG_CHUNK_DESC_LEN`) |
| 去重块 | `chunk bytes`（不压缩） | len |
| delta（P2-②） | `[logical_len:u32][base_seg:u32][base_off:u32][prefix_len:u32][suffix...]` | 16 + suffix (`VLOG_DELTA_HDR_LEN`) |

- delta 逻辑值 = 基值前 `prefix_len` 字节 + suffix；基值必须是**未压缩、非 reader 掩码**的
  普通条目（无链式），同段要求 `base_off < offset`；整值引用允许指向 delta 目标（最多两跳）；
- `seg_id` 是 manifest 里的段号，`off` 是该段内目标 entry 的起始偏移（`u32`，段上限 256 MB）；
- 整值引用与 CDC 块**共用一张索引** `dedup_index: HashMap<u128, (seg_id, off)>`。
  指纹 `(hash64 << 32) | crc32c` 含长度信息，4 KB 整值与它的切片不会撞；
- 段格式 `SegmentMeta.vlog_format` 位掩码扩展为 5 位：

| 位 | 值 | 含义 |
|---|---|---|
| 0 | 1 | `ENTRY_ZSTD` 含压缩 entry |
| 1 | 2 | `ENTRY_DEDUP` 含整值引用 |
| 2 | 4 | `ENTRY_CDC` 含分块表 |
| 3 | 8 | `ENTRY_BLOCK` 含 CDC 块 |
| 4 | 16 | `ENTRY_DELTA` 含 delta 条目（P2-②） |

`VLOG_FORMAT_MAX_KNOWN = 31`（>31 报 `BadPadding`）。开发期**不向前兼容**：旧二进制只用
`> 1` 判未知，这里 2/4/8/16 都会让它显式拒绝打开。

## 2. 跨段引用

### 2.1 写路径

- 索引迁到 `VlogWriter`，`rotate` 不清表；`live_segs` 记录仍存活的段，
  `lookup_alive(fp)` 命中时若目标段已不在 `live_segs` 就当作未命中（不写死引用）；
- 命中后写 12 B 引用条目。若当前活跃段装不下这条引用，**先封段滚新段再写**：
  目标在旧段、偏移不变，引用本身不必拆 entry；
- 写引用成功后 `note_ref_from(源段, 目标段)` 记一条段级出边
  （`out_refs: BTreeMap<u32, BTreeSet<u32>>`）；
- **自引用不入边**：`note_ref_from` 里 `cur == target` 直接 return。段内引用由"同段条目
  不可能比它自己更早死"天然安全（只在整段被 GC 时才涉及，见 §4）。

### 2.2 读路径

- 统一走 `materialize_into`：
  - `target_seg == 源段`：用当前段的 mmap 映射，要求 `target_off < 当前 offset`；
  - `target_seg != 源段`：用 `map_of(target_seg)`（无映射则 `pread`），**绝不复用源段 mmap 套目标偏移**
    （开发中修过一个"跨段却套源段 map"的真 bug，这里显式分叉）；
- 目标必须是普通条目或分块表（分块表不是引用 ⇒ 无引用链），长度必须等于 `logical_len`，
  任何不满足都是 `VlogError::Corrupt`；
- 扫描 `scan_segment` / `scan_segment_streaming` 遇到 `BLOCK` 条目（`key` 为空）直接跳过，
  不计数、不回给上层。

### 2.3 段级 pin 与 GC

引用目标是**其他段**时，目标段不能先于引用段被 GC 回收。做法是段级出边 + manifest 持久化：

| 组件 | 改动 |
|---|---|
| `VersionEdit::SegmentRefs { seg_id, refs }`（tag 10） | 记录"段 → 它的出边目标段列表" |
| `Version.seg_refs: BTreeMap<u32, Vec<u32>>` | `apply` 处理；`DropSegment` 时清掉该段自身与别人指向它的边，`SegmentRefs` 归一化去重/去自环 |
| `pinned_segments()` | 所有非空出边的目标段集合 |
| `snapshot_edits` | 快照时也输出 `SegmentRefs`，保证新成员/重开后有同样 pin |

写入时机：

1. `VlogWriter` 的 `dirty_refs` 标脏；
2. `db.rs` 的 `persist_dirty_seg_refs()` 取脏边 → 过滤（源段已知、目标段已知、非自环）→
   `manifest.append_many` + 逐条 `Version::apply`；
3. 调用点：`record_active_segment()` 之后、`flush_commit` 写入 SST 的同一批 edits 里。

GC（`gc_once`）三处配合：

- **选段 exclude**：活跃段 ∪ `version.pinned_segments()` ∪ `writer.all_out_refs()` 的全部目标段；
- **搬运前** `vlog_writer.forget_segment(seg_id)`：清掉 writer 索引里指向该段的旧偏移
  （该段的活条目会被重新 `append` 登记新位置）；被搬走的块/值因此不会引用已作废偏移；
- **搬运后** 调 `record_active_segment()` + `persist_dirty_seg_refs()`，把引用边更新到新布局。

### 2.4 已知语义边界（明确记录，不藏着）

1. **段级 pin 是粗粒度的**：只要源段里还有一条引用条目指向目标段（哪怕那条引用对应的
   key 已被覆盖成死数据），目标段就会一直 pin 到源段被 GC 整段丢弃为止。
   GC 选段会把"含死引用的源段"排除在外 ⇒ 需要先把源段本身标成可回收（覆盖率够高、
   被 GC 选中整段重写）才能释放目标。测试 `pinned_segment_becomes_collectable_after_refs_die`
   就是按这个前提构造的；
2. **CDC 块不单独回收**：一个块写进某段后，即使所有引用它的分块表都已死，块条目仍占空间
   直到整段被 GC；GC 重写分块表时，命中已有的块会复用（写入索引登记），错过的块会重写。
   彻底回收需要 mark-sweep 式块 GC，当前不做；
3. **重启后 writer 的 `dedup_index` 为空**：只影响续写空间（重开后的第一次写入重新存一遍
   值/块），不影响正确性；旧库的 pin 关系从 manifest 恢复，不依赖内存索引；
4. **不做引用链**：整值引用目标不能是整值引用；分块表条目本身作为整值索引目标是被允许的
   （`materialize_value` 会按目标条目类型分派），因为表不是"引用"；
5. **开发期不兼容**：新格式只在当前开发期内部一致，不承诺旧库向前/向后兼容。

## 3. CDC 分块（content-defined chunking）

- 算法：**gear hash** 滚动 `h = (h << 1) + GEAR[b]`，`h & mask == 0` 且长度 ≥ `min` 时切块，
  或达到 `max` 强制切；
- 参数由平均值 `avg = vlog_cdc_chunk` 导出：`bits = (usize::BITS - 1 - avg.leading_zeros()).clamp(8, 16)`，
  `min = max(avg / 4, 64)`，`max = avg * 4`（`cdc_bounds`）；
- 只有 `value.len() >= vlog_cdc_min_len` 的值才走分块；切出来 `< 2` 块直接回退整值路径；
- 每个块：先查索引指纹（与整值共用 `dedup_index`）
  - 命中且目标段存活 ⇒ 复用 `(seg_id, off)`，`cdc_chunk_refs += 1`；
  - 未命中 ⇒ 写 `VLOG_META_DEDUP_BLOCK` 条目（key 为空、原样不压缩）并 `remember_block`；
- 最后写一张 `VLOG_META_DEDUP_CHUNKS` 分块表（key 为真实 key，值区 = 表），
  按**表实际所在段**对每个块目标 `note_ref_from`（块写入与表写入之间可能已封段轮转，
  不能按命中时刻的段记边）；
- 写完表后**登记整值指纹指向表条目**：完全相同的值再次写入直接命中整值引用（12 B），
  不必再写一张表；
- 统计：`vlog_cdc_values / chunks / chunk_refs / saved_bytes`
  （`saved_bytes += value.len() - 表值区长度`，近似口径，不含块条目自身头开销）。

## 4. 配置面

| 层 | 项 | 说明 |
|---|---|---|
| `Options` | `vlog_cdc: u8` | 0 = 关（默认），1 = 开 |
| `Options` | `vlog_cdc_min_len: u32` | 默认 1024；`validate` 限 [64, 1 MB] |
| `Options` | `vlog_cdc_chunk: u32` | 默认 2048（平均块长）；`validate` 限 [256, 64 KB] |
| builder | `vlog_cdc()` / `vlog_cdc_min_len()` / `vlog_cdc_chunk()` | 同 `validate` 约束 |
| C API | `EBONY_OPT_VLOG_CDC = 36`、`EBONY_OPT_VLOG_CDC_MIN_LEN = 37`、`EBONY_OPT_VLOG_CDC_CHUNK = 38` | 见 `capi/ebony.h`；34/35 仍是 `VLOG_DEDUP*` |
| `VlogWriter` | `set_cdc(VlogCdc { enabled, min_len, avg_chunk })` | `db.rs` open 时按 Options 接线 |
| `dbcmp` | `--vlog_cdc` / `--vlog_cdc_min_len` / `--vlog_cdc_chunk`、`--value_pattern shared` | `shared` = 前 64 B 随机前缀里前 8 B 改写为自增序号（保证每条值指纹不同）+ 固定主体（局部重复，CDC 口径） |
| `run_compare.sh` | `VCDC` / `VCDC_MIN_LEN` / `VCDC_CHUNK`；`BLOB_FILE` / `TARGET_FILE` 可 env 覆盖 | `env.txt` 留痕；跨段口径用小段（如 `BLOB_FILE=4MB TARGET_FILE=256KB`） |
| `Options` | `vlog_cold_compression: u8` | P2-①，默认 0；GC 搬迁冷段时 zstd |
| `Options` | `vlog_cdc_cold_only: u8` | P1-②，默认 0；仅 GC 搬迁冷段做 CDC |
| `Options` | `vlog_cdc_compress: u8` | P1-②，默认 0；CDC 块同时 zstd |
| `Options` | `vlog_delta: u8` | P2-②，默认 0；同 key 前缀增量编码 |
| `Options` | `vlog_delta_min_len: u32` | P2-②，默认 256；`validate` 限 [64, 64 KB] |
| builder | `vlog_cold_compression()` / `vlog_cdc_cold_only()` / `vlog_cdc_compress()` / `vlog_delta()` / `vlog_delta_min_len()` | 同 `validate` 约束 |
| C API | `EBONY_OPT_VLOG_COLD_COMPRESSION = 39`、`..._CDC_COLD_ONLY = 40`、`..._CDC_COMPRESS = 41`、`..._DELTA = 42`、`..._DELTA_MIN_LEN = 43` | 见 `capi/ebony.h` |
| `dbcmp` | `--vlog_cold_compression` / `--vlog_cdc_cold_only` / `--vlog_cdc_compress` / `--vlog_delta` / `--vlog_delta_min_len` | 默认 0/0/0/0/256 |
| `run_compare.sh` | `VCOLD` / `VCDC_COLD_ONLY` / `VCDC_COMPRESS` / `VDELTA` / `VDELTA_MIN_LEN` | `env.txt` 留痕 |

## 5. 测试

- `ebony/src/vlog/writer.rs` 的 `mod cdc_tests`：
  - `bounds_cover_value_and_respect_limits`：切块覆盖全值、长度约束成立；
  - `shared_body_aligns_despite_different_prefix`：不同前缀 + 相同主体时后续块边界对齐；
- `ebony/tests/vlog_dedup.rs`（共 21 例）：
  - 既有段内 4 例（重复成引用、不同值不引用、低于 min_len 不去重、跨段轮转后引用仍可用）；
  - 跨段 pin 3 例：`cross_segment_pin_protects_target_from_gc_across_reopen`、
    `pinned_segment_becomes_collectable_after_refs_die`、`refs_survive_gc`；
  - CDC 3 例：`cdc_partial_values_dedup_by_chunks_and_read_back`、
    `cdc_survives_gc_and_reopen`、`dedup_and_cdc_can_coexist`；
  - 参数校验 2 例：`dedup_option_is_validated`、`cdc_option_is_validated`；
  - P1/P2 新增 9 例：`dedup_index_is_rebuilt_after_reopen`（P1-③）、
    `stale_pin_is_refined_for_live_source_segment`、`stale_cdc_blocks_are_reclaimed`（P1-①）、
    `cdc_cold_only_skips_hot_writes`、`cdc_block_compression_roundtrip`（P1-②/P1-② 叠放）、
    `cold_compression_applies_on_gc_migration`（P2-①）、
    `delta_values_are_encoded_and_read_back`、`delta_survives_gc_and_reopen`、
    `delta_option_is_validated_and_min_len_respected`（P2-②）。
- writer 单测 `dedup_index_evicts_lru_when_full`（P1-④），version_edit 单测同步格式位（P2-②）。
- 门禁：`cargo test -p ebony --features fault-inject`、
  `cargo clippy --workspace --all-targets --features fault-inject`。

## 6. 待办

- [x] writer：全局索引、跨段引用 12 B、CDC 切块/块表/索引登记、`note_ref_from` 分源段
- [x] reader：跨段目标用目标段 map、分块表拼接、scan 跳过块
- [x] version/version_edit：`SegmentRefs` tag 10、`pinned_segments()`、snapshot 输出
- [x] db：`persist_dirty_seg_refs`、flush/GC 接线、GC exclude/forget
- [x] options / capi / dbcmp / run_compare.sh 接线
- [x] 单测 + 集成测试 12 例；全量测试与 clippy 绿
- [x] 远端 `192.168.1.93` 复测：跨段（4 MB 小段口径 d0/d1）、CDC（`VPAT=shared`，c0 vs
      chunk=2048/512，含覆盖写+GC+重开）→ 已回填 `docs/bench/2026-12-19-kpi-round.md` §11

## 7. P1/P2 优化项落地（2026-12-22）

### 7.1 P1-① 段级 pin 精化 + CDC 陈旧块回收

- **pin 精化**：出边按 `(源段, 条目)` 记录后不再只增不减。GC 对**仍存活但已有死引用**的
  源段做精化扫描（`refine_seg_pins`，用 `VLOG_META_READER_MASK` 判定），只保留仍被存活
  条目引用的目标段；陈旧边从 `dirty_refs`/manifest 清掉，被钉死的目标段随之可回收。
- **陈旧块回收**：GC 扫描分块表时统计块存活标记，只有仍被存活分块表引用的 CDC 块才算
  活条目；只含陈旧块的段即可按垃圾率被 GC 选中回收（不再需要整段 mark-sweep）。
- 新增 2 例测试：`stale_pin_is_refined_for_live_source_segment`、`stale_cdc_blocks_are_reclaimed`。

### 7.2 P1-② CDC 写路径降本

- `vlog_cdc_cold_only = 1`：热写路径**不切块**，只在 GC 搬迁冷段时启用 CDC
  （`append_cold` 时临时打开分块开关）；
- `vlog_cdc_compress = 1`：CDC 块条目本身 zstd 压缩（与分块叠放，读路径解压后拼接）；
- 原计划的"块指纹索引 LRU 缓存"最终以 **`dedup_index` 统一 LRU + 冷段开关** 替代：
  P1-④ 把整值/块共用索引封顶并改按段 LRU 淘汰，配合 `cdc_cold_only` 将热写索引压力
  限制在活跃段范围内。

### 7.3 P1-③ 去重索引重启重建

重开库时从各存活段 `scan_segment_for_index` 重建 writer 的 `dedup_index`（只认
`VLOG_META_READER_MASK` 之前的普通条目/块作为可引用目标），跨重启的重复值仍走引用，
不再浪费"重开后首写重存一遍"。测试 `dedup_index_is_rebuilt_after_reopen`。

### 7.4 P1-④ `DEDUP_MAX_ENTRIES` 按段 LRU 淘汰

索引封顶后不整表清空，而是按**所在段**淘汰最久未用的条目（段粒度 LRU），避免"一满就
全部失忆、命中率周期性归零"。writer 单测 `dedup_index_evicts_lru_when_full`。

### 7.5 P2-① 冷段压缩

`vlog_cold_compression = 1`：只在 GC 搬迁冷段（`append_cold`）时对存活条值 zstd 压缩，
热写路径不压（不拖写吞吐）。与 `vlog_compression` 独立；GC 重写判定 mask 改为
`COMPRESSED | VLOG_META_READER_MASK`。测试 `cold_compression_applies_on_gc_migration`。

### 7.6 P2-② 前缀增量编码（delta）

- **写入**：仅热写普通路径（`append_plain`，非 `suppress_delta`）且 `len >= vlog_delta_min_len`；
  writer 维护有界 FIFO 基值缓存 `delta_bases`（按 key 记 `(seg, off, value)`，最多 1024 个 key、
  总副本 ≤4 MB、单基值 ≤64 KB）；公共前缀 ≥ 32 B 且 `suffix_len + 16 < value.len()` 且 entry 不超段时写 delta，
  否则写普通条目；写成功后 `note_ref_from(源段, 基值段)` 建跨段 pin，并把原文登记为新的基值
  （同一 key 的后续版本都相对最新普通基值编码，不产生链式依赖）；
- **值的基值约束**：基值必须是未压缩、非 `VLOG_META_READER_MASK` 的普通条目；同段要求
  `base_off < offset`；整值引用允许指向 delta 目标（ref→delta→plain 最多两跳，读路径走
  `materialize_delta`）；
- **GC**：`is_dedup_ref_raw` 改用 `READER_MASK`，delta 条目和引用一样走"解引用 → 重新写普通
  值"（`append_cold` 内 `suppress_delta = true`，不再制造新 delta 依赖）；`entry_out_targets`
  对 delta 取 `base_seg` 入 pin 图；`forget_segment` 同步清掉指向该段的基值缓存；
- **统计**：`vlog_delta_values`、`vlog_delta_saved_bytes`；
- **格式位**：`VLOG_FORMAT_ENTRY_DELTA = 16`，`VLOG_FORMAT_MAX_KNOWN = 31`；
- **选项**：`vlog_delta`（默认 0）、`vlog_delta_min_len`（默认 256，限 [64, 64 KB]）；
  C API 42/43、dbcmp、run_compare.sh 同步；
- **测试**：`delta_values_are_encoded_and_read_back`、`delta_survives_gc_and_reopen`、
  `delta_option_is_validated_and_min_len_respected`。
- **远端实测**（冷段 CDC / 块压缩 / 冷压缩 / delta 及重启重建代价）：已回填
  `docs/bench/2026-12-19-kpi-round.md` §12。
