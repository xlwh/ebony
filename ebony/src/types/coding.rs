//! 基础编码原语：小端整数、varint、CRC32C。
//!
//! 纪律（01 篇 §1）：
//! - 所有持久化整数一律**小端**；
//! - 读函数只接受 `&[u8]` + 偏移，越界返回 [`DecodeError::Truncated`]，永不 panic；
//! - 写函数由调用方保证缓冲区长度（写侧长度都是自己算出来的，越界即 bug），故用断言。
//!
//! CRC32C 在此自实现（表驱动，Castagnoli 多项式 0x82F63B78 的反射形式），
//! 目的是让格式层零外部依赖。P4 性能阶段可替换为硬件指令实现，接口不变。

use std::fmt;

/// varint64 的最长字节数。
pub const MAX_VARINT64_LEN: usize = 10;

/// 解码失败原因。所有 `get_*` 只产生这些错误，不做任何猜测性修复。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// 缓冲区不够：需要 `need` 字节，实际只有 `have`。
    Truncated { need: usize, have: usize },
    /// varint 超过 64 位表示范围。
    VarintOverflow,
    /// 枚举 tag 非法（如 `RefKind`、manifest edit tag）。
    BadTag(u8),
    /// 保留位非 0（DD-001：保留位必须为 0，用于检测错位）。
    BadPadding { byte: u8 },
    /// 校验和不匹配。
    BadCrc { expect: u32, actual: u32 },
    /// 解析完成后仍有多余字节（说明长度字段与内容不一致，或错位）。
    TrailingBytes { extra: usize },
    /// 两处声明的长度互相矛盾（如 WAL entry 的 `vlen` 与 `ValueRef.len`）。
    LengthMismatch { declared: u64, actual: u64 },
    /// 解压失败（压缩块损坏，或解压后长度与 `uncompressed_len` 不符）。
    DecompressFailed { expected_len: u64 },
    /// 读到压缩块，但本二进制没有编入该压缩方式的解码器（未启用 `zstd` 特性）。
    ///
    /// 与 `DecompressFailed` 分开：这不是数据损坏，是构建裁剪导致的"不认识"，
    /// 换一个带解码器的二进制就能读。
    CompressionUnavailable { compression: u8 },
    /// 值区是段内引用（内容感知编码），单条 entry 的解码器无法独立解出值。
    ///
    /// 必须由 `VlogReader` 先跟随引用再解码；出现在这里说明调用方跳过了读路径。
    RefNeedsReader,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Truncated { need, have } => {
                write!(f, "缓冲区不足：需要 {need} 字节，实际 {have}")
            }
            DecodeError::VarintOverflow => write!(f, "varint 超出 u64 范围"),
            DecodeError::BadTag(tag) => write!(f, "非法 tag: {tag}"),
            DecodeError::BadPadding { byte } => write!(f, "保留位非 0: {byte:#04x}"),
            DecodeError::BadCrc { expect, actual } => {
                write!(f, "CRC32C 不匹配：期望 {expect:#010x}，实际 {actual:#010x}")
            }
            DecodeError::TrailingBytes { extra } => {
                write!(f, "解析完成后多出 {extra} 字节")
            }
            DecodeError::LengthMismatch { declared, actual } => {
                write!(f, "长度不一致：声明 {declared}，实际 {actual}")
            }
            DecodeError::DecompressFailed { expected_len } => {
                write!(f, "解压失败（期望 {expected_len} 字节）")
            }
            DecodeError::CompressionUnavailable { compression } => {
                write!(
                    f,
                    "压缩方式 {compression} 未编入本二进制（未启用 `zstd` 特性）"
                )
            }
            DecodeError::RefNeedsReader => {
                write!(f, "值区是段内引用，必须由 VlogReader 解引用后再解码")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

// ---------------------------------------------------------------------------
// 切片读取
// ---------------------------------------------------------------------------

/// 取 `buf[off..off+n]`，越界报错（含偏移加法溢出）。
#[inline]
pub fn take(buf: &[u8], off: usize, n: usize) -> Result<&[u8], DecodeError> {
    let end = match off.checked_add(n) {
        Some(end) => end,
        None => {
            return Err(DecodeError::Truncated {
                need: usize::MAX,
                have: buf.len(),
            })
        }
    };
    if end > buf.len() {
        return Err(DecodeError::Truncated {
            need: end,
            have: buf.len(),
        });
    }
    Ok(&buf[off..end])
}

#[inline]
pub fn get_u8(buf: &[u8], off: usize) -> Result<u8, DecodeError> {
    Ok(take(buf, off, 1)?[0])
}

#[inline]
pub fn get_u16(buf: &[u8], off: usize) -> Result<u16, DecodeError> {
    let s = take(buf, off, 2)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
pub fn get_u32(buf: &[u8], off: usize) -> Result<u32, DecodeError> {
    let s = take(buf, off, 4)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// 读 6 字节小端整数（u48），用于 `ValueRef.offset`。
#[inline]
pub fn get_u48(buf: &[u8], off: usize) -> Result<u64, DecodeError> {
    let s = take(buf, off, 6)?;
    let mut wide = [0u8; 8];
    wide[..6].copy_from_slice(s);
    Ok(u64::from_le_bytes(wide))
}

#[inline]
pub fn get_u64(buf: &[u8], off: usize) -> Result<u64, DecodeError> {
    let s = take(buf, off, 8)?;
    let mut wide = [0u8; 8];
    wide.copy_from_slice(s);
    Ok(u64::from_le_bytes(wide))
}

// ---------------------------------------------------------------------------
// 切片写入（调用方保证长度）
// ---------------------------------------------------------------------------

#[inline]
pub fn put_u8(buf: &mut [u8], off: usize, v: u8) {
    assert!(buf.len() > off, "put_u8 越界");
    buf[off] = v;
}

#[inline]
pub fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    assert!(buf.len() >= off + 2, "put_u16 越界");
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    assert!(buf.len() >= off + 4, "put_u32 越界");
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// 写 6 字节小端整数（u48）。调用方须保证 `v < 1 << 48`。
#[inline]
pub fn put_u48(buf: &mut [u8], off: usize, v: u64) {
    assert!(buf.len() >= off + 6, "put_u48 越界");
    assert!(v < (1u64 << 48), "put_u48 值超出 48 位: {v}");
    buf[off..off + 6].copy_from_slice(&v.to_le_bytes()[..6]);
}

#[inline]
pub fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    assert!(buf.len() >= off + 8, "put_u64 越界");
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------
// varint（LEB128，无符号 64 位）
// ---------------------------------------------------------------------------

/// `v` 的 varint 编码字节数。
#[inline]
pub fn varint64_len(v: u64) -> usize {
    let mut n = 1;
    let mut v = v >> 7;
    while v != 0 {
        n += 1;
        v >>= 7;
    }
    n
}

/// 追加 varint 到 `out`。
pub fn put_varint64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// 从 `buf[*off]` 读 varint，成功后推进 `*off`。
///
/// 越界与溢出都返回错误，且**不推进** `off` 之外的状态（失败时 `off` 可能已前进，
/// 调用方应把失败视为整块解码失败，不要复用 `off`）。
pub fn get_varint64(buf: &[u8], off: &mut usize) -> Result<u64, DecodeError> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let b = get_u8(buf, *off)?;
        *off += 1;
        if shift > 63 {
            return Err(DecodeError::VarintOverflow);
        }
        let bits = u64::from(b & 0x7F);
        if shift == 63 && bits > 1 {
            return Err(DecodeError::VarintOverflow);
        }
        result |= bits << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

// ---------------------------------------------------------------------------
// CRC32C（Castagnoli）
// ---------------------------------------------------------------------------

const fn make_crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// slicing-by-8 的 8 张表：`T[0]` 就是单字节表，`T[k]` 是 `T[k-1]` 再"走一个字节"。
const fn make_crc32c_tables8() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = make_crc32c_table();
    let mut k = 1usize;
    while k < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

static CRC32C_T8: [[u32; 256]; 8] = make_crc32c_tables8();

/// 计算 `data` 的 CRC32C。
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_extend(0, data)
}

/// 在已有 CRC 上追加数据：`crc32c_extend(crc32c(a), b) == crc32c(a ++ b)`。
///
/// # 为什么是 slicing-by-8
///
/// 逐字节查表是 **1 字节/迭代**：一次 16KB 的块校验实测 **29.15µs**（`cargo run
/// --release --example crc_bench`），而点查每次都要校验整个 data block —— 这就是
/// 命中点查 73µs（对照 RocksDB 6.95µs）的主因。
///
/// slicing-by-8 一次吃 8 字节（8 张 256 项表），纯**安全 Rust**、约 8×。
/// 更强的 SSE4.2 `crc32` 指令还能再快 2~3×，但那需要 `unsafe`，而本模块有
/// `#![forbid(unsafe_code)]`（格式层不得出现 unsafe）——**刻意不用**，见 DD-075。
pub fn crc32c_extend(prev: u32, data: &[u8]) -> u32 {
    // 先试硬件（x86_64 SSE4.2 / aarch64 ARMv8 CRC）：在 `simd` 模块里，
    // 本层不出现 unsafe（DD-077）。
    if let Some(v) = crate::simd::crc32c_extend_hw(prev, data) {
        return v;
    }
    let mut crc = !prev;
    let mut it = data.chunks_exact(8);
    for c in &mut it {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = CRC32C_T8[7][(lo & 0xFF) as usize]
            ^ CRC32C_T8[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32C_T8[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32C_T8[4][((lo >> 24) & 0xFF) as usize]
            ^ CRC32C_T8[3][(hi & 0xFF) as usize]
            ^ CRC32C_T8[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32C_T8[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32C_T8[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in it.remainder() {
        crc = CRC32C_T8[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_standard_vectors() {
        // RFC 3720 / iSCSI 标准测试向量。
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b"a"), 0xC1D0_4330);
        assert_eq!(
            crc32c(b"abcd"),
            crc32c_extend(crc32c_extend(crc32c(b"a"), b"bc"), b"d")
        );
    }

    #[test]
    fn crc32c_extend_is_incremental() {
        let all = b"the quick brown fox jumps over the lazy dog";
        for split in 0..=all.len() {
            let (a, b) = all.split_at(split);
            assert_eq!(crc32c_extend(crc32c(a), b), crc32c(all), "split={split}");
        }
    }

    #[test]
    fn varint_roundtrip_boundaries() {
        let cases = [
            0u64,
            1,
            127,
            128,
            300,
            16383,
            16384,
            (1 << 21) - 1,
            (1 << 28) - 1,
            u32::MAX as u64,
            (1 << 35) - 1,
            (1 << 42) - 1,
            (1 << 49) - 1,
            (1 << 56) - 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        for v in cases {
            let mut buf = Vec::new();
            put_varint64(&mut buf, v);
            assert_eq!(buf.len(), varint64_len(v), "len mismatch for {v}");
            let mut off = 0;
            assert_eq!(get_varint64(&buf, &mut off).unwrap(), v);
            assert_eq!(off, buf.len());
        }
    }

    #[test]
    fn varint_overflow_rejected() {
        // 11 字节连续 0x80 结尾，超出 64 位。
        let bad = [
            0xFFu8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
        ];
        let mut off = 0;
        assert_eq!(
            get_varint64(&bad, &mut off),
            Err(DecodeError::VarintOverflow)
        );
    }

    #[test]
    fn varint_truncated_rejected() {
        let bad = [0x80u8, 0x80];
        let mut off = 0;
        assert!(matches!(
            get_varint64(&bad, &mut off),
            Err(DecodeError::Truncated { .. })
        ));
    }

    #[test]
    fn take_rejects_overflow_offset() {
        let buf = [0u8; 4];
        assert!(matches!(
            take(&buf, usize::MAX, 2),
            Err(DecodeError::Truncated { .. })
        ));
    }

    #[test]
    fn integers_roundtrip() {
        let mut buf = [0u8; 8];
        put_u16(&mut buf, 0, 0x1234);
        assert_eq!(get_u16(&buf, 0).unwrap(), 0x1234);
        put_u32(&mut buf, 0, 0xDEAD_BEEF);
        assert_eq!(get_u32(&buf, 0).unwrap(), 0xDEAD_BEEF);
        put_u64(&mut buf, 0, 0x0123_4567_89AB_CDEF);
        assert_eq!(get_u64(&buf, 0).unwrap(), 0x0123_4567_89AB_CDEF);
        put_u48(&mut buf, 0, 0x0000_FFFF_FFFF_FFFF);
        assert_eq!(get_u48(&buf, 0).unwrap(), 0x0000_FFFF_FFFF_FFFF);
    }

    #[test]
    #[should_panic(expected = "put_u48 值超出 48 位")]
    fn put_u48_rejects_oversize() {
        let mut buf = [0u8; 8];
        put_u48(&mut buf, 0, 1u64 << 48);
    }
}
