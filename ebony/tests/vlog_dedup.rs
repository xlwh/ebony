//! 内容感知编码（vLog 段内去重）端到端。
//!
//! 覆盖的是"引用条目"这条新格式路径的全部风险点：
//!
//! - 重复值只写一次整值 + N 条 8 字节引用，读路径必须跟随引用还原；
//! - 不重复的值零引用（不能把指纹命中的运气当收益）；
//! - 小于 `vlog_dedup_min_len` 的值不参与；
//! - 段滚动后引用不跨段（换了段旧偏移就失效）；
//! - GC 不能把引用按字节搬到新段（目标偏移指旧段），必须解引用后重写；
//! - 重开后 `SegmentMeta.vlog_format` 的 dedup 位要让读路径继续跟随引用。

use ebony::{Options, DB};
use std::path::Path;

mod common;
use common::TempDir;

/// 开 KV 分离 + 段内去重的小参数配置。
fn dedup_opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.vlog_enabled = true;
    o.inline_max_bytes = 64;
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.sync_writes = false;
    o.target_file_bytes = 8 * 1024;
    o.vlog_segment_bytes = 128 * 1024;
    o.vlog_gc_threshold = 0.20;
    o.vlog_gc_min_bytes = 0;
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 2;
    o.vlog_dedup = 1;
    o.vlog_dedup_min_len = 256;
    o
}

/// 4KB 值：前 8 字节是序号，其余由序号决定 —— 同一序号 ⇒ 同一份字节。
fn value_of(seed: u64, len: usize) -> Vec<u8> {
    let mut v = vec![(seed % 251) as u8; len];
    v[..8].copy_from_slice(&seed.to_le_bytes());
    v
}

/// 随机值（每条都不同），用来验证"没有重复就没有引用"。
///
/// 注意种子必须先打散再或 1：直接 `seed | 1` 会让 `2i` 与 `2i+1` 生成同一个
/// 序列，测试数据本身就重复了。
fn random_value(seed: u64, len: usize) -> Vec<u8> {
    let mut s = (seed as u32).wrapping_mul(2_654_435_761) | 1;
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (s >> 24) as u8
        })
        .collect()
}

#[test]
fn repeated_values_become_refs_and_read_back() {
    let d = TempDir::new("dedup_basic");
    let db = DB::open(dedup_opts(d.path())).unwrap();

    // 200 条 key，只有 4 个不同值 ⇒ 期望 ~196 条引用。
    let distinct = 4u64;
    for i in 0..200u64 {
        db.put(format!("k{i:04}").as_bytes(), &value_of(i % distinct, 4096))
            .unwrap();
    }

    let st = db.stats();
    assert!(
        st.vlog_dedup_refs >= 190,
        "应几乎全部命中引用，实际 {}",
        st.vlog_dedup_refs
    );
    assert!(
        st.vlog_dedup_saved_bytes >= 190 * 4000,
        "引用省下的字节数偏小：{}",
        st.vlog_dedup_saved_bytes
    );

    for i in 0..200u64 {
        let got = db.get(format!("k{i:04}").as_bytes()).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(value_of(i % distinct, 4096).as_slice()),
            "k{i:04} 读错"
        );
    }

    // 重开：格式位（dedup）必须让读路径继续跟随引用。
    drop(db);
    let db = DB::open(dedup_opts(d.path())).unwrap();
    for i in 0..200u64 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i % distinct, 4096).as_slice()),
            "重开后 k{i:04} 读错"
        );
    }
}

#[test]
fn distinct_values_produce_no_refs() {
    let d = TempDir::new("dedup_distinct");
    let w = dedup_opts(d.path());
    {
        let db = DB::open(w.clone()).unwrap();
        for i in 0..100u64 {
            db.put(format!("k{i:04}").as_bytes(), &random_value(i, 4096))
                .unwrap();
        }
        assert_eq!(
            db.stats().vlog_dedup_refs,
            0,
            "全不相同的值不应产生引用"
        );
        for i in 0..100u64 {
            assert_eq!(
                db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
                Some(random_value(i, 4096).as_slice())
            );
        }
    }
    let db = DB::open(w).unwrap();
    for i in 0..100u64 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(i, 4096).as_slice()),
            "重开后 k{i:04} 读错"
        );
    }
}

#[test]
fn values_below_min_len_are_not_deduped() {
    let d = TempDir::new("dedup_min_len");
    let mut o = dedup_opts(d.path());
    o.vlog_dedup_min_len = 1024;
    let db = DB::open(o).unwrap();

    // 128B > inline_max_bytes(64) ⇒ 走 vLog，但 < 1024 ⇒ 不去重。
    for i in 0..50u64 {
        db.put(format!("k{i:04}").as_bytes(), &value_of(7, 128))
            .unwrap();
    }
    assert_eq!(db.stats().vlog_dedup_refs, 0, "小值不应产生引用");
    for i in 0..50u64 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(7, 128).as_slice())
        );
    }
}

#[test]
fn refs_do_not_cross_segments_after_rotation() {
    let d = TempDir::new("dedup_rotate");
    let db = DB::open(dedup_opts(d.path())).unwrap();

    // 先写 20 个不同的 4KB 值把段填到滚动；随后交替写"新值（继续撑段）"
    // 与"旧值（命中引用）"，保证**既有跨段、又有引用**。
    let old = 20u64;
    for i in 0..old {
        db.put(format!("a{i:04}").as_bytes(), &value_of(i, 4096))
            .unwrap();
    }
    for i in 0..200u64 {
        let (key, val) = if i % 2 == 0 {
            (format!("b{i:04}"), value_of(1000 + i, 4096))
        } else {
            (format!("b{i:04}"), value_of(i % old, 4096))
        };
        db.put(key.as_bytes(), &val).unwrap();
    }

    let st = db.stats();
    assert!(st.vlog_segments >= 3, "应已滚过多段：{}", st.vlog_segments);
    assert!(st.vlog_dedup_refs > 0, "重复值应产生引用");

    for i in 0..old {
        assert_eq!(
            db.get(format!("a{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i, 4096).as_slice()),
            "a{i:04} 读错"
        );
    }
    for i in 0..200u64 {
        let val = if i % 2 == 0 {
            value_of(1000 + i, 4096)
        } else {
            value_of(i % old, 4096)
        };
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(val.as_slice()),
            "b{i:04} 读错"
        );
    }
}

/// GC 必须"解引用再重写"：原样搬运会让引用指向旧段。
#[test]
fn refs_survive_gc() {
    let d = TempDir::new("dedup_gc");
    let o = dedup_opts(d.path());
    let db = DB::open(o.clone()).unwrap();

    // 同一批 key 反复覆盖：8 轮 × 40 个不同值 ⇒ 数据量足以滚段，同时每轮的值
    // 与上一轮完全相同（前一轮全变垃圾），去重与 GC 同时被压到。
    let rounds = 8u64;
    for round in 0..rounds {
        for i in 0..40u64 {
            db.put(format!("k{i:04}").as_bytes(), &value_of(i, 4096))
                .unwrap();
        }
        let _ = round;
    }
    let expect: Vec<(String, Vec<u8>)> = (0..40u64)
        .map(|i| (format!("k{i:04}"), value_of(i, 4096)))
        .collect();

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 20 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");

    for (k, v) in &expect {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后 {k} 读错"
        );
    }

    drop(db);
    let db = DB::open(o).unwrap();
    for (k, v) in &expect {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC + 重开后 {k} 读错"
        );
    }
}

#[test]
fn dedup_option_is_validated() {
    let d = TempDir::new("dedup_validate");
    let mut o = dedup_opts(d.path());
    o.vlog_dedup = 2;
    assert!(DB::open(o).is_err(), "vlog_dedup 只接受 0/1");

    let d = TempDir::new("dedup_validate2");
    let mut o = dedup_opts(d.path());
    o.vlog_dedup_min_len = 63;
    assert!(DB::open(o).is_err(), "vlog_dedup_min_len 下限 64");
}