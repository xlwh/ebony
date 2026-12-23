//! 平台加速原语（**唯一允许出现 `unsafe` 的 L0 模块**）。
//!
//! 为什么单独一个模块：`types` 层有 `#![forbid(unsafe_code)]`（格式层不得出现 unsafe），
//! 但 CRC32C 用硬件指令能比 slicing-by-8 快数倍，而读/写路径的 CRC 占了可观比例
//! （实测：内联 4KB 值的点查里 **71%** 的时间在算 16KB 块的 CRC）。
//!
//! 于是把"用硬件指令"这件事收拢到本模块：`types::coding` 只调用
//! [`crc32c_extend_hw`]，拿不到（架构不支持或 CPU 没这个扩展）就返回 `None`，
//! 由调用方回退到纯安全的 slicing-by-8。**格式层的 `forbid(unsafe_code)` 原样保留**。
//!
//! # 两条硬件路径
//!
//! | 架构 | 指令 | 16KB 实测 |
//! |---|---|---|
//! | x86_64 | SSE4.2 `crc32` | 2.43µs（Xeon E5-2682 v4） |
//! | aarch64 | ARMv8 `crc32cd` | 1.49µs（Apple Silicon） |
//! | 回退 | slicing-by-8（纯安全） | 6.79µs（Apple Silicon） |
//!
//! **aarch64 这条是后补的**（DD-086）：早期只实现了 x86_64，Apple Silicon 上一直
//! 走 4.5× 慢的回退路径 —— 而 macOS 是主要开发环境，等于长期在慢路径上做基准。
//!
//! 本模块与 `types` 同属 L0（不依赖任何上层），见 12 篇 §1.1 与
//! `tests/api_contract.rs::module_dependency_direction_matches_design`。

use std::sync::OnceLock;

/// 256 字节定长移位的 GF(2) 线性变换表（4 张 256 项表，按字节查表）：
/// `shift_256(crc(A))` 把 `crc(A)` 向后平移 256 字节，满足
/// `crc(A ++ B) = shift_{|B|}(crc(A)) ^ crc(B)`。
///
/// CRC32C 的 SSE4.2 `crc32` 指令是 3 周期延迟的串行依赖链（约 0.375 周期/字节，
/// 4KB 值单条约 300~400ns，占 4KB 点查读延迟的大头）。把数据切成 256 字节的等长块、
/// 4 块并行跑独立 `crc32` 链（吞吐可到 1 指令/周期），再用查表合并，
/// 可把 4KB 的校验降到约 1/3；字节与结果与逐字节路径完全一致。
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
static CRC_SHIFT_TABLES: OnceLock<[[u32; 256]; 4]> = OnceLock::new();

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn crc_shift_tables() -> &'static [[u32; 256]; 4] {
    CRC_SHIFT_TABLES.get_or_init(build_crc_shift_tables)
}

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn build_crc_shift_tables() -> [[u32; 256]; 4] {
    // 反射多项式 0x82F63B78；对每个基向量做 256 字节（2048 bit）零输入移位。
    // 注意：这里算的是**纯线性**平移 T^2048（不带最终异或的仿射常数项），
    // 这样 `shift_256(x) ^ crc(B)` 才等于 `crc(A ++ B)`（x = crc(A)）。
    let mut basis = [0u32; 32];
    for (i, b) in basis.iter_mut().enumerate() {
        let mut raw = 1u32 << i;
        for _ in 0..(256 * 8) {
            if raw & 1 != 0 {
                raw = (raw >> 1) ^ 0x82F6_3B78;
            } else {
                raw >>= 1;
            }
        }
        *b = raw;
    }
    let mut tables = [[0u32; 256]; 4];
    for (byte_pos, table) in tables.iter_mut().enumerate() {
        for (val, slot) in table.iter_mut().enumerate() {
            let mut x = 0u32;
            for bit in 0..8 {
                if val >> bit & 1 != 0 {
                    x ^= basis[byte_pos * 8 + bit];
                }
            }
            *slot = x;
        }
    }
    tables
}

#[inline]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn shift_256_with(tables: &[[u32; 256]; 4], v: u32) -> u32 {
    tables[0][(v & 0xff) as usize]
        ^ tables[1][((v >> 8) & 0xff) as usize]
        ^ tables[2][((v >> 16) & 0xff) as usize]
        ^ tables[3][(v >> 24) as usize]
}

/// 用**硬件指令**计算 CRC32C；当前架构没有可用指令时返回 `None`。
///
/// 语义与 `types::coding::crc32c_extend` 完全一致（含"在已有 CRC 上追加"）：
/// `crc32c_extend_hw(crc32c(a), b) == Some(crc32c(a ++ b))`。
///
/// 支持：x86_64（SSE4.2）、aarch64（ARMv8 CRC）。其他架构返回 `None`，
/// 调用方回退到纯安全的 slicing-by-8。
#[cfg(target_arch = "x86_64")]
pub fn crc32c_extend_hw(prev: u32, data: &[u8]) -> Option<u32> {
    if !std::is_x86_feature_detected!("sse4.2") {
        return None;
    }
    // SAFETY: 上一行已用 `is_x86_feature_detected!` 在运行时确认 CPU 支持 sse4.2，
    // 因此调用被 `#[target_feature(enable = "sse4.2")]` 标注的函数是安全的。
    // 该函数本身只做整数运算与内存读，不读写任何共享状态。
    Some(unsafe { crc32c_extend_sse42_unchecked(prev, data) })
}

/// SSE4.2 实现：调用方**必须**已确认 CPU 支持 sse4.2。
///
/// # Safety
///
/// 调用者必须保证当前 CPU 支持 `sse4.2`（否则执行 `crc32` 指令会触发 `SIGILL`）。
/// 只应通过 [`crc32c_extend_sse42`] 调用。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_extend_sse42_unchecked(prev: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};

    if data.len() >= 1024 {
        let tables = crc_shift_tables();
        const CHUNK: usize = 256;
        const WORDS: usize = CHUNK / 8;
        let groups = data.len() / (CHUNK * 4);
        let mut acc = prev;
        let mut g = 0usize;
        while g < groups {
            let base = g * CHUNK * 4;
            let mut st = [u64::from(u32::MAX); 4];
            let mut w = 0usize;
            while w < WORDS {
                let o = base + w * 8;
                let mut lane = 0usize;
                while lane < 4 {
                    let p = o + lane * CHUNK;
                    let arr: [u8; 8] = data[p..p + 8].try_into().unwrap();
                    // SAFETY: 纯整数运算，无额外内存访问；sse4.2 已由调用方保证。
                    st[lane] = _mm_crc32_u64(st[lane], u64::from_le_bytes(arr));
                    lane += 1;
                }
                w += 1;
            }
            for lane in 0..4 {
                acc = shift_256_with(tables, acc) ^ !(st[lane] as u32);
            }
            g += 1;
        }
        let consumed = groups * CHUNK * 4;
        if consumed == data.len() {
            return acc;
        }
        let mut crc = u64::from(!acc);
        let mut it = data[consumed..].chunks_exact(8);
        for c in &mut it {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(c);
            // SAFETY: 纯整数运算，无内存访问；sse4.2 已由调用方保证。
            crc = _mm_crc32_u64(crc, u64::from_le_bytes(buf));
        }
        for &b in it.remainder() {
            // SAFETY: 同上。
            crc = u64::from(_mm_crc32_u8(crc as u32, b));
        }
        return !(crc as u32);
    }

    let mut crc = u64::from(!prev);
    let mut it = data.chunks_exact(8);
    for c in &mut it {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(c);
        // SAFETY: 纯整数运算，无内存访问；sse4.2 已由调用方保证。
        crc = _mm_crc32_u64(crc, u64::from_le_bytes(buf));
    }
    for &b in it.remainder() {
        // SAFETY: 同上。
        crc = u64::from(_mm_crc32_u8(crc as u32, b));
    }
    !(crc as u32)
}

/// aarch64（ARMv8 CRC 扩展）：用 `crc32cd` 计算 CRC32C；CPU 不支持时返回 `None`。
///
/// 为什么需要这条：Apple Silicon 是主要开发环境，而早期只实现了 x86_64 的 SSE4.2，
/// 导致 macOS 上一直走 slicing-by-8（实测 6.79µs/16KB vs 硬件 1.49µs，**4.5×**）。
#[cfg(target_arch = "aarch64")]
pub fn crc32c_extend_hw(prev: u32, data: &[u8]) -> Option<u32> {
    if !std::arch::is_aarch64_feature_detected!("crc") {
        return None;
    }
    // SAFETY: 上一行已用 `is_aarch64_feature_detected!` 在运行时确认 CPU 支持 crc 扩展，
    // 因此调用被 `#[target_feature(enable = "crc")]` 标注的函数是安全的。
    // 该函数只做整数运算与内存读，不读写任何共享状态。
    Some(unsafe { crc32c_extend_arm_crc_unchecked(prev, data) })
}

/// ARMv8 CRC 实现：调用方**必须**已确认 CPU 支持 `crc` 扩展。
///
/// # Safety
///
/// 调用者必须保证当前 CPU 支持 `crc` 扩展（否则执行 `crc32cd` 会触发 `SIGILL`）。
/// 只应通过 [`crc32c_extend_hw`] 调用。
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32c_extend_arm_crc_unchecked(prev: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};

    let mut crc = !prev;
    let mut it = data.chunks_exact(8);
    for c in &mut it {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(c);
        // SAFETY: 纯整数运算，无内存访问；crc 扩展已由调用方保证。
        crc = __crc32cd(crc, u64::from_le_bytes(buf));
    }
    for &b in it.remainder() {
        // SAFETY: 同上。
        crc = __crc32cb(crc, b);
    }
    !crc
}

/// 其他架构：没有硬件 CRC，返回 `None` 让调用方走纯安全实现。
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn crc32c_extend_hw(_prev: u32, _data: &[u8]) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_tables_combine_matches_portable() {
        let tables = crc_shift_tables();
        let a = vec![0x11u8; 256];
        let b = vec![0x22u8; 256];
        let ca = crate::types::coding::crc32c(&a);
        let cb = crate::types::coding::crc32c(&b);
        let mut ab = a.clone();
        ab.extend_from_slice(&b);
        let cab = crate::types::coding::crc32c(&ab);
        assert_eq!(shift_256_with(tables, ca) ^ cb, cab, "256B 移位合并与逐字节不一致");

        // 非零 prev 的增量语义也必须一致
        let c_with_prev = crate::types::coding::crc32c_extend(0x1234_5678, &ab);
        let ca2 = crate::types::coding::crc32c_extend(0x1234_5678, &a);
        assert_eq!(shift_256_with(tables, ca2) ^ cb, c_with_prev);
    }

    /// 硬件实现必须与**独立的逐位参考实现**逐字节一致（含 ≥1024 字节的 4 路并行路径）。
    #[test]
    fn hw_matches_bitwise_reference() {
        fn crc32c_bitwise(prev: u32, data: &[u8]) -> u32 {
            let mut crc = !prev;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    if crc & 1 != 0 {
                        crc = (crc >> 1) ^ 0x82F6_3B78;
                    } else {
                        crc >>= 1;
                    }
                }
            }
            !crc
        }
        let mut data = Vec::new();
        for i in 0..9000u32 {
            data.push((i % 251) as u8);
        }
        for len in [
            0usize, 1, 7, 8, 9, 1023, 1024, 1025, 1279, 1280, 2047, 2048, 2049, 4096, 4100,
            8192, 8199,
        ] {
            let slice = &data[..len];
            for prev in [0u32, 0xDEAD_BEEF] {
                let expected = crc32c_bitwise(prev, slice);
                if let Some(hw) = crc32c_extend_hw(prev, slice) {
                    assert_eq!(hw, expected, "长度 {len}、prev={prev:#x} 的硬件 CRC 不一致");
                }
            }
        }
    }

    /// 硬件实现必须与纯安全实现**逐字节一致**（否则同一份数据会算出两个 CRC）。
    #[test]
    fn hw_matches_portable() {
        let mut data = Vec::new();
        for i in 0..2000u32 {
            data.push((i % 251) as u8);
        }
        // 覆盖各种长度与各种 prev（增量语义）
        for len in [0usize, 1, 7, 8, 9, 15, 16, 31, 100, 1000, 1999] {
            let slice = &data[..len];
            let portable = crate::types::coding::crc32c(slice);
            if let Some(hw) = crc32c_extend_hw(0, slice) {
                assert_eq!(hw, portable, "长度 {len} 的硬件 CRC 与纯安全实现不一致");
            }
            // 增量：crc32c(a) 再追加 b
            if len >= 8 {
                let (a, b) = slice.split_at(5);
                let seed = crate::types::coding::crc32c(a);
                if let Some(hw) = crc32c_extend_hw(seed, b) {
                    assert_eq!(hw, portable, "长度 {len} 的增量硬件 CRC 不一致");
                }
            }
        }
    }
}
