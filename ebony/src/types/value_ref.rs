//! LSM 内的 value 引用：**16 字节定长**（01 篇 §2、DD-001、DD-005）。
//!
//! 字节布局（小端）：
//!
//! ```text
//! 偏移  宽度  字段      说明
//! 0     1     kind      RefKind：0=Value 1=Delete 2=Inline 3=VLog
//! 1     4     seg_id    vLog 段号（kind=Inline/Delete 时为 0）
//! 5     6     offset    段内字节偏移（u48，最大 256TB）
//! 11    4     len       value 字节数（Inline 时即内联长度）
//! 15    1     pad       保留位，必须为 0（DD-001：非 0 视为错位并报错）
//! ```
//!
//! 设计要点：
//! - **不用 `#[repr(C)]` + `transmute`**：offset 跨字节摆放，且我们要求编码结果与平台无关，
//!   因此手工 encode/decode（DD-001）。
//! - **Inline 也带完整 16B 引用**（DD-005）：WAL 与 SST 共用同一套解析路径，代价是
//!   小 value 多 16 字节，换来无分支解析与"entry 口径恒为 `klen + 52`"的可计算性。
//! - 引用里**没有 seqno**（DD-015）：新鲜度由层序与文件序保证，见 07 篇。

use crate::types::coding::{get_u32, get_u48, put_u32, put_u48, DecodeError};

/// 引用的固定编码长度。
pub const VALUE_REF_SIZE: usize = 16;

/// offset 字段位宽（u48）。
pub const MAX_OFFSET: u64 = (1u64 << 48) - 1;

/// 引用种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum RefKind {
    /// 普通 value，实体在 vLog。
    Value = 0,
    /// 墓碑（删除标记），无实体。
    Delete = 1,
    /// 小 value，实体紧跟引用之后。
    Inline = 2,
    /// 实体在 vLog（与 `Value` 同义，用于区分"曾经 GC 搬迁过"的统计口径）。
    VLog = 3,
    /// 带 TTL 的内联值（DD-095）：实体紧跟引用，布局 `[expire_ms:u64][value]`，
    /// `len` 含 8 字节前缀。
    ExpireInline = 4,
    /// 带 TTL 的 vLog 值（DD-095）：vLog 实体布局 `[expire_ms:u64][value]`，
    /// `len` 含 8 字节前缀。
    ExpireVLog = 5,
}

/// TTL 前缀长度：`expire_ms`（u64 LE）占用的字节数。
pub const EXPIRY_PREFIX: usize = 8;

/// 从 TTL 实体的字节里读出 `expire_ms`。
///
/// 不足 [`EXPIRY_PREFIX`] 字节时返回 `None`。调用方一律按"读不到过期时间 ⇒
/// 不判过期"处理：compaction 宁可保留也不静默删数据，读路径若真遇到损坏
/// 会在取 value 时如实报错。
#[inline]
pub fn expiry_of(entity: &[u8]) -> Option<u64> {
    entity
        .get(..EXPIRY_PREFIX)
        .and_then(|head| head.try_into().ok())
        .map(u64::from_le_bytes)
}

impl RefKind {
    #[inline]
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(RefKind::Value),
            1 => Ok(RefKind::Delete),
            2 => Ok(RefKind::Inline),
            3 => Ok(RefKind::VLog),
            4 => Ok(RefKind::ExpireInline),
            5 => Ok(RefKind::ExpireVLog),
            other => Err(DecodeError::BadTag(other)),
        }
    }

    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 是否在引用之后携带实体字节（用于解析 entry 长度）。
    #[inline]
    pub fn has_payload(self) -> bool {
        matches!(self, RefKind::Inline | RefKind::ExpireInline)
    }

    /// 是否指向 vLog。
    #[inline]
    pub fn in_vlog(self) -> bool {
        matches!(self, RefKind::Value | RefKind::VLog | RefKind::ExpireVLog)
    }

    /// 是否带 TTL（DD-095）。
    #[inline]
    pub fn is_expire(self) -> bool {
        matches!(self, RefKind::ExpireInline | RefKind::ExpireVLog)
    }
}

/// 16 字节 value 引用。
///
/// 字段私有：`offset` 必须始终满足 `<= MAX_OFFSET`，构造期断言保证不变式，
/// 解码期返回错误。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ValueRef {
    kind: RefKind,
    seg_id: u32,
    offset: u64,
    len: u32,
}

impl std::fmt::Debug for ValueRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            RefKind::Delete => write!(f, "ValueRef::Delete"),
            RefKind::Inline => write!(f, "ValueRef::Inline(len={})", self.len),
            RefKind::ExpireInline => write!(f, "ValueRef::ExpireInline(len={})", self.len),
            k => write!(
                f,
                "ValueRef::{:?}(seg={}, off={}, len={})",
                k, self.seg_id, self.offset, self.len
            ),
        }
    }
}

impl ValueRef {
    /// 墓碑引用（kind=Delete，其余字段为 0）。
    pub const TOMBSTONE: ValueRef = ValueRef {
        kind: RefKind::Delete,
        seg_id: 0,
        offset: 0,
        len: 0,
    };

    /// 构造指向 vLog 的引用。
    ///
    /// # Panics
    /// `offset > MAX_OFFSET`（256TB）说明段号复用或段大小配置有 bug，属内部不变式违反。
    #[inline]
    pub fn vlog(seg_id: u32, offset: u64, len: u32) -> Self {
        assert!(
            offset <= MAX_OFFSET,
            "vLog offset 超出 48 位: {offset}（seg_id={seg_id}）"
        );
        ValueRef {
            kind: RefKind::Value,
            seg_id,
            offset,
            len,
        }
    }

    /// 构造指向 vLog 的引用，并标记为"GC 搬迁过"（`RefKind::VLog`）。
    #[inline]
    pub fn vlog_migrated(seg_id: u32, offset: u64, len: u32) -> Self {
        let mut r = Self::vlog(seg_id, offset, len);
        r.kind = RefKind::VLog;
        r
    }

    /// 构造内联引用：实体紧跟引用之后存放，长度为 `len`。
    #[inline]
    pub fn inline(len: u32) -> Self {
        ValueRef {
            kind: RefKind::Inline,
            seg_id: 0,
            offset: 0,
            len,
        }
    }

    /// 构造带 TTL 的内联引用；`len` 必须**包含** 8 字节 expire 前缀。
    #[inline]
    pub fn expire_inline(len: u32) -> Self {
        debug_assert!(len as usize >= EXPIRY_PREFIX, "TTL inline len 必须含前缀");
        ValueRef {
            kind: RefKind::ExpireInline,
            seg_id: 0,
            offset: 0,
            len,
        }
    }

    /// 构造带 TTL 的 vLog 引用；`len` 必须**包含** 8 字节 expire 前缀。
    #[inline]
    pub fn expire_vlog(seg_id: u32, offset: u64, len: u32) -> Self {
        assert!(
            offset <= MAX_OFFSET,
            "vLog offset 超出 48 位: {offset}（seg_id={seg_id}）"
        );
        debug_assert!(len as usize >= EXPIRY_PREFIX, "TTL vLog len 必须含前缀");
        ValueRef {
            kind: RefKind::ExpireVLog,
            seg_id,
            offset,
            len,
        }
    }

    /// 把 vLog 引用改标记为 `RefKind::VLog`（GC 回写用，语义不变）。
    #[inline]
    pub fn mark_migrated(&mut self) {
        if self.kind == RefKind::Value {
            self.kind = RefKind::VLog;
        }
    }

    #[inline]
    pub fn kind(&self) -> RefKind {
        self.kind
    }

    #[inline]
    pub fn seg_id(&self) -> u32 {
        self.seg_id
    }

    #[inline]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    #[inline]
    pub fn len(&self) -> u32 {
        self.len
    }

    /// value 长度是否为 0（空 value 合法，故与 `len` 成对提供）。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn is_tombstone(&self) -> bool {
        self.kind == RefKind::Delete
    }

    /// 实体是否在 vLog（`Value` / `VLog` 两种 kind）。
    ///
    /// 用于 vLog 垃圾计量：只有这类引用的失效才需要给旧段扣减（05 篇 §5）。
    #[inline]
    pub fn is_vlog(&self) -> bool {
        self.kind.in_vlog()
    }

    /// 是否带 TTL（`ExpireInline` / `ExpireVLog`）。
    #[inline]
    pub fn is_expire(&self) -> bool {
        self.kind.is_expire()
    }

    /// TTL 引用的逻辑 value 长度（已扣掉 8 字节 expire 前缀）。
    ///
    /// 非 TTL 引用返回 `len` 本身。
    #[inline]
    pub fn value_len(&self) -> u32 {
        if self.kind.is_expire() {
            self.len.saturating_sub(EXPIRY_PREFIX as u32)
        } else {
            self.len
        }
    }

    /// 该引用在 entry 中额外占用的字节数（Inline 为 `len`，其余为 0）。
    #[inline]
    pub fn payload_len(&self) -> usize {
        if self.kind.has_payload() {
            self.len as usize
        } else {
            0
        }
    }

    /// 编码到定长数组。
    #[inline]
    pub fn encode(&self) -> [u8; VALUE_REF_SIZE] {
        let mut buf = [0u8; VALUE_REF_SIZE];
        self.encode_into(&mut buf);
        buf
    }

    /// 编码到调用方缓冲区的 `out[0..16]`。
    #[inline]
    pub fn encode_into(&self, out: &mut [u8]) {
        assert!(
            out.len() >= VALUE_REF_SIZE,
            "ValueRef::encode_into 缓冲区不足"
        );
        out[0] = self.kind.as_u8();
        put_u32(out, 1, self.seg_id);
        put_u48(out, 5, self.offset);
        put_u32(out, 11, self.len);
        out[15] = 0; // 保留位
    }

    /// 从缓冲区 `buf[0..16]` 解码。
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let kind = RefKind::from_u8(crate::types::coding::get_u8(buf, 0)?)?;
        let seg_id = get_u32(buf, 1)?;
        let offset = get_u48(buf, 5)?;
        let len = get_u32(buf, 11)?;
        let pad = crate::types::coding::get_u8(buf, 15)?;
        if pad != 0 {
            return Err(DecodeError::BadPadding { byte: pad });
        }
        // 语义校验：无实体种类不得携带地址，避免同一逻辑状态有多种编码（会让
        // "编码唯一性"这条属性测试失效，也会掩盖写入路径的 bug）。
        match kind {
            RefKind::Delete if seg_id != 0 || offset != 0 || len != 0 => {
                return Err(DecodeError::BadTag(kind.as_u8()));
            }
            RefKind::Inline if seg_id != 0 || offset != 0 => {
                return Err(DecodeError::BadTag(kind.as_u8()));
            }
            RefKind::ExpireInline
                if seg_id != 0 || offset != 0 || (len as usize) < EXPIRY_PREFIX =>
            {
                return Err(DecodeError::BadTag(kind.as_u8()));
            }
            RefKind::ExpireVLog if (len as usize) < EXPIRY_PREFIX => {
                return Err(DecodeError::BadTag(kind.as_u8()));
            }
            // VLog 引用必须指向**非空**实体：0 字节的值走 Inline（写路径
            // `val.len() > inline_max_bytes` 保证），所以 VLog + len==0
            // 只可能是编码损坏或写路径 bug，读侧直接拒绝。
            RefKind::Value | RefKind::VLog if len == 0 => {
                return Err(DecodeError::BadTag(kind.as_u8()));
            }
            _ => {}
        }
        Ok(ValueRef {
            kind,
            seg_id,
            offset,
            len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::coding::crc32c;

    /// 确定性伪随机（xorshift64*），避免为测试引入外部依赖。
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed | 1)
        }
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn next_u32(&mut self) -> u32 {
            (self.next_u64() >> 32) as u32
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
    }

    #[test]
    fn layout_is_exactly_16_bytes() {
        assert_eq!(VALUE_REF_SIZE, 16);
        let r = ValueRef::vlog(0x1122_3344, 0x0000_5566_7788_99AA & MAX_OFFSET, 0xDEAD_BEEF);
        let b = r.encode();
        assert_eq!(b.len(), 16);
        // 逐字节核对布局（DD-001）。
        assert_eq!(b[0], 0); // Value
        assert_eq!(&b[1..5], &[0x44, 0x33, 0x22, 0x11]);
        assert_eq!(&b[5..11], &[0xAA, 0x99, 0x88, 0x77, 0x66, 0x55]);
        assert_eq!(&b[11..15], &[0xEF, 0xBE, 0xAD, 0xDE]);
        assert_eq!(b[15], 0);
    }

    #[test]
    fn tombstone_is_all_zero_except_kind() {
        let b = ValueRef::TOMBSTONE.encode();
        assert_eq!(b[0], RefKind::Delete.as_u8());
        assert!(b[1..].iter().all(|&x| x == 0));
        assert!(ValueRef::decode(&b).unwrap().is_tombstone());
    }

    #[test]
    fn inline_keeps_len_and_zero_address() {
        let r = ValueRef::inline(512);
        let b = r.encode();
        assert_eq!(b[0], RefKind::Inline.as_u8());
        assert_eq!(&b[1..11], &[0u8; 10]);
        assert_eq!(&b[11..15], &512u32.to_le_bytes());
        let d = ValueRef::decode(&b).unwrap();
        assert_eq!(d, r);
        assert_eq!(d.payload_len(), 512);
    }

    #[test]
    fn offset_boundary() {
        let r = ValueRef::vlog(1, MAX_OFFSET, 1);
        assert_eq!(ValueRef::decode(&r.encode()).unwrap().offset(), MAX_OFFSET);
    }

    #[test]
    #[should_panic(expected = "超出 48 位")]
    fn offset_over_u48_panics() {
        let _ = ValueRef::vlog(1, 1u64 << 48, 1);
    }

    #[test]
    fn bad_padding_rejected() {
        let mut b = ValueRef::vlog(1, 2, 3).encode();
        b[15] = 1;
        assert_eq!(
            ValueRef::decode(&b),
            Err(DecodeError::BadPadding { byte: 1 })
        );
    }

    #[test]
    fn bad_tag_rejected() {
        let mut b = ValueRef::vlog(1, 2, 3).encode();
        b[0] = 9;
        assert_eq!(ValueRef::decode(&b), Err(DecodeError::BadTag(9)));
    }

    #[test]
    fn truncated_rejected() {
        let b = ValueRef::vlog(1, 2, 3).encode();
        for n in 0..16 {
            assert!(matches!(
                ValueRef::decode(&b[..n]),
                Err(DecodeError::Truncated { .. })
            ));
        }
    }

    #[test]
    fn non_canonical_encodings_rejected() {
        // Delete 带地址 → 拒绝。
        let mut b = ValueRef::TOMBSTONE.encode();
        b[1] = 1;
        assert!(ValueRef::decode(&b).is_err());
        // Inline 带 seg_id → 拒绝。
        let mut b = ValueRef::inline(4).encode();
        b[1] = 7;
        assert!(ValueRef::decode(&b).is_err());
    }

    #[test]
    fn encode_decode_is_bijective() {
        let mut rng = Rng::new(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            let seg = rng.next_u32();
            let off = rng.below(MAX_OFFSET + 1);
            let len = rng.next_u32();
            let r = ValueRef::vlog(seg, off, len);
            let b = r.encode();
            let d = ValueRef::decode(&b).unwrap();
            assert_eq!(r, d);
            // 编码唯一性：同一逻辑值只有一种字节表示。
            assert_eq!(d.encode(), b);
        }
    }

    #[test]
    fn crc_covers_whole_ref() {
        // 保证 16B 全被 CRC 覆盖（写入侧用同一份编码算 CRC）。
        let r = ValueRef::vlog(9, 12345, 4096);
        let b = r.encode();
        let mut flipped = b;
        flipped[15] = 0xFF;
        assert_ne!(crc32c(&b), crc32c(&flipped));
    }
}
