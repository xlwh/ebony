//! 11 篇 §11「**P9 无假阴性在 1e6 key 规模上验证**」。
//!
//! P9 的定义（11 篇 §6 表）：`contains(key)==true` 对**每个真实存在的 key** 都成立，
//! 判定方式是「全库扫描比对」。假阴性是 bloom 最致命的失效模式 —— 它会让读路径
//! 直接跳过这个 SST，于是**已写入的数据读不到**（静默丢数据）。
//!
//! 小规模（几百 key）的假阴性概率极低，跑不出来；必须在 1e6 规模上验证才有意义。
//! 本用例同时给出假阳性率的实测值，确认过滤器没有退化成"全 true"。

use ebony::io::{IoBackend, SyncIo};
use ebony::lsm::sst::{SstReader, SstWriteOptions, SstWriter};
use ebony::types::ValueRef;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const N: u32 = 1_000_000;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-bloom-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 真实存在的 key（确定性，便于重放比对）。
fn key_of(i: u32) -> Vec<u8> {
    format!("key{i:09}").into_bytes()
}

/// 确定不存在的 key：加 `z` 前缀，与真实 key 空间不相交。
fn absent_key_of(i: u32) -> Vec<u8> {
    format!("zzz{i:09}").into_bytes()
}

#[test]
fn p9_no_false_negative_at_1e6_keys() {
    let d = TempDir::new("p9");
    let io: Box<dyn IoBackend> = Box::new(SyncIo::new());
    let sst_id = 1u64;
    let value_len = 24usize;
    let value = vec![0x5Au8; value_len];

    // ---- 1) 写 1e6 条 ----
    let mut w = SstWriter::create(
        &*io,
        d.dir(),
        sst_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            compression: 0,
            compression_level: 0,
        },
    )
    .unwrap();
    for i in 0..N {
        let k = key_of(i);
        w.add(
            &k,
            ValueRef::inline(value_len as u32),
            Some(&value),
            i as u64 + 1,
        )
        .unwrap();
    }
    let info = w.finish().unwrap();
    let path = d.dir().join(format!("{sst_id:08}.sst"));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), info.file_size);

    let r = SstReader::open(&*io, &path).expect("打开 SST");
    assert!(
        r.bloom_verified(),
        "bloom 块必须通过 crc 校验（否则本用例校验的是一个已损坏的过滤器）"
    );
    assert_eq!(r.entry_count(), N as u64, "条目数应为 1e6");

    // ---- 2) P9 主判定：每个真实 key 都必须 may_contain == true ----
    let mut false_negatives: Vec<u32> = Vec::new();
    for i in 0..N {
        if !r.may_contain(&key_of(i)) {
            false_negatives.push(i);
            if false_negatives.len() >= 10 {
                break;
            }
        }
    }
    assert!(
        false_negatives.is_empty(),
        "P9 失败：{} 个真实存在的 key 被 bloom 判为不存在（假阴性 ⇒ 静默丢数据），样例 {:?}",
        false_negatives.len(),
        false_negatives
    );

    // ---- 3) 假阳性率实测：确认过滤器没退化成"全 true" ----
    // 10 bits/key 的理论假阳性率约 1%；给足余量取 5%，超了就说明过滤器有问题。
    let probes = 200_000u32;
    let mut false_positives = 0u32;
    for i in 0..probes {
        if r.may_contain(&absent_key_of(i)) {
            false_positives += 1;
        }
    }
    let fpr = false_positives as f64 / probes as f64;
    assert!(
        fpr < 0.05,
        "假阳性率 {:.2}% 过高（10 bits/key 应在 1% 量级）—— 过滤器可能退化成全 true",
        fpr * 100.0
    );

    // ---- 4) bloom 不能挡住真实读：抽样走完整 get 路径 ----
    for i in (0..N).step_by(9_973) {
        let k = key_of(i);
        let got = r.get(&k).expect("get 不应报错");
        let v = got.unwrap_or_else(|| panic!("key {i} 应能读到（bloom 假阴性？）"));
        assert_eq!(
            v.inline.as_deref(),
            Some(&value[..]),
            "key {i} 的值内容/长度不对"
        );
    }

    // ---- 5) 不存在的 key 走 get 必须返回 None（允许假阳性，但不许返回错值）----
    for i in 0..2000u32 {
        let got = r.get(&absent_key_of(i)).expect("get 不应报错");
        assert!(got.is_none(), "不存在的 key {i} 不应读出值");
    }
}
