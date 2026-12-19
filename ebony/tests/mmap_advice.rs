//! S3：`Options::mmap_advice` 三种取值的**正确性**测试。
//!
//! 预读建议只该影响内核何时把页读进来，不该影响读到的内容。本测试对
//! `WillNeed` / `Random` / `None` 各跑一遍"写入 → flush → 关闭 → 带建议重开 →
//! 点查 + 扫描"，确保三条路径拿到同一份数据；其中 4KB 值落 vLog（走 vLog 映射），
//! 小值留在 SST（走 SST 映射），两条映射路径都被覆盖。

use ebony::options::MapAdvice;
use ebony::{Options, DB};

mod common;
use common::TempDir;

fn roundtrip(advice: MapAdvice) {
    let dir = TempDir::new(&format!("mmap-{}", advice.as_str()));
    let small: Vec<Vec<u8>> = (0..64u32)
        .map(|i| format!("v{i:03}").into_bytes())
        .collect();
    let big = vec![b'B'; 4096];

    {
        let mut o = Options::new(dir.path());
        o.sync_writes = false;
        o.vlog_enabled = true;
        o.inline_max_bytes = 256; // 小值内联进 SST，4KB 值落 vLog
        o.mmap_advice = advice;
        let db = DB::open(o).expect("open");

        for (i, v) in small.iter().enumerate() {
            db.put(format!("k{i:03}").as_bytes(), v).unwrap();
        }
        db.put(b"k-big", &big).unwrap();
        db.flush().unwrap();
        db.close().unwrap();
    }

    // 重开：此时 SST / vLog 都会在首次访问时建立映射并施加建议。
    let mut o = Options::new(dir.path());
    o.vlog_enabled = true;
    o.inline_max_bytes = 256;
    o.mmap_advice = advice;
    let db = DB::open(o).expect("reopen");

    // 点查：小值走 SST 映射，大值走 vLog 映射。
    for (i, v) in small.iter().enumerate() {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&v[..]),
            "{} 点查不一致",
            advice.as_str()
        );
    }
    assert_eq!(db.get(b"k-big").unwrap().as_deref(), Some(&big[..]));

    // 扫描：顺带覆盖同一块被二次访问（S3 的"二访才进缓存"路径）。
    let mut n = 0;
    for (k, v) in db.scan().unwrap() {
        assert!(!k.is_empty() && !v.is_empty());
        n += 1;
    }
    assert_eq!(n, small.len() + 1, "{} 扫描条目数不对", advice.as_str());
}

#[test]
fn willneed_reads_correctly() {
    roundtrip(MapAdvice::WillNeed);
}

#[test]
fn random_reads_correctly() {
    roundtrip(MapAdvice::Random);
}

#[test]
fn none_reads_correctly() {
    roundtrip(MapAdvice::None);
}
