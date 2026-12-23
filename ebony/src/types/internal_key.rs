//! MemTable 内部 key：`user_key || BE(!seqno) || kind`（03 篇 §2、DD-024）。
//!
//! # 为什么不能用裸 `memcmp`
//!
//! `user_key` 是**变长**的，尾部 tag 定长 9 字节。前缀情形下裸字节比较会串位：
//!
//! ```text
//! a = "a"  + tag(seqno=1)   → 61 FF FF FF FF FF FF FF FE 00
//! b = "ab" + tag(seqno=5)   → 61 62 FF FF FF FF FF FF FA 00
//!                               ↑ 第 2 字节：0xFF vs 0x62
//! 裸 memcmp: a > b   ❌（"a" 应当排在 "ab" 之前）
//! 正确比较:  a < b   ✅（先比 user_key "a" < "ab"）
//! ```
//!
//! 因此比较必须**两段式**：先按 `user_key` 字节序，相等时再比 9 字节 tag。
//! 这与 RocksDB 的 internal comparator 同理；`03` 篇原表述"裸 memcmp"是错的，
//! 已由 DD-024 修正。
//!
//! # tag 的排序语义
//!
//! tag = `BE(!seqno)` 8 字节 + `kind` 1 字节：
//! - `seqno` 越大 ⇒ `!seqno` 越小 ⇒ 字节序越靠前 ⇒ **同一 key 的新版本先被读到**；
//! - 同一 seqno 下 `kind` 升序：`Value(0)` 在 `Deletion(1)` 之前（同 seqno 不会同时
//!   出现两种 kind，此序只用于确定性与调试可复现）。

use crate::types::coding::{get_u8, DecodeError};
use std::cmp::Ordering;

/// 尾部 tag 长度：8 字节 `BE(!seqno)` + 1 字节 kind。
pub const INTERNAL_TAG_SIZE: usize = 9;

/// 用户 key 的长度上限。
///
/// 格式里所有 key 长度字段都是 `u16`（WAL 物理记录、SST 块共享/独享长度、
/// vLog entry、manifest 的 smallest/largest key），而内部 key 还要再拼上
/// [`INTERNAL_TAG_SIZE`] 字节 tag。因此用户 key 最多
/// `u16::MAX - INTERNAL_TAG_SIZE` 字节 —— 超过就在**写入口**拒绝，
/// 而不是等编码时 panic 或把长度截断成错误值。
pub const MAX_USER_KEY_BYTES: usize = u16::MAX as usize - INTERNAL_TAG_SIZE;

/// memtable 内的版本种类（与 SST 的 [`crate::types::RefKind`] 不是同一个概念：
/// 后者描述 value 实体位置，前者只区分"有值/墓碑"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ValueKind {
    Value = 0,
    Deletion = 1,
}

impl ValueKind {
    #[inline]
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(ValueKind::Value),
            1 => Ok(ValueKind::Deletion),
            other => Err(DecodeError::BadTag(other)),
        }
    }

    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// 解析后的内部 key 视图（借用原始字节，零拷贝）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedInternalKey<'a> {
    pub user_key: &'a [u8],
    pub seqno: u64,
    pub kind: ValueKind,
}

/// 追加编码到 `out`。
pub fn append_into(out: &mut Vec<u8>, user_key: &[u8], seqno: u64, kind: ValueKind) {
    out.reserve(user_key.len() + INTERNAL_TAG_SIZE);
    out.extend_from_slice(user_key);
    out.extend_from_slice(&(!seqno).to_be_bytes());
    out.push(kind.as_u8());
}

/// 编码进调用方缓冲（不分配）：返回写入长度。
///
/// # Panics
/// `out` 长度不足 `ikey_len(user_key.len())`。
pub fn encode_into_slice(
    out: &mut [u8],
    user_key: &[u8],
    seqno: u64,
    kind: ValueKind,
) -> usize {
    let n = user_key.len();
    let total = n + INTERNAL_TAG_SIZE;
    assert!(out.len() >= total, "内部 key 缓冲不足: {} < {total}", out.len());
    out[..n].copy_from_slice(user_key);
    out[n..n + 8].copy_from_slice(&(!seqno).to_be_bytes());
    out[n + 8] = kind.as_u8();
    total
}

/// 编码为独立 `Vec`。
pub fn encode(user_key: &[u8], seqno: u64, kind: ValueKind) -> Vec<u8> {
    let mut out = Vec::with_capacity(user_key.len() + INTERNAL_TAG_SIZE);
    append_into(&mut out, user_key, seqno, kind);
    out
}

/// 内部 key 的长度（`user_key` 长度 + 9）。
#[inline]
pub fn ikey_len(user_key_len: usize) -> usize {
    user_key_len + INTERNAL_TAG_SIZE
}

/// 从内部 key 中切出 `user_key` 部分。
///
/// # Panics
/// `ikey` 短于 9 字节（内部 key 的最短长度）—— 说明上游编码有 bug。
#[inline]
pub fn user_key_of(ikey: &[u8]) -> &[u8] {
    assert!(
        ikey.len() >= INTERNAL_TAG_SIZE,
        "内部 key 长度不足: {} < {INTERNAL_TAG_SIZE}",
        ikey.len()
    );
    &ikey[..ikey.len() - INTERNAL_TAG_SIZE]
}

/// 从内部 key 中取 9 字节 tag（`BE(!seqno) || kind`）。
#[inline]
pub fn tag_of(ikey: &[u8]) -> &[u8] {
    assert!(
        ikey.len() >= INTERNAL_TAG_SIZE,
        "内部 key 长度不足: {} < {INTERNAL_TAG_SIZE}",
        ikey.len()
    );
    &ikey[ikey.len() - INTERNAL_TAG_SIZE..]
}

/// 解析内部 key。
pub fn parse(ikey: &[u8]) -> Result<ParsedInternalKey<'_>, DecodeError> {
    if ikey.len() < INTERNAL_TAG_SIZE {
        return Err(DecodeError::Truncated {
            need: INTERNAL_TAG_SIZE,
            have: ikey.len(),
        });
    }
    let split = ikey.len() - INTERNAL_TAG_SIZE;
    let tag = &ikey[split..];
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&tag[..8]);
    let seqno = !u64::from_be_bytes(raw);
    let kind = ValueKind::from_u8(get_u8(tag, 8)?)?;
    Ok(ParsedInternalKey {
        user_key: &ikey[..split],
        seqno,
        kind,
    })
}

/// 只取 seqno（热路径，避免构造整个结构）。
pub fn seqno_of(ikey: &[u8]) -> Result<u64, DecodeError> {
    if ikey.len() < INTERNAL_TAG_SIZE {
        return Err(DecodeError::Truncated {
            need: INTERNAL_TAG_SIZE,
            have: ikey.len(),
        });
    }
    let split = ikey.len() - INTERNAL_TAG_SIZE;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&ikey[split..split + 8]);
    Ok(!u64::from_be_bytes(raw))
}

/// 内部 key 的全序：`(user_key ASC, seqno DESC, kind ASC)`。
///
/// **这是 memtable 与 WAL 重放唯一允许使用的比较函数**（DD-024）。
#[inline]
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let (ak, atag) = split(a);
    let (bk, btag) = split(b);
    match ak.cmp(bk) {
        Ordering::Equal => atag.cmp(btag),
        other => other,
    }
}

#[inline]
fn split(ikey: &[u8]) -> (&[u8], &[u8]) {
    if ikey.len() < INTERNAL_TAG_SIZE {
        // 非法 key 参与比较说明上游有 bug：退化为整串比较，保证不 panic 且顺序稳定。
        return (ikey, &[]);
    }
    let at = ikey.len() - INTERNAL_TAG_SIZE;
    (&ikey[..at], &ikey[at..])
}

/// 构造"只比较 user_key 的前缀上界"用的哨兵 key。
///
/// 语义：`seek_ge(user_key)` 用 `(user_key, seqno=MAX, kind=Value)` 即可命中该 key
/// 的最大 seqno 版本（因为 seqno 降序，最大 seqno 排最前）。
#[inline]
pub fn lookup_key(user_key: &[u8]) -> Vec<u8> {
    encode(user_key, u64::MAX, ValueKind::Value)
}

/// 与 [`lookup_key`] 等价的比较，但**不构造 probe key**（点查热路径用）。
///
/// `lookup_key` 的 tag 是 `(seqno=MAX, kind=Value)`，即同一 user_key 下最小的 tag
/// （seqno 降序 → 最大 seqno 的 tag 最小）。所以对任意 `ikey`：
/// - user_key 相等 ⇒ `ikey >= probe`（tag 恒 ≥ 最小值），返回 `Greater` 让
///   "第一条 >= probe" 的查找停在该 user_key 的第一条上；
/// - 其余按 user_key 决定。
#[inline]
pub fn cmp_lookup_probe(ikey: &[u8], user_key: &[u8]) -> Ordering {
    let (ik, _) = split(ikey);
    match ik.cmp(user_key) {
        Ordering::Equal => Ordering::Greater,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let k = encode(b"hello", 42, ValueKind::Deletion);
        assert_eq!(k.len(), 5 + 9);
        let p = parse(&k).unwrap();
        assert_eq!(p.user_key, b"hello");
        assert_eq!(p.seqno, 42);
        assert_eq!(p.kind, ValueKind::Deletion);
        assert_eq!(user_key_of(&k), b"hello");
        assert_eq!(seqno_of(&k).unwrap(), 42);
    }

    #[test]
    fn tag_layout_is_be_not_seqno() {
        let k = encode(b"", 1, ValueKind::Value);
        assert_eq!(&k[..8], &[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]);
        assert_eq!(k[8], 0);
        let k = encode(b"", 0, ValueKind::Value);
        assert_eq!(&k[..8], &[0xFF; 8]);
    }

    #[test]
    fn same_key_orders_by_seqno_desc() {
        let old = encode(b"k", 1, ValueKind::Value);
        let new = encode(b"k", 9, ValueKind::Value);
        assert_eq!(compare(&new, &old), Ordering::Less, "大 seqno 必须排在前");
        assert_eq!(compare(&old, &new), Ordering::Greater);
        assert_eq!(compare(&old, &old), Ordering::Equal);
    }

    #[test]
    fn different_keys_order_by_user_key() {
        let a = encode(b"aaa", 5, ValueKind::Value);
        let b = encode(b"aab", 1, ValueKind::Value);
        assert_eq!(compare(&a, &b), Ordering::Less);
    }

    /// DD-024 的回归测试：前缀 key 下裸 memcmp 会给出相反结论。
    #[test]
    fn prefix_keys_break_naive_memcmp() {
        let a = encode(b"a", 1, ValueKind::Value);
        let b = encode(b"ab", 5, ValueKind::Value);
        assert_eq!(compare(&a, &b), Ordering::Less, "正确序：\"a\" < \"ab\"");
        assert_eq!(
            a.as_slice().cmp(b.as_slice()),
            Ordering::Greater,
            "裸 memcmp 确实是错的（本测试锁死该事实，防止有人改回裸比较）"
        );
    }

    #[test]
    fn empty_user_key_is_valid() {
        let a = encode(b"", 1, ValueKind::Value);
        let b = encode(b"", 2, ValueKind::Value);
        assert_eq!(compare(&b, &a), Ordering::Less);
        assert_eq!(parse(&a).unwrap().user_key, b"");
    }

    #[test]
    fn lookup_key_hits_newest() {
        let newest = encode(b"k", 100, ValueKind::Value);
        let older = encode(b"k", 50, ValueKind::Value);
        let lookup = lookup_key(b"k");
        assert_eq!(
            compare(&lookup, &newest),
            Ordering::Less,
            "哨兵排在所有版本之前"
        );
        assert_eq!(compare(&lookup, &older), Ordering::Less);
        assert_eq!(
            compare(&lookup, &encode(b"j", 999, ValueKind::Value)),
            Ordering::Greater
        );
    }

    #[test]
    fn truncated_and_bad_kind_rejected() {
        assert!(matches!(
            parse(&[0u8; 8]),
            Err(DecodeError::Truncated { .. })
        ));
        let mut k = encode(b"x", 1, ValueKind::Value);
        *k.last_mut().unwrap() = 7;
        assert_eq!(parse(&k), Err(DecodeError::BadTag(7)));
    }

    #[test]
    fn ordering_is_total_over_generated_keys() {
        // 确定性伪随机：验证比较器满足全序（反对称 + 传递）且与解析出的字段一致。
        let mut rng = Rng::new(0xDEAD_BEEF_CAFE_1234);
        let mut keys = Vec::new();
        for _ in 0..2000 {
            let len = rng.below(6) as usize;
            let mut uk = vec![0u8; len];
            for b in uk.iter_mut() {
                *b = b'a' + rng.below(4) as u8;
            }
            let seq = rng.below(1000);
            let kind = if rng.below(2) == 0 {
                ValueKind::Value
            } else {
                ValueKind::Deletion
            };
            keys.push(encode(&uk, seq, kind));
        }
        // 与"解析后按 (uk, !seqno, kind) 排序"的结果逐位一致。
        let mut by_cmp = keys.clone();
        by_cmp.sort_by(|a, b| compare(a, b));
        let mut by_fields = keys.clone();
        by_fields.sort_by(|a, b| {
            let pa = parse(a).unwrap();
            let pb = parse(b).unwrap();
            pa.user_key
                .cmp(pb.user_key)
                .then(pb.seqno.cmp(&pa.seqno))
                .then(pa.kind.cmp(&pb.kind))
        });
        assert_eq!(by_cmp, by_fields);
    }

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed | 1)
        }
        fn below(&mut self, n: u64) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        }
    }
}
