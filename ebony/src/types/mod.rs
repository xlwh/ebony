//! Ebony 格式层：全部持久化结构的编解码。
//!
//! 本 crate 是**纯函数库**：无 IO、无状态、无全局变量、无 unsafe。
//! 上层（`ebony-io` / `ebony-lsm` / `ebony-vlog` / `ebony`）的所有落盘字节
//! 都必须经过这里的编解码器，保证"格式只有一处定义"。
//!
//! 权威文档：`docs/design/detailed/01-on-disk-format.md`。

#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod bloom;
pub mod coding;
pub(crate) mod fast_hash;
pub mod internal_key;
pub mod sst_block;
pub mod sst_index;
pub mod sst_meta;
pub mod value_ref;
pub mod version_edit;
pub mod vlog_entry;
pub mod wal_record;

/// 线程局部的 zstd 编解码器缓存与可压性探测（P0：降低解压/压缩的重复建上下文开销）。
///
/// - 解压：`zstd::bulk` 每次调用都会新建 `DCtx`（几十 KB 内存 + 参数初始化），
///   点查 4KB 值这笔开销与解压本身同量级；改为每线程常驻一个 `Decompressor`。
/// - 压缩：SST block 编码同样复用线程局部 `Compressor`。
/// - 探测：[`likely_incompressible`] 用 fast 档试压少量采样字节，明显不可压时
///   直接跳过完整压缩（随机/已压缩数据不再白付 CPU）。
#[cfg(feature = "zstd")]
pub(crate) mod zstd_cache {
    use std::cell::RefCell;
    use std::io::Cursor;

    thread_local! {
        static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
            const { RefCell::new(None) };
        static COMPRESSOR: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> =
            const { RefCell::new(None) };
        static PROBE: RefCell<Option<ProbeCache>> = const { RefCell::new(None) };
    }

    struct ProbeCache {
        c: zstd::bulk::Compressor<'static>,
        out: Vec<u8>,
        /// 判不可压后还要连续复用该结论的次数（采样周期，见 `likely_incompressible`）。
        skip_incompressible: u32,
    }

    fn with_decompressor<R>(
        f: impl FnOnce(&mut zstd::bulk::Decompressor<'static>) -> R,
    ) -> Option<R> {
        DECOMPRESSOR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = zstd::bulk::Decompressor::new().ok();
            }
            slot.as_mut().map(f)
        })
    }

    /// 解压并**追加**到 `out`（`out` 原有字节保留）。
    ///
    /// 解压直接写进 `Vec` 的 spare capacity（`Cursor<&mut Vec<u8>>` 作为
    /// `WriteBuf`），不做预先 `resize(.., 0)` 的整段清零；失败时把 `out`
    /// 截断回调用前长度。成功返回 `true`（且实际解压长度恰为 `logical_len`）。
    pub(crate) fn decompress_append(src: &[u8], logical_len: usize, out: &mut Vec<u8>) -> bool {
        let start = out.len();
        out.reserve(logical_len);
        let mut cur = Cursor::new(out);
        cur.set_position(start as u64);
        let ok = with_decompressor(|d| {
            d.decompress_to_buffer(src, &mut cur)
                .map(|n| n == logical_len)
                .unwrap_or(false)
        }) == Some(true);
        if !ok {
            cur.get_mut().truncate(start);
        }
        ok
    }

    /// 解压出恰好 `expected_len` 字节的 `Vec`（SST block 用）；失败返回 `None`。
    pub(crate) fn decompress_to_vec(src: &[u8], expected_len: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(expected_len);
        let ok = with_decompressor(|d| {
            d.decompress_to_buffer(src, &mut out)
                .map(|n| n == expected_len)
                .unwrap_or(false)
        }) == Some(true);
        if ok {
            Some(out)
        } else {
            None
        }
    }

    /// 用线程局部 `Compressor` 压出 `Vec`（按 `level` 缓存上下文）；失败返回 `None`。
    pub(crate) fn compress_to_vec(src: &[u8], level: i32) -> Option<Vec<u8>> {
        COMPRESSOR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().map_or(true, |(l, _)| *l != level) {
                *slot = zstd::bulk::Compressor::new(level)
                    .ok()
                    .map(|c| (level, c));
            }
            let (_, c) = slot.as_mut()?;
            let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(src.len()));
            match c.compress_to_buffer(src, &mut out) {
                Ok(n) if n > 0 => Some(out),
                _ => None,
            }
        })
    }

    /// 写路径 cheap probe：值是否**明显不可压**。
    ///
    /// 1. 取 256B 样本（大值取中部）数字节多样性：不同字节值 < 144 时视为
    ///    低熵/可压（直接返回 false，不花试压的开销；压缩类负载里这是绝大多数）；
    /// 2. 否则用 zstd fast 档（-5）对样本试压：压缩后长度 ≥ 采样的 95% 判不可压，
    ///    调用方跳过完整压缩、直接存原文；
    /// 3. 判不可压后连续 7 条复用该结论（每 8 条采样 1 条）：单条 4KB 不可压值的
    ///    完整压缩约 4µs，而 256B 试压本身也要 ~1.8µs，逐条试压会吃掉大半收益；
    ///    采样周期的代价是负载切换时最多 7 条数据存原文，空间影响可忽略。
    ///
    /// 宁可漏判可压数据（损失压缩率），也不误判压得动的数据。
    pub(crate) fn likely_incompressible(data: &[u8]) -> bool {
        const SAMPLE: usize = 256;
        const SKIP_AFTER_INCOMPRESSIBLE: u32 = 7;
        const MIN_DISTINCT: u32 = 144;
        if data.len() < SAMPLE {
            return false;
        }
        let n = data.len();
        let start = (n - SAMPLE) / 2;
        let sample = &data[start..start + SAMPLE];
        PROBE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if let Some(p) = slot.as_mut() {
                if p.skip_incompressible > 0 {
                    p.skip_incompressible -= 1;
                    return true;
                }
            }
            // 字节多样性预筛：低熵数据（文本、0x5A、重复片段）直接判可压。
            // 用 4×u64 位图代替 256B 布尔表，初始化/计数都不走分支。
            let mut bits = [0u64; 4];
            for &b in sample {
                bits[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            let distinct: u32 = bits.iter().map(|w| w.count_ones()).sum();
            if distinct < MIN_DISTINCT {
                if let Some(p) = slot.as_mut() {
                    p.skip_incompressible = 0;
                }
                return false;
            }
            if slot.is_none() {
                match zstd::bulk::Compressor::new(-5) {
                    Ok(c) => {
                        *slot = Some(ProbeCache {
                            c,
                            out: Vec::new(),
                            skip_incompressible: 0,
                        })
                    }
                    Err(_) => return false, // 探测不可用：保守地走完整压缩
                }
            }
            let p = slot.as_mut().expect("刚初始化");
            p.out.clear();
            // 输出缓冲必须预留 compress_bound 的容量：`Vec<u8>` 作为 WriteBuf
            // 只往 spare capacity 里写，容量不足会直接报错。
            let bound = zstd::zstd_safe::compress_bound(sample.len());
            if p.out.capacity() < bound {
                p.out.reserve(bound);
            }
            let incompressible = match p.c.compress_to_buffer(sample, &mut p.out) {
                Ok(k) if k > 0 => k * 100 >= sample.len() * 95,
                // 探测异常：保守走完整压缩
                _ => false,
            };
            p.skip_incompressible = if incompressible {
                SKIP_AFTER_INCOMPRESSIBLE
            } else {
                0
            };
            incompressible
        })
    }

    /// 单测用：清掉"连续 7 条复用不可压结论"的粘滞缓存，保证用例互相独立。
    #[cfg(test)]
    pub(crate) fn reset_probe_hint() {
        PROBE.with(|cell| {
            if let Some(p) = cell.borrow_mut().as_mut() {
                p.skip_incompressible = 0;
            }
        });
    }
}

pub use self::coding::{crc32c, crc32c_extend, varint64_len, DecodeError, MAX_VARINT64_LEN};
pub use self::internal_key::{
    compare as compare_internal_key, parse as parse_internal_key, ParsedInternalKey, ValueKind,
    INTERNAL_TAG_SIZE,
};
pub use self::value_ref::{RefKind, ValueRef, MAX_OFFSET, VALUE_REF_SIZE};

/// 落盘格式版本，写入每个文件头，用于 forward-compat 校验。
///
/// 版本递增规则见 01 篇 §1.3：只增不改语义；读取端遇到更高版本必须拒绝启动
/// （`Error::FormatVersionTooNew`），不得猜测。
pub const FORMAT_VERSION: u16 = 2;

/// v1 格式版本：SST entry 无逐条 seqno（DD-015），读侧按文件 `seqno_range.max`
/// 赋一个**文件级虚拟 seqno**。v2 引擎仍可读（DD-128）。
pub const FORMAT_VERSION_V1: u16 = 1;

#[cfg(all(test, feature = "zstd"))]
mod zstd_cache_tests {
    use super::zstd_cache;

    fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
        let mut s = seed | 1;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect()
    }

    /// cheap probe：随机数据判为不可压，重复/文本类数据判为可压。
    #[test]
    fn probe_separates_random_from_compressible() {
        let random = pseudo_random(7, 4096);
        assert!(zstd_cache::likely_incompressible(&random));
        let text: Vec<u8> = b"{\"event\":\"click\",\"user\":12345,\"page\":\"/home\"}\n"
            .iter()
            .cycle()
            .take(4096)
            .copied()
            .collect();
        // 判不可压后连续 7 条复用结论（采样周期）；清掉粘滞缓存后独立判定。
        assert!(zstd_cache::likely_incompressible(&text));
        zstd_cache::reset_probe_hint();
        assert!(!zstd_cache::likely_incompressible(&text));
        // dbcmp 的 mixed 口径：50B 随机重复两遍；中部 256B 样本也要判可压。
        let mut mixed = Vec::with_capacity(4096);
        let mut s = 301u64;
        while mixed.len() < 4096 {
            let mut raw = [0u8; 50];
            for b in raw.iter_mut() {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 5;
                *b = (s >> 24) as u8 % 127;
            }
            mixed.extend_from_slice(&raw);
            mixed.extend_from_slice(&raw);
        }
        mixed.truncate(4096);
        assert!(!zstd_cache::likely_incompressible(&mixed));
    }

    /// 解压追加保留原有前缀、不预清零；失败时回滚到调用前长度。
    #[test]
    fn decompress_append_preserves_prefix_and_rolls_back() {
        let value: Vec<u8> = (0..4096u32).map(|i| (i % 97) as u8).collect();
        let payload = zstd::bulk::compress(&value, 1).unwrap();
        let mut out = b"prefix".to_vec();
        assert!(zstd_cache::decompress_append(
            &payload,
            value.len(),
            &mut out
        ));
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(&out[6..], &value[..]);

        let before = out.clone();
        assert!(!zstd_cache::decompress_append(
            &payload,
            value.len() + 1,
            &mut out
        ));
        assert_eq!(out, before, "解压失败必须回滚，不污染调用方缓冲");
        assert!(!zstd_cache::decompress_append(&[0u8; 8], 16, &mut out));
        assert_eq!(out, before);
    }

    /// 压缩/解压辅助函数往返一致，长度不符判失败。
    #[test]
    fn compress_and_decompress_helpers_roundtrip() {
        let value: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let compressed = zstd_cache::compress_to_vec(&value, 1).expect("压缩应成功");
        assert!(compressed.len() < value.len());
        let out = zstd_cache::decompress_to_vec(&compressed, value.len()).expect("解压应成功");
        assert_eq!(out, value);
        assert!(zstd_cache::decompress_to_vec(&compressed, value.len() + 1).is_none());
    }
}
