//! 逐条 TTL（M1b / DD-095）。
//!
//! 关键契约：
//! 1. `now >= expire_ms` ⇒ 视为不存在，`get` / `scan` 同一口径；
//! 2. 跨 flush / reopen 仍然不可见（过期判定是"读时算"，不是"写时删"）；
//! 3. compaction 真的回收（`sst_bytes` 下降），不是只过滤；
//! 4. 新库 manifest version = 2；版本更高的库报 `Error::FormatUnsupported`；
//! 5. vLog 值（kind 5）与内联值（kind 4）语义一致。
//!
//! 时钟一律注入假时钟：真实 sleep 等过期既慢又不可靠。

use ebony::{Clock, Error, Options, WriteBatch, DB};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod common;
use common::TempDir;

fn fake_clock(start: u64) -> (Clock, Arc<AtomicU64>) {
    let t = Arc::new(AtomicU64::new(start));
    let t2 = Arc::clone(&t);
    let clock = Clock(Arc::new(move || t2.load(Ordering::SeqCst)));
    (clock, t)
}

fn opts_with_clock(dir: &PathBuf, clock: Clock) -> Options {
    let mut o = Options::new(dir);
    o.clock = Some(clock);
    o
}

#[test]
fn ttl_visibility_is_shared_by_get_and_scan() {
    let d_td = TempDir::new("vis");
    let d = d_td.path().to_path_buf();
    let (clock, now) = fake_clock(1_000_000);
    let db = DB::open(opts_with_clock(&d, clock)).unwrap();

    db.put_with_ttl(b"k", b"v", Duration::from_secs(1)).unwrap();
    db.put(b"forever", b"v").unwrap();

    // 999ms：还活着。
    now.store(1_000_999, Ordering::SeqCst);
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(&b"v"[..]));

    // 1001ms：过期。边界语义是 `now >= expire_ms` ⇒ 不存在。
    now.store(1_001_001, Ordering::SeqCst);
    assert!(db.get(b"k").unwrap().is_none(), "过期项必须查不到");
    assert_eq!(
        db.get(b"forever").unwrap().as_deref(),
        Some(&b"v"[..]),
        "无 TTL 的键不受影响"
    );

    // scan 与 get 必须同口径，否则两条路径会漂移。
    let (rows, _) = db
        .scan_page_with(&db.scan_snapshot(), None, None, None, 100)
        .unwrap();
    let keys: Vec<&[u8]> = rows.iter().map(|(k, _)| k.as_slice()).collect();
    assert_eq!(
        keys,
        vec![&b"forever"[..]],
        "scan 必须过滤过期项，实际 {keys:?}"
    );
}

#[test]
fn ttl_batch_and_expire_at() {
    let d_td = TempDir::new("batch");
    let d = d_td.path().to_path_buf();
    let (clock, now) = fake_clock(2_000_000);
    let db = DB::open(opts_with_clock(&d, clock)).unwrap();

    let mut batch = WriteBatch::new();
    batch.put_with_ttl(b"a", b"1", Duration::from_millis(500));
    batch.put(b"b", b"2");
    db.write_batch(&batch).unwrap();

    // `expire_at` 用绝对时间：把 c 精确设置到 2_000_400。
    db.put(b"c", b"3").unwrap();
    db.expire_at(b"c", 2_000_400).unwrap();
    // 0 = 清除 TTL。
    db.put(b"e", b"5").unwrap();
    db.expire_at(b"e", 2_000_300).unwrap();
    db.expire_at(b"e", 0).unwrap();

    now.store(2_000_600, Ordering::SeqCst);
    assert!(db.get(b"a").unwrap().is_none(), "batch TTL 必须生效");
    assert_eq!(db.get(b"b").unwrap().as_deref(), Some(&b"2"[..]));
    assert!(db.get(b"c").unwrap().is_none(), "expire_at 必须生效");
    assert_eq!(
        db.get(b"e").unwrap().as_deref(),
        Some(&b"5"[..]),
        "expire_at(0) 必须清除 TTL"
    );
    // 不存在的键设置 TTL 是无操作，不产生墓碑。
    db.expire_at(b"nope", 1).unwrap();
    assert!(db.get(b"nope").unwrap().is_none());
}

#[test]
fn expired_entries_stay_invisible_across_flush_reopen() {
    let d_td = TempDir::new("persist");
    let d = d_td.path().to_path_buf();
    let (clock, now) = fake_clock(3_000_000);
    let o = opts_with_clock(&d, clock);
    {
        let db = DB::open(o.clone()).unwrap();
        db.put_with_ttl(b"gone", b"x", Duration::from_secs(1))
            .unwrap();
        db.put(b"stay", b"y").unwrap();
        db.flush().unwrap();
        now.store(3_002_000, Ordering::SeqCst);
        assert!(db.get(b"gone").unwrap().is_none());
    }
    // 落盘后重开：过期判定不依赖内存状态。
    let db = DB::open(o.clone()).unwrap();
    assert!(db.get(b"gone").unwrap().is_none(), "重开后过期项仍不可见");
    assert_eq!(db.get(b"stay").unwrap().as_deref(), Some(&b"y"[..]));

    // 过期项重新写入普通值即可复活（没有残留墓碑）。
    db.put(b"gone", b"revived").unwrap();
    assert_eq!(db.get(b"gone").unwrap().as_deref(), Some(&b"revived"[..]));
}

#[test]
fn compaction_reclaims_expired_entries() {
    let d_td = TempDir::new("compact");
    let d = d_td.path().to_path_buf();
    let (clock, now) = fake_clock(4_000_000);
    let o = opts_with_clock(&d, clock);
    let db = DB::open(o.clone()).unwrap();

    for i in 0..200u32 {
        db.put_with_ttl(
            format!("t{i:03}").as_bytes(),
            &[b't'; 200],
            Duration::from_secs(1),
        )
        .unwrap();
    }
    for i in 0..200u32 {
        db.put(format!("p{i:03}").as_bytes(), &[b'p'; 200]).unwrap();
    }
    db.flush().unwrap();

    now.store(4_002_000, Ordering::SeqCst);
    let before = db.stats().sst_bytes;
    let compacted = db.compact_range(b"", b"\xff").unwrap();
    assert!(compacted > 0, "应有文件参与 compaction");
    let after = db.stats().sst_bytes;
    assert!(
        after < before,
        "compaction 必须物理回收过期项：{before} -> {after}"
    );

    for i in 0..200u32 {
        let t = format!("t{i:03}");
        let p = format!("p{i:03}");
        assert!(db.get(t.as_bytes()).unwrap().is_none(), "{t} 应已回收");
        assert!(db.get(p.as_bytes()).unwrap().is_some(), "{p} 必须保留");
    }

    drop(db);
    let db = DB::open(o).unwrap();
    assert!(db.get(b"t000").unwrap().is_none());
    assert!(db.get(b"p000").unwrap().is_some());
}

#[test]
fn vlog_values_support_ttl() {
    let d_td = TempDir::new("vlog");
    let d = d_td.path().to_path_buf();
    let (clock, now) = fake_clock(5_000_000);
    let mut o = opts_with_clock(&d, clock);
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.vlog_enabled = true;
    o.inline_max_bytes = 8;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.vlog_segment_bytes = 256 * 1024;

    let db = DB::open(o.clone()).unwrap();
    db.put_with_ttl(b"big", &[b'x'; 4096], Duration::from_secs(1))
        .unwrap();
    db.put(b"keep", &[b'y'; 4096]).unwrap();
    assert_eq!(db.get(b"big").unwrap().unwrap().len(), 4096);
    db.flush().unwrap();

    now.store(5_002_000, Ordering::SeqCst);
    assert!(db.get(b"big").unwrap().is_none(), "vLog 上的 TTL 必须生效");
    assert_eq!(db.get(b"keep").unwrap().unwrap().len(), 4096);

    // vLog 值也必须能被 compaction 回收（kind 5 走 vLog 读取出 expire）。
    let before = db.stats().sst_bytes + db.stats().vlog_live_bytes;
    db.compact_range(b"", b"\xff").unwrap();
    let after = db.stats().sst_bytes + db.stats().vlog_live_bytes;
    assert!(after < before, "过期 vLog 值应被回收：{before} -> {after}");

    drop(db);
    let db = DB::open(o).unwrap();
    assert!(db.get(b"big").unwrap().is_none());
    assert_eq!(db.get(b"keep").unwrap().unwrap().len(), 4096);
}

#[test]
fn manifest_version_is_three_and_newer_is_unsupported() {
    let d_td = TempDir::new("manifest");
    let d = d_td.path().to_path_buf();
    {
        let db = DB::open(Options::new(&d)).unwrap();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }

    let cur = std::fs::read_to_string(d.join("CURRENT")).unwrap();
    let num: u64 = cur.trim().parse().unwrap();
    let mpath = d.join(format!("MANIFEST-{num:010}"));
    let mut head = std::fs::read(&mpath).unwrap();
    assert_eq!(
        u16::from_le_bytes([head[4], head[5]]),
        3,
        "新库 manifest version 必须是 3（DD-102 TTL + DD-128 entry seqno）"
    );

    // 模拟"未来引擎"写出的库：版本号 4。
    head[4..6].copy_from_slice(&4u16.to_le_bytes());
    std::fs::write(&mpath, &head).unwrap();
    match DB::open(Options::new(&d)) {
        Err(Error::FormatUnsupported(m)) => {
            assert!(m.contains('4'), "错误信息应指明磁盘版本：{m}")
        }
        other => panic!("版本过高必须报 FormatUnsupported，实际 {other:?}"),
    }

    // 老库（version=1）新引擎照读，并在可写打开时把版本升到 3。
    head[4..6].copy_from_slice(&1u16.to_le_bytes());
    std::fs::write(&mpath, &head).unwrap();
    {
        let db = DB::open(Options::new(&d)).unwrap();
        assert_eq!(db.get(b"a").unwrap().as_deref(), Some(&b"1"[..]));
    }
    let head = std::fs::read(&mpath).unwrap();
    assert_eq!(
        u16::from_le_bytes([head[4], head[5]]),
        3,
        "可写打开应把 v1 manifest 升到 v3"
    );
}
