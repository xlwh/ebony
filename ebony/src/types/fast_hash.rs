//! 内部缓存键用的小型快速哈希器（BlockCache / vLog 段表用）。
//!
//! `std::collections::HashMap` 默认的 SipHash-1-3 面向抗哈希 DoS，对 4~16 字节
//! 整型键偏慢；多线程点查里 `BlockKey` / `sst_id` / `seg_id` 的哈希实测占 2%~5%
//! CPU（见 2026-12-23 读命中优化性能采样）。这里换成截断 FxHash（旋转异或 + 乘），
//! 只用于**进程内缓存键**（不对外暴露、不进持久格式、键集合不受外部输入控制），
//! 不需要抗碰撞，但保持确定性。

use std::hash::{BuildHasherDefault, Hasher};

/// 截断 FxHash：`(h.rotate_left(5) ^ v) * 常数`。
#[derive(Debug, Default)]
pub(crate) struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add(&mut self, v: u64) {
        self.hash = (self.hash.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(c);
            self.add(u64::from_le_bytes(buf));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
}

pub(crate) type FastBuildHasher = BuildHasherDefault<FastHasher>;

/// 便捷别名：内部整型键缓存表统一用它。
pub(crate) type FastHashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
