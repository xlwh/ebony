//! vLog entry 编解码（01 篇 §5.1）。
//!
//! ```text
//! [0..4]   crc32c: u32   覆盖 [4 .. 4+body_len]（含 pad，不含 crc 自身）
//! [4..5]   meta: u8      bit0 = "GC 拷贝产物"（仅诊断用，读路径忽略）
//!                        bit1 = 1 → value 区是压缩载荷
//!                        bit2..3 = codec（0 = zstd，其余保留）
//!                        bit4 = 1 → value 区是**去重引用**（内容感知编码）
//!                        bit5 = 1 → value 区是 **CDC 分块表**
//!                        bit6 = 1 → 本条是 **CDC 去重块**（key 恒为空）
//!                        bit7 = 1 → value 区是**前缀增量编码**（delta，指向同 key 的旧版本值）
//! [5..7]   klen: u16
//! [7..11]  vlen: u32     value 区的**物理**字节数（压缩时 = 4 + 载荷长度）
//! [11..]   key bytes
//! [..]     value bytes
//!          未压缩：原样值，长度 = vlen
//!          压缩：  [0..4] logical_len: u32（解压后长度）、[4..] zstd frame
//!          引用：  [0..4] logical_len: u32（目标值的逻辑长度）、
//!                  [4..8] seg_id: u32（目标所在段）、
//!                  [8..12] target_off: u32（目标 entry 在段内的偏移）
//!          分块：  [0..4] logical_len: u32、[4..6] count: u16、
//!                  随后 count × [len: u32][seg_id: u32][off: u32]
//!          增量：  [0..4] logical_len: u32、[4..8] base_seg: u32、
//!                  [8..12] base_off: u32、[12..16] prefix_len: u32、[16..] suffix
//! [..]     pad: 0x00，补齐到 4B 边界（长度不显式存储，由 klen/vlen 推出）
//!
//! body_len = 1 + 2 + 4 + klen + vlen + pad
//! 物理总长 = 4 + body_len，恒为 4 的倍数
//! ```
//!
//! 与 WAL record 的差别：这里 **`body_len` 不落盘**，完全由 `klen`/`vlen` 推出，
//! 所以 CRC 覆盖域就是 `[4 .. 4+body_len]`（起点 4、长度 body_len），没有 WAL 那处
//! 偏 3 字节的坑（DD-025）。
//!
//! pad 字节被 CRC 覆盖，因此**必须是确定的 0x00**，否则同一逻辑 entry 会有多种合法编码。
//!
//! # 压缩：为什么 `vlen` 取物理长度
//!
//! `ValueRef::len` 直接等于 `vlen`，而它同时被用作**空间记账**（`compaction.rs` 的
//! live-bytes、GC 的 `discardable_bytes`）与**读路径一次 pread 的覆盖长度**。让它与
//! `vlen` 一样取"磁盘上占多少字节"，这两处语义天然保持正确；逻辑长度只存在于压缩
//! 值区的 4 字节前缀里，由 [`decode_value_into`] 现取现校验。这样 11 字节头、
//! `encoded_len` / `padding_for` 的推导、以及单次 pread 优化都不需要改动。

use crate::types::coding::{crc32c, get_u16, get_u32, put_u16, put_u32, take, DecodeError};

/// entry 定长头长度（`crc(4) + meta(1) + klen(2) + vlen(4)`）。
pub const VLOG_HEADER_SIZE: usize = 11;

/// 对齐粒度。
pub const VLOG_ALIGN: usize = 4;

/// `meta` bit0：本条是 GC 拷贝产物（诊断用）。
pub const VLOG_META_GC_COPY: u8 = 0b0000_0001;

/// `meta` bit1：value 区是压缩载荷（`[logical_len: u32][payload]`）。
pub const VLOG_META_COMPRESSED: u8 = 0b0000_0010;

/// `meta` bit2..3：codec。
pub const VLOG_META_CODEC_SHIFT: u8 = 2;
/// `meta` bit2..3 的掩码（未右移）。
pub const VLOG_META_CODEC_MASK: u8 = 0b0000_1100;

/// codec：zstd。
pub const VLOG_CODEC_ZSTD: u8 = 0;

/// `meta` bit4：value 区是**去重引用**（内容感知编码），指向某个段的一条整值。
///
/// 引用条目的值区只有 12 字节，指向别处先落盘的那条值；读路径必须跟随引用
/// （见 `VlogReader::get_into`），否则会把 12 字节的引用当成值返回。
pub const VLOG_META_DEDUP_REF: u8 = 0b0001_0000;

/// `meta` bit5：value 区是**分块表**（CDC 内容定义切块）。
///
/// 值区 = `[logical_len: u32][count: u16]` + `count` × `[len: u32][seg_id: u32][off: u32]`。
/// 每块本身是目标段里的一条 [`VLOG_META_DEDUP_BLOCK`] 条目。
pub const VLOG_META_DEDUP_CHUNKS: u8 = 0b0010_0000;

/// `meta` bit6：本条是**去重块**（CDC 切出来的一段原始字节，key 恒为空）。
///
/// 块不是用户值：它只被分块表按 `(seg_id, off)` 引用，读路径不能把它当值返回。
pub const VLOG_META_DEDUP_BLOCK: u8 = 0b0100_0000;

/// `meta` bit7：value 区是**前缀增量编码**（P2-②），指向同 key 的旧版本普通值。
///
/// 值区 = `[logical_len: u32][base_seg: u32][base_off: u32][prefix_len: u32][suffix...]`；
/// 逻辑值 = 基值前 `prefix_len` 字节 + `suffix`。基值必须是未压缩、非引用/分块/增量的
/// 普通条目（不允许链式）。与去重/压缩互斥（写入时不叠加）。
pub const VLOG_META_DELTA: u8 = 0b1000_0000;

/// 三个"需要 reader 解引用"的 meta 位掩码。
///
/// GC 与单条解码器都用它判断"这条 entry 的字节不能原样搬、也不能直接当值"。
pub const VLOG_META_DEDUP_MASK: u8 =
    VLOG_META_DEDUP_REF | VLOG_META_DEDUP_CHUNKS | VLOG_META_DEDUP_BLOCK;

/// 所有"必须由 reader 解引用"的 meta 位掩码（去重家族 + delta）。
pub const VLOG_META_READER_MASK: u8 = VLOG_META_DEDUP_MASK | VLOG_META_DELTA;

/// 压缩值区里逻辑长度前缀的字节数。
pub const VLOG_VALUE_LEN_PREFIX: usize = 4;

/// 引用值区的字节数：`[logical_len: u32][seg_id: u32][target_off: u32]`。
pub const VLOG_REF_ZONE_LEN: usize = 12;

/// 引用值区里目标段号的起始位置。
pub const VLOG_REF_SEG_OFF: usize = 4;

/// 引用值区里目标偏移的起始位置。
pub const VLOG_REF_TARGET_OFF: usize = 8;

/// 分块表的定长头：`[logical_len: u32][count: u16]`。
pub const VLOG_CHUNK_HDR_LEN: usize = 6;

/// 分块表里每条块描述的字节数：`[len: u32][seg_id: u32][off: u32]`。
pub const VLOG_CHUNK_DESC_LEN: usize = 12;

/// delta 值区定长头：`[logical_len][base_seg][base_off][prefix_len]`。
pub const VLOG_DELTA_HDR_LEN: usize = 16;

/// 引用 / 块偏移的上界：段内偏移用 u32 表示（单段 ≤ 4GB，远大于默认 256MB）。
pub const VLOG_REF_MAX_TARGET: u64 = u32::MAX as u64;

/// 计算 `(klen, vlen)` 对应的 padding 字节数（补齐到 4B）。
#[inline]
pub fn padding_for(klen: usize, vlen: usize) -> usize {
    let body = 7 + klen + vlen; // meta1 + klen2 + vlen4
    (VLOG_ALIGN - body % VLOG_ALIGN) % VLOG_ALIGN
}

/// 计算 `(klen, vlen)` 对应的物理总长度（含 4B crc 头与 pad）。
#[inline]
pub fn encoded_len(klen: usize, vlen: usize) -> usize {
    4 + 7 + klen + vlen + padding_for(klen, vlen)
}

/// 解析出的 entry 视图（借用输入缓冲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedVlogEntry<'a> {
    pub meta: u8,
    pub key: &'a [u8],
    pub value: &'a [u8],
    /// 本条占用的物理字节数（调用方用它推进 offset）。
    pub total_len: usize,
}

impl ParsedVlogEntry<'_> {
    /// 是否为 GC 拷贝产物。
    #[inline]
    pub fn is_gc_copy(&self) -> bool {
        self.meta & VLOG_META_GC_COPY != 0
    }

    /// value 区是否为压缩载荷。
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.meta & VLOG_META_COMPRESSED != 0
    }

    /// 压缩载荷的 codec（未压缩时无意义）。
    #[inline]
    pub fn codec(&self) -> u8 {
        (self.meta & VLOG_META_CODEC_MASK) >> VLOG_META_CODEC_SHIFT
    }

    /// value 区是否为去重引用（指向另一条整值）。
    #[inline]
    pub fn is_dedup_ref(&self) -> bool {
        self.meta & VLOG_META_DEDUP_REF != 0
    }

    /// value 区是否为 CDC 分块表。
    #[inline]
    pub fn is_chunked(&self) -> bool {
        self.meta & VLOG_META_DEDUP_CHUNKS != 0
    }

    /// 本条是否为去重块条目。
    #[inline]
    pub fn is_block(&self) -> bool {
        self.meta & VLOG_META_DEDUP_BLOCK != 0
    }

    /// 本条是否为 delta（前缀增量）编码。
    #[inline]
    pub fn is_delta(&self) -> bool {
        self.meta & VLOG_META_DELTA != 0
    }

    /// 本条必须由 reader 解引用/拼接才能得到用户值。
    #[inline]
    pub fn needs_reader(&self) -> bool {
        self.meta & VLOG_META_READER_MASK != 0
    }

    /// delta 值区的 `(logical_len, base_seg, base_off, prefix_len, suffix)`；
    /// 调用前须确认 [`Self::is_delta`]。
    ///
    /// 头部不足 16 字节或 `logical_len != prefix_len + suffix.len()` ⇒ 数据损坏。
    pub fn delta_ref(&self) -> Result<(u64, u32, u32, usize, &[u8]), DecodeError> {
        let v = self.value;
        if v.len() < VLOG_DELTA_HDR_LEN {
            return Err(DecodeError::LengthMismatch {
                declared: VLOG_DELTA_HDR_LEN as u64,
                actual: v.len() as u64,
            });
        }
        let get = |o: usize| -> u32 {
            u32::from_le_bytes([v[o], v[o + 1], v[o + 2], v[o + 3]])
        };
        let logical_len = get(0) as u64;
        let base_seg = get(4);
        let base_off = get(8);
        let prefix_len = get(12) as usize;
        let suffix = &v[VLOG_DELTA_HDR_LEN..];
        let actual = prefix_len as u64 + suffix.len() as u64;
        if actual != logical_len {
            return Err(DecodeError::LengthMismatch {
                declared: logical_len,
                actual,
            });
        }
        Ok((logical_len, base_seg, base_off, prefix_len, suffix))
    }

    /// 引用条目的 `(logical_len, seg_id, target_off)`；调用前须确认 [`Self::is_dedup_ref`]。
    ///
    /// 值区长度不是恰好 12 字节 ⇒ 数据损坏（不猜、不裁剪）。
    pub fn dedup_ref(&self) -> Result<(u64, u32, u32), DecodeError> {
        if self.value.len() != VLOG_REF_ZONE_LEN {
            return Err(DecodeError::LengthMismatch {
                declared: VLOG_REF_ZONE_LEN as u64,
                actual: self.value.len() as u64,
            });
        }
        let get = |o: usize| -> u32 {
            u32::from_le_bytes([
                self.value[o],
                self.value[o + 1],
                self.value[o + 2],
                self.value[o + 3],
            ])
        };
        Ok((
            get(0) as u64,
            get(VLOG_REF_SEG_OFF),
            get(VLOG_REF_TARGET_OFF),
        ))
    }

    /// 分块表的 `(logical_len, 块描述列表)`；调用前须确认 [`Self::is_chunked`]。
    ///
    /// 头部或尾部长度不符 ⇒ 数据损坏。
    pub fn chunk_table(&self) -> Result<(u64, Vec<ChunkDesc>), DecodeError> {
        let v = self.value;
        if v.len() < VLOG_CHUNK_HDR_LEN {
            return Err(DecodeError::LengthMismatch {
                declared: VLOG_CHUNK_HDR_LEN as u64,
                actual: v.len() as u64,
            });
        }
        let logical_len =
            u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as u64;
        let count = u16::from_le_bytes([v[4], v[5]]) as usize;
        let want = VLOG_CHUNK_HDR_LEN + count * VLOG_CHUNK_DESC_LEN;
        if v.len() != want {
            return Err(DecodeError::LengthMismatch {
                declared: want as u64,
                actual: v.len() as u64,
            });
        }
        let mut out = Vec::with_capacity(count);
        let mut cur = VLOG_CHUNK_HDR_LEN;
        for _ in 0..count {
            let get = |o: usize| -> u32 {
                u32::from_le_bytes([v[o], v[o + 1], v[o + 2], v[o + 3]])
            };
            out.push(ChunkDesc {
                len: get(cur),
                seg_id: get(cur + 4),
                off: get(cur + 8),
            });
            cur += VLOG_CHUNK_DESC_LEN;
        }
        Ok((logical_len, out))
    }
}

/// 分块表里的一条块描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkDesc {
    /// 块在目标段里的物理值区长度（= 块字节数）。
    pub len: u32,
    pub seg_id: u32,
    pub off: u32,
}

/// 从一条 entry 的**原始字节**判断它是不是引用 / 分块 / 块 / delta 条目。
///
/// GC 用：这几类条目都不能按字节原样搬到新段（引用、分块表与 delta 里的段号/偏移
/// 会指错，块条目只能被 pinned 段整体保留或整体丢弃）。
#[inline]
pub fn is_dedup_ref_raw(raw: &[u8]) -> bool {
    raw.len() > 4 && raw[4] & VLOG_META_READER_MASK != 0
}

/// 把 entry 的 value 区解出**逻辑值**并追加进 `out`；未压缩时直接追加。
///
/// 压缩条目的 value 区 = `[logical_len: u32 LE][payload]`，解压后长度必须等于
/// `logical_len`，否则按数据损坏处理（不猜、不裁剪）。
pub fn decode_value_into(
    parsed: &ParsedVlogEntry<'_>,
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    // 引用 / 分块条目没有独立的逻辑值：必须由 `VlogReader` 解引用。这里显式报错，
    // 绝不能把引用字节当成值交给调用方（否则是静默错误数据）。
    // 块条目（BLOCK）允许解压：块压缩（P1-②）时 value 区同样是 `[logical_len][zstd]`，
    // 由 reader 的 `read_block` 解出块字节。
    if parsed.meta & (VLOG_META_DEDUP_REF | VLOG_META_DEDUP_CHUNKS | VLOG_META_DELTA) != 0 {
        return Err(DecodeError::RefNeedsReader);
    }
    if !parsed.is_compressed() {
        out.extend_from_slice(parsed.value);
        return Ok(());
    }
    let raw = parsed.value;
    if raw.len() < VLOG_VALUE_LEN_PREFIX {
        return Err(DecodeError::LengthMismatch {
            declared: VLOG_VALUE_LEN_PREFIX as u64,
            actual: raw.len() as u64,
        });
    }
    let logical_len = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    decompress_into(
        parsed.codec(),
        &raw[VLOG_VALUE_LEN_PREFIX..],
        logical_len,
        out,
    )
}

#[cfg(feature = "zstd")]
fn decompress_into(
    codec: u8,
    payload: &[u8],
    logical_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    if codec != VLOG_CODEC_ZSTD {
        return Err(DecodeError::CompressionUnavailable { compression: codec });
    }
    let start = out.len();
    out.resize(start + logical_len, 0);
    match zstd::bulk::decompress_to_buffer(payload, &mut out[start..]) {
        Ok(n) if n == logical_len => Ok(()),
        _ => {
            out.truncate(start);
            Err(DecodeError::DecompressFailed {
                expected_len: logical_len as u64,
            })
        }
    }
}

#[cfg(not(feature = "zstd"))]
fn decompress_into(
    codec: u8,
    _payload: &[u8],
    _logical_len: usize,
    _out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    // 构建裁剪掉的二进制不是"数据损坏"，单独报，换带解码器的二进制就能读。
    Err(DecodeError::CompressionUnavailable { compression: codec })
}

/// 追加一条 entry 到 `out`，返回写入的物理字节数。
///
/// # Panics
/// - `key.len() > u16::MAX`；
/// - `value.len() > u32::MAX`；
/// - `out` 的当前长度不是 4 的倍数（entry 起点必须 4B 对齐）。
pub fn append_entry(out: &mut Vec<u8>, key: &[u8], value: &[u8], meta: u8) -> usize {
    assert!(
        key.len() <= u16::MAX as usize,
        "vLog key 超长: {} > 65535",
        key.len()
    );
    assert!(
        value.len() <= u32::MAX as usize,
        "vLog value 超长: {} > u32::MAX",
        value.len()
    );
    assert!(
        out.len() % VLOG_ALIGN == 0,
        "vLog entry 起点未 4B 对齐: off={}",
        out.len()
    );
    let total = encoded_len(key.len(), value.len());
    let start = out.len();
    out.resize(start + total, 0);

    put_u16(out, start + 5, key.len() as u16);
    put_u32(out, start + 7, value.len() as u32);
    out[start + 4] = meta;
    out[start + VLOG_HEADER_SIZE..start + VLOG_HEADER_SIZE + key.len()].copy_from_slice(key);
    let vstart = start + VLOG_HEADER_SIZE + key.len();
    out[vstart..vstart + value.len()].copy_from_slice(value);
    // pad 区域已由 resize 置 0；CRC 覆盖它，所以必须恒为 0x00（否则同一逻辑 entry
    // 会有多种合法编码）。
    let body_len = total - 4;
    let crc = crc32c(&out[start + 4..start + 4 + body_len]);
    put_u32(out, start, crc);
    total
}

/// 在 `buf[off..]` 解析一条 entry 并校验 CRC 与对齐。
///
/// 注意：本函数**不**校验 `klen/vlen` 与 `ValueRef` 是否一致（那是读路径的职责，
/// 见 01 篇 §5.1），但会把两者都返回，便于调用方比较。
pub fn parse_entry(buf: &[u8], off: usize) -> Result<ParsedVlogEntry<'_>, DecodeError> {
    parse_entry_impl(buf, off, true)
}

/// 同 [`parse_entry`]，但**跳过 CRC 校验**。
///
/// 只能用于调用方**已经校验过**这条 entry 的场景（见 `vlog::verified::VerifiedSet`）：
/// vLog 段只追加、不原地修改，段被回收后 id 会复用 —— 复用时调用方必须清空记录。
///
/// 结构、对齐、长度仍然全部校验，只有那一次 O(n) 的 CRC32C 计算被省掉。
pub fn parse_entry_verified(buf: &[u8], off: usize) -> Result<ParsedVlogEntry<'_>, DecodeError> {
    parse_entry_impl(buf, off, false)
}

fn parse_entry_impl(
    buf: &[u8],
    off: usize,
    check_crc: bool,
) -> Result<ParsedVlogEntry<'_>, DecodeError> {
    if off % VLOG_ALIGN != 0 {
        return Err(DecodeError::Truncated {
            need: off + VLOG_ALIGN,
            have: buf.len(),
        });
    }
    let crc = get_u32(buf, off)?;
    let meta = crate::types::coding::get_u8(buf, off + 4)?;
    let klen = get_u16(buf, off + 5)? as usize;
    let vlen = get_u32(buf, off + 7)? as usize;
    let body_len = 7 + klen + vlen + padding_for(klen, vlen);
    let body = take(buf, off + 4, body_len)?;
    if check_crc {
        let actual = crc32c(body);
        if actual != crc {
            return Err(DecodeError::BadCrc {
                expect: crc,
                actual,
            });
        }
    }
    let key = &body[7..7 + klen];
    let value = &body[7 + klen..7 + klen + vlen];
    Ok(ParsedVlogEntry {
        meta,
        key,
        value,
        total_len: 4 + body_len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一条压缩 entry 的 value 区（`[logical_len][zstd payload]`）。
    fn compressed_zone(value: &[u8], logical_len: Option<u32>) -> Vec<u8> {
        let payload = zstd::bulk::compress(value, 1).unwrap();
        let mut zone = Vec::with_capacity(VLOG_VALUE_LEN_PREFIX + payload.len());
        let n = logical_len.unwrap_or(value.len() as u32);
        zone.extend_from_slice(&n.to_le_bytes());
        zone.extend_from_slice(&payload);
        zone
    }

    #[test]
    fn compressed_value_roundtrip() {
        let value = vec![0x5Au8; 4096];
        let zone = compressed_zone(&value, None);
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k1", &zone, VLOG_META_COMPRESSED);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(e.is_compressed());
        assert_eq!(e.codec(), VLOG_CODEC_ZSTD);
        // vlen 是物理长度（含 4B 前缀），不是逻辑长度
        assert_eq!(e.value.len(), zone.len());
        assert!(e.value.len() < value.len());

        let mut out = Vec::new();
        decode_value_into(&e, &mut out).unwrap();
        assert_eq!(out, value);
    }

    /// 引用值区：编码/解析对称，且单条解码器**必须**拒绝它。
    #[test]
    fn dedup_ref_zone_roundtrip_and_decode_rejected() {
        let mut zone = Vec::new();
        zone.extend_from_slice(&4096u32.to_le_bytes());
        zone.extend_from_slice(&7u32.to_le_bytes()); // seg_id
        zone.extend_from_slice(&128u32.to_le_bytes()); // off
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k1", &zone, VLOG_META_DEDUP_REF);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(e.is_dedup_ref());
        assert!(is_dedup_ref_raw(&buf));
        assert_eq!(e.dedup_ref().unwrap(), (4096, 7, 128));
        // 不能把 12 字节引用当成值交出去
        let mut out = Vec::new();
        assert_eq!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::RefNeedsReader)
        );
        assert!(out.is_empty());
    }

    /// 引用值区长度不是 12 ⇒ 损坏，不能猜。
    #[test]
    fn dedup_ref_zone_bad_len_rejected() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &[0u8; 11], VLOG_META_DEDUP_REF);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(matches!(
            e.dedup_ref(),
            Err(DecodeError::LengthMismatch { .. })
        ));
    }

    /// 分块表：编码/解析对称；长度不符报错；解码器拒绝。
    #[test]
    fn chunk_table_roundtrip_and_bad_len_rejected() {
        let mut zone = Vec::new();
        zone.extend_from_slice(&8000u32.to_le_bytes());
        zone.extend_from_slice(&2u16.to_le_bytes());
        for (len, seg, off) in [(3000u32, 1u32, 64u32), (5000, 1, 4096)] {
            zone.extend_from_slice(&len.to_le_bytes());
            zone.extend_from_slice(&seg.to_le_bytes());
            zone.extend_from_slice(&off.to_le_bytes());
        }
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &zone, VLOG_META_DEDUP_CHUNKS);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(e.is_chunked());
        assert!(!e.is_dedup_ref());
        assert!(is_dedup_ref_raw(&buf));
        let (logical, chunks) = e.chunk_table().unwrap();
        assert_eq!(logical, 8000);
        assert_eq!(
            chunks,
            vec![
                ChunkDesc {
                    len: 3000,
                    seg_id: 1,
                    off: 64
                },
                ChunkDesc {
                    len: 5000,
                    seg_id: 1,
                    off: 4096
                }
            ]
        );
        let mut out = Vec::new();
        assert_eq!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::RefNeedsReader)
        );
        // 尾部多 1 字节 ⇒ 长度不符
        let mut bad = zone.clone();
        bad.push(0);
        let mut buf2 = Vec::new();
        append_entry(&mut buf2, b"k", &bad, VLOG_META_DEDUP_CHUNKS);
        let e2 = parse_entry(&buf2, 0).unwrap();
        assert!(matches!(
            e2.chunk_table(),
            Err(DecodeError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn uncompressed_value_passes_through() {
        let value = vec![0x11u8; 32];
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &value, VLOG_META_GC_COPY);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(!e.is_compressed());
        let mut out = Vec::new();
        decode_value_into(&e, &mut out).unwrap();
        assert_eq!(out, value);
    }

    #[test]
    fn compressed_logical_len_mismatch_is_rejected() {
        let value = vec![0x5Au8; 4096];
        // 声明比真实解压结果更长：必须报错，不能把短板值交给调用方
        let zone = compressed_zone(&value, Some(8192));
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &zone, VLOG_META_COMPRESSED);
        let e = parse_entry(&buf, 0).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::DecompressFailed { .. })
        ));
        // 失败时不能留下半截数据
        assert!(out.is_empty());
    }

    #[test]
    fn compressed_value_shorter_than_prefix_is_rejected() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &[0u8; 2], VLOG_META_COMPRESSED);
        let e = parse_entry(&buf, 0).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn unknown_codec_is_reported_not_silently_wrong() {
        let value = vec![0x5Au8; 4096];
        let zone = compressed_zone(&value, None);
        // codec 置 3（保留位）
        let meta = VLOG_META_COMPRESSED | (3 << VLOG_META_CODEC_SHIFT);
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &zone, meta);
        let e = parse_entry(&buf, 0).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::CompressionUnavailable { compression: 3 })
        ));
    }

    #[test]
    fn padding_is_minimal_to_4b() {
        // body = 7 + klen + vlen
        assert_eq!(padding_for(0, 0), 1); // 7 → 8
        assert_eq!(padding_for(1, 0), 0); // 8
        assert_eq!(padding_for(0, 1), 0); // 8
        assert_eq!(padding_for(0, 2), 3); // 9 → 12
        assert_eq!(padding_for(5, 4), 0); // 16
        for klen in 0..40usize {
            for vlen in 0..40usize {
                assert_eq!(encoded_len(klen, vlen) % 4, 0, "k={klen} v={vlen}");
                assert!(encoded_len(klen, vlen) >= 4 + 7 + klen + vlen);
            }
        }
    }

    #[test]
    fn roundtrip_various_sizes() {
        for (klen, vlen) in [(0, 0), (1, 0), (16, 1), (24, 4096), (100, 65536)] {
            let key = vec![b'k'; klen];
            let value = vec![0xA5u8; vlen];
            let mut buf = Vec::new();
            let n = append_entry(&mut buf, &key, &value, 0);
            assert_eq!(n, encoded_len(klen, vlen));
            assert_eq!(buf.len(), n);
            let e = parse_entry(&buf, 0).unwrap();
            assert_eq!(e.key, &key[..]);
            assert_eq!(e.value, &value[..]);
            assert_eq!(e.total_len, n);
            assert!(!e.is_gc_copy());
        }
    }

    #[test]
    fn consecutive_entries_are_all_4b_aligned() {
        let mut buf = Vec::new();
        for i in 0..50u8 {
            let n = append_entry(&mut buf, &[b'a', i], &vec![i; (i as usize) * 7], 0);
            assert_eq!(n % 4, 0);
        }
        let mut off = 0;
        let mut count = 0;
        while off < buf.len() {
            let e = parse_entry(&buf, off).unwrap();
            off += e.total_len;
            count += 1;
        }
        assert_eq!(off, buf.len());
        assert_eq!(count, 50);
    }

    #[test]
    fn crc_covers_padding_bytes() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", b"v", 0); // body=9 → pad=3
        let total = buf.len();
        assert_eq!(total, 16);
        // pad 区域 = [4+9 .. 4+12]
        let mut tampered = buf.clone();
        tampered[total - 1] = 0xFF;
        assert!(matches!(
            parse_entry(&tampered, 0),
            Err(DecodeError::BadCrc { .. })
        ));
    }

    #[test]
    fn crc_covers_meta_and_lengths() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"key", b"value", 0);
        for idx in [0usize, 1, 4, 5, 7] {
            let mut t = buf.clone();
            t[idx] ^= 0x01;
            assert!(parse_entry(&t, 0).is_err(), "翻转 offset {idx} 后应当报错");
        }
    }

    #[test]
    fn gc_copy_flag() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", b"v", VLOG_META_GC_COPY);
        assert!(parse_entry(&buf, 0).unwrap().is_gc_copy());
    }

    #[test]
    fn truncated_rejected() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"hello", b"world", 0);
        for n in 0..buf.len() {
            let r = parse_entry(&buf[..n], 0);
            assert!(r.is_err(), "截断到 {n} 字节仍解析成功");
        }
    }

    #[test]
    fn misaligned_offset_rejected() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", b"v", 0);
        assert!(parse_entry(&buf, 1).is_err());
    }

    #[test]
    #[should_panic(expected = "起点未 4B 对齐")]
    fn append_requires_alignment() {
        let mut buf = vec![0u8; 3];
        append_entry(&mut buf, b"k", b"v", 0);
    }

    #[test]
    fn empty_key_and_value() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"", b"", 0);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(e.key.is_empty());
        assert!(e.value.is_empty());
        assert_eq!(e.total_len, 12);
    }
}
