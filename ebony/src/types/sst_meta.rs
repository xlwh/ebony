//! SST footer（64B）与 meta block（TLV）（01 篇 §6.6/§6.7、DD-003/DD-006/DD-026）。
//!
//! # footer（文件末 64B，定长）
//!
//! | 偏移 | 大小 | 字段 |
//! |---|---|---|
//! | 0 | 4 | `magic = 0x45424E59` |
//! | 4 | 2 | `format_version` |
//! | 6 | 1 | `flags`（全 0） |
//! | 7 | 1 | `level` |
//! | 8 | 12 | `index_handle` |
//! | 20 | 12 | `bloom_handle` |
//! | 32 | 12 | `meta_handle` |
//! | 44 | 4 | `entry_count` |
//! | 48 | 4 | `footer_crc32c`（覆盖 `[0,48)`） |
//! | 52 | 12 | `reserved`（全 0） |
//!
//! **DD-026**：`u48 offset + u32 len` 只有 10 字节，而 footer 给每个 handle 12 字节。
//! 差的 2 字节是 **padding（必须为 0）**，作用是让 `index/bloom/meta` 三个 handle 与
//! 后续字段全部落在 4B 边界上（8→20→32→44→48 均 4 对齐）。index block 内的
//! `BlockHandle` 用紧凑的 10B 形态，两者不要混用。
//!
//! # meta block（TLV：`tag u16 | len u32 | payload`）
//!
//! 变长元数据（min/max key、per-seg 计量）不能塞进定长 footer，故移到这里（DD-003）：
//! GC 只需 mmap 一页 meta block 就能读到 per-seg live 统计，不必遍历整个文件。

use crate::types::coding::{
    crc32c, get_u16, get_u32, get_u64, get_u8, put_u16, put_u32, put_u64, take, DecodeError,
};

/// SST magic：`"EBNY"`。
pub const SST_MAGIC: u32 = 0x4542_4E59;

/// SST 文件的物理对齐单位（01 篇 §5）：header 占 1 个对齐单位，每个 block 也按它
/// 向上取整写入，footer 紧接最后一个 block。
///
/// 这是**磁盘格式的一部分**（不是实现细节），所以放在格式层而不是 writer 里。
pub const SST_BLOCK_ALIGN: usize = 4096;

/// footer 定长。
pub const FOOTER_SIZE: usize = 64;

/// footer 内 CRC 覆盖长度。
const FOOTER_CRC_COVER: usize = 48;

/// index block 内 `BlockHandle` 的紧凑长度。
pub const HANDLE_COMPACT_SIZE: usize = 10;

/// footer（与 header）的 flags bit0：data/index block 的 entry 携带逐条 seqno
/// （格式版本 2，DD-128）。
pub const FOOTER_FLAG_ENTRIES_HAVE_SEQNO: u8 = 0x01;

/// footer 内 `BlockHandle` 的占位长度（含 2B padding，DD-026）。
pub const HANDLE_FOOTER_SIZE: usize = 12;

/// 一个 block 的位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockHandle {
    pub offset: u64,
    pub len: u32,
}

impl BlockHandle {
    pub const INVALID: BlockHandle = BlockHandle { offset: 0, len: 0 };

    pub fn new(offset: u64, len: u32) -> Self {
        assert!(offset < (1u64 << 48), "block offset 超出 u48: {offset}");
        BlockHandle { offset, len }
    }

    /// 紧凑形态（index block 的 value，10B）。
    pub fn encode_compact(&self) -> [u8; HANDLE_COMPACT_SIZE] {
        let mut out = [0u8; HANDLE_COMPACT_SIZE];
        put_u48_local(&mut out, 0, self.offset);
        put_u32(&mut out, 6, self.len);
        out
    }

    pub fn decode_compact(buf: &[u8]) -> Result<Self, DecodeError> {
        let s = take(buf, 0, HANDLE_COMPACT_SIZE)?;
        Ok(BlockHandle {
            offset: get_u48_local(s, 0)?,
            len: get_u32(s, 6)?,
        })
    }

    /// footer 形态（12B，含 2B 零 padding）。
    fn encode_footer_into(&self, out: &mut [u8], at: usize) {
        assert!(out.len() >= at + HANDLE_FOOTER_SIZE, "footer 缓冲区不足");
        put_u48_local(out, at, self.offset);
        put_u32(out, at + 6, self.len);
        put_u16(out, at + 10, 0); // padding，必须为 0
    }

    fn decode_footer(buf: &[u8], at: usize) -> Result<Self, DecodeError> {
        let s = take(buf, at, HANDLE_FOOTER_SIZE)?;
        let pad = get_u16(s, 10)?;
        if pad != 0 {
            return Err(DecodeError::BadPadding {
                byte: (pad & 0xFF) as u8,
            });
        }
        Ok(BlockHandle {
            offset: get_u48_local(s, 0)?,
            len: get_u32(s, 6)?,
        })
    }
}

#[inline]
fn put_u48_local(buf: &mut [u8], at: usize, v: u64) {
    crate::types::coding::put_u48(buf, at, v);
}

#[inline]
fn get_u48_local(buf: &[u8], at: usize) -> Result<u64, DecodeError> {
    crate::types::coding::get_u48(buf, at)
}

/// SST footer。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footer {
    pub format_version: u16,
    /// bit0 = [`FOOTER_FLAG_ENTRIES_HAVE_SEQNO`]；其余位保留（必须为 0）。
    pub flags: u8,
    /// 产出该文件的层号（04 篇 trivial move 与校验用）。
    pub level: u8,
    pub index: BlockHandle,
    pub bloom: BlockHandle,
    pub meta: BlockHandle,
    pub entry_count: u32,
}

impl Footer {
    /// 编码为 64B。
    pub fn encode(&self) -> [u8; FOOTER_SIZE] {
        let mut out = [0u8; FOOTER_SIZE];
        put_u32(&mut out, 0, SST_MAGIC);
        put_u16(&mut out, 4, self.format_version);
        out[6] = self.flags;
        out[7] = self.level;
        self.index.encode_footer_into(&mut out, 8);
        self.bloom.encode_footer_into(&mut out, 20);
        self.meta.encode_footer_into(&mut out, 32);
        put_u32(&mut out, 44, self.entry_count);
        let crc = crc32c(&out[..FOOTER_CRC_COVER]);
        put_u32(&mut out, 48, crc);
        // [52..64) reserved 已为 0
        out
    }

    /// 从文件末 64B 解析。
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        if buf.len() < FOOTER_SIZE {
            return Err(DecodeError::Truncated {
                need: FOOTER_SIZE,
                have: buf.len(),
            });
        }
        let b = &buf[..FOOTER_SIZE];
        let magic = get_u32(b, 0)?;
        if magic != SST_MAGIC {
            return Err(DecodeError::BadTag((magic & 0xFF) as u8));
        }
        let format_version = get_u16(b, 4)?;
        let flags = get_u8(b, 6)?;
        // 已知位只有 bit0；其余位必须为 0（未知能力位不得猜测）。
        if flags & !FOOTER_FLAG_ENTRIES_HAVE_SEQNO != 0 {
            return Err(DecodeError::BadPadding { byte: flags });
        }
        let expect = get_u32(b, FOOTER_CRC_COVER)?;
        let actual = crc32c(&b[..FOOTER_CRC_COVER]);
        if expect != actual {
            return Err(DecodeError::BadCrc { expect, actual });
        }
        // reserved 必须全 0（检测错位与版本混用）
        if b[52..64].iter().any(|&x| x != 0) {
            return Err(DecodeError::BadPadding { byte: b[52] });
        }
        Ok(Footer {
            format_version,
            flags,
            level: b[7],
            index: BlockHandle::decode_footer(b, 8)?,
            bloom: BlockHandle::decode_footer(b, 20)?,
            meta: BlockHandle::decode_footer(b, 32)?,
            entry_count: get_u32(b, 44)?,
        })
    }
}

// ---------------------------------------------------------------------------
// meta block
// ---------------------------------------------------------------------------

/// TLV tag：文件最小 user key。
pub const META_TAG_MIN_KEY: u16 = 1;
/// TLV tag：文件最大 user key。
pub const META_TAG_MAX_KEY: u16 = 2;
/// TLV tag：`[min u64][max u64]`。
pub const META_TAG_SEQNO_RANGE: u16 = 3;
/// TLV tag：`[put u32][delete u32][inline_bytes u64][ref_count u32]`。
pub const META_TAG_COUNTS: u16 = 4;
/// TLV tag：per-seg 计量。
pub const META_TAG_VLOG_REFS: u16 = 5;
/// TLV tag：产出层号。
pub const META_TAG_LEVEL_HINT: u16 = 6;

/// 文件内条目计数（meta tag 4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileCounts {
    pub puts: u32,
    pub deletes: u32,
    pub inline_bytes: u64,
    /// 指向 vLog 的引用条数。
    pub ref_count: u32,
}

/// 单个 vLog 段的存活计量（meta tag 5 的元素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegLive {
    pub seg_id: u32,
    pub live_bytes: u64,
    pub live_count: u32,
}

/// meta block 内容。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetaBlock {
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
    pub seqno_min: u64,
    pub seqno_max: u64,
    pub counts: FileCounts,
    pub vlog_refs: Vec<SegLive>,
    pub level_hint: Option<u8>,
}

impl MetaBlock {
    /// 编码为 TLV 序列。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            64 + self.min_key.len() + self.max_key.len() + 12 * self.vlog_refs.len(),
        );
        push_tlv(&mut out, META_TAG_MIN_KEY, &self.min_key);
        push_tlv(&mut out, META_TAG_MAX_KEY, &self.max_key);
        let mut buf = [0u8; 16];
        put_u64(&mut buf, 0, self.seqno_min);
        put_u64(&mut buf, 8, self.seqno_max);
        push_tlv(&mut out, META_TAG_SEQNO_RANGE, &buf);
        let mut c = [0u8; 20];
        put_u32(&mut c, 0, self.counts.puts);
        put_u32(&mut c, 4, self.counts.deletes);
        put_u64(&mut c, 8, self.counts.inline_bytes);
        put_u32(&mut c, 16, self.counts.ref_count);
        push_tlv(&mut out, META_TAG_COUNTS, &c);
        if !self.vlog_refs.is_empty() {
            let mut v = Vec::with_capacity(self.vlog_refs.len() * 16);
            for s in &self.vlog_refs {
                let mut e = [0u8; 16];
                put_u32(&mut e, 0, s.seg_id);
                put_u64(&mut e, 4, s.live_bytes);
                put_u32(&mut e, 12, s.live_count);
                v.extend_from_slice(&e);
            }
            push_tlv(&mut out, META_TAG_VLOG_REFS, &v);
        }
        if let Some(l) = self.level_hint {
            push_tlv(&mut out, META_TAG_LEVEL_HINT, &[l]);
        }
        out
    }

    /// 解析 TLV 序列。未知 tag 被跳过（前向兼容，01 篇 §10）。
    pub fn decode(raw: &[u8]) -> Result<Self, DecodeError> {
        let mut meta = MetaBlock::default();
        let mut off = 0usize;
        let mut seen_counts = false;
        while off < raw.len() {
            let tag = get_u16(raw, off)?;
            let len = get_u32(raw, off + 2)? as usize;
            let payload = take(raw, off + 6, len)?;
            off += 6 + len;
            match tag {
                META_TAG_MIN_KEY => meta.min_key = payload.to_vec(),
                META_TAG_MAX_KEY => meta.max_key = payload.to_vec(),
                META_TAG_SEQNO_RANGE => {
                    if payload.len() != 16 {
                        return Err(DecodeError::LengthMismatch {
                            declared: 16,
                            actual: payload.len() as u64,
                        });
                    }
                    meta.seqno_min = get_u64(payload, 0)?;
                    meta.seqno_max = get_u64(payload, 8)?;
                }
                META_TAG_COUNTS => {
                    if payload.len() != 20 {
                        return Err(DecodeError::LengthMismatch {
                            declared: 20,
                            actual: payload.len() as u64,
                        });
                    }
                    meta.counts = FileCounts {
                        puts: get_u32(payload, 0)?,
                        deletes: get_u32(payload, 4)?,
                        inline_bytes: get_u64(payload, 8)?,
                        ref_count: get_u32(payload, 16)?,
                    };
                    seen_counts = true;
                }
                META_TAG_VLOG_REFS => {
                    if payload.len() % 16 != 0 {
                        return Err(DecodeError::LengthMismatch {
                            declared: (payload.len() / 16 * 16) as u64,
                            actual: payload.len() as u64,
                        });
                    }
                    for chunk in payload.chunks_exact(16) {
                        meta.vlog_refs.push(SegLive {
                            seg_id: get_u32(chunk, 0)?,
                            live_bytes: get_u64(chunk, 4)?,
                            live_count: get_u32(chunk, 12)?,
                        });
                    }
                }
                META_TAG_LEVEL_HINT => {
                    meta.level_hint = Some(get_u8(payload, 0)?);
                }
                _ => {} // 未知 tag：跳过，保持前向兼容
            }
        }
        if !seen_counts {
            return Err(DecodeError::Truncated {
                need: 6 + 20,
                have: raw.len(),
            });
        }
        Ok(meta)
    }
}

fn push_tlv(out: &mut Vec<u8>, tag: u16, payload: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_footer() -> Footer {
        Footer {
            format_version: 1,
            flags: 0,
            level: 3,
            index: BlockHandle::new(4096, 512),
            bloom: BlockHandle::new(4608, 128),
            meta: BlockHandle::new(4736, 256),
            entry_count: 12345,
        }
    }

    #[test]
    fn footer_roundtrip_and_layout() {
        let f = sample_footer();
        let raw = f.encode();
        assert_eq!(raw.len(), 64);
        assert_eq!(&raw[0..4], &SST_MAGIC.to_le_bytes());
        assert_eq!(Footer::decode(&raw).unwrap(), f);
        // handle 起始偏移必须 4B 对齐（DD-026 的目的）
        for at in [8usize, 20, 32, 44, 48] {
            assert_eq!(at % 4, 0);
        }
    }

    #[test]
    fn footer_handle_padding_must_be_zero() {
        let mut raw = sample_footer().encode();
        // 重新算 CRC 后仍应因 padding 非 0 被拒。
        raw[18] = 1; // index_handle 的 padding 低位
        let crc = crc32c(&raw[..FOOTER_CRC_COVER]);
        put_u32(&mut raw, FOOTER_CRC_COVER, crc);
        assert!(matches!(
            Footer::decode(&raw),
            Err(DecodeError::BadPadding { .. })
        ));
    }

    #[test]
    fn footer_bad_magic_and_crc() {
        let mut raw = sample_footer().encode();
        raw[0] ^= 0xFF;
        assert!(Footer::decode(&raw).is_err());

        let mut raw = sample_footer().encode();
        raw[7] = 9; // 改 level 但不更新 CRC
        assert!(matches!(
            Footer::decode(&raw),
            Err(DecodeError::BadCrc { .. })
        ));
    }

    #[test]
    fn footer_truncated_and_reserved_nonzero() {
        let raw = sample_footer().encode();
        assert!(Footer::decode(&raw[..63]).is_err());

        let mut raw = raw;
        raw[60] = 1;
        let crc = crc32c(&raw[..FOOTER_CRC_COVER]);
        put_u32(&mut raw, FOOTER_CRC_COVER, crc);
        assert!(matches!(
            Footer::decode(&raw),
            Err(DecodeError::BadPadding { .. })
        ));
    }

    #[test]
    fn handle_compact_vs_footer_size() {
        let h = BlockHandle::new(1 << 40, 4096);
        let compact = h.encode_compact();
        assert_eq!(compact.len(), 10);
        assert_eq!(BlockHandle::decode_compact(&compact).unwrap(), h);

        let f = Footer {
            format_version: 2,
            flags: FOOTER_FLAG_ENTRIES_HAVE_SEQNO,
            level: 0,
            index: h,
            bloom: BlockHandle::INVALID,
            meta: BlockHandle::INVALID,
            entry_count: 0,
        };
        assert_eq!(Footer::decode(&f.encode()).unwrap(), f);
    }

    #[test]
    fn meta_roundtrip() {
        let m = MetaBlock {
            min_key: b"aaa".to_vec(),
            max_key: b"zzz".to_vec(),
            seqno_min: 10,
            seqno_max: 99,
            counts: FileCounts {
                puts: 100,
                deletes: 5,
                inline_bytes: 8192,
                ref_count: 95,
            },
            vlog_refs: vec![
                SegLive {
                    seg_id: 3,
                    live_bytes: 1 << 20,
                    live_count: 50,
                },
                SegLive {
                    seg_id: 7,
                    live_bytes: 1 << 30,
                    live_count: 45,
                },
            ],
            level_hint: Some(2),
        };
        let raw = m.encode();
        assert_eq!(MetaBlock::decode(&raw).unwrap(), m);
    }

    #[test]
    fn meta_unknown_tag_is_skipped() {
        let m = MetaBlock {
            min_key: b"a".to_vec(),
            max_key: b"b".to_vec(),
            counts: FileCounts::default(),
            ..MetaBlock::default()
        };
        let mut raw = m.encode();
        push_tlv(&mut raw, 999, b"future-field");
        assert_eq!(MetaBlock::decode(&raw).unwrap(), m);
    }

    #[test]
    fn meta_requires_counts() {
        let mut raw = Vec::new();
        push_tlv(&mut raw, META_TAG_MIN_KEY, b"a");
        assert!(MetaBlock::decode(&raw).is_err());
    }

    #[test]
    fn meta_bad_payload_len_rejected() {
        let mut raw = Vec::new();
        push_tlv(&mut raw, META_TAG_SEQNO_RANGE, &[0u8; 8]); // 应为 16
        push_tlv(&mut raw, META_TAG_COUNTS, &[0u8; 20]);
        assert!(matches!(
            MetaBlock::decode(&raw),
            Err(DecodeError::LengthMismatch { .. })
        ));

        let mut raw = Vec::new();
        push_tlv(&mut raw, META_TAG_VLOG_REFS, &[0u8; 15]); // 非 16 倍数
        push_tlv(&mut raw, META_TAG_COUNTS, &[0u8; 20]);
        assert!(MetaBlock::decode(&raw).is_err());
    }

    #[test]
    fn meta_truncated_tlv_rejected() {
        let m = MetaBlock {
            counts: FileCounts::default(),
            ..MetaBlock::default()
        };
        let raw = m.encode();
        for n in 1..raw.len() {
            // 截断到任意长度：要么报错，要么解析出部分字段但绝不 panic。
            let _ = MetaBlock::decode(&raw[..n]);
        }
        assert!(MetaBlock::decode(&raw[..5]).is_err());
    }
}
