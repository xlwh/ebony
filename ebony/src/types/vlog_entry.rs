//! vLog entry 编解码（01 篇 §5.1）。
//!
//! ```text
//! [0..4]   crc32c: u32   覆盖 [4 .. 4+body_len]（含 pad，不含 crc 自身）
//! [4..5]   meta: u8      bit0 = "GC 拷贝产物"（仅诊断用，读路径忽略）
//! [5..7]   klen: u16
//! [7..11]  vlen: u32
//! [11..]   key bytes
//! [..]     value bytes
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

use crate::types::coding::{crc32c, get_u16, get_u32, put_u16, put_u32, take, DecodeError};

/// entry 定长头长度（`crc(4) + meta(1) + klen(2) + vlen(4)`）。
pub const VLOG_HEADER_SIZE: usize = 11;

/// 对齐粒度。
pub const VLOG_ALIGN: usize = 4;

/// `meta` bit0：本条是 GC 拷贝产物（诊断用）。
pub const VLOG_META_GC_COPY: u8 = 0b0000_0001;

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
