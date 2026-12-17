//! WAL 物理 record 与逻辑批的编解码（01 篇 §4）。
//!
//! # 物理布局
//!
//! ```text
//! 文件按 32KB block 组织；一条物理 record 不得跨 block。
//! [0..4]  crc32c      u32  覆盖 [4 .. 7+payload_len]（DD-025）
//! [4..6]  payload_len u16
//! [6..7]  rec_type    u8   0=Fragment 1=Full 2=First 3=Middle 4=Last
//! [7..]   payload
//! ```
//!
//! **DD-025**：01 篇 v1.0 §4.2 写作"覆盖 `[4 .. 4+payload_len]`"，该区间会漏掉 payload
//! 末 3 字节、又把 `payload_len` 自身算错位。落地为 `[4 .. 7+payload_len]`
//! （即 `payload_len` + `rec_type` + `payload` 全覆盖，与 RocksDB 一致：不覆盖 crc 自身）。
//!
//! # 逻辑布局（`rec_type=Full`，或 First/Middle/Last 拼接完成后）
//!
//! ```text
//! [0..8]   seq   u64   本批首条记录的 seqno（批内第 i 条为 seq+i）
//! [8..12]  count u32   条目数
//! [12..]   entries[count]
//! ```
//!
//! entry：
//! ```text
//! op=1 Put    : [1][klen u16][vlen u32][key][ValueRef 16B][inline value?]
//! op=2 Delete : [2][klen u16][key]
//! ```
//!
//! 本模块只做编解码与切分**规划**；文件读写、fsync 时序、截断属 P0-14/P0-15 的
//! `ebony-lsm::wal`。

use crate::types::coding::{
    crc32c, get_u16, get_u32, get_u64, get_u8, put_u16, put_u32, put_u64, take, DecodeError,
};
use crate::types::value_ref::{RefKind, ValueRef, VALUE_REF_SIZE};

/// WAL block 大小。
pub const WAL_BLOCK_SIZE: usize = 32 * 1024;

/// 物理 record 头长度。
pub const WAL_PHYS_HEADER_SIZE: usize = 7;

/// 单条物理 record 的 payload 上限。
pub const WAL_MAX_PAYLOAD: usize = WAL_BLOCK_SIZE - WAL_PHYS_HEADER_SIZE;

/// Put 操作的 op 码。
pub const OP_PUT: u8 = 1;
/// Delete 操作的 op 码。
pub const OP_DELETE: u8 = 2;

/// 物理 record 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordType {
    /// 填充：本 block 剩余空间放不下下一条 record，写零填充后换 block。
    Fragment = 0,
    /// 完整逻辑记录。
    Full = 1,
    /// 跨 block 逻辑记录的第一片。
    First = 2,
    /// 跨 block 逻辑记录的中间片。
    Middle = 3,
    /// 跨 block 逻辑记录的最后一片。
    Last = 4,
}

impl RecordType {
    #[inline]
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(RecordType::Fragment),
            1 => Ok(RecordType::Full),
            2 => Ok(RecordType::First),
            3 => Ok(RecordType::Middle),
            4 => Ok(RecordType::Last),
            other => Err(DecodeError::BadTag(other)),
        }
    }

    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 是否为拼接片（需要与前后片合并）。
    #[inline]
    pub fn is_fragment_of_logical(self) -> bool {
        matches!(
            self,
            RecordType::First | RecordType::Middle | RecordType::Last
        )
    }
}

/// 解析出的物理 record（payload 借用输入缓冲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysRecord<'a> {
    pub rec_type: RecordType,
    pub payload: &'a [u8],
}

/// 追加一条物理 record 到 `out`，返回写入字节数。
///
/// # 不变式
/// `payload.len() <= WAL_MAX_PAYLOAD`。由 [`plan_fragments`] 保证，属**内部不变式**：
/// 违反它说明切分逻辑有 bug，`debug_assert` 在测试轮次直接暴露，release 下
/// 长度字段按编译期已证的上界收窄（见下方 `const` 断言），不 panic。
pub fn append_phys_record(out: &mut Vec<u8>, rec_type: RecordType, payload: &[u8]) -> usize {
    debug_assert!(
        payload.len() <= WAL_MAX_PAYLOAD,
        "物理 record payload 超限: {} > {WAL_MAX_PAYLOAD}",
        payload.len()
    );
    // 编译期钉死：payload_len 字段是 u16，而块内上限必须放得进去。
    const _: () = assert!(WAL_MAX_PAYLOAD <= u16::MAX as usize);
    let len = payload.len() as u16;
    let start = out.len();
    out.resize(start + WAL_PHYS_HEADER_SIZE, 0);
    out.extend_from_slice(payload);
    // 先写好 [4..] 再回填 crc，保证 CRC 覆盖域与解析端一致（DD-025）。
    put_u16(out, start + 4, len);
    out[start + 6] = rec_type.as_u8();
    let crc = crc32c(&out[start + 4..start + WAL_PHYS_HEADER_SIZE + payload.len()]);
    put_u32(out, start, crc);
    WAL_PHYS_HEADER_SIZE + payload.len()
}

/// 在 `buf[off..]` 解析一条物理 record 并校验 CRC。
///
/// 返回 `Ok(None)` 表示 `off` 之后不足一个 record 头（文件尾部残余，视为未提交尾部）。
pub fn parse_phys_record(buf: &[u8], off: usize) -> Result<Option<PhysRecord<'_>>, DecodeError> {
    if buf.len() < off + WAL_PHYS_HEADER_SIZE {
        return Ok(None);
    }
    let crc = get_u32(buf, off)?;
    let len = get_u16(buf, off + 4)? as usize;
    let rec_type = RecordType::from_u8(get_u8(buf, off + 6)?)?;
    if len > WAL_MAX_PAYLOAD {
        return Err(DecodeError::Truncated {
            need: off + WAL_PHYS_HEADER_SIZE + len,
            have: buf.len(),
        });
    }
    let payload = take(buf, off + WAL_PHYS_HEADER_SIZE, len)?;
    let actual = crc32c(&buf[off + 4..off + WAL_PHYS_HEADER_SIZE + len]);
    if actual != crc {
        return Err(DecodeError::BadCrc {
            expect: crc,
            actual,
        });
    }
    Ok(Some(PhysRecord { rec_type, payload }))
}

/// 判断 `buf[off..]` 是否全零（WAL 预分配的尾部）。
#[inline]
pub fn is_zeroed(buf: &[u8], off: usize) -> bool {
    buf[off..].iter().all(|&b| b == 0)
}

// ---------------------------------------------------------------------------
// 切分规划
// ---------------------------------------------------------------------------

/// 切分计划的一片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanPiece {
    /// 裸零填充：本 block 剩余不足 7 字节，连 record 头都放不下。
    ZeroPad(usize),
    /// 一条物理 record。
    Record {
        rec_type: RecordType,
        payload_len: usize,
    },
}

impl PlanPiece {
    /// 本片占用的物理字节数。
    #[inline]
    pub fn physical_len(&self) -> usize {
        match self {
            PlanPiece::ZeroPad(n) => *n,
            PlanPiece::Record { payload_len, .. } => WAL_PHYS_HEADER_SIZE + payload_len,
        }
    }
}

/// 计算把 `logical_len` 字节的逻辑记录写入"当前 block 偏移 `block_off`"处的切分方案。
///
/// 不变式（测试逐条覆盖）：
/// - 每个 `Record` 的 `payload_len <= WAL_MAX_PAYLOAD`，即绝不跨 block；
/// - `payload_len` 之和 == `logical_len`；
/// - 各片 `physical_len()` 之和 + `block_off` 恰好推进到逻辑记录结束位置；
/// - `Full` 只在整条记录放得进当前 block 时出现。
pub fn plan_fragments(logical_len: usize, block_off: usize) -> Vec<PlanPiece> {
    debug_assert!(block_off < WAL_BLOCK_SIZE, "block_off 越界: {block_off}");
    let mut plan = Vec::new();
    if logical_len == 0 {
        return plan;
    }
    let mut remaining = logical_len;
    let mut cur = block_off;
    // 是否已经写出过 payload 片。注意不能用 `cur == block_off` 判断首片：
    // ZeroPad 之后 `cur` 已归零，但记录仍未开始。
    let mut started = false;
    while remaining > 0 {
        let space = WAL_BLOCK_SIZE - cur;
        // `space == WAL_PHYS_HEADER_SIZE` 时"头放得下但 payload 一个字节都放不下"，
        // 此时若发出一个 payload 为 0 的分片，等于白烧 7 字节头且让分片数虚增。
        // 因此把"容量为 0"一并算作换 block。
        if space <= WAL_PHYS_HEADER_SIZE {
            // 放不下任何 payload：裸填零换 block。
            plan.push(PlanPiece::ZeroPad(space));
            cur = 0;
            continue;
        }
        let capacity = space - WAL_PHYS_HEADER_SIZE;
        let take_len = remaining.min(capacity);
        let rec_type = if !started && take_len == remaining {
            RecordType::Full
        } else if !started {
            RecordType::First
        } else if take_len == remaining {
            RecordType::Last
        } else {
            RecordType::Middle
        };
        started = true;
        plan.push(PlanPiece::Record {
            rec_type,
            payload_len: take_len,
        });
        remaining -= take_len;
        cur += WAL_PHYS_HEADER_SIZE + take_len;
        if cur == WAL_BLOCK_SIZE {
            cur = 0;
        }
    }
    plan
}

// ---------------------------------------------------------------------------
// 逻辑批
// ---------------------------------------------------------------------------

/// 批内一条 Put 的 value 形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalValue {
    /// value 在 vLog：只写 16B 引用（`RefKind::Value` / `RefKind::VLog`）。
    Ref(ValueRef),
    /// value 内联在 WAL：写 `RefKind::Inline` 引用 + 本体。
    Inline(Vec<u8>),
    /// 带 TTL 的内联值（DD-095）：写 `RefKind::ExpireInline` 引用 +
    /// `[expire_ms:u64 LE][value]`。WAL 物理格式不变（`vlen` 含 8B 前缀）。
    InlineTtl { expire_ms: u64, value: Vec<u8> },
}

impl WalValue {
    /// 对应的引用（Inline 时由长度现算，保证 `ref.len == value.len`）。
    #[inline]
    pub fn value_ref(&self) -> ValueRef {
        match self {
            WalValue::Ref(r) => *r,
            WalValue::Inline(v) => ValueRef::inline(v.len() as u32),
            WalValue::InlineTtl { value, .. } => ValueRef::expire_inline(
                crate::types::value_ref::EXPIRY_PREFIX as u32 + value.len() as u32,
            ),
        }
    }
}

/// 批内一条操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalOp {
    Put { key: Vec<u8>, value: WalValue },
    Delete { key: Vec<u8> },
}

impl WalValue {
    /// value 在 WAL 里占的字节数（引用段之外的 payload）。
    #[inline]
    fn payload_len(&self) -> usize {
        match self {
            WalValue::Ref(_) => 0,
            WalValue::Inline(v) => v.len(),
            WalValue::InlineTtl { value, .. } => {
                crate::types::value_ref::EXPIRY_PREFIX + value.len()
            }
        }
    }
}

impl WalOp {
    #[inline]
    pub fn key(&self) -> &[u8] {
        match self {
            WalOp::Put { key, .. } | WalOp::Delete { key } => key,
        }
    }

    /// 本 op 编码后的字节数。
    ///
    /// 用于给 payload 预留精确容量：4KB×256 的批约 1MB，若沿用固定 48B/op 的
    /// 预估，`Vec` 要连翻 8 次（累计多拷 ~4MB/批，4 万批就是 1.6GB 的纯浪费）。
    #[inline]
    pub fn encoded_len(&self) -> usize {
        match self {
            WalOp::Put { key, value } => {
                1 + 2 + 4 + key.len() + VALUE_REF_SIZE + value.payload_len()
            }
            WalOp::Delete { key } => 1 + 2 + key.len(),
        }
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        let key = self.key();
        assert!(
            key.len() <= u16::MAX as usize,
            "WAL key 超长: {} > 65535",
            key.len()
        );
        match self {
            WalOp::Put { value, .. } => {
                out.push(OP_PUT);
                let r = value.value_ref();
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&r.len().to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&r.encode());
                if let WalValue::Inline(v) = value {
                    out.extend_from_slice(v);
                } else if let WalValue::InlineTtl { expire_ms, value } = value {
                    out.extend_from_slice(&expire_ms.to_le_bytes());
                    out.extend_from_slice(value);
                }
            }
            WalOp::Delete { .. } => {
                out.push(OP_DELETE);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(key);
            }
        }
    }
}

/// 一个 WriteBatch 的 WAL 逻辑记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBatch {
    /// 批内首条的 seqno；第 i 条为 `seq + i`。
    pub seq: u64,
    pub ops: Vec<WalOp>,
}

impl WriteBatch {
    pub fn new(seq: u64) -> Self {
        WriteBatch {
            seq,
            ops: Vec::new(),
        }
    }

    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: WalValue) -> &mut Self {
        self.ops.push(WalOp::Put {
            key: key.into(),
            value,
        });
        self
    }

    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(WalOp::Delete { key: key.into() });
        self
    }

    /// 逻辑 payload 的字节数（无需先编码就能做上限校验）。
    pub fn encoded_len(&self) -> usize {
        12 + self.ops.iter().map(WalOp::encoded_len).sum::<usize>()
    }

    /// 编码为逻辑 payload。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        self.encode_into(&mut out);
        out
    }

    /// 编码进调用方的复用缓冲（清空后写入）。
    ///
    /// WAL 写入器按批调用本方法：4KB×256 的批 payload ≈ 1MB，每批新分配一次
    /// （超过 malloc 的 mmap 阈值）会把分配/缺页成本摊到每个 op 上。
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.clear();
        out.reserve(self.encoded_len());
        let mut hdr = [0u8; 12];
        put_u64(&mut hdr, 0, self.seq);
        put_u32(&mut hdr, 8, self.ops.len() as u32);
        out.extend_from_slice(&hdr);
        for op in &self.ops {
            op.encode_into(out);
        }
    }

    /// 从逻辑 payload 解码。要求**恰好**消费完整个 payload。
    pub fn decode(payload: &[u8]) -> Result<Self, DecodeError> {
        let seq = get_u64(payload, 0)?;
        let count = get_u32(payload, 8)? as usize;
        // 合理性校验：避免被损坏的 count 拖入超长循环（每条至少 3 字节）。
        if count > payload.len() {
            return Err(DecodeError::Truncated {
                need: 12 + count * 3,
                have: payload.len(),
            });
        }
        let mut off = 12usize;
        let mut ops = Vec::with_capacity(count);
        for _ in 0..count {
            let op = get_u8(payload, off)?;
            off += 1;
            match op {
                OP_PUT => {
                    let klen = get_u16(payload, off)? as usize;
                    off += 2;
                    let vlen = get_u32(payload, off)?;
                    off += 4;
                    let key = take(payload, off, klen)?.to_vec();
                    off += klen;
                    let r = ValueRef::decode(take(payload, off, VALUE_REF_SIZE)?)?;
                    off += VALUE_REF_SIZE;
                    if r.len() != vlen {
                        return Err(DecodeError::LengthMismatch {
                            declared: u64::from(vlen),
                            actual: u64::from(r.len()),
                        });
                    }
                    let value = match r.kind() {
                        RefKind::Inline => {
                            let v = take(payload, off, vlen as usize)?.to_vec();
                            off += vlen as usize;
                            WalValue::Inline(v)
                        }
                        RefKind::ExpireInline => {
                            let raw = take(payload, off, vlen as usize)?;
                            off += vlen as usize;
                            let (head, body) = raw.split_at(crate::types::value_ref::EXPIRY_PREFIX);
                            let mut b = [0u8; 8];
                            b.copy_from_slice(head);
                            WalValue::InlineTtl {
                                expire_ms: u64::from_le_bytes(b),
                                value: body.to_vec(),
                            }
                        }
                        RefKind::Value | RefKind::VLog | RefKind::ExpireVLog => WalValue::Ref(r),
                        RefKind::Delete => return Err(DecodeError::BadTag(OP_PUT)),
                    };
                    ops.push(WalOp::Put { key, value });
                }
                OP_DELETE => {
                    let klen = get_u16(payload, off)? as usize;
                    off += 2;
                    let key = take(payload, off, klen)?.to_vec();
                    off += klen;
                    ops.push(WalOp::Delete { key });
                }
                other => return Err(DecodeError::BadTag(other)),
            }
        }
        if off != payload.len() {
            return Err(DecodeError::TrailingBytes {
                extra: payload.len() - off,
            });
        }
        Ok(WriteBatch { seq, ops })
    }
}

/// 跨物理 record 拼装逻辑记录的状态机（读取侧用）。
///
/// 用法：对每个物理 record 调用 [`LogicalAssembler::push`]；
/// `Fragment` 与全零填充被自动跳过。
#[derive(Debug, Default)]
pub struct LogicalAssembler {
    buf: Vec<u8>,
    in_progress: bool,
}

impl LogicalAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条物理 record。
    ///
    /// 返回 `Some(payload)` 表示一条逻辑记录已拼装完成。
    pub fn push(&mut self, rec: PhysRecord<'_>) -> Result<Option<Vec<u8>>, DecodeError> {
        match rec.rec_type {
            RecordType::Fragment => {
                if self.in_progress {
                    // 拼接中途遇到填充 ⇒ 前一条逻辑记录被撕裂（崩溃），丢弃。
                    self.reset();
                    return Err(DecodeError::Truncated {
                        need: self.buf.len() + 1,
                        have: self.buf.len(),
                    });
                }
                Ok(None)
            }
            RecordType::Full => {
                if self.in_progress {
                    self.reset();
                    return Err(DecodeError::Truncated {
                        need: self.buf.len() + 1,
                        have: self.buf.len(),
                    });
                }
                Ok(Some(rec.payload.to_vec()))
            }
            RecordType::First => {
                if self.in_progress {
                    self.reset();
                    return Err(DecodeError::Truncated {
                        need: self.buf.len() + 1,
                        have: self.buf.len(),
                    });
                }
                self.buf.clear();
                self.buf.extend_from_slice(rec.payload);
                self.in_progress = true;
                Ok(None)
            }
            RecordType::Middle => {
                if !self.in_progress {
                    return Err(DecodeError::Truncated { need: 1, have: 0 });
                }
                self.buf.extend_from_slice(rec.payload);
                Ok(None)
            }
            RecordType::Last => {
                if !self.in_progress {
                    return Err(DecodeError::Truncated { need: 1, have: 0 });
                }
                self.buf.extend_from_slice(rec.payload);
                self.in_progress = false;
                Ok(Some(std::mem::take(&mut self.buf)))
            }
        }
    }

    /// 是否处于"正在拼接"状态（用于判断文件尾部是否撕裂）。
    #[inline]
    pub fn in_progress(&self) -> bool {
        self.in_progress
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.in_progress = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phys_record_roundtrip() {
        let mut buf = Vec::new();
        let n = append_phys_record(&mut buf, RecordType::Full, b"hello");
        assert_eq!(n, 7 + 5);
        assert_eq!(buf.len(), n);
        let r = parse_phys_record(&buf, 0).unwrap().unwrap();
        assert_eq!(r.rec_type, RecordType::Full);
        assert_eq!(r.payload, b"hello");
    }

    #[test]
    fn phys_record_crc_covers_len_and_type() {
        // 翻转 payload_len 必须被发现（DD-025：CRC 覆盖 [4..7+len]）。
        let mut buf = Vec::new();
        append_phys_record(&mut buf, RecordType::Full, b"abcdef");
        let mut tampered = buf.clone();
        tampered[4] = 5; // payload_len 6 → 5：CRC 覆盖域随之变化
        assert!(matches!(
            parse_phys_record(&tampered, 0),
            Err(DecodeError::BadCrc { .. })
        ));
        // 翻转 rec_type 必须被发现。
        let mut tampered = buf.clone();
        tampered[6] = RecordType::First.as_u8();
        assert!(matches!(
            parse_phys_record(&tampered, 0),
            Err(DecodeError::BadCrc { .. })
        ));
        // 翻转 payload 必须被发现。
        let mut tampered = buf;
        *tampered.last_mut().unwrap() ^= 0x80;
        assert!(matches!(
            parse_phys_record(&tampered, 0),
            Err(DecodeError::BadCrc { .. })
        ));
    }

    #[test]
    fn parse_returns_none_on_short_tail() {
        let buf = [0u8; 3];
        assert!(parse_phys_record(&buf, 0).unwrap().is_none());
    }

    #[test]
    fn batch_roundtrip_inline_and_ref() {
        let mut b = WriteBatch::new(1000);
        b.put(b"k1".to_vec(), WalValue::Inline(b"v1".to_vec()));
        b.put(b"k2".to_vec(), WalValue::Ref(ValueRef::vlog(3, 4096, 1024)));
        b.delete(b"k3".to_vec());
        let enc = b.encode();
        let dec = WriteBatch::decode(&enc).unwrap();
        assert_eq!(dec, b);
        assert_eq!(dec.seq, 1000);
        assert_eq!(dec.ops.len(), 3);
    }

    #[test]
    fn batch_decode_rejects_vlen_mismatch() {
        let mut b = WriteBatch::new(1);
        b.put(b"k".to_vec(), WalValue::Inline(b"vv".to_vec()));
        let mut enc = b.encode();
        // vlen 字段位于 12(头) + 1(op) + 2(klen) = 15
        enc[15] = 99;
        assert!(WriteBatch::decode(&enc).is_err());
    }

    #[test]
    fn batch_decode_rejects_trailing_bytes() {
        let mut b = WriteBatch::new(1);
        b.put(b"k".to_vec(), WalValue::Inline(b"v".to_vec()));
        let mut enc = b.encode();
        enc.push(0xAB);
        assert_eq!(
            WriteBatch::decode(&enc),
            Err(DecodeError::TrailingBytes { extra: 1 })
        );
    }

    #[test]
    fn batch_decode_rejects_bad_op() {
        let mut b = WriteBatch::new(1);
        b.put(b"k".to_vec(), WalValue::Inline(b"v".to_vec()));
        let mut enc = b.encode();
        enc[12] = 9; // 首条 op 改为非法值
        assert_eq!(WriteBatch::decode(&enc), Err(DecodeError::BadTag(9)));
    }

    #[test]
    fn batch_decode_rejects_absurd_count() {
        let mut enc = Vec::new();
        enc.extend_from_slice(&1u64.to_le_bytes());
        enc.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(WriteBatch::decode(&enc).is_err());
    }

    #[test]
    fn plan_single_block_fits() {
        let plan = plan_fragments(100, 0);
        assert_eq!(
            plan,
            vec![PlanPiece::Record {
                rec_type: RecordType::Full,
                payload_len: 100
            }]
        );
        assert_eq!(plan.iter().map(|p| p.physical_len()).sum::<usize>(), 107);
    }

    #[test]
    fn plan_spans_two_blocks() {
        // block 剩 50 字节 → 可放 payload 43。
        let plan = plan_fragments(100, WAL_BLOCK_SIZE - 50);
        assert_eq!(
            plan,
            vec![
                PlanPiece::Record {
                    rec_type: RecordType::First,
                    payload_len: 43
                },
                PlanPiece::Record {
                    rec_type: RecordType::Last,
                    payload_len: 57
                },
            ]
        );
    }

    #[test]
    fn plan_pads_when_header_does_not_fit() {
        let plan = plan_fragments(100, WAL_BLOCK_SIZE - 5);
        assert_eq!(
            plan,
            vec![
                PlanPiece::ZeroPad(5),
                PlanPiece::Record {
                    rec_type: RecordType::Full,
                    payload_len: 100
                },
            ]
        );
    }

    #[test]
    fn plan_three_pieces_have_middle() {
        let logical = WAL_MAX_PAYLOAD * 2 + 10;
        let plan = plan_fragments(logical, 0);
        assert_eq!(plan.len(), 3);
        assert_eq!(
            plan[0],
            PlanPiece::Record {
                rec_type: RecordType::First,
                payload_len: WAL_MAX_PAYLOAD
            }
        );
        assert_eq!(
            plan[1],
            PlanPiece::Record {
                rec_type: RecordType::Middle,
                payload_len: WAL_MAX_PAYLOAD
            }
        );
        assert_eq!(
            plan[2],
            PlanPiece::Record {
                rec_type: RecordType::Last,
                payload_len: 10
            }
        );
    }

    #[test]
    fn plan_invariants_hold_over_range() {
        for logical in [
            1usize,
            7,
            100,
            4096,
            WAL_MAX_PAYLOAD,
            WAL_MAX_PAYLOAD + 1,
            200_000,
        ] {
            for block_off in [0usize, 1, 100, WAL_BLOCK_SIZE - 7, WAL_BLOCK_SIZE - 1] {
                let plan = plan_fragments(logical, block_off);
                // 1) payload 总量守恒
                let payload_sum: usize = plan
                    .iter()
                    .map(|p| match p {
                        PlanPiece::Record { payload_len, .. } => *payload_len,
                        PlanPiece::ZeroPad(_) => 0,
                    })
                    .sum();
                assert_eq!(payload_sum, logical, "logical={logical} off={block_off}");
                // 2) 任何 record 不跨界，且不超上限
                let mut cur = block_off;
                for piece in &plan {
                    match *piece {
                        PlanPiece::ZeroPad(n) => {
                            assert!(cur + n <= WAL_BLOCK_SIZE);
                            cur = 0;
                        }
                        PlanPiece::Record {
                            rec_type,
                            payload_len,
                        } => {
                            assert!(payload_len <= WAL_MAX_PAYLOAD);
                            assert!(cur + WAL_PHYS_HEADER_SIZE + payload_len <= WAL_BLOCK_SIZE);
                            // 3) Full 只在整个逻辑记录放得下时出现
                            if rec_type == RecordType::Full {
                                assert_eq!(payload_len, logical);
                            }
                            cur += WAL_PHYS_HEADER_SIZE + payload_len;
                            if cur == WAL_BLOCK_SIZE {
                                cur = 0;
                            }
                        }
                    }
                }
            }
        }
    }

    /// 端到端：写 → 按 plan 切分 → 解析 → 拼装 → 解出同一批。
    #[test]
    fn end_to_end_across_blocks() {
        // 构造一个超过一个 block 的大批（含 4KB inline value）。
        let mut batch = WriteBatch::new(77);
        for i in 0..20u8 {
            batch.put(vec![i; 32], WalValue::Inline(vec![i; 4096]));
        }
        let logical = batch.encode();
        assert!(logical.len() > WAL_BLOCK_SIZE, "本用例必须跨 block");

        // 从 block_off=0 开始写，按 plan 切分。
        let plan = plan_fragments(logical.len(), 0);
        let mut file = Vec::new();
        let mut consumed = 0usize;
        for piece in &plan {
            match *piece {
                PlanPiece::ZeroPad(n) => file.extend(std::iter::repeat(0u8).take(n)),
                PlanPiece::Record {
                    rec_type,
                    payload_len,
                } => {
                    let end = consumed + payload_len;
                    append_phys_record(&mut file, rec_type, &logical[consumed..end]);
                    consumed = end;
                }
            }
        }
        assert_eq!(consumed, logical.len());

        // 顺序解析 + 拼装。
        let mut assembler = LogicalAssembler::new();
        let mut off = 0usize;
        let mut got = None;
        while let Some(rec) = parse_phys_record(&file, off).unwrap() {
            off += WAL_PHYS_HEADER_SIZE + rec.payload.len();
            if let Some(payload) = assembler.push(rec).unwrap() {
                got = Some(payload);
                break;
            }
        }
        let got = got.expect("未拼装出逻辑记录");
        assert_eq!(WriteBatch::decode(&got).unwrap(), batch);
    }

    #[test]
    fn assembler_detects_torn_first() {
        let mut a = LogicalAssembler::new();
        let first = PhysRecord {
            rec_type: RecordType::First,
            payload: b"abc",
        };
        assert!(a.push(first).unwrap().is_none());
        assert!(a.in_progress());
        // 下一片直接是 Full（说明前一条被撕裂）。
        assert!(a
            .push(PhysRecord {
                rec_type: RecordType::Full,
                payload: b"x"
            })
            .is_err());
        assert!(!a.in_progress());
    }

    #[test]
    fn assembler_rejects_orphan_middle_and_last() {
        let mut a = LogicalAssembler::new();
        assert!(a
            .push(PhysRecord {
                rec_type: RecordType::Middle,
                payload: b"m"
            })
            .is_err());
        let mut a = LogicalAssembler::new();
        assert!(a
            .push(PhysRecord {
                rec_type: RecordType::Last,
                payload: b"l"
            })
            .is_err());
    }

    #[test]
    fn zeroed_tail_detection() {
        let buf = [0u8; 64];
        assert!(is_zeroed(&buf, 0));
        assert!(is_zeroed(&buf, 63));
        let mut buf = buf;
        buf[10] = 1;
        assert!(!is_zeroed(&buf, 0));
        assert!(is_zeroed(&buf, 11));
    }
}
