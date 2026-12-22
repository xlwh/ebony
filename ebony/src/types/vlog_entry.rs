//! vLog entry 编解码（01 篇 §5.1）。
//!
//! ```text
//! [0..4]   crc32c: u32   覆盖 [4 .. 4+body_len]（含 pad，不含 crc 自身）
//! [4..5]   meta: u8      bit0 = "GC 拷贝产物"（仅诊断用，读路径忽略）
//!                        bit1 = 1 → value 区是压缩载荷
//!                        bit2..3 = codec（0 = zstd，其余保留）
//!                        bit4 = 1 → value 区是**段内引用**（内容感知编码）
//! [5..7]   klen: u16
//! [7..11]  vlen: u32     value 区的**物理**字节数（压缩时 = 4 + 载荷长度）
//! [11..]   key bytes
//! [..]     value bytes
//!          未压缩：原样值，长度 = vlen
//!          压缩：  [0..4] logical_len: u32（解压后长度）、[4..] zstd frame
//!          引用：  [0..4] logical_len: u32（目标值的逻辑长度）、
//!                  [4..8] target_off: u32（**同段内**目标 entry 的偏移）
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

/// `meta` bit4：value 区是**段内引用**（内容感知编码 / 段内去重）。
///
/// 引用条目的值区只有 8 字节，指向**同一个段**里先前落盘的那条值；读路径必须
/// 跟随引用（见 `VlogReader::get_into`），否则会把 8 字节的引用当成值返回。
pub const VLOG_META_DEDUP_REF: u8 = 0b0001_0000;

/// 压缩值区里逻辑长度前缀的字节数。
pub const VLOG_VALUE_LEN_PREFIX: usize = 4;

/// 引用值区的字节数：`[logical_len: u32][target_off: u32]`。
pub const VLOG_REF_ZONE_LEN: usize = 8;

/// 引用值区里目标偏移的起始位置。
pub const VLOG_REF_TARGET_OFF: usize = 4;

/// 引用值区里目标偏移的上界：段内偏移用 u32 表示（单段 ≤ 4GB，远大于默认 256MB）。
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

    /// value 区是否为段内引用。
    #[inline]
    pub fn is_dedup_ref(&self) -> bool {
        self.meta & VLOG_META_DEDUP_REF != 0
    }

    /// 引用条目的 `(logical_len, target_off)`；调用前须确认 [`Self::is_dedup_ref`]。
    ///
    /// 值区长度不是恰好 8 字节 ⇒ 数据损坏（不猜、不裁剪）。
    pub fn dedup_ref(&self) -> Result<(u64, u32), DecodeError> {
        if self.value.len() != VLOG_REF_ZONE_LEN {
            return Err(DecodeError::LengthMismatch {
                declared: VLOG_REF_ZONE_LEN as u64,
                actual: self.value.len() as u64,
            });
        }
        let logical_len = u32::from_le_bytes([
            self.value[0],
            self.value[1],
            self.value[2],
            self.value[3],
        ]) as u64;
        let target_off = u32::from_le_bytes([
            self.value[VLOG_REF_TARGET_OFF],
            self.value[VLOG_REF_TARGET_OFF + 1],
            self.value[VLOG_REF_TARGET_OFF + 2],
            self.value[VLOG_REF_TARGET_OFF + 3],
        ]);
        Ok((logical_len, target_off))
    }
}

/// 从一条 entry 的**原始字节**判断它是不是段内引用。
///
/// GC 用：引用条目不能按字节原样搬到新段（目标偏移指向前一个段），必须先解引用。
#[inline]
pub fn is_dedup_ref_raw(raw: &[u8]) -> bool {
    raw.len() > 4 && raw[4] & VLOG_META_DEDUP_REF != 0
}

/// 把 entry 的 value 区解出**逻辑值**并追加进 `out`；未压缩时直接追加。
///
/// 压缩条目的 value 区 = `[logical_len: u32 LE][payload]`，解压后长度必须等于
/// `logical_len`，否则按数据损坏处理（不猜、不裁剪）。
pub fn decode_value_into(
    parsed: &ParsedVlogEntry<'_>,
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    // 引用条目没有独立的值：必须由 `VlogReader` 先跟随引用。这里显式报错，
    // 绝不能把 8 字节的引用当成值交给调用方（否则是静默错误数据）。
    if parsed.is_dedup_ref() {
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
        zone.extend_from_slice(&128u32.to_le_bytes());
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k1", &zone, VLOG_META_DEDUP_REF);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(e.is_dedup_ref());
        assert!(is_dedup_ref_raw(&buf));
        assert_eq!(e.dedup_ref().unwrap(), (4096, 128));
        // 不能把 8 字节引用当成值交出去
        let mut out = Vec::new();
        assert_eq!(
            decode_value_into(&e, &mut out),
            Err(DecodeError::RefNeedsReader)
        );
        assert!(out.is_empty());
    }

    /// 引用值区长度不是 8 ⇒ 损坏，不能猜。
    #[test]
    fn dedup_ref_zone_bad_len_rejected() {
        let mut buf = Vec::new();
        append_entry(&mut buf, b"k", &[0u8; 7], VLOG_META_DEDUP_REF);
        let e = parse_entry(&buf, 0).unwrap();
        assert!(matches!(
            e.dedup_ref(),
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
