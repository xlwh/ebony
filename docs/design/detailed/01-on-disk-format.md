# 01 磁盘与内存编码格式规范

| 项 | 值 |
|---|---|
| 所属文档集 | Ebony 详细设计（`docs/design/detailed/`） |
| 上游基线 | `docs/design/2026-12-08-ebony-lsm-design.md` v0.3 §3.3 §6.1 §8 §9.1 §13.1 |
| 状态 | 草案 v1.0 |
| 适用范围 | 所有落盘字节 + 跨模块交换的定长结构 |
| 读者 | 实现者、格式评审者、崩溃恢复测试编写者 |

## 1. 目的与范围

本篇唯一职责：**把一次用户可见的数据变更，精确映射为磁盘上的字节**。任何模块只要产出一个字节，其布局必须能在这篇里查到；本篇没有定义的字节序列一律禁止落盘。

覆盖：

- 通用约定（字节序、对齐、CRC、变长整数、字符串）
- `ValueRef`（16B 定长）
- WAL record / WAL block
- vLog entry
- SST 文件（header / data block / restart / index / bloom / meta / footer）
- manifest edit 与 snapshot
- 内存侧需要与磁盘同构的结构（`FileMeta`、`SegmentMeta`、`LogNumber`）

不覆盖：封闭格式以外的运行期结构（索引缓存条目、迭代器内部状态）—— 见 07 篇。

**v1 / P2 标注纪律**：每节标注 `[v1]` 或 `[P2]`。P2 内容只定义"预留位与不破坏兼容的方式"，不给实现。

## 2. 通用约定

| 约定 | 取值 | 理由 |
|---|---|---|
| 字节序 | 全部 **little-endian** | 目标平台 x86_64 / aarch64 均为 LE；零点拷贝解析 |
| 定长整数 | 显式宽度，禁止 `usize` 落盘 | 跨平台与跨版本稳定 |
| 变长整数 | LEB128 无符号（`varint`），仅用于 manifest edit 与 index 的 delta | 元数据体积敏感 |
| 长度字段 | key 用 `u16`（≤ 4KB 约束下的 64 倍余量），value 用 `u32` | 与 §3.1 语义上限一致 |
| 对齐 | WAL/SST 物理写 4KB 对齐；SST block 起点 4KB 对齐；vLog entry 4B 对齐 | O_DIRECT 兼容（§11.2） |
| 对齐填充字节 | 全 **0x00** | 解析时"长度=0 且剩余全零"可判定为填充区 |
| CRC 算法 | **CRC32C**（Castagnoli，多项式 0x1EDC6F41 反射式 0x82F63B78，init 0xFFFFFFFF，xorout 0xFFFFFFFF） | 硬件 SSE4.2/ARMv8 CRC 指令可用，`crc32c` crate |
| CRC 存储位置 | 紧邻被保护数据的尾部（或结构体末字段），**小端 u32** | 解析时先读整块再校验 |
| magic | `0x45424E59` = ASCII `EBNY` | SST header/footer、manifest 快照 |
| 保留字段 | 一律显式 `reserved: [u8; N]` 且写 0，读时**忽略** | 前向兼容 |
| 未知 enum 判别值 | 读侧报 `Err(Corrupt{reason})`，**不得**猜测 | 防止跨版本误读 |

**禁止事项**：`#[repr(C)]` 结构体直接 `memcpy` 落盘（未定义 padding 内容）；对 `&[u8]` 做 unaligned 引用转换而不做长度校验；用平台 `DefaultHasher` 做任何持久化哈希。

## 3. ValueRef（16B 定长）[v1]

LSM 内所有 value 引用与 WAL 中分离 value 的引用，统一使用该结构。

| 偏移 | 大小 | 字段 | 说明 |
|---|---|---|---|
| 0 | 1 | `kind: u8` | **0=Value（vLog 引用）、1=Delete（墓碑）、2=Inline、3=VLog（GC 搬迁过）**；4..=255 保留（读侧报 Corrupt）。**DD-054**：原表写作 "0=Inline/1=VLog/2=Tombstone"，与实现不符且缺"GC 搬迁过"这一状态 |
| 1 | 4 | `seg_id: u32` | vLog 段号；kind≠VLog 时必写 0 |
| 5 | 6 | `offset: u48` | 段内偏移；kind≠VLog 时必写 0；有效位 48（上限 256TB） |
| 11 | 4 | `len: u32` | Inline：value 字节数；VLog：vLog entry 的 value 字节数；Tombstone：0 |
| 15 | 1 | `pad: u8` | 必写 0，读时忽略 |

内存表示与编码分离：

```rust
pub const VALUE_REF_LEN: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ValueRef {
    pub kind: RefKind,   // Inline | VLog | Tombstone
    pub seg_id: u32,
    pub offset: u64,     // 仅低 48 位有效
    pub len: u32,
}

impl ValueRef {
    pub fn encode(&self) -> [u8; VALUE_REF_LEN];       // 纯函数，无 panic
    pub fn decode(b: &[u8; VALUE_REF_LEN]) -> Result<Self, Error>;
}
```

- 解码校验（**6 条**，逐条有测试 `ebony/tests/value_ref_rules.rs`）：① `kind <= 3`；② `Inline` 时 `seg_id == 0`；③ `Inline` 时 `offset == 0`；④ `Delete` 时 `seg_id/offset/len` 全为 0；⑤ vLog 引用（`Value`/`VLog`）时 `len > 0`；⑥ `pad == 0`。违反即 `Corrupt`（`offset` 的 48 位上限是结构性的：`get_u48` 只读 6 字节）。
- **DD-001**：总体设计 v0.3 §3.3 的"pad 补齐到 16B"落地为"偏移 15 的 1 字节保留"，offset 保持 6 字节紧凑摆放（跨字节边界），实现层用 `[u8;16]` + 手工 encode/decode，不做 `repr(C)` 直映射。代价是每次访问一次 6 字节拼装，收益是零对齐陷阱、格式稳定。

## 4. WAL record 与 WAL 文件 [v1]

### 4.1 文件组织

- 单 WAL 文件上限 128MB（§6.1），文件名 `%08u64.wal`（`log_number` 单调递增，落盘为 u64 十进制定长）。
- 文件按 **32KB block** 组织；**一条 record 不得跨 block**。
- block 内剩余空间不足以放下一条 record 时，写一个 `fragment` 记录（见 4.2 的 `rec_type=0`），把本 block 剩余空间填零，下一条记录从下一 block 起点开始。
- 物理 IO 一律 4KB 对齐、按 4KB 整数倍写出（不足部分由 committer 的写缓冲补零，见 02 篇）。

**DD-004**：总体设计 v0.3 §6.1 表述为"记录按 4KB 扇区对齐填充"。逐条 4KB 对齐会让小记录（≈50B）产生 80 倍空间放大且浪费写带宽。落地为"32KB block + 记录不跨界 + 物理写 4KB 对齐"，语义（可重放、可截断）不变。

### 4.2 record 布局

```
[0..4]  crc32c: u32      覆盖 [4 .. 7+payload_len]（DD-025）
[4..6]  payload_len: u16 本条 payload 字节数（不含 crc 与自身）
[6..7]  rec_type: u8     0=Fragment(不可解析的填充) 1=Full 2=First 3=Middle 4=Last
[7..]   payload
```

- `rec_type=1 (Full)`：payload 完整自洽，直接解析。
- `rec_type=2/3/4`：超大 record（>32KB）被切分为多个物理 record 跨 block 拼接。v1 中 value > 4KB 走 vLog，因此**WAL payload 上限约 4KB×批 + 头**，`First/Middle/Last` 仅在单个 WriteBatch 极大（>32KB）时出现。**实现必须支持**（否则大批量提交会 panic），测试必须覆盖。
- `payload` 内部（`rec_type=Full` 或拼接完成后的逻辑 record）：

```
[0..8]   seq: u64          本批首条记录的 seqno（批内后续记录 seq = seq+i）
[8..12]  count: u32        批内条目数
[12..]   entries[count]
```

- `entry` 布局：

```
[0..1]  op: u8        1=Put 2=Delete
[1..7]  klen/vlen 复合: 
        op=Put  -> [1..3] klen: u16, [3..7] vlen: u32,  [7..] key, 随后 inline value 或 ref
        op=Delete -> [1..3] klen: u16, [3..] key
```

Put 的 value 段由 `value_ref.kind` 决定：
- `kind=Inline`：`[ref 16B][value bytes (ref.len)]` —— Inline 时 ref 的 `seg_id/offset` 为 0，`len` = value 长度，value 本体紧随其后。
- `kind=VLog`：`[ref 16B]`，**value 本体不写入 WAL**（§6.1）。

> 为什么 Inline 也写 16B ref：让 WAL 的重放代码与 SST 的 entry 解析共用同一套 `ValueRef::decode`，减少一条独立格式与对应的测试面。1 条 16B 开销相对典型 4KB value 为 0.4%，可接受（分离阈值 `inline_max_bytes` 的口径见 09 篇 §2.3）。**DD-005**。

**DD-025（实现期修正）**：本节 v1.0 把 CRC 覆盖域写作 `[4 .. 4+payload_len]`，该区间既不包含完整的 `rec_type`，又漏掉 payload 末 3 字节，且长度算错位。落地为 **`[4 .. 7+payload_len]`**，即 `payload_len` + `rec_type` + `payload` 全覆盖、不覆盖 `crc` 自身（与 RocksDB 一致）。同时 entry 布局的范围标注 `[1..5]` 是笔误，Put 实际用到 `[1..7]`（`klen` 2B + `vlen` 4B），已改为 `[1..7]`。

- 已在 `ebony/src/types/wal_record.rs` 落地，并有专门测试逐字节翻转 `payload_len` / `rec_type` / payload 末字节，验证三者都会触发 `BadCrc`。

### 4.3 读取与截断

- 顺序解析。遇到 `crc32c` 不匹配、`payload_len` 越界、`op` 非法值 → **停止解析，视本 record 及其后全部内容为未提交尾部**，按 06 篇恢复流程 `truncate` 到最后一个成功 record 的物理结束位置。
- 遇到 `rec_type=0` 或全零 block 尾部 → 跳到下一 block 边界继续（正常填充，非错误）。
- WAL 重放**必须幂等**：同一 record 重放到已含该 seqno 的 memtable 上，以 max(seqno) 覆盖，不追加新版本。

## 5. vLog entry 与 segment 文件 [v1]

### 5.1 entry 布局

```
[0..4]   crc32c: u32     覆盖 [4 .. 4+body_len]
[4..5]   meta: u8        bit0=1 "GC 拷贝产物"（诊断用）；bit1=1 "值区已压缩"；
                        bit2..3 = codec（0=zstd）；其余位必须为 0
[5..7]   klen: u16
[7..11]  vlen: u32       值区**物理**字节数（压缩时是密文长度，不是原始长度）
[11..]   key bytes
[..]     value bytes     bit1=0 时即原始值；bit1=1 时 = [logical_len:u32 LE][codec 密文]
[..]     pad: 0x00，补齐到 4B 边界（padding 长度不显式存储，由 klen/vlen 推出）
```

- `body_len = 1 + 2 + 4 + klen + vlen + pad`。
- entry 起点由 `ValueRef.offset` 给出，`ValueRef.len == vlen`（**物理**长度）。读侧**必须**校验 `klen/vlen` 与 `ValueRef` 一致、crc 正确；不一致 → `Err(ValueCorrupt{ key, seg_id, offset })`（单键错误，不传染，§9.4）。
- **压缩（bit1）的长度口径**：`vlen` 取密文长度，是为了让 `encoded_len` / `padding_for` / 单次 `pread` 的 `want` 计算 / crc 覆盖范围 / `live_bytes` 记账全部不需要为压缩分叉；逻辑长度写在值区头 4 B（小端），只有解压时用。`padding` 被 crc 覆盖，因此必须确定写 `0x00`。
- entry 不跨 segment：若 active segment 剩余空间 < `最大单 entry 预估`（见 5.3），直接封段滚动。

### 5.2 segment 文件

- 文件名 `%08u32.vlog`（`seg_id` 复用后覆盖写，不使用 `O_APPEND` 语义依赖）。
- 定长预分配策略：`fallocate(seg_size)` 一次性预分配，避免运行期元数据扩展（v1 可选，见 08 篇）。
- segment 无独立 header；**段的元数据全部在 manifest**（`SegmentMeta`：`seg_id / committed_len / total_bytes / discardable_bytes / live_bytes`），因此段文件本身可被判为"纯 append 数据流"，损坏只影响其内 entry。

### 5.3 段内写入约束

| 约束 | 值 | 违反后果 |
|---|---|---|
| 单 entry 上限 | `seg_size - 4KB` | 构造期拒绝写入 `Err(ValueTooLarge)` |
| entry 起点对齐 | 4B | 记录错位 → crc 校验失败 |
| 段剩余空间不足 | 滚动新段，不拆 entry | — |
| 单段上限 | 512MB（默认） | — |

## 6. SST 文件格式 [v1]

### 6.1 文件全景

```
+0        header (8B)
+?        data block 0
          data block 1
          ...
          data block n-1
          index block
          bloom block
          meta block
+f_size-64 footer (64B)
```

- 所有 block 起点 **4KB 对齐**；block 末尾补零到 4KB 倍数。读取时用 footer 内的 `len`（未对齐长度）而非文件切分推导。
- 单文件目标大小由 04 篇的输出切分策略给定（默认 ≥ 2× 下层 target、≤ 32× 该层 target）。

### 6.2 header（8B）

| 偏移 | 大小 | 字段 |
|---|---|---|
| 0 | 4 | `magic = 0x45424E59` |
| 4 | 2 | `format_version = 2`（DD-128；v1 文件为 1，读侧兼容） |
| 6 | 2 | `flags`（bit0..3 保留，全 0） |

### 6.3 data block

```
[block_head: 9B]      仅有 seqno 的块（v2 data/index）
[entries...]
[restart_offsets: u32 × n_restarts]   相对 entries 区起点
[n_restarts: u32]
[block_type: u8]      bit7 = 存在 9B block 头（DD-128），低 7 位 0=data 1=index 2=bloom 3=meta
[compression: u8]     0=none 1=zstd
[payload_uncompressed_len: u32]
[crc32c: u32]         覆盖 [0 .. 该字段起点)，含压缩后 payload 与前述 trailer 字段
```

- 压缩作用于 `block_head + entries + restart 区`；`n_restarts/block_type/compression/uncompressed_len` 明文，便于不整块解压就能判断。
- `block_size`（默认 16KB）指 **压缩前 entries 区** 的目标大小；封块时机为"写入下一条 entry 会超过目标"。单条 entry 超过 block_size 时允许单条独块（避免撕裂写放大）。
- **9B block 头（DD-128，格式 v2）**：

```
[0..8]  base_seqno: u64   该块第 1 条 entry 的 seqno
[8]     block_flags: u8   bit0 = entries_have_seqno（v2 写 1，其余保留）
```

- 头的存在性由 trailer 的 `block_type` bit7 自描述（`BLOCK_TYPE_SEQNO_FLAG = 0x80`）：
  读侧先解析 trailer，再去掉 header 得到 entries 区。因此**不需要给 `Block::parse`
  传文件版本**，同一个解析器同时吃 v1/v2 块。
- v1 块没有头（bit7=0），entry 也不带 seqno；读侧用 `meta.seqno_range.max` 作
  文件级虚拟 seqno（DD-128）。

entry 布局（prefix-compressed，v2 在 `unshared` 后插 seqno delta）：

```
[0..2]   shared: u16      与上一 entry 的 key 公共前缀长度
[2..4]   unshared: u16    本条 key 剩余长度
[..]     seqno_delta      zigzag varint(seqno - base_seqno)（仅 v2 块）
[..]     key_delta        长度 = unshared
[..]     ref: 16B         ValueRef（kind=Inline 时紧跟 value 本体）
[..]     inline_value     ref.kind==Inline 时存在，长度 = ref.len
```

- restart 间隔 **16**：每隔 16 条 entry，`shared=0` 且 key 完整编码，其起点记入 `restart_offsets`。
- 查找：先解码 restart 区得到 `restart_offsets`；对 restart key 二分找到 `<= target` 的最大区间；区间内顺序线性扫描（≤16 条）比较完整 key。restart 偏移仍相对 entries 区起点（v2 为 header 之后），二分/线性扫描算法不变。
- **DD-128 的 delta 必须带符号（对设计草案的修正）**：seqno 与 key 顺序**无关**
  ——同一块里 key 递增、seqno 可能忽大忽小。若按草案只允许非负 delta 并以首条
  entry 的 seqno 为基准，遇到更小的 seqno 会下溢。落地为 **zigzag varint**：
  |偏差| < 64 仍只占 1 字节，与草案的 +1.2B/条 预算一致；块内 seqno 单调时编码
  与无符号写法逐字节相同。
- **DD-005 连带**：entry 统一携带 16B `ValueRef`；Inline value 紧随其后。32B key + 16B ref + 4B 头 ≈ 52B/条，与 §3.4 的 48B 估算同量级，代价模型按 52B 校准；v2 再加约 1.2B/条（DD-128）。

### 6.4 index block

- 结构同 `data block` 的通用 block 容器（`block_type=1`、`compression=0` 强制不压缩：index 本身小且需常驻）。
- v2 的 index 块同样带 9B 头（`block_type` bit7=1）以统一读路径；entry 的
  `seqno_delta` 恒为 0（index entry 不携带 seqno），只多 1B/条与 9B/块。
- 每条 entry 的"key" = 对应 data block 的 **last_key**，"value" = `BlockHandle`：

```
[0..6]  offset: u48
[6..10] len: u32
```

- **DD-006**：总体设计 v0.3 §8.3 写"每个 data block 一条 first_key"。落地为 `last_key`：给定 `target`，`upper_bound(index, target)` 得到的即是可能包含 target 的 block，语义更直接且省一次回退。文件最小 key 由 meta block 记录，不依赖 index。

### 6.5 bloom block

```
[bit_slice: ceil(bits_per_key × n_keys / 8) 字节]
[bits_per_key: u8]
[k: u8]             探测哈希个数
[seed: u32]         参与哈希的 seed（v1 固定 0x9747B28C）
[n_keys_marker: u32] 追加的元素个数（诊断与假阳率统计用）
--- 以下为 §6.3 的统一 trailer（DD-057）---
[n_restarts: u32]   固定 0（bloom 无 restart 表）
[block_type: u8]    2 = bloom
[compression: u8]   固定 0（bloom 不压缩）
[uncompressed_len: u32]
[crc32c: u32]       覆盖 [0 .. 该字段起点)
```

**必须有 trailer/CRC（DD-057）**：没有 CRC 时，位图的位翻转仍能"正常解析"，
`may_contain` 会对存在的 key 返回 `false` → 读路径据此**一次 IO 都不做**，
直接判"不存在" = 静默漏数据。读侧校验失败时退化为"可能存在"（不影响正确性，
但会丢性能），`ebony-inspect verify` 会把它报出来。

- 对 **user key 原始字节**建 bloom；只对 `kind != Tombstone` 的 entry 加入（删掉的 key 不该被判"可能存在"→ 但我们仍需 bloom 过滤 tombstone 查询，**v1 决策：tombstone 也加入 bloom**，理由：查询 tombstone 必须进 block 才能返回"不存在"，bloom 若排除会退化为多层穿透；标注为可配置 `bloom_include_deletes=true`）。
- 哈希：`h1 = crc32c(key, seed)`, `h2 = splitmix64(h1)`；第 i 个探测位 `(h1 + i×h2) % nbits`（double hashing）。
- 假阳性率采集：读侧统计"bloom 命中但 block 内未找到"的次数 → 10 篇指标。

### 6.6 meta block

存放变长元数据，编码为 TLV（`tag u16 | len u32 | payload`），TLV 之后同样跟
§6.3 的统一 trailer（`n_restarts=0`、`block_type=3`、`compression=0`、crc32c，**DD-057**）。
meta 校验失败必须**显式报损坏**（不是降级）：区间/计数错了会误导 compaction。

| tag | 名称 | 内容 |
|---|---|---|
| 1 | `min_key` | 文件最小 user key（含 tombstone） |
| 2 | `max_key` | 文件最大 user key |
| 3 | `seqno_range` | `[min u64][max u64]`。v2 文件里**必须等于** entry seqno 的 `[min, max]`（`verify` 校验，DD-128）；v1 文件是文件级区间，读侧用其 `max` 作虚拟 seqno |
| 4 | `counts` | `[put u32][delete u32][inline_bytes u64][ref_count u32]` |
| 5 | `vlog_refs` | 用于 GC 计量的 per-seg 计数，`[seg_id u32][live_bytes u64][live_count u32] × n` |
| 6 | `level_hint` | 产出该文件的层号（用于 trivial move 与校验） |

**DD-003**：总体设计 v0.3 §8.1 要求 footer 64B 内含"min/max key、entry 数、level"。任意长度 key 塞不进 64B 定长。落地为：footer 只放定长 handle 与计数，**变长 key 与 per-seg 计量移入 meta block**。这同时让 GC 的 live 统计可以在 `mmap` 一页 meta block 后直接读取，无需遍历文件。

### 6.7 footer（64B，文件末固定偏移）

| 偏移 | 大小 | 字段 | 校验 |
|---|---|---|---|
| 0 | 4 | `magic = 0x45424E59` | 必须匹配 |
| 4 | 2 | `format_version = 2` | 必须 ≤ 支持版本（v1 文件为 1） |
| 6 | 1 | `flags` | bit0 = `entries_have_seqno`（v2 写 1）；其余位必须 0 |
| 7 | 1 | `level: u8` | ≤ 最大值 |
| 8 | 12 | `index_handle` | off u48 + len u32 |
| 20 | 12 | `bloom_handle` | off u48 + len u32 |
| 32 | 12 | `meta_handle` | off u48 + len u32 |
| 44 | 4 | `entry_count: u32` | 与 meta counts 一致 |
| 48 | 4 | `footer_crc32c: u32` | 覆盖 [0,48) |
| 52 | 12 | `reserved: [u8;12]` | 全 0 |

打开流程：`pread(文件长度-4096, 4096)` 一次 4KB 对齐读 → 取末 64B → 校验 magic/version/crc → 得到三个 handle。（§8.3 "1 次 4KB 对齐读"）

**版本裁决（DD-128）**：

- `format_version > FORMAT_VERSION` ⇒ `FORMAT_UNSUPPORTED=13`，错误信息提示用
  `ebony-migrate --to-v2` 或升级引擎；**绝不尝试猜测解析**。
- 文件头 `flags` 只允许 bit0（v3 及以后才可增位）；未知位 ⇒ `CORRUPT`。
- `format_version >= 2 && flags.bit0 == 0` 是自相矛盾的文件 ⇒ `CORRUPT`。
- 混合目录：v2 引擎**默认允许**目录里残留 v1 文件（逐文件按各自版本读，
  `Options::allow_v1_files_in_v2_dir=true`）；显式关掉时打开阶段逐个 footer
  检查，遇到 v1 文件即 `FORMAT_UNSUPPORTED`（DD-128）。

### 6.8 写出语义

1. 写到 `<sst_id>.sst.tmp`；
2. 依次写 header / data blocks / index / bloom / meta / footer，全程 4KB 对齐缓冲；
3. `fdatasync(file)`；
4. `rename(tmp → <sst_id>.sst)`；
5. `fsync(dir)`；
6. **此后**才允许在 manifest edit 中引用该文件（06 篇）。

启动时凡是 `.tmp` 一律删除；凡是 manifest 未引用的 `.sst` 一律删除（孤儿文件），两者顺序在恢复流程中固定。

## 7. manifest edit 与 snapshot [v1]

### 7.1 edit record

```
[0..1]   type: u8
[1..5]   len: u32           payload 长度
[5..]    payload
[..]     crc32c: u32        覆盖 [0, 5+len)
```

| type | 名称 | payload |
|---|---|---|
| 1 | `SetSeqno` | `seq: u64`（已持久化的最大 seqno） |
| 2 | `AddFile` | `level u8` + `FileMeta`（见 7.3） |
| 3 | `DelFile` | `level u8` + `sst_id u64` |
| 4 | `AddSegment` | `SegmentMeta`（见 7.4） |
| 5 | `UpdateSegment` | `seg_id u32` + `committed_len u64` + `discardable_bytes u64` |
| 6 | `DropSegment` | `seg_id u32` |
| 7 | `SetLogNumber` | `log_number u64`（此后重放起点） |
| 8 | `CompactionProgress` | 04 篇定义（`level` + range + 已完成字节） |
| 9 | `Snapshot` 起止标记 | 见 7.2 |

- edit 追加写 + `fdatasync` + 原子性由"每条 edit 自带 crc + 尾部截断"保证（不做 rename 整文件替换，v1 改为**追加式 MANIFEST + 定期 snapshot 重建**）。

**DD-007**：总体设计 v0.3 §13.1 描述"每 compaction 一批 `fdatasync` + rename `MANIFEST.tmp → MANIFEST`"。整文件 rename 每次都要重写全量 edit（PB 级文件数可达百万级，不可行）。落地为：`MANIFEST` 追加式日志 + 每 1024 条 edit 生成 `MANIFEST.<n>` snapshot 并 `rename` 切换（sst_id/file 数在 snapshot 中一次性写出）。语义（原子提交、启动回放 ≤1024 条）保持不变。

### 7.2 snapshot 文件

```
header: magic u32 | version u16 | flags u16 | seq u64 | file_count u32 | seg_count u32
body  : FileMeta × file_count ; SegmentMeta × seg_count
tail  : crc32c u32（覆盖 header+body）
```

文件名 `MANIFEST-<n>`，`CURRENT` 文件内容为一行十进制 `n` + `\n`（10 字节定长补零），写 `CURRENT.tmp` + `fsync` + `rename` 切换。

### 7.3 FileMeta（磁盘形态）

```
[sst_id u64][file_size u64][level u8][flags u8][smallest_key: u16 len + bytes]
[largest_key: u16 len + bytes][seqno_min u64][seqno_max u64]
[entry_count u64][deleted_count u64][vlog_live_bytes u64][reserved u8×8]
```

- `FileMeta` 是 manifest 与内存 `Version` 的唯一权威形态；读路径只读内存副本。

### 7.4 SegmentMeta（磁盘形态）

```
[seg_id u32][committed_len u64][total_bytes u64][discardable_bytes u64]
[live_bytes u64][state u8][vlog_format u8][codec u8][reserved u8×5]
```

- `state`：0=Active 1=Sealed 2=GcSource 3=PendingDrop 4=Dead（状态机与命名以 05 篇 §3 为准）。
- `vlog_format`：0=`RAW`（段内全是未压缩 entry）1=`ENTRY_ZSTD`（**可能**含压缩 entry，按 entry 的 `meta` bit1 判断）。
  `codec` 预留为整段默认 codec（当前恒 0）。**降级门禁**：读到 `vlog_format > 1` 或 `reserved` 尾部非 0
  → `DecodeError::BadPadding`，打开失败而不是静默误解析 —— 老二进制不认识这两个字节，
  因此"新库可在老版本打开"这件事只对 `vlog_format=0` 且 `reserved` 全 0 的库成立。

## 8. 内存同构约束

以下结构在内存与磁盘必须字段一致（可多不可少，多的必须是可重算的缓存）：

| 结构 | 磁盘 | 必存字段 | 可重算缓存 |
|---|---|---|---|
| `ValueRef` | WAL / SST entry / vLog 引用 | kind, seg_id, offset, len | — |
| `FileMeta` | manifest / meta block | 全部 | bloom 指纹、index 驻留标记 |
| `SegmentMeta` | manifest | 全部 | 垃圾率（= discardable/total，可重算但需持久化以省启动扫描） |

## 9. 失败路径与错误码

| 场景 | 检测点 | 返回 | 后续 |
|---|---|---|---|
| `ValueRef` 判别值非法 / 字段自相矛盾 | decode | `Corrupt{ file, offset, reason }` | 该 block 判损坏；点读单键失败，scan 中断并报错 |
| SST footer magic/crc 错 | 打开文件 | `SstCorrupt` | 文件不可用；该 sst_id 列入 `corrupt_files`，manifest 保留记录以便诊断，不自动删除 |
| block crc 错 | 读 block | `SstCorrupt` | 同上 |
| block 解压失败 / 解压后长度不符 | 读 block | `SstCorrupt` | 同上 |
| vLog entry crc 错 | 点读 | `ValueCorrupt{ seg_id, offset }` | 单键错误（§9.4），GC 将其视为不可拷贝并记录告警 |
| vLog `klen/vlen` 与 ref 不符 | 点读 | `ValueCorrupt` | 同上 |
| WAL record crc 错 | 重放 | 非错误：按未提交尾部处理 | truncate（06 篇） |
| manifest edit crc 错 | 回放 | 非错误：尾部截断至最后一条合法 edit | 结合 snapshot 重放；若 gap 在中间则 `RecoveryFailed` |
| 未知 `format_version` | 打开 | `UnsupportedVersion` | 拒绝打开，不尝试读 |

## 10. 版本兼容与演进规则

- `format_version` 升级仅在**不兼容变更**时 +1；新增字段优先占用 `reserved`/`flags` 位。
- 读侧规则：`flags` 中未知位为 0 → 可读；未知位为 1 → 拒绝（`UnsupportedFeature`）。
- 写侧规则：新版本写旧格式时，必须置对应 `flags` 位而非静默改布局。
- **P2**：文件头 `flags` bit0..3 仍全保留（bit0..1 曾计划给"block 级 varint key 长度"/"per-block 独立压缩算法"）；footer 的 `flags` bit0 已被 DD-128 用作 `entries_have_seqno`，P2 只能继续往上增位。

## 11. 自检清单

- [x] 任取一次 `set(k,v)`，能从本篇唯一推出 WAL 与 vLog 的完整字节序列（含 padding 位置）。**已验证**：`ebony/tests/format_spec.rs::vlog_entry_bytes_are_derivable_from_spec` 与 `wal_record_bytes_are_derivable_from_spec` —— 做法是**按文档手写**期望字节（逐字段按偏移拼、pad 长度按 `4 - body%4` 算、crc 按文档给的覆盖域算），再与实现的编码器**逐字节比对**。若文档漏了 padding 位置、crc 覆盖域或字段宽度，手写版立刻对不上。两条用例同时断言"文档推导出的长度 == 实现返回的长度"（vLog 的 `padding_for`/`encoded_len`、WAL 的 `physical_len`），并反向解析验证内容一致。
- [x] `ValueRef` 三种 kind 的非法组合共 6 条校验规则全部有明确返回。**已验证**：`ebony/tests/value_ref_rules.rs`（规则 1 kind>3、规则 2/3 Inline 带 seg_id/offset、规则 4 Delete 带 seg_id/offset/len、规则 5 vLog 引用 len=0、规则 6 pad≠0；另有反向用例确保合法编码不被误拒）。其中规则 5 原实现缺失，已补（**DD-054**）。
- [x] WAL 记录不跨 32KB block 的规则可由"写入器"与"解析器"双向验证（构造 32767B 边界用例）。**已验证**：`format_spec.rs::wal_fragments_never_cross_block_boundary`（**计划侧**：遍历 `block_off ∈ {0,1,7,8,32760,32761,32767}` × `logical_len ∈ {1, 7, WAL_MAX_PAYLOAD, WAL_MAX_PAYLOAD+1, 100KB}`，逐片断言"`cur + 7 + payload ≤ 32768`"且各片 payload 之和等于逻辑长度）+ `wal_32767_boundary_round_trips_through_real_bytes`（**字节侧**：先占 1 字节使剩余恰为 32767，把"刚好填满"与"多 1 字节"两种逻辑记录**真的写出来**，再用 `parse_phys_record` 逐片解析拼回，与原始 payload 逐字节比对）。写这两条时发现测试自身的两处边界假设错误（恰好填满 block 后 `cur` 必须归零，计划里不会为"剩余 0 字节"发 `ZeroPad(0)`）—— 说明该边界确实容易写错，值得用例守住。
- [x] SST 各 block 的 crc 覆盖域互不重叠、无未覆盖字节（有图示）。**已验证**：`ebony/tests/sst_coverage.rs` —— 对真实写出的 SST 逐字节校验：block 起点 4KB 对齐且无空洞、`header(4KB) + Σ对齐后 block + footer(64B) == 文件长度`、每个 block 的 crc 覆盖 `[off, off+len-4)` 且两两不重叠、对齐填充全 0、footer crc 覆盖 `[0,48)`。**该用例暴露了真问题**：§6.5/§6.6 的 bloom / meta 布局没有 trailer，即**完全没有 CRC** —— bloom 位翻转会变成假阴性（存在的 key 被判"一定不存在"→ 静默漏数据）。已按 §6.3 的 `block_type` 枚举补齐 trailer（**DD-057**），并用 `corrupted_bloom_degrades_instead_of_false_negative` / `corrupted_meta_block_is_detected` 锁定行为。
- [x] footer 64B 字段总长 = 64 且 `footer_crc32c` 覆盖 [0,48)。**已验证**：`format_spec.rs::footer_layout_matches_spec` —— 按 §6.7 表格**逐字段断言偏移与宽度**：`[0..4)` magic、`[4..6)` version=2、`[6]` flags=1（`entries_have_seqno`）、`[7]` level、`[8..14)`+`[14..18)` index handle（off u48 + len u32）、`[20..26)`+`[26..30)` bloom、`[32..38)`+`[38..42)` meta、`[44..48)` entry_count、`[48..52)` crc（断言 `crc == crc32c(&bytes[..48])`）、`[52..64)` reserved 全 0；并反向 `Footer::decode` 校验字段一致。`sst_coverage.rs` 另有端到端断言（footer 位于文件末 64B 且 crc 自洽）。
- [x] index 用 `last_key` + `upper_bound` 能唯一定位任一 key 的 block（构造含 restart 边界的用例）。**已验证**：`format_spec.rs::index_upper_bound_locates_every_key_including_restart_boundaries` —— 三个 block 的 `last_key` 取在 restart 间隔（16）的整数倍（`k015`/`k031`/`k047`），逐条断言 `upper_bound` 的五种边界：① key **恰好等于**某块 last_key ⇒ 定位到该块（不是下一块）；② 落在两块之间 ⇒ 下一块；③ 小于第一块 ⇒ 0；④ 大于所有 ⇒ `None`（不在本文件）；⑤ 遍历 0..48 每个 key 都能定位到合法 block。block 内的 restart 边界二分由 `ebony/tests/read_path.rs::restart_boundary_keys_are_found` 覆盖，两者合起来是"index → block → 块内二分"的完整链路。
- [x] manifest 追加 + snapshot 切换后，回放结果与原 edit 序列等价（差分测试）。**已验证**：`ebony/tests/manifest_recovery.rs::snapshot_roll_equals_continuous_appends` —— A 单 manifest 连续追加 1200 条 edit 不滚动；B 同一串 edit 在 `should_roll()`（1024 条）为真时滚动一次。断言两边 `Version` **完全相等**（`Version: PartialEq`），且 A/B 的 manifest 代数不同（确认 B 真的滚动过）。
- [x] 所有 `[P2]` 标记项均落在 `reserved`/`flags` 上，不影响 v1 解析。**已验证**：`format_spec.rs::reserved_bits_reject_non_zero_values` —— ① footer `flags[6]` 出现 bit0 之外的位 ⇒ **拒绝**；② footer `reserved[52..64)` 非 0 ⇒ **拒绝**（§6.7 校验列写明"全 0"）；③ `ValueRef` 的 `pad` 非 0 ⇒ 拒绝（DD-054 规则 6）；④ vLog entry 的 `meta` 未定义位被 CRC 覆盖 ⇒ 改它必然被发现。**P2 的正确姿势由此确定**：预留字节必须保持 0，P2 扩展要**升 `format_version`**（打开层比对 `FORMAT_VERSION` 后拒绝高版本）。两条路都让 v1 永远不会**静默误解析** P2 数据 —— 这才是"不影响 v1 解析"的准确含义。附注：本篇目前**没有实际的 `[P2]` 条目**（只有 §1 的标注纪律声明），因此本项验的是"预留位契约"，未来新增 P2 条目时直接套用。

## 12. 变更记录

| 日期 | 版本 | 变更 |
|---|---|---|
| 2026-12-08 | v1.0 | 首版：确立 DD-001/003/004/005/006/007 |
| 2026-12-19 | v1.1 | 格式 v2（DD-128~132）：§6.2/§6.7 版本号升 2、footer `flags` bit0 定名 `entries_have_seqno`；§6.3 增 9B block 头（`base_seqno` + `block_flags`，trailer `block_type` bit7 自描述）与 entry 的 zigzag varint `seqno_delta`（**对草案的修正**：seqno 与 key 顺序无关，非负 delta 会下溢）；§6.4 index 同步带 9B 头（delta 恒 0）；§6.6 `seqno_range` 在 v2 必须等于 entry 的 `[min,max]`；§6.7 补版本裁决与混合目录策略（`allow_v1_files_in_v2_dir`、`ebony-migrate --to-v2`） |
| 2026-12-09 | v1.3 | §11 勾选剩余 6 项（字节序列可推导、WAL 不跨 block 双向验证、footer 布局、index 定位、manifest 回放等价、预留位契约）；新增 `ebony/tests/format_spec.rs`（7 用例） |
| 2026-12-08 | v1.2 | §6.5/§6.6 补统一 trailer：bloom / meta 原来**完全没有 CRC**，bloom 位翻转会造成假阴性（静默漏数据）（**DD-057**）；§11 勾选 crc 覆盖域验收项 |
| 2026-12-08 | v1.1 | 修正 §4.2 两处错误：CRC 覆盖域改为 `[4..7+payload_len]`、entry 范围标注 `[1..5]`→`[1..7]`（DD-025）；已在 `ebony-types::wal_record` 落地 |