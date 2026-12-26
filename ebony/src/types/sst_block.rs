//! SST block 容器与 data block entry 编码（01 篇 §6.3、DD-005/DD-006）。
//!
//! # 通用 block 布局
//!
//! ```text
//! [payload]                          entries + restart_offsets（压缩作用于这一整段）
//! [n_restarts: u32]
//! [block_type: u8]                   0=data 1=index 2=bloom 3=meta
//! [compression: u8]                  0=none 1=zstd
//! [payload_uncompressed_len: u32]
//! [crc32c: u32]                      覆盖 [0 .. 该字段起点)
//! ```
//!
//! trailer 定长 14B。`n_restarts`/`block_type`/`compression`/`uncompressed_len` 明文，
//! 因此**不整块解压**就能判断类型与是否压缩。
//!
//! # data block entry（prefix compressed）
//!
//! v1：
//!
//! ```text
//! [0..2]  shared: u16     与上一条 key 的公共前缀长度
//! [2..4]  unshared: u16   本条 key 剩余长度
//! [4..]   key_delta
//! [..]    ref: 16B        ValueRef
//! [..]    inline_value    ref.kind == Inline 时存在，长度 = ref.len
//! ```
//!
//! v2（格式版本 2，DD-128）：payload 最前面多 9 字节头，entry 在 `unshared` 之后
//! 插入 `varint(seqno - base_seqno)`：
//!
//! ```text
//! [0..8]  base_seqno: u64   本块首条 entry 的 seqno
//! [8]     block_flags: u8   bit0 = entry 携带 seqno delta
//! --- entry ---
//! [0..2]  shared: u16
//! [2..4]  unshared: u16
//! [4..]   seqno_delta: zigzag varint(seqno - base_seqno)
//! [..]    key_delta
//! [..]    ref / inline_value
//! ```
//!
//! delta 用 **zigzag**：SST 内 entry 按 key 排序，而 seqno 与 key 顺序无关，
//! 因此块内 seqno 相对首条可能更小；zigzag 让"|偏差| < 64"仍只占 1 字节。
//!
//! 头部的存在性由 trailer 里 `block_type` 的 bit7（[`BLOCK_TYPE_SEQNO_FLAG`]）标记，
//! 因此块**自描述**：读侧不需要额外传入文件格式版本。restart 偏移仍然相对 entries
//! 区起点（即头之后），所以 restart 二分与块内线性扫描算法不变。
//!
//! restart 间隔 16：每隔 16 条写一条 `shared=0` 的完整 key，其起点记入 restart 表。
//!
//! 本模块**不含压缩实现**：`compression=1` 的块解析返回
//! [`DecodeError::BadTag`]，zstd 编解码在 P4 随 feature 引入（届时只替换
//! [`Block::parse`] 与 [`BlockBuilder::finish_with`] 内部，接口不变）。

use crate::types::coding::{
    crc32c, get_u16, get_u32, get_u64, get_u8, get_varint64, put_u16, put_u64, put_varint64, take,
    DecodeError,
};
use crate::types::value_ref::{RefKind, ValueRef, VALUE_REF_SIZE};
use std::cell::RefCell;
use std::fmt;

thread_local! {
    /// 点查路径的 key 重建缓冲（线程局部复用，避免每次查找堆分配）。
    static KEY_SCRATCH: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(64));
}

/// 借用线程局部 key 重建缓冲执行闭包（进入前清空）。
#[inline]
fn with_key_scratch<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    KEY_SCRATCH.with(|cell| {
        let mut key = cell.borrow_mut();
        key.clear();
        f(&mut key)
    })
}

/// restart 间隔。
pub const RESTART_INTERVAL: usize = 16;

/// 块内一次条目解码的结果：`(entry seqno, value 引用, inline 值)`。
///
/// v1 块的 seqno 恒为 0；`inline` 只有 `RefKind::Inline` 才有值。
type DecodedEntry = (u64, ValueRef, Option<Vec<u8>>);

/// trailer 长度：`n_restarts(4) + block_type(1) + compression(1) + uncompressed_len(4) + crc(4)`。
pub const BLOCK_TRAILER_SIZE: usize = 14;

/// v2 data/index block 的 9 字节头：`base_seqno(u64) + block_flags(u8)`。
pub const BLOCK_HEADER_SIZE: usize = 9;

/// trailer `block_type` 的 bit7：payload 前面有 [`BLOCK_HEADER_SIZE`] 字节头，
/// 且每条 entry 都带 `varint(seqno - base_seqno)`。
pub const BLOCK_TYPE_SEQNO_FLAG: u8 = 0x80;

/// block 头的 `block_flags` bit0：entry 携带 seqno delta。
pub const BLOCK_FLAG_ENTRIES_HAVE_SEQNO: u8 = 0x01;

#[inline]
fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// data block。
pub const BLOCK_TYPE_DATA: u8 = 0;
/// index block。
pub const BLOCK_TYPE_INDEX: u8 = 1;
/// bloom block。
pub const BLOCK_TYPE_BLOOM: u8 = 2;
/// meta block。
pub const BLOCK_TYPE_META: u8 = 3;

/// 不压缩。
pub const COMPRESSION_NONE: u8 = 0;
/// zstd（P4）。
pub const COMPRESSION_ZSTD: u8 = 1;

/// 封块失败（不 panic：交给调用方转成 `SstError`，flush/compaction 正常报错）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEncodeError {
    /// trailer 里写了未知的压缩 tag（只可能是上层传错值）。
    UnknownCompression(u8),
    /// 该压缩方式在本二进制里没有编入编码器（`zstd` 特性未开启）。
    ///
    /// `Options::validate` 会提前拒绝这种配置，这里是兜底：
    /// 万一绕过校验，也只会返回错误而不是在 compaction 线程里 panic。
    CompressionUnavailable(u8),
    /// 编码器自己报错（如 zstd 内存不足）。
    CompressionFailed(u8),
}

impl fmt::Display for BlockEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockEncodeError::UnknownCompression(tag) => write!(f, "未知压缩方式: {tag}"),
            BlockEncodeError::CompressionUnavailable(tag) => {
                write!(f, "压缩方式 {tag} 未编入本二进制（未启用 `zstd` 特性）")
            }
            BlockEncodeError::CompressionFailed(tag) => write!(f, "压缩方式 {tag} 编码失败"),
        }
    }
}

impl std::error::Error for BlockEncodeError {}

/// 一条 data block entry 的解码结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockEntry<'a> {
    pub key: &'a [u8],
    pub value_ref: ValueRef,
    /// `value_ref.kind() == Inline` 时为内联字节，否则为 `None`。
    pub inline: Option<&'a [u8]>,
    /// v2 的逐条 seqno；v1 块为 0。
    pub seqno: u64,
}

/// 拥有所有权的 entry（[`Block::get`] 的返回类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedBlockEntry {
    pub key: Vec<u8>,
    pub value_ref: ValueRef,
    pub inline: Option<Vec<u8>>,
}

/// 一条 entry 的解码结果：`(seqno, 引用, 内联字节, 下一条的偏移)`。
///
/// v1 块返回的 seqno 恒为 0（由调用方替换为文件级虚拟 seqno）。
/// key 不作为返回值：前缀压缩意味着 key 必须由"上一条 key"重建，重建结果写回调用方
/// 传入的缓冲（`key.truncate(shared)` + 追加 delta），顺序扫描/点查/二分定位都
/// **只在缓冲里滚动，不再逐条分配**。
pub(crate) type DecodedEntryV2<'a> = (u64, ValueRef, Option<&'a [u8]>, usize);

/// 解码 `data[off..]` 处的一条 entry；`base_seqno = Some` 时按 v2 读 zigzag delta。
pub(crate) fn decode_entry_impl<'a>(
    data: &'a [u8],
    off: usize,
    key: &mut Vec<u8>,
    base_seqno: Option<u64>,
) -> Result<DecodedEntryV2<'a>, DecodeError> {
    let shared = get_u16(data, off)? as usize;
    let unshared = get_u16(data, off + 2)? as usize;
    if shared > key.len() {
        return Err(DecodeError::LengthMismatch {
            declared: shared as u64,
            actual: key.len() as u64,
        });
    }
    let mut cur = off + 4;
    let seqno = match base_seqno {
        Some(base) => {
            let zz = get_varint64(data, &mut cur)?;
            let delta = zigzag_decode(zz);
            (base as i128 + delta as i128) as u64
        }
        None => 0,
    };
    let delta = take(data, cur, unshared)?;
    key.truncate(shared);
    key.extend_from_slice(delta);
    cur += unshared;

    let r = ValueRef::decode(take(data, cur, VALUE_REF_SIZE)?)?;
    cur += VALUE_REF_SIZE;
    let inline = if r.kind().has_payload() {
        let v = take(data, cur, r.len() as usize)?;
        cur += r.len() as usize;
        Some(v)
    } else {
        None
    };
    Ok((seqno, r, inline, cur))
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

/// data block 构造器。
///
/// 使用方式：不断 [`add`](Self::add)，最后 [`finish`](Self::finish)。
#[derive(Debug, Default)]
pub struct BlockBuilder {
    buf: Vec<u8>,
    restarts: Vec<u32>,
    last_key: Vec<u8>,
    entries: usize,
    /// v2：payload 前置 9 字节头，entry 带 varint seqno delta。
    seqno_header: bool,
    base_seqno: u64,
    /// 上一条 entry 的 seqno（v2 校验"同 key 的 seqno 严格递减"）。
    last_seqno: u64,
}

impl BlockBuilder {
    pub fn new() -> Self {
        BlockBuilder::default()
    }

    /// v2 data/index block（带 seqno 头）。
    pub fn new_with_seqno() -> Self {
        BlockBuilder {
            seqno_header: true,
            ..BlockBuilder::default()
        }
    }

    /// 预分配（按 block 目标大小）。
    pub fn with_capacity(cap: usize) -> Self {
        BlockBuilder {
            buf: Vec::with_capacity(cap),
            ..BlockBuilder::default()
        }
    }

    /// 预分配 + v2 seqno 头。
    pub fn with_capacity_and_seqno(cap: usize) -> Self {
        BlockBuilder {
            buf: Vec::with_capacity(cap),
            seqno_header: true,
            ..BlockBuilder::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    pub fn entries(&self) -> usize {
        self.entries
    }

    /// 当前 entries 区字节数（含 v2 的 9B 头，不含 trailer）。
    pub fn entries_len(&self) -> usize {
        self.buf.len()
            + if self.seqno_header {
                BLOCK_HEADER_SIZE
            } else {
                0
            }
    }

    /// 该 entry 能否作为 restart 点（`shared = 0`）。
    ///
    /// v2 允许同一 user_key 携带多个版本，而 restart 点**只能落在 key 组的首条**：
    /// 否则 `locate_in_table` 的 restart 二分可能落到组中间，让点查先读到旧版本。
    fn is_restart_point(&self, key: &[u8]) -> bool {
        self.entries == 0
            || (self.entries % RESTART_INTERVAL == 0 && self.last_key.as_slice() != key)
    }

    /// 加上下一条 entry 后的估算大小（用于封块判定，01 篇 §6.3）。
    pub fn estimated_add_size(&self, key: &[u8], inline_len: usize) -> usize {
        let shared = if self.is_restart_point(key) {
            0
        } else {
            common_prefix_len(&self.last_key, key)
        };
        4 + (key.len() - shared) + VALUE_REF_SIZE + inline_len
    }

    /// v2 版本：额外计入 varint delta 的字节数。
    pub fn estimated_add_size_with_seqno(
        &self,
        key: &[u8],
        inline_len: usize,
        seqno: u64,
    ) -> usize {
        let delta = if self.entries == 0 {
            0
        } else {
            zigzag_encode(seqno as i64 - self.base_seqno as i64)
        };
        self.estimated_add_size(key, inline_len) + crate::types::coding::varint64_len(delta)
    }

    /// 追加一条 entry。
    ///
    /// # Panics
    /// - `key` 不是严格递增（SST 内 key 唯一且有序，违反即上层 bug）；
    /// - `shared`/`unshared` 超出 u16；
    /// - `inline` 与 `value_ref` 的 kind 不匹配。
    pub fn add(&mut self, key: &[u8], value_ref: &ValueRef, inline: Option<&[u8]>) {
        self.add_impl(key, value_ref, inline, None)
    }

    /// v2：追加一条带 seqno 的 entry。
    ///
    /// base 取块内首条 entry 的 seqno，delta 走 zigzag，因此 seqno 与 key 顺序无关。
    pub fn add_with_seqno(
        &mut self,
        key: &[u8],
        value_ref: &ValueRef,
        inline: Option<&[u8]>,
        seqno: u64,
    ) {
        assert!(self.seqno_header, "add_with_seqno 只能用于 v2 block");
        self.add_impl(key, value_ref, inline, Some(seqno))
    }

    fn add_impl(
        &mut self,
        key: &[u8],
        value_ref: &ValueRef,
        inline: Option<&[u8]>,
        seqno: Option<u64>,
    ) {
        match (value_ref.kind(), inline) {
            (RefKind::Inline | RefKind::ExpireInline, Some(v)) => assert_eq!(
                v.len(),
                value_ref.len() as usize,
                "inline 字节数与 ValueRef.len 不一致"
            ),
            (RefKind::Inline | RefKind::ExpireInline, None) => {
                panic!("内联引用必须提供 inline 字节")
            }
            (_, Some(_)) => panic!("非 Inline 引用不得携带 inline 字节"),
            (_, None) => {}
        }
        if self.entries > 0 {
            if self.seqno_header {
                // v2：允许同 key 多版本（seqno 降序），组内 seqno 必须严格递减。
                assert!(
                    self.last_key.as_slice() <= key,
                    "SST key 必须非递减：{:?} 之后不能是 {:?}",
                    self.last_key,
                    key
                );
                if self.last_key.as_slice() == key {
                    assert!(
                        seqno.expect("v2 block 必须提供 seqno") < self.last_seqno,
                        "同 key 的 seqno 必须严格递减"
                    );
                }
            } else {
                assert!(
                    self.last_key.as_slice() < key,
                    "SST key 必须严格递增：{:?} 之后不能是 {:?}",
                    self.last_key,
                    key
                );
            }
        }

        let is_restart = self.is_restart_point(key);
        let shared = if is_restart {
            self.restarts.push(self.buf.len() as u32);
            0
        } else {
            common_prefix_len(&self.last_key, key)
        };
        let unshared = key.len() - shared;
        // 内部不变式：key 长度上限由写入口统一校验（`MAX_USER_KEY_BYTES`），
        // 这里长度字段是 u16，越界说明上层漏了校验 —— 测试轮次直接暴露。
        debug_assert!(shared <= u16::MAX as usize, "shared 超 u16");
        debug_assert!(unshared <= u16::MAX as usize, "key 太长：unshared 超 u16");

        if self.seqno_header && self.entries == 0 {
            self.base_seqno = seqno.expect("v2 block 必须提供 seqno");
        }
        let start = self.buf.len();
        self.buf.resize(start + 4, 0);
        put_u16(&mut self.buf, start, shared as u16);
        put_u16(&mut self.buf, start + 2, unshared as u16);
        if self.seqno_header {
            let s = seqno.expect("v2 block 必须提供 seqno");
            put_varint64(
                &mut self.buf,
                zigzag_encode(s as i64 - self.base_seqno as i64),
            );
        }
        self.buf.extend_from_slice(&key[shared..]);
        let r = value_ref.encode();
        self.buf.extend_from_slice(&r);
        if let Some(v) = inline {
            self.buf.extend_from_slice(v);
        }

        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        if let Some(s) = seqno {
            self.last_seqno = s;
        }
        self.entries += 1;
    }

    /// 封块（不压缩）。`COMPRESSION_NONE` 不需要编码器，因此不会失败。
    pub fn finish(self) -> Vec<u8> {
        let has_seqno = self.seqno_header;
        let (raw, n_restarts, uncompressed_len) = self.into_payload();
        seal(
            raw,
            n_restarts,
            uncompressed_len,
            COMPRESSION_NONE,
            has_seqno,
        )
    }

    /// 封块并指定压缩方式与级别。
    ///
    /// `compression` 见 [`COMPRESSION_NONE`] / [`COMPRESSION_ZSTD`]；`level` 只在
    /// zstd 时生效（09 篇：flush 层不压，深层用 3~7）。
    ///
    /// 与旧版不同，这里不再 panic：未知 tag 或本二进制没有 zstd 编码器都返回
    /// [`BlockEncodeError`]，由调用方转成 `SstError`（flush/compaction 报错而不是
    /// 在后台线程里崩溃）。
    pub fn finish_with(self, compression: u8, level: i32) -> Result<Vec<u8>, BlockEncodeError> {
        let has_seqno = self.seqno_header;
        let (raw, n_restarts, uncompressed_len) = self.into_payload();
        // 写路径 cheap probe：明显不可压的块（随机值/已压缩值）直接按原文封块，
        // 既省压缩 CPU 又避免块被压大。压缩后没有净收益时同样回退原文。
        let (payload, tag) = match compression {
            COMPRESSION_NONE => (raw, COMPRESSION_NONE),
            COMPRESSION_ZSTD => {
                #[cfg(feature = "zstd")]
                let skip = crate::types::zstd_cache::likely_incompressible(&raw);
                #[cfg(not(feature = "zstd"))]
                let skip = false;
                if skip {
                    (raw, COMPRESSION_NONE)
                } else {
                    let compressed = compress_block(&raw, level)?;
                    if compressed.len() >= raw.len() {
                        (raw, COMPRESSION_NONE)
                    } else {
                        (compressed, COMPRESSION_ZSTD)
                    }
                }
            }
            other => return Err(BlockEncodeError::UnknownCompression(other)),
        };
        Ok(seal(
            payload,
            n_restarts,
            uncompressed_len,
            tag,
            has_seqno,
        ))
    }

    /// 取出 `entries + restart 表` 的连续字节，以及封块需要的两个长度。
    ///
    /// v2 的 9B 头放在 entries 区最前面（restart 偏移仍相对 entries 区，无需平移），
    /// 且同样受压缩与 CRC 覆盖。
    fn into_payload(self) -> (Vec<u8>, usize, usize) {
        let mut raw = if self.seqno_header {
            let mut v = Vec::with_capacity(self.buf.len() + BLOCK_HEADER_SIZE);
            let mut hdr = [0u8; BLOCK_HEADER_SIZE];
            put_u64(&mut hdr, 0, self.base_seqno);
            hdr[8] = BLOCK_FLAG_ENTRIES_HAVE_SEQNO;
            v.extend_from_slice(&hdr);
            v.extend_from_slice(&self.buf);
            v
        } else {
            self.buf
        };
        for off in &self.restarts {
            raw.extend_from_slice(&off.to_le_bytes());
        }
        let uncompressed_len = raw.len();
        (raw, self.restarts.len(), uncompressed_len)
    }
}

/// 拼上定长 trailer 与 CRC。
fn seal(
    payload: Vec<u8>,
    n_restarts: usize,
    uncompressed_len: usize,
    compression: u8,
    has_seqno: bool,
) -> Vec<u8> {
    let mut out = payload;
    out.extend_from_slice(&(n_restarts as u32).to_le_bytes());
    out.push(BLOCK_TYPE_DATA | if has_seqno { BLOCK_TYPE_SEQNO_FLAG } else { 0 });
    out.push(compression);
    out.extend_from_slice(&(uncompressed_len as u32).to_le_bytes());
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// 压缩一个 block 的 payload。
#[cfg(feature = "zstd")]
fn compress_block(raw: &[u8], level: i32) -> Result<Vec<u8>, BlockEncodeError> {
    crate::types::zstd_cache::compress_to_vec(raw, level)
        .ok_or(BlockEncodeError::CompressionFailed(COMPRESSION_ZSTD))
}

#[cfg(not(feature = "zstd"))]
fn compress_block(_raw: &[u8], _level: i32) -> Result<Vec<u8>, BlockEncodeError> {
    Err(BlockEncodeError::CompressionUnavailable(COMPRESSION_ZSTD))
}

/// 解压一个 block 的 payload，并校验解压后长度。
#[cfg(feature = "zstd")]
fn decompress_block(data: &[u8], expected_len: usize) -> Result<Vec<u8>, DecodeError> {
    crate::types::zstd_cache::decompress_to_vec(data, expected_len).ok_or(
        DecodeError::DecompressFailed {
            expected_len: expected_len as u64,
        },
    )
}

#[cfg(not(feature = "zstd"))]
fn decompress_block(_data: &[u8], _expected_len: usize) -> Result<Vec<u8>, DecodeError> {
    Err(DecodeError::CompressionUnavailable {
        compression: COMPRESSION_ZSTD,
    })
}

/// 公共前缀长度。
#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

// ---------------------------------------------------------------------------
// Block（只读视图）
// ---------------------------------------------------------------------------

/// 解析后的 block（borrow 原始字节，零拷贝）。
#[derive(Debug)]
pub struct Block<'a> {
    /// entries + restart_offsets（不压缩时直接借用输入）。
    payload: std::borrow::Cow<'a, [u8]>,
    /// entries 区长度（payload 去掉 restart 表后的部分）。
    entries_end: usize,
    /// entries 区起点（v2 为 [`BLOCK_HEADER_SIZE`]，v1 为 0）。
    entries_start: usize,
    /// v2 的块基准 seqno；v1 块无意义（0）。
    base_seqno: u64,
    /// payload 是否带 v2 seqno 头。
    has_seqno: bool,
    block_type: u8,
    compression: u8,
}

/// 把一块**已通过 CRC 校验**的块转成"无压缩块"字节（trailer 压缩位清零、重算 CRC）。
///
/// block cache 存的是归一化之后的字节：缓存命中时 `Block::parse_assuming_valid`
/// 直接零拷贝借用，不再每次解压（默认 L2+ 是 zstd，否则每次命中点查都要解压 16KB）。
///
/// 已是无压缩块时返回 `Ok(None)`，调用方无需替换。
/// **调用方必须先 [`Block::verify`]**：否则损坏的压缩数据会被重新算出合法 CRC。
pub fn normalize_uncompressed(raw: &[u8]) -> Result<Option<Vec<u8>>, DecodeError> {
    if raw.len() < BLOCK_TRAILER_SIZE {
        return Err(DecodeError::Truncated {
            need: BLOCK_TRAILER_SIZE,
            have: raw.len(),
        });
    }
    let compression = get_u8(raw, raw.len() - 9)?;
    if compression == COMPRESSION_NONE {
        return Ok(None);
    }
    if compression != COMPRESSION_ZSTD {
        return Err(DecodeError::BadTag(compression));
    }
    let n_restarts = get_u32(raw, raw.len() - BLOCK_TRAILER_SIZE)?;
    let block_type = get_u8(raw, raw.len() - 10)?;
    let uncompressed_len = get_u32(raw, raw.len() - 8)? as usize;
    let payload = decompress_block(&raw[..raw.len() - BLOCK_TRAILER_SIZE], uncompressed_len)?;

    let mut out = Vec::with_capacity(payload.len() + BLOCK_TRAILER_SIZE);
    out.extend_from_slice(&payload);
    out.extend_from_slice(&n_restarts.to_le_bytes());
    out.push(block_type);
    out.push(COMPRESSION_NONE);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(Some(out))
}

impl<'a> Block<'a> {
    /// 只校验 CRC（不解析 restarts）。
    ///
    /// 单独拆出来是为了"**一块只校验一次**"：块缓存插入前校验，之后每次读都走
    /// [`parse_assuming_valid`](Self::parse_assuming_valid)，不再重复算 CRC。
    /// 16KB 块的 CRC 从逐字节改成 slicing-by-8 后仍需 ≈6.6µs，而点查会反复读同一块
    /// —— 重复校验是纯浪费（DD-075）。
    pub fn verify(raw: &[u8]) -> Result<(), DecodeError> {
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
        Ok(())
    }

    /// 解析 block 并校验 CRC + restart 表。
    ///
    /// 读路径**不**走这里（它按块只读一次，见 [`parse_assuming_valid`]）；
    /// 全量校验（`ebony verify`、测试）走这里，restart 表的完整校验只在此时付。
    pub fn parse(raw: &'a [u8]) -> Result<Self, DecodeError> {
        Self::verify(raw)?;
        let blk = Self::parse_assuming_valid(raw)?;
        blk.validate_restarts()?;
        Ok(blk)
    }

    /// 逐项校验 restart 偏移都落在 entries 区内。
    ///
    /// O(n_restarts)，属于全量校验动作；点查热路径不做（`locate_in_table`
    /// 里每次取偏移都是越界检查的，损坏的偏移会以错误形式浮出，不会读越界）。
    fn validate_restarts(&self) -> Result<(), DecodeError> {
        let entries_len = self.entries_end - self.entries_start;
        for i in 0..self.restart_count() {
            let off = get_u32(&self.payload, self.entries_end + i * 4)?;
            if off as usize >= entries_len {
                return Err(DecodeError::LengthMismatch {
                    declared: u64::from(off),
                    actual: entries_len as u64,
                });
            }
        }
        Ok(())
    }

    /// 解析 block，**假定 CRC 已校验过**（调用方必须已经 [`verify`](Self::verify)
    /// 过，或从"只存已校验块"的缓存拿到）。仅解析 trailer 与 restart 表，不重算 CRC。
    pub fn parse_assuming_valid(raw: &'a [u8]) -> Result<Self, DecodeError> {
        if raw.len() < BLOCK_TRAILER_SIZE {
            return Err(DecodeError::Truncated {
                need: BLOCK_TRAILER_SIZE,
                have: raw.len(),
            });
        }
        let n_restarts = get_u32(raw, raw.len() - BLOCK_TRAILER_SIZE)? as usize;
        let raw_type = get_u8(raw, raw.len() - 10)?;
        let has_seqno = raw_type & BLOCK_TYPE_SEQNO_FLAG != 0;
        let block_type = raw_type & !BLOCK_TYPE_SEQNO_FLAG;
        let compression = get_u8(raw, raw.len() - 9)?;
        let payload_raw = &raw[..raw.len() - BLOCK_TRAILER_SIZE];

        let uncompressed_len = get_u32(raw, raw.len() - 8)? as usize;
        let payload = match compression {
            COMPRESSION_NONE => std::borrow::Cow::Borrowed(payload_raw),
            COMPRESSION_ZSTD => {
                std::borrow::Cow::Owned(decompress_block(payload_raw, uncompressed_len)?)
            }
            other => return Err(DecodeError::BadTag(other)),
        };

        let table_len = n_restarts.checked_mul(4).ok_or(DecodeError::Truncated {
            need: usize::MAX,
            have: payload.len(),
        })?;
        if table_len > payload.len() {
            return Err(DecodeError::Truncated {
                need: table_len,
                have: payload.len(),
            });
        }
        let entries_end = payload.len() - table_len;
        let (entries_start, base_seqno) = if has_seqno {
            if entries_end < BLOCK_HEADER_SIZE {
                return Err(DecodeError::Truncated {
                    need: BLOCK_HEADER_SIZE,
                    have: entries_end,
                });
            }
            let base = get_u64(&payload, 0)?;
            let flags = get_u8(&payload, 8)?;
            if flags & BLOCK_FLAG_ENTRIES_HAVE_SEQNO == 0 {
                return Err(DecodeError::BadTag(flags));
            }
            (BLOCK_HEADER_SIZE, base)
        } else {
            (0, 0)
        };
        // restart 表不物化成 `Vec<u32>`：它在 payload 尾部，按需读 4 字节即可。
        // 这里也不再逐项校验（每块 25 次左右的越界检查会落进每次命中点查）——
        // 完整校验留给 `Block::parse`（verify 命令行/测试）。
        Ok(Block {
            payload,
            entries_end,
            entries_start,
            base_seqno,
            has_seqno,
            block_type,
            compression,
        })
    }

    #[inline]
    pub fn block_type(&self) -> u8 {
        self.block_type
    }

    #[inline]
    pub fn compression(&self) -> u8 {
        self.compression
    }

    #[inline]
    pub fn restart_count(&self) -> usize {
        // payload = entries + n × u32
        (self.payload.len() - self.entries_end) / 4
    }

    /// restart 偏移表的裸字节（每个元素 4B 小端）。
    #[inline]
    fn restart_table(&self) -> &[u8] {
        &self.payload[self.entries_end..]
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries_end == self.entries_start
    }

    #[inline]
    fn data(&self) -> &[u8] {
        &self.payload[self.entries_start..self.entries_end]
    }

    /// entries 区在 payload 内的起点（v2 为 9，v1 为 0）。
    #[inline]
    pub fn entries_start(&self) -> usize {
        self.entries_start
    }

    /// v2 块基准 seqno。
    #[inline]
    pub fn base_seqno(&self) -> u64 {
        self.base_seqno
    }

    /// payload 是否带逐条 seqno。
    #[inline]
    pub fn has_seqno(&self) -> bool {
        self.has_seqno
    }

    /// entries 区字节数（payload 去掉 restart 表后的长度）。
    #[inline]
    pub fn entries_end(&self) -> usize {
        self.entries_end
    }

    /// 取出整段 payload（entries + restart 表），必要时把解压结果带走。
    ///
    /// 零拷贝游标用它把"压缩块解压一次"的结果存进游标自己的缓冲里。
    pub(crate) fn into_payload(self) -> Vec<u8> {
        self.payload.into_owned()
    }

    /// restart 偏移表（裸字节，每元素 4B 小端）。
    #[inline]
    pub fn restarts(&self) -> &[u8] {
        self.restart_table()
    }

    /// 顺序迭代。
    pub fn iter(&self) -> BlockIter<'_> {
        BlockIter {
            data: self.data(),
            off: 0,
            key: Vec::new(),
            pending: None,
            base: self.has_seqno.then_some(self.base_seqno),
            done: self.is_empty(),
        }
    }

    /// 定位到第一个 `key >= target` 的 entry（01 篇 §6.3 的查找算法）。
    ///
    /// 先对 restart key 二分，再在区间内（≤16 条）线性扫描。
    pub fn seek(&self, target: &[u8]) -> Result<BlockIter<'_>, DecodeError> {
        if self.is_empty() {
            return Ok(self.iter());
        }
        let start_off = self.locate(target)?;
        let mut key = Vec::with_capacity(64);
        let mut off = start_off;
        let base = self.has_seqno.then_some(self.base_seqno);
        // 从 restart 点开始重建 key 并线性扫描（key 缓冲原位滚动，不逐条分配）。
        while off < self.data().len() {
            let (seqno, r, inl, next) = decode_entry_impl(self.data(), off, &mut key, base)?;
            if key.as_slice() >= target {
                // 命中的这条已经在 `key` 里解好了：让迭代器先吐它，再从 `next` 继续。
                return Ok(BlockIter {
                    data: self.data(),
                    off: next,
                    key,
                    pending: Some((seqno, r, inl)),
                    base,
                    done: false,
                });
            }
            off = next;
        }
        Ok(BlockIter {
            data: self.data(),
            off: self.data().len(),
            key: Vec::new(),
            pending: None,
            base,
            done: true,
        })
    }

    /// 精确点查（找不到返回 `None`）。
    ///
    /// 返回拥有所有权的 [`OwnedBlockEntry`]：命中时 key 恒等于 `target`，但迭代器
    /// 路径下 key 存在迭代器内部的重建缓冲里，无法同时满足 `&self` 与 `target`
    /// 两个独立生命周期，故此处拷出（inline value ≤ `inline_max_bytes`，代价可忽略）。
    pub fn get(&self, target: &[u8]) -> Result<Option<OwnedBlockEntry>, DecodeError> {
        Ok(self
            .get_value(target)?
            .map(|(_, value_ref, inline)| OwnedBlockEntry {
                key: target.to_vec(),
                value_ref,
                inline,
            }))
    }

    /// 点查只取值：命中时不再复制 key（SST 的 key 恒等于 `target`）。
    ///
    /// 返回 `(entry seqno, 引用, inline)`；v1 块的 seqno 为 0。
    pub fn get_value(&self, target: &[u8]) -> Result<Option<DecodedEntry>, DecodeError> {
        if self.is_empty() {
            return Ok(None);
        }
        let base = self.has_seqno.then_some(self.base_seqno);
        // 同一个缓冲先给 restart 二分当 scratch，再给块内线性扫描重建 key（线程局部复用）。
        with_key_scratch(|key| {
            let mut off =
                locate_in_table(self.data(), self.restart_table(), target, key, base)?;
            while off < self.data().len() {
                let (seqno, r, inl, next) = decode_entry_impl(self.data(), off, key, base)?;
                if key.as_slice() == target {
                    return Ok(Some((seqno, r, inl.map(|v| v.to_vec()))));
                }
                if key.as_slice() > target {
                    return Ok(None);
                }
                off = next;
            }
            Ok(None)
        })
    }

    /// 带 [`BlockIndex`] 的点查：二分索引直接定位命中的 entry，只解码这一条。
    pub(crate) fn get_value_indexed(
        &self,
        target: &[u8],
        index: &BlockIndex,
    ) -> Result<Option<DecodedEntry>, DecodeError> {
        if self.is_empty() {
            return Ok(None);
        }
        let i = index.lower_bound(target);
        if i >= index.len() || index.key(i) != target {
            return Ok(None);
        }
        let base = self.has_seqno.then_some(self.base_seqno);
        let off = index.entry_starts[i] as usize;
        let (seqno, r, inl) = decode_entry_rest(self.data(), off, base)?;
        Ok(Some((seqno, r, inl.map(|v| v.to_vec()))))
    }

    /// 带 [`BlockIndex`] 的快照点查：同 key 的版本连续存放，取第一条
    /// `seqno <= read_seq` 的版本。
    pub(crate) fn get_value_at_indexed(
        &self,
        target: &[u8],
        read_seq: u64,
        index: &BlockIndex,
    ) -> Result<Option<DecodedEntry>, DecodeError> {
        if self.is_empty() {
            return Ok(None);
        }
        let base = self.has_seqno.then_some(self.base_seqno);
        let mut i = index.lower_bound(target);
        while i < index.len() && index.key(i) == target {
            let off = index.entry_starts[i] as usize;
            let (seqno, r, inl) = decode_entry_rest(self.data(), off, base)?;
            if seqno <= read_seq {
                return Ok(Some((seqno, r, inl.map(|v| v.to_vec()))));
            }
            i += 1;
        }
        Ok(None)
    }

    /// 快照点查（DD-130）：取 `seqno <= read_seq` 的最新版本。
    ///
    /// 同 key 的版本按 seqno 降序连续存放（写出侧保证同一 key 不跨块），
    /// 因此第一条可见版本就是答案。返回 `(entry seqno, 引用, inline)`。
    pub fn get_value_at(
        &self,
        target: &[u8],
        read_seq: u64,
    ) -> Result<Option<DecodedEntry>, DecodeError> {
        if self.is_empty() {
            return Ok(None);
        }
        let base = self.has_seqno.then_some(self.base_seqno);
        with_key_scratch(|key| {
            let mut off =
                locate_in_table(self.data(), self.restart_table(), target, key, base)?;
            while off < self.data().len() {
                let (seqno, r, inl, next) = decode_entry_impl(self.data(), off, key, base)?;
                if key.as_slice() == target {
                    if seqno <= read_seq {
                        return Ok(Some((seqno, r, inl.map(|v| v.to_vec()))));
                    }
                } else if key.as_slice() > target {
                    return Ok(None);
                }
                off = next;
            }
            Ok(None)
        })
    }

    /// 取某个 key 的**全部版本**（DD-130 的 vLog 判活 / 扫描归并用）。
    ///
    /// 返回按 seqno 降序的 `(entry seqno, 引用, inline)`；v1 块逐条虚拟 seqno 为 0。
    pub fn versions(&self, target: &[u8]) -> Result<Vec<DecodedEntry>, DecodeError> {
        let mut out = Vec::new();
        if self.is_empty() {
            return Ok(out);
        }
        let base = self.has_seqno.then_some(self.base_seqno);
        with_key_scratch(|key| {
            let mut off =
                locate_in_table(self.data(), self.restart_table(), target, key, base)?;
            while off < self.data().len() {
                let (seqno, r, inl, next) = decode_entry_impl(self.data(), off, key, base)?;
                if key.as_slice() == target {
                    out.push((seqno, r, inl.map(|v| v.to_vec())));
                } else if key.as_slice() > target {
                    break;
                }
                off = next;
            }
            Ok(out)
        })
    }

}

/// 只解出 entry 的 `(seqno, ValueRef, inline)`，不重建 key。
///
/// 仅用于 [`BlockIndex`] 已确认 key 匹配的命中 entry（块内偏移与 key 均由索引给出）。
#[inline]
fn decode_entry_rest(
    data: &[u8],
    off: usize,
    base_seqno: Option<u64>,
) -> Result<(u64, ValueRef, Option<&[u8]>), DecodeError> {
    let _shared = get_u16(data, off)?;
    let unshared = get_u16(data, off + 2)? as usize;
    let mut cur = off + 4;
    let seqno = match base_seqno {
        Some(base) => {
            let zz = get_varint64(data, &mut cur)?;
            let delta = zigzag_decode(zz);
            (base as i128 + delta as i128) as u64
        }
        None => 0,
    };
    let _delta = take(data, cur, unshared)?;
    cur += unshared;
    let r = ValueRef::decode(take(data, cur, VALUE_REF_SIZE)?)?;
    cur += VALUE_REF_SIZE;
    let inline = if r.kind().has_payload() {
        Some(take(data, cur, r.len() as usize)?)
    } else {
        None
    };
    Ok((seqno, r, inline))
}

/// 点查 key 索引（随 data block 入 block cache 时构建一次）。
///
/// 旧路径每次点查都要「restart 二分（每条都重建 key）+ 块内线性扫描（平均 ~8 条
/// 全量解码）」，冷 T1 采样里 decode/varint/ValueRef 合计约占 20% 读耗时。
/// 索引把整块 key 拍平成有序数组：二分直接落到目标 entry，只解码命中那一条。
///
/// 额外内存 ≈ (key 字节 + 8B)/entry，计入 [`CachedBlock`] 的 `bytes` 账。
#[derive(Debug)]
pub struct BlockIndex {
    /// 所有 entry 的 key 顺序拼接（升序，允许同 key 多版本连续重复）。
    keys: Vec<u8>,
    /// 每个 key 在 `keys` 里的结束偏移。
    key_ends: Vec<u32>,
    /// 每个 entry 在 entries 区里的起始偏移。
    entry_starts: Vec<u32>,
}

impl BlockIndex {
    /// 从已校验/已归一化的块字节构建索引；逐条全量解码（含 ValueRef 语义校验），
    /// 因此块内任何结构损坏都会在构建时暴露（调用方失败则该块退回无索引路径）。
    pub fn build(raw: &[u8]) -> Result<Self, DecodeError> {
        let blk = Block::parse_assuming_valid(raw)?;
        let data = blk.data();
        let base = blk.has_seqno.then_some(blk.base_seqno);
        let mut keys = Vec::with_capacity(data.len() / 2);
        let mut key_ends = Vec::new();
        let mut entry_starts = Vec::new();
        let mut key = Vec::with_capacity(64);
        let mut off = 0usize;
        while off < data.len() {
            entry_starts.push(u32::try_from(off).map_err(|_| DecodeError::LengthMismatch {
                declared: off as u64,
                actual: u32::MAX as u64,
            })?);
            let (_seqno, _r, _inl, next) = decode_entry_impl(data, off, &mut key, base)?;
            keys.extend_from_slice(&key);
            key_ends.push(u32::try_from(keys.len()).map_err(|_| DecodeError::LengthMismatch {
                declared: keys.len() as u64,
                actual: u32::MAX as u64,
            })?);
            off = next;
        }
        Ok(BlockIndex {
            keys,
            key_ends,
            entry_starts,
        })
    }

    #[inline]
    fn len(&self) -> usize {
        self.key_ends.len()
    }

    #[inline]
    fn key(&self, i: usize) -> &[u8] {
        let start = if i == 0 {
            0
        } else {
            self.key_ends[i - 1] as usize
        };
        &self.keys[start..self.key_ends[i] as usize]
    }

    /// 第一个 `key >= target` 的下标（升序表上的 lower_bound）。
    #[inline]
    fn lower_bound(&self, target: &[u8]) -> usize {
        let (mut lo, mut hi) = (0usize, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key(mid) < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// 索引自身占用字节（计入 block cache 容量账）。
    pub fn bytes(&self) -> usize {
        self.keys.len() + self.key_ends.len() * 4 + self.entry_starts.len() * 4
    }
}

impl Block<'_> {
    /// 二分 restart 表，返回线性扫描的起点偏移（最后一个 restart_key <= target 的 entry）。
    fn locate(&self, target: &[u8]) -> Result<usize, DecodeError> {
        let base = self.has_seqno.then_some(self.base_seqno);
        with_key_scratch(|scratch| {
            locate_in_table(self.data(), self.restart_table(), target, scratch, base)
        })
    }
}

/// 在**裸 payload**（entries + restart 表）上做 restart 二分。
///
/// 与 [`Block::locate`] 算法完全一致，但不需要 trailer：零拷贝游标手里只有 payload。
/// `table` 是 restart 表的裸字节（每元素 4B 小端），`scratch` 是 key 重建缓冲，由调用方复用。
pub(crate) fn locate_in_table(
    data: &[u8],
    table: &[u8],
    target: &[u8],
    scratch: &mut Vec<u8>,
    base_seqno: Option<u64>,
) -> Result<usize, DecodeError> {
    let n = table.len() / 4;
    if n == 0 {
        return Ok(0);
    }
    let mut lo = 0usize;
    let mut hi = n;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let off = get_u32(table, mid * 4)? as usize;
        // restart 点的 entry 必然 `shared=0`，原位解码等价于整条重建。
        decode_entry_impl(data, off, scratch, base_seqno)?;
        if scratch.as_slice() <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let start_idx = lo.saturating_sub(1);
    Ok(get_u32(table, start_idx * 4)? as usize)
}

/// block 顺序迭代器。
///
/// `key` 是**唯一**的重建缓冲：每条 entry 原位更新它（`truncate(shared)` + 追加 delta），
/// 因此整块扫描的分配次数是 O(1)（首条扩容一次），而不是 O(entries)。
#[derive(Debug)]
pub struct BlockIter<'a> {
    data: &'a [u8],
    off: usize,
    key: Vec<u8>,
    /// `seek` 已解好的首条 entry（key 已在 `key` 里），等第一次 `next_entry` 吐出。
    pending: Option<(u64, ValueRef, Option<&'a [u8]>)>,
    /// v2 块基准 seqno；v1 为 `None`。
    base: Option<u64>,
    done: bool,
}

impl<'a> BlockIter<'a> {
    /// 取下一条 entry。
    ///
    /// # 为什么不是 `Iterator`
    /// 前缀压缩要求迭代器持有"当前 key"（拥有所有权的 `Vec`），而返回的
    /// `BlockEntry` 要借用它。`Iterator::Item` 不允许借用 `&mut self`，
    /// 因此这里用显式方法，让返回值的生命周期绑定到 `&mut self`（零拷贝、
    /// 无 unsafe）。需要 `Iterator` 语义时用 [`Self::collect_keys`] 或自己
    /// 写 `while let` 循环。
    pub fn next_entry(&mut self) -> Result<Option<BlockEntry<'_>>, DecodeError> {
        if let Some((seqno, value_ref, inline)) = self.pending.take() {
            return Ok(Some(BlockEntry {
                key: &self.key,
                value_ref,
                inline,
                seqno,
            }));
        }
        if self.done || self.off >= self.data.len() {
            self.done = true;
            return Ok(None);
        }
        let (seqno, r, inl, next) =
            decode_entry_impl(self.data, self.off, &mut self.key, self.base)?;
        self.off = next;
        Ok(Some(BlockEntry {
            key: &self.key,
            value_ref: r,
            inline: inl,
            seqno,
        }))
    }

    /// 收集剩余全部 key（测试与 `verify` 用，非热路径）。
    pub fn collect_keys(mut self) -> Result<Vec<Vec<u8>>, DecodeError> {
        let mut out = Vec::new();
        while let Some(e) = self.next_entry()? {
            out.push(e.key.to_vec());
        }
        Ok(out)
    }
}

/// 给**非 restart 型** payload（bloom / meta）套上统一的 14B trailer（DD-057）。
///
/// 01 篇 §6.3 的 trailer 里 `block_type` 枚举包含 `2=bloom 3=meta`，但 §6.5/§6.6
/// 给的布局没有 trailer —— 结果是 bloom / meta **完全没有 CRC**：
/// bloom 位翻转会变成**假阴性**（存在的 key 被判"一定不存在"→ 静默漏数据），
/// meta 损坏会让区间/计数错误进而误导 compaction。故统一补上 trailer，
/// 保证 SST **每个字节都被某个 CRC 覆盖**。这两个块不压缩（`compression=0`），
/// `n_restarts` 记为 0（它们没有 restart 表）。
pub fn wrap_raw_block(payload: Vec<u8>, block_type: u8) -> Vec<u8> {
    debug_assert!(
        block_type == BLOCK_TYPE_BLOOM || block_type == BLOCK_TYPE_META,
        "wrap_raw_block 只用于 bloom/meta"
    );
    let mut out = payload;
    let uncompressed_len = out.len() as u32;
    out.extend_from_slice(&0u32.to_le_bytes()); // n_restarts = 0
    out.push(block_type);
    out.push(COMPRESSION_NONE);
    out.extend_from_slice(&uncompressed_len.to_le_bytes());
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// `wrap_raw_block` 的逆操作：校验 CRC / 类型 / 压缩方式，返回裸 payload。
///
/// 校验失败必须**当成损坏上报**，不能"尽力解析"：bloom 的位翻转如果被当成
/// 合法数据，就会产生假阴性。
pub fn strip_raw_block(raw: &[u8], expect_type: u8) -> Result<&[u8], DecodeError> {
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
    let trailer = raw.len() - BLOCK_TRAILER_SIZE;
    let block_type = get_u8(raw, trailer + 4)?;
    if block_type != expect_type {
        return Err(DecodeError::BadTag(block_type));
    }
    let compression = get_u8(raw, trailer + 5)?;
    if compression != COMPRESSION_NONE {
        return Err(DecodeError::BadTag(compression));
    }
    let payload = &raw[..trailer];
    let declared = get_u32(raw, trailer + 6)? as usize;
    if declared != payload.len() {
        return Err(DecodeError::Truncated {
            need: declared,
            have: payload.len(),
        });
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(i: usize) -> (Vec<u8>, ValueRef) {
        let key = format!("key{i:06}").into_bytes();
        let r = ValueRef::vlog(1, (i as u64) * 4096, 4096);
        (key, r)
    }

    fn build_block(n: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut b = BlockBuilder::new();
        let mut keys = Vec::new();
        for i in 0..n {
            let (k, r) = kv(i);
            b.add(&k, &r, None);
            keys.push(k);
        }
        (b.finish(), keys)
    }

    #[test]
    fn builder_and_iter_roundtrip() {
        let (raw, keys) = build_block(100);
        let blk = Block::parse(&raw).unwrap();
        assert_eq!(blk.block_type(), BLOCK_TYPE_DATA);
        assert!(!blk.is_empty());
        let got = blk.iter().collect_keys().unwrap();
        assert_eq!(got, keys);
    }

    #[test]
    fn restart_interval_is_16() {
        let (raw, _) = build_block(100);
        let blk = Block::parse(&raw).unwrap();
        // 100 条 → restart 在第 0,16,32,...,96 条 → 7 个
        assert_eq!(blk.restart_count(), 7);
    }

    #[test]
    fn block_index_matches_linear_lookup() {
        let (raw, keys) = build_block(200);
        let blk = Block::parse(&raw).unwrap();
        let idx = BlockIndex::build(&raw).unwrap();
        assert!(idx.bytes() > 0);
        assert_eq!(idx.lower_bound(b"key000000"), 0);
        for (i, k) in keys.iter().enumerate() {
            let linear = blk.get_value(k).unwrap().expect("线性查找应命中");
            let indexed = blk.get_value_indexed(k, &idx).unwrap().expect("索引查找应命中");
            assert_eq!(indexed.0, linear.0);
            assert_eq!(indexed.1, linear.1);
            assert_eq!(indexed.2, linear.2);
            assert_eq!(idx.lower_bound(k), i);
        }
        for probe in [
            &b"a"[..],
            &b"key0000000"[..],
            &b"key0000005"[..],
            &b"key000199x"[..],
            &b"zzz"[..],
        ] {
            let linear = blk.get_value(probe).unwrap().is_none();
            let indexed = blk.get_value_indexed(probe, &idx).unwrap().is_none();
            assert!(linear && indexed, "不存在的 key 两侧都应未命中: {probe:?}");
        }
    }

    #[test]
    fn block_index_multiversion_visible_seq() {
        // 同 key 三个版本（seqno 降序），带版本的块走 BlockIndex::get_value_at_indexed
        let mut b = BlockBuilder::new_with_seqno();
        b.add_with_seqno(b"k1", &ValueRef::vlog(0, 0, 8), None, 30);
        b.add_with_seqno(b"k1", &ValueRef::vlog(0, 8, 8), None, 20);
        b.add_with_seqno(b"k1", &ValueRef::vlog(0, 16, 8), None, 10);
        b.add_with_seqno(b"k2", &ValueRef::vlog(0, 24, 8), None, 5);
        let raw = b.finish();
        let blk = Block::parse(&raw).unwrap();
        let idx = BlockIndex::build(&raw).unwrap();
        for (read_seq, want_seq, want_off) in [(30, 30, 0), (25, 20, 8), (10, 10, 16)] {
            let linear = blk.get_value_at(b"k1", read_seq).unwrap().unwrap();
            let indexed = blk.get_value_at_indexed(b"k1", read_seq, &idx).unwrap().unwrap();
            assert_eq!(indexed.0, want_seq);
            assert_eq!(indexed.0, linear.0);
            assert_eq!(indexed.1, linear.1);
            assert_eq!(indexed.1.offset(), want_off);
        }
        assert!(blk.get_value_at_indexed(b"k1", 5, &idx).unwrap().is_none());
        assert!(blk.get_value_at(b"k1", 5).unwrap().is_none());
        assert!(blk.get_value_at_indexed(b"k2", 4, &idx).unwrap().is_none());
        assert!(blk.get_value_at_indexed(b"k3", 99, &idx).unwrap().is_none());
    }

    #[test]
    fn prefix_compression_actually_compresses() {
        // 100 条 "key000000".."key000099"：除 restart 点外 shared 应为 8（前缀 "key0000"）。
        let mut b = BlockBuilder::new();
        let mut first_key_len = 0usize;
        for i in 0..20 {
            let (k, r) = kv(i);
            if i == 0 {
                first_key_len = k.len();
            }
            b.add(&k, &r, None);
        }
        let raw = b.finish();
        let blk = Block::parse(&raw).unwrap();
        // 第 1 条（非 restart）的 shared 字段应为 8（"key00000" 是 "key000000"/"key000001" 的公共前缀）。
        let second_entry_off = 4 + first_key_len + VALUE_REF_SIZE;
        let shared = get_u16(blk.data(), second_entry_off).unwrap();
        assert_eq!(shared, 8, "应复用 8 字节公共前缀");
    }

    #[test]
    fn seek_hits_exact_and_next() {
        let (raw, keys) = build_block(100);
        let blk = Block::parse(&raw).unwrap();
        for i in [0usize, 1, 15, 16, 17, 50, 99] {
            let mut it = blk.seek(&keys[i]).unwrap();
            let e = it.next_entry().unwrap().unwrap();
            assert_eq!(e.key, &keys[i][..], "seek 到第 {i} 条");
        }
        // 中间值：key000050 与 key000051 之间
        let probe = b"key0000505".to_vec();
        let mut it = blk.seek(&probe).unwrap();
        let e = it.next_entry().unwrap().unwrap();
        assert_eq!(e.key, &keys[51][..]);
        // 小于最小值 → 第一条
        let mut it = blk.seek(b"a").unwrap();
        let e = it.next_entry().unwrap().unwrap();
        assert_eq!(e.key, &keys[0][..]);
        // 大于最大值 → 无
        assert!(blk.seek(b"zzz").unwrap().next_entry().unwrap().is_none());
    }

    #[test]
    fn get_returns_none_for_missing() {
        let (raw, keys) = build_block(50);
        let blk = Block::parse(&raw).unwrap();
        assert!(blk.get(&keys[7]).unwrap().is_some());
        assert!(blk.get(b"key999999").unwrap().is_none());
        assert!(blk.get(b"key0000005").unwrap().is_none());
    }

    #[test]
    fn inline_value_roundtrip() {
        let mut b = BlockBuilder::new();
        let r = ValueRef::inline(5);
        b.add(b"a", &r, Some(b"hello"));
        let r2 = ValueRef::vlog(2, 8, 4096);
        b.add(b"b", &r2, None);
        let raw = b.finish();
        let blk = Block::parse(&raw).unwrap();
        let e = blk.get(b"a").unwrap().unwrap();
        assert_eq!(e.inline.as_deref(), Some(&b"hello"[..]));
        assert_eq!(e.value_ref, r);
        let e = blk.get(b"b").unwrap().unwrap();
        assert_eq!(e.inline, None);
        assert_eq!(e.value_ref, r2);
    }

    #[test]
    fn crc_corruption_detected() {
        let (mut raw, _) = build_block(10);
        let mid = raw.len() / 2;
        raw[mid] ^= 0xFF;
        assert!(matches!(
            Block::parse(&raw),
            Err(DecodeError::BadCrc { .. })
        ));
    }

    #[test]
    fn truncated_block_rejected() {
        let (raw, _) = build_block(10);
        for n in 0..BLOCK_TRAILER_SIZE {
            assert!(Block::parse(&raw[..n]).is_err());
        }
    }

    #[test]
    fn empty_block_is_valid() {
        let raw = BlockBuilder::new().finish();
        let blk = Block::parse(&raw).unwrap();
        assert!(blk.is_empty());
        assert_eq!(blk.restart_count(), 0);
        assert!(blk.iter().next_entry().unwrap().is_none());
        assert!(blk.seek(b"x").unwrap().next_entry().unwrap().is_none());
    }

    #[test]
    fn large_single_entry() {
        let mut b = BlockBuilder::new();
        let key = vec![b'k'; 1000];
        let r = ValueRef::vlog(1, 0, 1 << 20);
        b.add(&key, &r, None);
        let raw = b.finish();
        let blk = Block::parse(&raw).unwrap();
        assert_eq!(blk.get(&key).unwrap().unwrap().value_ref, r);
    }

    #[test]
    fn v2_block_roundtrips_seqno_and_restarts() {
        // 40 条（跨 restart 点），seqno 与 key 顺序无关，且 delta 需要 1~2 字节。
        let mut b = BlockBuilder::new_with_seqno();
        let mut keys = Vec::new();
        for i in 0..40usize {
            let (k, r) = kv(i);
            let seqno = 1000 + ((i as u64 * 37) % 300);
            b.add_with_seqno(&k, &r, None, seqno);
            keys.push((k, seqno));
        }
        let raw = b.finish();
        let blk = Block::parse(&raw).unwrap();
        assert!(blk.has_seqno());
        assert_eq!(blk.base_seqno(), keys[0].1);
        let mut it = blk.iter();
        for (k, seqno) in &keys {
            let e = it.next_entry().unwrap().unwrap();
            assert_eq!(e.key, &k[..]);
            assert_eq!(e.seqno, *seqno);
        }
        assert!(it.next_entry().unwrap().is_none());
        // seek 与点查同样能拿到 seqno
        let (k, seqno) = &keys[17];
        let mut it = blk.seek(k).unwrap();
        let e = it.next_entry().unwrap().unwrap();
        assert_eq!(e.key, &k[..]);
        assert_eq!(e.seqno, *seqno);
        let (got, r, _) = blk.get_value(k).unwrap().unwrap();
        assert_eq!(got, *seqno);
        assert_eq!(r, blk.get(k).unwrap().unwrap().value_ref);
    }

    #[test]
    fn v2_block_entry_has_one_varint_delta_byte_in_small_range() {
        // 同一块内 seqno 跨度 < 128 ⇒ 每条 delta 恰好 1 字节，总开销 = 9 + n。
        let mut v1 = BlockBuilder::new();
        let mut b = BlockBuilder::new_with_seqno();
        for i in 0..20usize {
            let (k, r) = kv(i);
            v1.add(&k, &r, None);
            b.add_with_seqno(&k, &r, None, 500 + i as u64);
        }
        assert_eq!(b.entries_len(), v1.entries_len() + 20 + BLOCK_HEADER_SIZE);
        let _ = b.finish();
    }

    #[test]
    fn estimated_add_size_matches_actual() {
        let mut b = BlockBuilder::new();
        let (k1, r1) = kv(1);
        let (k2, r2) = kv(2);
        b.add(&k1, &r1, None);
        let before = b.entries_len();
        let est = b.estimated_add_size(&k2, 0);
        b.add(&k2, &r2, None);
        assert_eq!(b.entries_len() - before, est);
    }

    #[test]
    #[should_panic(expected = "严格递增")]
    fn out_of_order_key_panics() {
        let mut b = BlockBuilder::new();
        let r = ValueRef::vlog(1, 0, 1);
        b.add(b"b", &r, None);
        b.add(b"a", &r, None);
    }

    #[test]
    #[should_panic(expected = "严格递增")]
    fn duplicate_key_panics() {
        let mut b = BlockBuilder::new();
        let r = ValueRef::vlog(1, 0, 1);
        b.add(b"a", &r, None);
        b.add(b"a", &r, None);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_block_roundtrip() {
        let mut b = BlockBuilder::new();
        // 可压缩数据：重复前缀
        for i in 0..200usize {
            let key = format!("key{i:06}").into_bytes();
            b.add(&key, &ValueRef::vlog(1, i as u64 * 100, 100), None);
        }
        let raw = b.finish_with(COMPRESSION_ZSTD, 3).unwrap();
        let blk = Block::parse(&raw).unwrap();
        assert_eq!(blk.compression(), COMPRESSION_ZSTD);
        let keys = blk.iter().collect_keys().unwrap();
        assert_eq!(keys.len(), 200);
        assert_eq!(keys[0], b"key000000".to_vec());
        assert_eq!(keys[199], b"key000199".to_vec());
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_actually_shrinks_compressible_data() {
        let mut plain = BlockBuilder::new();
        let mut comp = BlockBuilder::new();
        for i in 0..300usize {
            let key = format!("prefix{:08}", i).into_bytes();
            let r = ValueRef::inline(64);
            let v = [7u8; 64]; // 高度可压缩
            plain.add(&key, &r, Some(&v));
            comp.add(&key, &r, Some(&v));
        }
        let plain_bytes = plain.finish();
        let comp_bytes = comp.finish_with(COMPRESSION_ZSTD, 3).unwrap();
        assert!(
            comp_bytes.len() < plain_bytes.len() / 2,
            "zstd 应显著缩小可压缩块：{} vs {}",
            comp_bytes.len(),
            plain_bytes.len()
        );
        // 内容仍然一致
        let a = Block::parse(&plain_bytes).unwrap();
        let b = Block::parse(&comp_bytes).unwrap();
        assert_eq!(
            a.iter().collect_keys().unwrap(),
            b.iter().collect_keys().unwrap()
        );
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_corrupt_payload_is_detected() {
        let mut b = BlockBuilder::new();
        for i in 0..50usize {
            b.add(
                format!("k{i:04}").as_bytes(),
                &ValueRef::vlog(1, i as u64, 10),
                None,
            );
        }
        let mut raw = b.finish_with(COMPRESSION_ZSTD, 3).unwrap();
        // 破坏压缩后的 payload 中段（CRC 也会变，但先命中 CRC 或解压失败都算检出）
        let mid = raw.len() / 2;
        raw[mid] ^= 0xFF;
        assert!(Block::parse(&raw).is_err(), "损坏的压缩块必须报错");
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn uncompressed_len_is_recorded() {
        let mut b = BlockBuilder::new();
        b.add(b"a", &ValueRef::inline(3), Some(b"xyz"));
        let raw = b.finish_with(COMPRESSION_ZSTD, 1).unwrap();
        // trailer 的 uncompressed_len 字段（倒数第 8..4 字节）应等于原始 payload 长度
        let n = raw.len();
        let recorded = u32::from_le_bytes([raw[n - 8], raw[n - 7], raw[n - 6], raw[n - 5]]);
        assert!(recorded > 0);
        // 解压后能正确读回
        let blk = Block::parse(&raw).unwrap();
        assert_eq!(
            blk.get(b"a").unwrap().unwrap().inline.as_deref(),
            Some(&b"xyz"[..])
        );
    }

    #[test]
    #[should_panic(expected = "inline 字节数与 ValueRef.len 不一致")]
    fn inline_len_mismatch_panics() {
        let mut b = BlockBuilder::new();
        b.add(b"a", &ValueRef::inline(3), Some(b"hello"));
    }

    #[test]
    fn unknown_compression_returns_err_instead_of_panic() {
        // 上层传错 tag 时不能 panic（flush/compaction 线程里 panic 会带走整个 DB）。
        let mut b = BlockBuilder::new();
        b.add(b"k", &ValueRef::inline(1), Some(b"v"));
        assert_eq!(
            b.finish_with(9, 0).unwrap_err(),
            BlockEncodeError::UnknownCompression(9)
        );
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn zstd_without_feature_returns_err() {
        // 未开 `zstd` 特性：封块要报"没有编码器"，解压要报"没有解码器"，
        // 两者都是可诊断的错误而不是 panic。
        let mut b = BlockBuilder::new();
        b.add(b"k", &ValueRef::inline(1), Some(b"v"));
        assert_eq!(
            b.finish_with(COMPRESSION_ZSTD, 3).unwrap_err(),
            BlockEncodeError::CompressionUnavailable(COMPRESSION_ZSTD)
        );
        assert_eq!(
            decompress_block(b"whatever", 8).unwrap_err(),
            DecodeError::CompressionUnavailable {
                compression: COMPRESSION_ZSTD
            }
        );
    }
}
