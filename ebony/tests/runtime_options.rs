//! 运行时热调（`DB::set_options`，对齐 RocksDB `SetOptions`）。
//!
//! 覆盖三件事：① 合法子集能改且立刻可见；② 非法批整批拒绝、旧值不变；
//! ③ 改完仍能正常读写（不会因为改了水位把写路径弄坏）。

use std::path::Path;

use ebony::{Options, DB};

fn open(dir: &Path, l0: (usize, usize, usize)) -> DB {
    let mut o = Options::new(dir);
    o.levels.l0_soft_files = l0.0;
    o.levels.l0_slow_files = l0.1;
    o.levels.l0_stop_files = l0.2;
    o.write_buffer_bytes = 64 * 1024;
    o.block_cache_bytes = 8 * 1024 * 1024;
    DB::open(o).unwrap()
}

fn tmp(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("ebony-runtime-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn set_options_updates_supported_subset() {
    let dir = tmp("subset");
    let db = open(&dir, (8, 20, 36));
    assert_eq!(
        db.runtime_options(),
        vec![
            ("l0_soft_files", 8),
            ("l0_slow_files", 20),
            ("l0_stop_files", 36),
            ("slow_delay_us", 50),
            ("io_rate_limit_bytes_per_sec", 256 * 1024 * 1024),
        ]
    );
    db.set_options(&[
        ("l0_soft_files", 4),
        ("l0_slow_files", 12),
        ("l0_stop_files", 24),
        ("slow_delay_us", 0),
        ("io_rate_limit_bytes_per_sec", 0),
    ])
    .unwrap();
    assert_eq!(
        db.runtime_options(),
        vec![
            ("l0_soft_files", 4),
            ("l0_slow_files", 12),
            ("l0_stop_files", 24),
            ("slow_delay_us", 0),
            ("io_rate_limit_bytes_per_sec", 0),
        ]
    );
    // 改完还能正常写读：水位放宽到 4/12/24 不影响正确性
    for i in 0..200u32 {
        db.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
    }
    for i in 0..200u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice())
        );
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_options_rejects_invalid_batch_atomically() {
    let dir = tmp("invalid");
    let db = open(&dir, (8, 20, 36));
    // soft > slow：交叉校验失败
    let e = db
        .set_options(&[("l0_soft_files", 30), ("l0_slow_files", 20)])
        .unwrap_err();
    assert!(
        format!("{e}").contains("l0_soft_files"),
        "错误信息要指出哪个键不合法，便于现网排查：{e}"
    );
    // stop <= slow：同样拒绝
    assert!(db.set_options(&[("l0_stop_files", 20)]).is_err());
    // 未知键不静默忽略
    assert!(db.set_options(&[("write_buffer_bytes", 1024)]).is_err());
    // 越界
    assert!(db.set_options(&[("l0_soft_files", 0)]).is_err());
    assert!(db.set_options(&[("slow_delay_us", 2_000_000)]).is_err());
    // 全部失败后旧值必须原样保留
    assert_eq!(db.runtime_options()[0], ("l0_soft_files", 8));
    assert_eq!(db.runtime_options()[1], ("l0_slow_files", 20));
    assert_eq!(db.runtime_options()[2], ("l0_stop_files", 36));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tightening_stop_watermark_still_serves_reads() {
    let dir = tmp("tighten");
    let db = open(&dir, (8, 20, 36));
    for i in 0..500u32 {
        db.put(format!("k{i:04}").as_bytes(), &vec![b'v'; 256])
            .unwrap();
    }
    // 收紧到 1/2/3：写侧从此更容易被拖慢，但已经写入的数据必须照常可读
    db.set_options(&[
        ("l0_soft_files", 1),
        ("l0_slow_files", 2),
        ("l0_stop_files", 3),
        ("slow_delay_us", 0),
    ])
    .unwrap();
    for i in 0..500u32 {
        assert!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().is_some(),
            "收紧水位不能影响读路径"
        );
    }
    // 继续写入：要么成功、要么明确报 Stalled（可重试），不允许静默丢
    for i in 500..540u32 {
        match db.put(format!("k{i:04}").as_bytes(), b"v") {
            Ok(()) => {}
            Err(e) => assert!(
                matches!(e.code(), ebony::ErrorCode::Stalled),
                "收紧水位后只允许出现可重试的 Stalled：{e}"
            ),
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
