//! Bloom filter（01 篇 §6.5）。
//!
//! ```text
//! [bit_slice: ceil(nbits/8) 字节]
//! [bits_per_key: u8]
//! [k: u8]              探测个数
//! [seed: u32]          参与哈希的 seed（v1 固定 0x9747B28C）
//! [n_keys_marker: u32] 追加的元素个数（诊断与假阳率统计用）
//! ```
//!
//! 哈希：`h1 = crc32c_extend(seed, key)`，`h2 = splitmix64(h1)`，
//! 第 i 个探测位 `(h1 + i×h2) % nbits`（double hashing）。
//!
//! # 为什么 builder 先收集 `h1`
//!
//! 位数组大小 = `bits_per_key × n_keys`，而 SST writer 是"边写 block 边喂 key"，
//! 写入时并不知道最终条数。若像某些实现那样按需扩容位数组，早期 key 的位是按旧
//! `nbits` 算的，查询端用最终 `nbits` 就会漏判（假阴性，不可接受）。
//! 因此 builder 只收集 `h1`（4B/条），`finish()` 时一次性按最终 `nbits` 置位。
//! 60 万条 entry 约 2.4MB 临时内存，可接受。
//!
//! # tombstone 也加入 bloom
//!
//! v1 决策（01 篇 §6.5）：tombstone 也加入。查询一个已删除的 key 必须进 block 才能
//! 确认"不存在"，bloom 若排除 tombstone 会让这类查询穿透到更深的层。
//! 对应可配项 `bloom_include_deletes`（09 篇）。

use crate::types::coding::{crc32c_extend, get_u32, get_u8, DecodeError};

/// v1 固定 seed。
pub const BLOOM_SEED: u32 = 0x9747_B28C;

/// 尾部元数据长度：`bits_per_key(1) + k(1) + seed(4) + n_keys(4)`。
pub const BLOOM_TRAILER_SIZE: usize = 10;

/// 探测个数上限（防止退化）。
pub const MAX_PROBES: u8 = 30;

/// 位数组最小字节数（空 filter 也保留 8 字节，避免除零）。
const MIN_BITS_BYTES: usize = 8;

/// 由 `bits_per_key` 推出最优探测个数：`round(bpk × ln2)`。
#[inline]
pub fn probes_for(bits_per_key: u8) -> u8 {
    let k = (u32::from(bits_per_key) * 69 + 50) / 100;
    k.clamp(1, u32::from(MAX_PROBES)) as u8
}

/// splitmix64 终混函数（用于派生 h2）。
#[inline]
fn splitmix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 计算 key 的 h1。
#[inline]
fn hash1(key: &[u8], seed: u32) -> u32 {
    crc32c_extend(seed, key)
}

/// bloom 构造器。
#[derive(Debug)]
pub struct BloomBuilder {
    bits_per_key: u8,
    k: u8,
    seed: u32,
    hashes: Vec<u32>,
}

impl BloomBuilder {
    pub fn new(bits_per_key: u8) -> Self {
        assert!(bits_per_key > 0, "bits_per_key 必须 > 0");
        BloomBuilder {
            bits_per_key,
            k: probes_for(bits_per_key),
            seed: BLOOM_SEED,
            hashes: Vec::new(),
        }
    }

    /// 使用自定义 seed（仅测试与兼容旧文件用）。
    pub fn with_seed(bits_per_key: u8, seed: u32) -> Self {
        let mut b = Self::new(bits_per_key);
        b.seed = seed;
        b
    }

    /// 加入一个 key（必须是 **user key**，不含内部 key 的 tag）。
    pub fn add(&mut self, key: &[u8]) {
        self.hashes.push(hash1(key, self.seed));
    }

    pub fn n_keys(&self) -> usize {
        self.hashes.len()
    }

    /// 预估最终字节数（用于 SST writer 的空间规划）。
    pub fn estimated_len(&self) -> usize {
        let nbits = self.bits_per_key as usize * self.hashes.len();
        nbits.div_ceil(8).max(MIN_BITS_BYTES) + BLOOM_TRAILER_SIZE
    }

    /// 生成 bloom 块。
    pub fn finish(self) -> Vec<u8> {
        let want_bytes = (self.bits_per_key as usize * self.hashes.len())
            .div_ceil(8)
            .max(MIN_BITS_BYTES);
        let mut bits = vec![0u8; want_bytes];
        // 关键：nbits 用"字节对齐后"的真实位宽，查询端才能算出同样的模数。
        let nbits = (bits.len() * 8) as u64;
        for h1 in &self.hashes {
            let h1 = u64::from(*h1);
            let h2 = splitmix64(h1);
            for i in 0..u64::from(self.k) {
                let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % nbits) as usize;
                bits[bit / 8] |= 1 << (bit % 8);
            }
        }
        let mut out = bits;
        out.push(self.bits_per_key);
        out.push(self.k);
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&(self.hashes.len() as u32).to_le_bytes());
        out
    }
}

/// 解析后的 bloom 视图（借用原始字节）。
#[derive(Debug, Clone, Copy)]
pub struct BloomFilter<'a> {
    bits: &'a [u8],
    nbits: u64,
    k: u8,
    seed: u32,
    n_keys: u32,
    bits_per_key: u8,
}

impl<'a> BloomFilter<'a> {
    /// 解析 bloom 块。
    pub fn parse(raw: &'a [u8]) -> Result<Self, DecodeError> {
        if raw.len() < BLOOM_TRAILER_SIZE {
            return Err(DecodeError::Truncated {
                need: BLOOM_TRAILER_SIZE,
                have: raw.len(),
            });
        }
        let n = raw.len();
        let n_keys = get_u32(raw, n - 4)?;
        let seed = get_u32(raw, n - 8)?;
        let k = get_u8(raw, n - 9)?;
        let bits_per_key = get_u8(raw, n - 10)?;
        if k == 0 || k > MAX_PROBES {
            return Err(DecodeError::BadTag(k));
        }
        let bits = &raw[..n - BLOOM_TRAILER_SIZE];
        if bits.is_empty() {
            return Err(DecodeError::Truncated { need: 1, have: 0 });
        }
        Ok(BloomFilter {
            bits,
            nbits: (bits.len() * 8) as u64,
            k,
            seed,
            n_keys,
            bits_per_key,
        })
    }

    /// 是否**可能**存在。返回 `false` 时一定不存在（无假阴性）。
    #[inline]
    pub fn may_contain(&self, key: &[u8]) -> bool {
        let h1 = u64::from(hash1(key, self.seed));
        let h2 = splitmix64(h1);
        for i in 0..u64::from(self.k) {
            let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % self.nbits) as usize;
            if self.bits[bit / 8] & (1 << (bit % 8)) == 0 {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn n_keys(&self) -> u32 {
        self.n_keys
    }

    #[inline]
    pub fn bits_per_key(&self) -> u8 {
        self.bits_per_key
    }

    #[inline]
    pub fn probes(&self) -> u8 {
        self.k
    }

    /// 位数组字节数（诊断用）。
    #[inline]
    pub fn bit_bytes(&self) -> usize {
        self.bits.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed | 1)
        }
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    #[test]
    fn probes_formula() {
        assert_eq!(probes_for(1), 1);
        assert_eq!(probes_for(10), 7); // round(6.9)
        assert_eq!(probes_for(8), 6); // round(5.52)
        assert_eq!(probes_for(16), 11); // round(11.04)
        assert_eq!(probes_for(255), MAX_PROBES);
    }

    #[test]
    fn no_false_negatives() {
        let mut b = BloomBuilder::new(10);
        let keys: Vec<Vec<u8>> = (0..5000)
            .map(|i| format!("key{i:08}").into_bytes())
            .collect();
        for k in &keys {
            b.add(k);
        }
        let raw = b.finish();
        let f = BloomFilter::parse(&raw).unwrap();
        for k in &keys {
            assert!(f.may_contain(k), "假阴性: {:?}", String::from_utf8_lossy(k));
        }
        assert_eq!(f.n_keys(), 5000);
        assert_eq!(f.bits_per_key(), 10);
    }

    #[test]
    fn false_positive_rate_near_theory() {
        let mut b = BloomBuilder::new(10);
        let n = 20_000;
        for i in 0..n {
            b.add(format!("in{i:08}").as_bytes());
        }
        let raw = b.finish();
        let f = BloomFilter::parse(&raw).unwrap();
        // 理论 FPR ≈ (1-e^{-k*n/nbits})^k ≈ 1%；给 3× 余量。
        let mut fp = 0;
        let probes = 20_000;
        for i in 0..probes {
            if f.may_contain(format!("out{i:08}").as_bytes()) {
                fp += 1;
            }
        }
        let rate = fp as f64 / probes as f64;
        assert!(rate < 0.03, "假阳率过高: {rate:.4}");
    }

    #[test]
    fn empty_filter_is_valid_and_rejects() {
        let raw = BloomBuilder::new(10).finish();
        let f = BloomFilter::parse(&raw).unwrap();
        assert_eq!(f.n_keys(), 0);
        // 空 filter 所有位为 0，任何 key 都不命中。
        assert!(!f.may_contain(b"anything"));
    }

    #[test]
    fn estimated_len_matches_actual() {
        for n in [0usize, 1, 7, 100, 5000] {
            let mut b = BloomBuilder::new(10);
            for i in 0..n {
                b.add(format!("k{i}").as_bytes());
            }
            let est = b.estimated_len();
            let raw = b.finish();
            assert_eq!(est, raw.len(), "n={n}");
        }
    }

    #[test]
    fn deterministic_output() {
        let build = || {
            let mut b = BloomBuilder::new(12);
            for i in 0..100 {
                b.add(format!("k{i}").as_bytes());
            }
            b.finish()
        };
        assert_eq!(build(), build(), "同一输入必须产生逐字节相同的 filter");
    }

    #[test]
    fn truncated_and_bad_probe_rejected() {
        let mut b = BloomBuilder::new(10);
        b.add(b"x");
        let raw = b.finish();
        for n in 0..BLOOM_TRAILER_SIZE {
            assert!(BloomFilter::parse(&raw[..n]).is_err());
        }
        // k = 0 → 拒绝
        let mut bad = raw.clone();
        let n = bad.len();
        bad[n - 9] = 0;
        assert_eq!(
            BloomFilter::parse(&bad).unwrap_err(),
            DecodeError::BadTag(0)
        );
        // k > MAX_PROBES → 拒绝
        let mut bad = raw;
        let n = bad.len();
        bad[n - 9] = MAX_PROBES + 1;
        assert!(BloomFilter::parse(&bad).is_err());
    }

    #[test]
    fn custom_seed_changes_bits() {
        let mut a = BloomBuilder::with_seed(10, 1);
        let mut b = BloomBuilder::with_seed(10, 2);
        a.add(b"key");
        b.add(b"key");
        let ra = a.finish();
        let rb = b.finish();
        assert_ne!(
            &ra[..ra.len() - BLOOM_TRAILER_SIZE],
            &rb[..rb.len() - BLOOM_TRAILER_SIZE]
        );
        // 各自都能查到自己（seed 随块一起存盘）。
        assert!(BloomFilter::parse(&ra).unwrap().may_contain(b"key"));
        assert!(BloomFilter::parse(&rb).unwrap().may_contain(b"key"));
    }

    #[test]
    fn binary_keys_work() {
        let mut rng = Rng::new(0xABCD_1234);
        let mut b = BloomBuilder::new(10);
        let mut keys = Vec::new();
        for _ in 0..2000 {
            let len = (rng.next() % 64) as usize;
            let key: Vec<u8> = (0..len).map(|_| (rng.next() % 256) as u8).collect();
            keys.push(key.clone());
            b.add(&key);
        }
        let raw = b.finish();
        let f = BloomFilter::parse(&raw).unwrap();
        for k in &keys {
            assert!(f.may_contain(k));
        }
    }

    #[test]
    #[should_panic(expected = "bits_per_key 必须 > 0")]
    fn zero_bits_per_key_panics() {
        let _ = BloomBuilder::new(0);
    }
}
