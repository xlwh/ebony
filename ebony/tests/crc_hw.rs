//! 硬件 CRC 路径的**接线验证**（DD-086）。
//!
//! `simd.rs` 的单元测试只验证"硬件结果与纯安全结果一致"，但**不能**发现
//! "硬件路径根本没被调用"这类缺陷 —— DD-086 正是这种：`crc32c_extend_hw`
//! 在 aarch64 上直接返回 `None`，所有 CRC 悄悄走了 4.5× 慢的 slicing-by-8，
//! 而一致性测试依然全绿。
//!
//! 本文件守两件事：
//! 1. **CPU 支持时，硬件路径必须真的返回 `Some`**（没接线就失败）；
//! 2. 硬件结果与纯安全实现**逐字节一致**（接错线就失败）。

use ebony::types::coding;

/// 本平台是否具备硬件 CRC 能力（用于区分"没接线"与"本来就没有"）。
fn platform_has_hw_crc() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("sse4.2")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("crc")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// **核心**：CPU 支持硬件 CRC 时，路径必须真的被接线。
#[test]
fn hw_path_is_wired_up_when_cpu_supports_it() {
    let data = vec![0x5Au8; 4096];
    let got = ebony::simd::crc32c_extend_hw(0, &data);
    if platform_has_hw_crc() {
        assert!(
            got.is_some(),
            "本平台支持硬件 CRC，但 `crc32c_extend_hw` 返回 None —— \
             说明硬件路径没接线（DD-086 的原始缺陷），所有 CRC 都在走慢路径"
        );
    } else {
        assert!(
            got.is_none(),
            "本平台没有硬件 CRC 能力，`crc32c_extend_hw` 却返回了 Some"
        );
    }
}

/// 硬件与纯安全实现必须逐字节一致（长度、增量语义都要覆盖）。
#[test]
fn hw_matches_portable_across_lengths() {
    let mut data = Vec::with_capacity(5000);
    for i in 0..5000u32 {
        data.push((i.wrapping_mul(31) % 256) as u8);
    }

    let mut lens: Vec<usize> = (0..=80).collect();
    lens.extend([127, 128, 129, 255, 256, 257, 1000, 4096, 4999]);

    for len in lens {
        let slice = &data[..len];
        let portable = coding::crc32c(slice);
        if let Some(hw) = ebony::simd::crc32c_extend_hw(0, slice) {
            assert_eq!(hw, portable, "长度 {len}：硬件与纯安全 CRC 不一致");
        }

        // 增量语义：crc32c(a) 之后再追加 b，必须等于一次算 a++b
        if len >= 16 {
            let (a, b) = slice.split_at(len / 2);
            let seed = coding::crc32c(a);
            if let Some(hw) = ebony::simd::crc32c_extend_hw(seed, b) {
                assert_eq!(hw, portable, "长度 {len}：增量 CRC 不一致");
            }
        }
    }
}

/// `crc32c`（公开入口）必须与"先算前段、再增量算后段"一致 —— 这条把
/// `coding` 与 `simd` 的接线也一起守住。
#[test]
fn public_entry_matches_incremental() {
    let data: Vec<u8> = (0..3000u32).map(|i| (i % 97) as u8).collect();
    for split in [0usize, 1, 7, 8, 100, 1500, 2999, 3000] {
        let (a, b) = data.split_at(split);
        let whole = coding::crc32c(&data);
        let incremental = coding::crc32c_extend(coding::crc32c(a), b);
        assert_eq!(
            whole, incremental,
            "split={split}：一次性算与增量算结果不一致（硬件路径的增量语义有问题）"
        );
    }
}
