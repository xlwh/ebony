//! SST index block（01 篇 §6.4、DD-006）。
//!
//! 结构与 data block 共用同一套 block 容器（`payload + trailer`），差别只在
//! entry 的 value 是 [`BlockHandle`]（10B）而不是 `ValueRef`：
//!
//! ```text
//! entry: [shared u16][unshared u16][key_delta][BlockHandle 10B]
//! ```
//!
//! key = 对应 data block 的 **last_key**（DD-006）。查找时用
//! `upper_bound(last_keys, target)` 得到"可能包含 target 的 block"，
//! 语义比 `first_key` + 回退更直接。
//!
//! restart 间隔与 data block 一致（16），因此可以直接复用同一套"restart 二分 +
//! 区间内线性扫描"的查找策略。

use crate::types::coding::{
    crc32c, get_u16, get_u32, get_u8, get_varint64, put_u16, put_u64, put_varint64, take,
    DecodeError,
};
use crate::types::sst_block::{
    BLOCK_FLAG_ENTRIES_HAVE_SEQNO, BLOCK_HEADER_SIZE, BLOCK_TRAILER_SIZE, BLOCK_TYPE_INDEX,
    BLOCK_TYPE_SEQNO_FLAG, COMPRESSION_NONE, RESTART_INTERVAL,
};
use crate::types::sst_meta::BlockHandle;

/// index block 构造器。
#[derive(Debug, Default)]
pub struct IndexBuilder {
    buf: Vec<u8>,
    restarts: Vec<u32>,
    last_key: Vec<u8>,
    entries: usize,
    /// v2：payload 前有 9B 头，每条 entry 带一个恒为 0 的 varint delta，
    /// 以保持"data/index 共用同一套容器"（DD-128）。
    seqno_header: bool,
}

impl IndexBuilder {
    pub fn new() -> Self {
        IndexBuilder::default()
    }

    /// v2 index block（带 9B 头 + 零 delta）。
    pub fn new_with_seqno() -> Self {
        IndexBuilder {
            seqno_header: true,
            ..IndexBuilder::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    pub fn entries(&self) -> usize {
        self.entries
    }

    /// 追加一条 `(last_key, handle)`。
    ///
    /// # Panics
    /// `last_key` 必须严格递增（data block 的 last_key 天然递增）。
    pub fn add(&mut self, last_key: &[u8], handle: BlockHandle) {
        if self.entries > 0 {
            assert!(
                self.last_key.as_slice() < last_key,
                "index 的 last_key 必须严格递增"
            );
        }
        let is_restart = self.entries % RESTART_INTERVAL == 0;
        let shared = if is_restart {
            self.restarts.push(self.buf.len() as u32);
            0
        } else {
            common_prefix_len(&self.last_key, last_key)
        };
        let unshared = last_key.len() - shared;
        assert!(shared <= u16::MAX as usize && unshared <= u16::MAX as usize);

        let start = self.buf.len();
        self.buf.resize(start + 4, 0);
        put_u16(&mut self.buf, start, shared as u16);
        put_u16(&mut self.buf, start + 2, unshared as u16);
        if self.seqno_header {
            put_varint64(&mut self.buf, 0);
        }
        self.buf.extend_from_slice(&last_key[shared..]);
        self.buf.extend_from_slice(&handle.encode_compact());

        self.last_key.clear();
        self.last_key.extend_from_slice(last_key);
        self.entries += 1;
    }

    /// 封块（index 强制不压缩：它本身小且需常驻，01 篇 §6.4）。
    pub fn finish(self) -> Vec<u8> {
        let mut out = if self.seqno_header {
            let mut v = Vec::with_capacity(self.buf.len() + BLOCK_HEADER_SIZE);
            let mut hdr = [0u8; BLOCK_HEADER_SIZE];
            put_u64(&mut hdr, 0, 0); // base_seqno = 0
            hdr[8] = BLOCK_FLAG_ENTRIES_HAVE_SEQNO;
            v.extend_from_slice(&hdr);
            v.extend_from_slice(&self.buf);
            v
        } else {
            self.buf
        };
        for off in &self.restarts {
            out.extend_from_slice(&off.to_le_bytes());
        }
        let payload_len = out.len();
        out.extend_from_slice(&(self.restarts.len() as u32).to_le_bytes());
        out.push(
            BLOCK_TYPE_INDEX
                | if self.seqno_header {
                    BLOCK_TYPE_SEQNO_FLAG
                } else {
                    0
                },
        );
        out.push(COMPRESSION_NONE);
        out.extend_from_slice(&(payload_len as u32).to_le_bytes());
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }
}

/// 解析 index block，返回按 key 升序的 `(last_key, handle)`。
pub fn parse_index(raw: &[u8]) -> Result<Vec<(Vec<u8>, BlockHandle)>, DecodeError> {
    if raw.len() < BLOCK_TRAILER_SIZE {
        return Err(DecodeError::Truncated {
            need: BLOCK_TRAILER_SIZE,
            have: raw.len(),
        });
    }
    let crc_off = raw.len() - 4;
    let expect = get_u32(raw, crc_off)?;
    let actual = crc32c(&raw[..crc_off]);
    if expect != actual {
        return Err(DecodeError::BadCrc { expect, actual });
    }
    let n_restarts = get_u32(raw, raw.len() - BLOCK_TRAILER_SIZE)? as usize;
    let raw_type = get_u8(raw, raw.len() - 10)?;
    let has_seqno = raw_type & BLOCK_TYPE_SEQNO_FLAG != 0;
    let block_type = raw_type & !BLOCK_TYPE_SEQNO_FLAG;
    if block_type != BLOCK_TYPE_INDEX {
        return Err(DecodeError::BadTag(raw_type));
    }
    let compression = get_u8(raw, raw.len() - 9)?;
    if compression != COMPRESSION_NONE {
        return Err(DecodeError::BadTag(compression));
    }
    let payload = &raw[..raw.len() - BLOCK_TRAILER_SIZE];
    let table_len = n_restarts * 4;
    if table_len > payload.len() {
        return Err(DecodeError::Truncated {
            need: table_len,
            have: payload.len(),
        });
    }
    let entries_end = payload.len() - table_len;
    let (entries_start, data) = if has_seqno {
        if entries_end < BLOCK_HEADER_SIZE {
            return Err(DecodeError::Truncated {
                need: BLOCK_HEADER_SIZE,
                have: entries_end,
            });
        }
        (BLOCK_HEADER_SIZE, &payload[BLOCK_HEADER_SIZE..entries_end])
    } else {
        (0, &payload[..entries_end])
    };
    let entries_end = entries_end - entries_start;

    let mut out = Vec::new();
    let mut prev_key: Vec<u8> = Vec::new();
    let mut off = 0usize;
    while off < entries_end {
        let shared = get_u16(data, off)? as usize;
        let unshared = get_u16(data, off + 2)? as usize;
        if shared > prev_key.len() {
            return Err(DecodeError::LengthMismatch {
                declared: shared as u64,
                actual: prev_key.len() as u64,
            });
        }
        let mut cur = off + 4;
        if has_seqno {
            // index 的 seqno delta 恒为 0，读出推进即可。
            get_varint64(data, &mut cur)?;
        }
        let delta = take(data, cur, unshared)?;
        let mut key = Vec::with_capacity(shared + unshared);
        key.extend_from_slice(&prev_key[..shared]);
        key.extend_from_slice(delta);
        let handle_off = cur + unshared;
        let handle = BlockHandle::decode_compact(take(data, handle_off, 10)?)?;
        out.push((key.clone(), handle));
        prev_key = key;
        off = handle_off + 10;
    }
    Ok(out)
}

#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// 在升序的 `last_keys` 上做 `upper_bound`：返回第一个 `last_key >= target` 的下标。
///
/// 找不到（target 大于所有 key）返回 `None`。
pub fn upper_bound(keys: &[(Vec<u8>, BlockHandle)], target: &[u8]) -> Option<usize> {
    let mut lo = 0usize;
    let mut hi = keys.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if keys[mid].0.as_slice() < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo < keys.len() {
        Some(lo)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::coding::put_u32;

    fn build(n: usize) -> Vec<u8> {
        let mut b = IndexBuilder::new();
        for i in 0..n {
            let key = format!("key{i:06}").into_bytes();
            b.add(&key, BlockHandle::new((i as u64) * 4096, 4096));
        }
        b.finish()
    }

    #[test]
    fn roundtrip() {
        let raw = build(50);
        let idx = parse_index(&raw).unwrap();
        assert_eq!(idx.len(), 50);
        for (i, (k, h)) in idx.iter().enumerate() {
            assert_eq!(k, &format!("key{i:06}").into_bytes());
            assert_eq!(*h, BlockHandle::new((i as u64) * 4096, 4096));
        }
    }

    #[test]
    fn prefix_compression_applied() {
        let mut b = IndexBuilder::new();
        for i in 0..20 {
            b.add(format!("key{i:06}").as_bytes(), BlockHandle::new(i, 100));
        }
        let raw = b.finish();
        let idx = parse_index(&raw).unwrap();
        assert_eq!(idx.len(), 20);
        // 第二条的 shared 应为 8（"key00000" vs "key00001"）
        let payload = &raw[..raw.len() - BLOCK_TRAILER_SIZE];
        let second = 4 + 9 + 10; // 第一条 entry 长度
        assert_eq!(get_u16(payload, second).unwrap(), 8);
    }

    #[test]
    fn v2_index_roundtrip() {
        let mut b = IndexBuilder::new_with_seqno();
        for i in 0..50 {
            let key = format!("key{i:06}").into_bytes();
            b.add(&key, BlockHandle::new((i as u64) * 4096, 4096));
        }
        let raw = b.finish();
        let idx = parse_index(&raw).unwrap();
        assert_eq!(idx.len(), 50);
        assert_eq!(idx[49].0, b"key000049".to_vec());
        assert_eq!(idx[49].1, BlockHandle::new(49 * 4096, 4096));
    }

    #[test]
    fn upper_bound_semantics() {
        let idx = parse_index(&build(10)).unwrap();
        // 精确命中 → 该 block
        assert_eq!(upper_bound(&idx, b"key000003"), Some(3));
        // 中间值 → 下一个 block
        assert_eq!(upper_bound(&idx, b"key0000035"), Some(4));
        // 小于最小 → 第一个
        assert_eq!(upper_bound(&idx, b"aaa"), Some(0));
        // 大于最大 → None
        assert_eq!(upper_bound(&idx, b"zzz"), None);
    }

    #[test]
    fn empty_index() {
        let raw = IndexBuilder::new().finish();
        let idx = parse_index(&raw).unwrap();
        assert!(idx.is_empty());
        assert_eq!(upper_bound(&idx, b"x"), None);
    }

    #[test]
    fn crc_and_type_checked() {
        let mut raw = build(5);
        let n = raw.len();
        raw[n / 2] ^= 0xFF;
        assert!(matches!(parse_index(&raw), Err(DecodeError::BadCrc { .. })));

        let mut raw = build(5);
        let n = raw.len();
        raw[n - 10] = 0; // block_type 改成 data
        let crc = crc32c(&raw[..n - 4]);
        put_u32(&mut raw, n - 4, crc);
        assert_eq!(parse_index(&raw), Err(DecodeError::BadTag(0)));
    }

    #[test]
    #[should_panic(expected = "严格递增")]
    fn out_of_order_panics() {
        let mut b = IndexBuilder::new();
        b.add(b"b", BlockHandle::new(0, 1));
        b.add(b"a", BlockHandle::new(1, 1));
    }
}
