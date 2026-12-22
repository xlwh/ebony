//! 内容感知编码（vLog 去重）端到端。
//!
//! 覆盖的是"引用条目 / 分块表 / 块条目"这条新格式路径的全部风险点：
//!
//! - 重复值只写一次整值 + N 条 12 字节引用，读路径必须跟随引用还原；
//! - 不重复的值零引用（不能把指纹命中的运气当收益）；
//! - 小于 `vlog_dedup_min_len` 的值不参与；
//! - 引用可跨段：段滚动后旧值仍能命中引用，读路径按目标段号取数据；
//! - 被引用的段由段级 pin 保护，GC 不能回收；in-degree 归零后才可回收；
//! - pin 随 manifest 持久化，重开后仍然生效；
//! - GC 不能把引用/分块表按字节搬到新段（目标是相对布局的），必须解引用重写；
//! - CDC 分块去重：局部相同的值按块复用，读路径按块表拼接，GC/重开后仍正确。

use ebony::{Options, DB};
use std::path::Path;

mod common;
use common::TempDir;

/// 开 KV 分离 + 整值去重的小参数配置。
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

/// 开 CDC 分块去重的小参数配置（默认不带整值去重，单独验证分块路径）。
fn cdc_opts(dir: &Path) -> Options {
    let mut o = dedup_opts(dir);
    o.vlog_dedup = 0;
    o.vlog_cdc = 1;
    o.vlog_cdc_min_len = 512;
    o.vlog_cdc_chunk = 1024;
    o.vlog_segment_bytes = 128 * 1024;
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

/// "不同前缀 + 相同主体"的值：整值指纹各不相同，但主体里的块大量相同。
fn prefixed_value(prefix: &[u8], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(prefix.len() + body.len());
    v.extend_from_slice(prefix);
    v.extend_from_slice(body);
    v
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

/// P1-③：重开后去重索引必须从已有段重建，跨重启的重复值仍走引用。
#[test]
fn dedup_index_is_rebuilt_after_reopen() {
    let d = TempDir::new("dedup_rebuild");
    let o = dedup_opts(d.path());
    {
        let db = DB::open(o.clone()).unwrap();
        db.put(b"base", &value_of(1, 4096)).unwrap();
        db.flush().unwrap();
    }
    let db = DB::open(o.clone()).unwrap();
    let before = db.stats().vlog_dedup_refs;
    db.put(b"dup-after-reopen", &value_of(1, 4096)).unwrap();
    let st = db.stats();
    assert!(
        st.vlog_dedup_refs > before,
        "重开后写相同值应命中引用：before={before} after={}",
        st.vlog_dedup_refs
    );
    assert_eq!(
        db.get(b"dup-after-reopen").unwrap().as_deref(),
        Some(value_of(1, 4096).as_slice())
    );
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

/// 段滚动后，新段里写旧值必须仍能命中引用（跨段引用），读路径按目标段取数。
#[test]
fn refs_cross_segments_after_rotation() {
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

/// 被跨段引用的段有 pin，GC 不能回收；重开后 pin 仍然生效。
#[test]
fn cross_segment_pin_protects_target_from_gc_across_reopen() {
    let d = TempDir::new("dedup_pin_gc");
    let o = dedup_opts(d.path());
    let db = DB::open(o.clone()).unwrap();

    // ① 早段写入 30 个不同的 4KB 基准值（几乎填满段 1）。
    let base = 30u64;
    for i in 0..base {
        db.put(format!("a{i:04}").as_bytes(), &value_of(i, 4096))
            .unwrap();
    }
    db.flush().unwrap();
    let early_segs: Vec<u32> = db.vlog_stats().segment_ids();
    assert!(!early_segs.is_empty(), "应有已登记的段");
    let target_seg = *early_segs.iter().min().expect("至少一个段");

    // ② 用另一批 key 引用这些基准值：段 1 只剩几 KB，引用会溢到段 2，
    //    形成"段 2 → 段 1"的跨段 pin。
    for i in 0..400u64 {
        db.put(format!("b{i:04}").as_bytes(), &value_of(i % base, 4096))
            .unwrap();
    }
    assert!(db.stats().vlog_dedup_refs > 0, "应产生引用");
    db.flush().unwrap();

    // ③ 制造垃圾：另起一批 key 写随机值再覆盖，让后续段变成垃圾段。
    for i in 0..80u64 {
        db.put(format!("c{i:04}").as_bytes(), &random_value(10_000 + i, 8192))
            .unwrap();
    }
    db.flush().unwrap();
    for i in 0..80u64 {
        db.put(format!("c{i:04}").as_bytes(), &random_value(20_000 + i, 8192))
            .unwrap();
    }
    db.flush().unwrap();

    // 重开：pin 必须从 manifest 的 SegmentRefs 恢复。
    drop(db);
    let db = DB::open(o.clone()).unwrap();
    assert!(
        db.stats().vlog_segments > 2,
        "应有多段：{}",
        db.stats().vlog_segments
    );

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 50 {
            break;
        }
    }
    assert!(ran > 0, "垃圾段应被回收（pin 只保护被引用的段）");
    assert!(
        db.vlog_stats().segment_ids().contains(&target_seg),
        "被引用的段 {target_seg} 不能被 GC 回收，当前段 {:?}",
        db.vlog_stats().segment_ids()
    );

    // 数据必须仍然读得对（跨段引用还在）。
    for i in 0..base {
        assert_eq!(
            db.get(format!("a{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i, 4096).as_slice()),
            "GC 后 a{i:04} 读错"
        );
    }
    for i in 0..400u64 {
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i % base, 4096).as_slice()),
            "GC 后 b{i:04} 读错"
        );
    }
    for i in 0..80u64 {
        assert_eq!(
            db.get(format!("c{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(20_000 + i, 8192).as_slice()),
            "GC 后 c{i:04} 读错"
        );
    }
}

/// 引用全消失后，原本被 pin 的段 in-degree 归零，应该可以被 GC 回收。
#[test]
fn pinned_segment_becomes_collectable_after_refs_die() {
    let d = TempDir::new("dedup_unpin");
    let mut o = dedup_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    // ① 基准值落在段 1。
    let base = 10u64;
    for i in 0..base {
        db.put(format!("a{i:04}").as_bytes(), &value_of(i, 4096))
            .unwrap();
    }
    // ② 填几个不同的 8KB 值把段 1 顶满，逼"只含引用"的段单独落到段 2。
    for i in 0..5u64 {
        db.put(format!("f{i:04}").as_bytes(), &random_value(70_000 + i, 8192))
            .unwrap();
    }
    db.flush().unwrap();
    let target_seg = *db
        .vlog_stats()
        .segment_ids()
        .iter()
        .min()
        .expect("至少一个段");

    // ③ 用大量引用 key 把后面段填成"只有引用"的段（每条引用 ~28B）。
    for i in 0..1000u64 {
        db.put(format!("b{i:04}").as_bytes(), &value_of(i % base, 4096))
            .unwrap();
    }
    assert!(db.stats().vlog_dedup_refs >= 900, "引用数偏少");
    db.flush().unwrap();

    // ④ 换一批新随机值覆盖掉全部 key：老值/老引用全成垃圾。
    for i in 0..base {
        db.put(format!("a{i:04}").as_bytes(), &random_value(30_000 + i, 512))
            .unwrap();
    }
    for i in 0..5u64 {
        db.put(format!("f{i:04}").as_bytes(), &random_value(35_000 + i, 512))
            .unwrap();
    }
    for i in 0..1000u64 {
        db.put(format!("b{i:04}").as_bytes(), &random_value(40_000 + i, 512))
            .unwrap();
    }
    db.flush().unwrap();

    let mut ran = 0;
    let mut collected_target = false;
    while let Some(out) = db.gc_once().unwrap() {
        ran += 1;
        if out.seg_id == target_seg {
            collected_target = true;
        }
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应有段被回收");
    // 注意不能断言 `segment_ids()` 不含 target_seg：段号会被释放并复用，
    // 后续 GC 搬运撑满活跃段新建的段可能恰好拿到同一个号。直接看 GC 结果。
    assert!(
        collected_target,
        "引用都死掉后段 {target_seg} 应被 GC 回收，当前 {:?}",
        db.vlog_stats().segment_ids()
    );

    for i in 0..base {
        assert_eq!(
            db.get(format!("a{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(30_000 + i, 512).as_slice()),
            "a{i:04} 读错"
        );
    }
    for i in 0..1000u64 {
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(40_000 + i, 512).as_slice()),
            "b{i:04} 读错"
        );
    }

    drop(db);
    let db = DB::open(o).unwrap();
    for i in 0..1000u64 {
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(40_000 + i, 512).as_slice()),
            "重开后 b{i:04} 读错"
        );
    }
}

/// GC 必须"解引用再重写"：含引用条目的段被回收后数据仍可读。
#[test]
fn refs_survive_gc() {
    let d = TempDir::new("dedup_gc");
    let mut o = dedup_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    // 先写一批基准值，再用引用 key 把它们复用起来，最后覆盖出垃圾段。
    let base = 16u64;
    for i in 0..base {
        db.put(format!("a{i:04}").as_bytes(), &value_of(i, 4096))
            .unwrap();
    }
    db.flush().unwrap();
    for i in 0..200u64 {
        db.put(format!("b{i:04}").as_bytes(), &value_of(i % base, 4096))
            .unwrap();
    }
    assert!(db.stats().vlog_dedup_refs > 0, "应产生引用");
    db.flush().unwrap();

    // 覆盖出一批全垃圾的段（含引用条目的段也会进候选）。
    for i in 0..60u64 {
        db.put(format!("c{i:04}").as_bytes(), &random_value(50_000 + i, 8192))
            .unwrap();
    }
    db.flush().unwrap();
    for i in 0..60u64 {
        db.put(format!("c{i:04}").as_bytes(), &random_value(60_000 + i, 8192))
            .unwrap();
    }
    db.flush().unwrap();

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 50 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");

    for i in 0..base {
        assert_eq!(
            db.get(format!("a{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i, 4096).as_slice()),
            "GC 后 a{i:04} 读错"
        );
    }
    for i in 0..200u64 {
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i % base, 4096).as_slice()),
            "GC 后 b{i:04} 读错"
        );
    }
    for i in 0..60u64 {
        assert_eq!(
            db.get(format!("c{i:04}").as_bytes()).unwrap().as_deref(),
            Some(random_value(60_000 + i, 8192).as_slice()),
            "GC 后 c{i:04} 读错"
        );
    }

    drop(db);
    let db = DB::open(o).unwrap();
    for i in 0..200u64 {
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(value_of(i % base, 4096).as_slice()),
            "GC + 重开后 b{i:04} 读错"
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

/// CDC：前缀不同、主体相同的值靠块复用压低体积，读路径按块表拼接。
#[test]
fn cdc_partial_values_dedup_by_chunks_and_read_back() {
    let d = TempDir::new("cdc_basic");
    let db = DB::open(cdc_opts(d.path())).unwrap();

    let body = random_value(999, 8192);
    let mut expect: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..20u64 {
        let prefix = random_value(70_000 + i, 200);
        let val = prefixed_value(&prefix, &body);
        let key = format!("k{i:04}");
        db.put(key.as_bytes(), &val).unwrap();
        expect.push((key, val));
    }

    let st = db.stats();
    assert!(st.vlog_cdc_values > 0, "应走分块表路径：{}", st.vlog_cdc_values);
    assert!(
        st.vlog_cdc_chunk_refs > 0,
        "主体相同的块应命中复用：{}",
        st.vlog_cdc_chunk_refs
    );
    assert!(
        st.vlog_cdc_saved_bytes > 0,
        "应省下字节：{}",
        st.vlog_cdc_saved_bytes
    );
    assert_eq!(st.vlog_dedup_refs, 0, "未开整值去重，不应有整值引用");

    for (k, v) in &expect {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "{k} 读错"
        );
    }
    // 重算/重开都必须能拼回原值。
    let _ = db.recount_vlog().unwrap();
    drop(db);

    let db = DB::open(cdc_opts(d.path())).unwrap();
    for (k, v) in &expect {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "重开后 {k} 读错"
        );
    }
}

/// CDC + 垃圾回收 + 重开：块条目和分块表都不能被 GC 当用户条目搬到新段。
#[test]
fn cdc_survives_gc_and_reopen() {
    let d = TempDir::new("cdc_gc");
    let mut o = cdc_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    let body = random_value(1234, 8192);
    // 同一批 key 多轮覆盖：每轮前缀不同（整条值不同，但主体块共享）。每轮新增
    // 的"前缀块 + 分块表"约 100KB，会把 64KB 的段填满并封段，旧段随后全成垃圾；
    // 主体块只在第一轮写一次，后续轮次靠跨段块引用复用。
    for round in 0..4u64 {
        for i in 0..100u64 {
            let prefix = random_value(80_000 + round * 100 + i, 200);
            let val = prefixed_value(&prefix, &body);
            db.put(format!("k{i:04}").as_bytes(), &val)
                .unwrap();
        }
        db.flush().unwrap();
    }
    let expect: Vec<(String, Vec<u8>)> = (0..100u64)
        .map(|i| {
            let prefix = random_value(80_000 + 3 * 100 + i, 200);
            (format!("k{i:04}"), prefixed_value(&prefix, &body))
        })
        .collect();
    assert!(db.stats().vlog_cdc_values > 0, "应走分块路径");
    assert!(db.stats().vlog_cdc_chunk_refs > 0, "块应被复用");

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 100 {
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

/// 整值去重与 CDC 同开：完全相同的值走整值引用，局部相同的值走分块。
#[test]
fn dedup_and_cdc_can_coexist() {
    let d = TempDir::new("dedup_cdc");
    let mut o = cdc_opts(d.path());
    o.vlog_dedup = 1;
    o.vlog_dedup_min_len = 256;
    let db = DB::open(o).unwrap();

    let whole = random_value(4242, 8192);
    let body = random_value(5555, 8192);
    for i in 0..10u64 {
        // 完全相同 ⇒ 整值引用。
        db.put(format!("w{i:04}").as_bytes(), &whole).unwrap();
        // 前缀不同、主体相同 ⇒ 分块表。
        let val = prefixed_value(&random_value(90_000 + i, 200), &body);
        db.put(format!("p{i:04}").as_bytes(), &val).unwrap();
    }

    let st = db.stats();
    assert!(st.vlog_dedup_refs >= 8, "整值应走引用：{}", st.vlog_dedup_refs);
    assert!(st.vlog_cdc_values >= 10, "局部相同应走分块：{}", st.vlog_cdc_values);
    assert!(st.vlog_cdc_chunk_refs > 0, "块应复用：{}", st.vlog_cdc_chunk_refs);

    for i in 0..10u64 {
        assert_eq!(
            db.get(format!("w{i:04}").as_bytes()).unwrap().as_deref(),
            Some(whole.as_slice())
        );
        let val = prefixed_value(&random_value(90_000 + i, 200), &body);
        assert_eq!(
            db.get(format!("p{i:04}").as_bytes()).unwrap().as_deref(),
            Some(val.as_slice())
        );
    }
}

#[test]
fn cdc_option_is_validated() {
    let d = TempDir::new("cdc_validate");
    let mut o = cdc_opts(d.path());
    o.vlog_cdc = 2;
    assert!(DB::open(o).is_err(), "vlog_cdc 只接受 0/1");

    let d = TempDir::new("cdc_validate2");
    let mut o = cdc_opts(d.path());
    o.vlog_cdc_chunk = 128;
    assert!(DB::open(o).is_err(), "平均块长下限 256");

    let d = TempDir::new("cdc_validate3");
    let mut o = cdc_opts(d.path());
    o.vlog_cdc_min_len = 32;
    assert!(DB::open(o).is_err(), "vlog_cdc_min_len 下限 64");

    for field in ["vlog_cold_compression", "vlog_cdc_cold_only", "vlog_cdc_compress"] {
        let d = TempDir::new(&format!("cold_validate_{field}"));
        let mut o = cdc_opts(d.path());
        match field {
            "vlog_cold_compression" => o.vlog_cold_compression = 2,
            "vlog_cdc_cold_only" => o.vlog_cdc_cold_only = 2,
            _ => o.vlog_cdc_compress = 2,
        }
        assert!(DB::open(o).is_err(), "{field} 只接受 0/1");
    }
}

/// P2-①：冷段压缩只在 GC 搬迁时生效，热写路径不压。
#[test]
fn cold_compression_applies_on_gc_migration() {
    let d = TempDir::new("cold_compress");
    let mut o = dedup_opts(d.path());
    o.vlog_dedup = 0;
    o.vlog_compression = 0;
    o.vlog_compression_min_len = 256;
    o.vlog_cold_compression = 1;
    o.vlog_segment_bytes = 256 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    // 8 条高可压缩的存活值（16KB × 8）放进同一段，再塞满会被覆盖的垃圾。
    let comp = vec![b'a'; 16 * 1024];
    for i in 0..8u64 {
        db.put(format!("keep{i:04}").as_bytes(), &comp).unwrap();
    }
    let junk = 24u64;
    for i in 0..junk {
        db.put(format!("junk{i:04}").as_bytes(), &random_value(700 + i, 8 * 1024))
            .unwrap();
    }
    db.flush().unwrap();
    let hot_written = db.metrics().vlog_write_bytes;
    assert!(
        hot_written >= 8 * 16 * 1024,
        "热写路径不应压缩：物理写入 {hot_written}"
    );

    // 覆盖垃圾 key，让含 keep 的旧段成为高垃圾率候选。
    for i in 0..junk {
        db.put(format!("junk{i:04}").as_bytes(), &random_value(900 + i, 8 * 1024))
            .unwrap();
    }
    db.flush().unwrap();

    let mut ran = 0;
    let mut moved_entries = 0u64;
    let mut moved_bytes = 0u64;
    while let Some(out) = db.gc_once().unwrap() {
        ran += 1;
        moved_entries += out.moved_entries;
        moved_bytes += out.moved_bytes;
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");
    assert!(moved_entries >= 8, "存活条目应被搬迁：{moved_entries}");
    let _ = moved_bytes; // GcOutcome 记的是逻辑搬移字节，不是物理大小
    // 物理校验：.vlog 文件总量应远小于未压缩时的 8×16KB 存活值。
    // 压缩后存活 keep ≈ 几 KB；两轮垃圾（最新版本 24×8KB）≈192KB。
    let mut seg_bytes = 0u64;
    for ent in std::fs::read_dir(d.path()).unwrap() {
        let ent = ent.unwrap();
        if ent.file_name().to_string_lossy().ends_with(".vlog") {
            seg_bytes += ent.metadata().unwrap().len();
        }
    }
    assert!(
        seg_bytes < 250 * 1024,
        "冷段搬迁应压缩存活值：.vlog 总大小 {seg_bytes}（未压缩应 ≥ 320KB）"
    );

    for i in 0..8u64 {
        assert_eq!(
            db.get(format!("keep{i:04}").as_bytes()).unwrap().as_deref(),
            Some(comp.as_slice()),
            "GC 后 keep{i:04} 读错"
        );
    }
    drop(db);
    let db = DB::open(o).unwrap();
    for i in 0..8u64 {
        assert_eq!(
            db.get(format!("keep{i:04}").as_bytes()).unwrap().as_deref(),
            Some(comp.as_slice()),
            "GC + 重开后 keep{i:04} 读错"
        );
    }
}

/// P1-②：`vlog_cdc_cold_only` 让热写路径不切块，只在 GC 搬迁时切块去重。
#[test]
fn cdc_cold_only_skips_hot_writes() {
    let d = TempDir::new("cdc_cold_only");
    let mut o = cdc_opts(d.path());
    o.vlog_cdc_cold_only = 1;
    o.vlog_segment_bytes = 128 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    let body = random_value(6543, 4096);
    let n = 12u64;
    for i in 0..n {
        let val = prefixed_value(&random_value(40_000 + i, 200), &body);
        db.put(format!("k{i:04}").as_bytes(), &val).unwrap();
    }
    db.flush().unwrap();
    assert_eq!(
        db.stats().vlog_cdc_values,
        0,
        "冷段模式下热写路径不应分块"
    );

    // 覆盖出垃圾，GC 搬迁时对存活大值切块。
    for i in 0..n {
        db.put(format!("junk{i:04}").as_bytes(), &random_value(60_000 + i, 6 * 1024))
            .unwrap();
    }
    db.flush().unwrap();
    for i in 0..n {
        db.put(format!("junk{i:04}").as_bytes(), &random_value(70_000 + i, 6 * 1024))
            .unwrap();
    }
    db.flush().unwrap();

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");
    assert!(
        db.stats().vlog_cdc_values > 0,
        "GC 搬迁冷段时应启用分块：{}",
        db.stats().vlog_cdc_values
    );
    for i in 0..n {
        let expect = prefixed_value(&random_value(40_000 + i, 200), &body);
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(expect.as_slice()),
            "GC 后 k{i:04} 读错"
        );
    }
    drop(db);
    let db = DB::open(o).unwrap();
    for i in 0..n {
        let expect = prefixed_value(&random_value(40_000 + i, 200), &body);
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(expect.as_slice()),
            "GC + 重开后 k{i:04} 读错"
        );
    }
}

/// P1-②：CDC 块压缩与分块叠放，读路径能正确解压块。
#[test]
fn cdc_block_compression_roundtrip() {
    let d = TempDir::new("cdc_block_zstd");
    let mut o = cdc_opts(d.path());
    o.vlog_cdc_compress = 1;
    o.vlog_compression_level = 1;
    let db = DB::open(o.clone()).unwrap();
    // 可压缩主体：同一份大 body，不同前缀 ⇒ 多个块复用。
    let body = vec![b'z'; 8192];
    for i in 0..8u64 {
        let val = prefixed_value(&random_value(50_000 + i, 200), &body);
        db.put(format!("b{i:04}").as_bytes(), &val).unwrap();
    }
    db.flush().unwrap();
    assert!(db.stats().vlog_cdc_values > 0, "应走分块路径");
    for i in 0..8u64 {
        let val = prefixed_value(&random_value(50_000 + i, 200), &body);
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(val.as_slice()),
            "压缩块回读错 b{i:04}"
        );
    }
    drop(db);
    let db = DB::open(o).unwrap();
    for i in 0..8u64 {
        let val = prefixed_value(&random_value(50_000 + i, 200), &body);
        assert_eq!(
            db.get(format!("b{i:04}").as_bytes()).unwrap().as_deref(),
            Some(val.as_slice()),
            "重开后压缩块读错 b{i:04}"
        );
    }
}

/// 目录下所有 `.vlog` 段文件的物理字节总和（用于验证陈旧块回收）。
fn vlog_dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    for ent in std::fs::read_dir(dir).unwrap() {
        let ent = ent.unwrap();
        if ent.file_name().to_string_lossy().ends_with(".vlog") {
            total += ent.metadata().unwrap().len();
        }
    }
    total
}

/// 开 delta 前缀增量编码的小参数配置（去重关，避免同值被整值引用先截胡）。
fn delta_opts(dir: &Path) -> Options {
    let mut o = dedup_opts(dir);
    o.vlog_dedup = 0;
    o.vlog_delta = 1;
    o.vlog_delta_min_len = 256;
    o
}

/// P2-②：同 key 版本化值只改尾部时写成 delta，读回/重开都还原正确。
#[test]
fn delta_values_are_encoded_and_read_back() {
    let d = TempDir::new("delta_basic");
    let db = DB::open(delta_opts(d.path())).unwrap();
    let prefix = random_value(1001, 3072);
    let make = |ver: u64| {
        let mut v = prefix.clone();
        v.extend_from_slice(&random_value(2000 + ver, 1024));
        v
    };
    // 第 0 版是普通条目（建立基值），后续 9 版只改尾部 ⇒ delta。
    db.put(b"ver", &make(0)).unwrap();
    for ver in 1..10u64 {
        let val = make(ver);
        db.put(b"ver", &val).unwrap();
        assert_eq!(
            db.get(b"ver").unwrap().as_deref(),
            Some(val.as_slice()),
            "第 {ver} 版读错"
        );
    }
    let st = db.stats();
    assert!(
        st.vlog_delta_values >= 9,
        "后续版本应写成 delta：{}",
        st.vlog_delta_values
    );
    assert!(
        st.vlog_delta_saved_bytes >= 9 * 3000,
        "delta 省下字节偏小：{}",
        st.vlog_delta_saved_bytes
    );

    drop(db);
    let db = DB::open(delta_opts(d.path())).unwrap();
    assert_eq!(
        db.get(b"ver").unwrap().as_deref(),
        Some(make(9).as_slice()),
        "重开后读错"
    );
}

/// P2-②：delta 条目跨段引用基值（基值段被 pin）；GC 把 delta 解引用重写后仍正确。
#[test]
fn delta_survives_gc_and_reopen() {
    let d = TempDir::new("delta_gc");
    let mut o = delta_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    let prefix = random_value(4242, 3072);
    let make = |ver: u64| {
        let mut v = prefix.clone();
        v.extend_from_slice(&random_value(5000 + ver, 1024));
        v
    };
    // 多轮覆盖 + 穿插唯一垃圾值把段顶满滚动，delta 条目跨段引用早期基值。
    for ver in 0..20u64 {
        db.put(b"ver", &make(ver)).unwrap();
        db.put(
            format!("j{ver:04}").as_bytes(),
            &random_value(9000 + ver, 8192),
        )
        .unwrap();
    }
    db.flush().unwrap();
    for ver in 0..20u64 {
        db.put(
            format!("j{ver:04}").as_bytes(),
            &random_value(9500 + ver, 512),
        )
        .unwrap();
    }
    db.flush().unwrap();
    assert!(
        db.stats().vlog_delta_values >= 10,
        "应有 delta 条目：{}",
        db.stats().vlog_delta_values
    );

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");
    assert_eq!(
        db.get(b"ver").unwrap().as_deref(),
        Some(make(19).as_slice()),
        "GC 后读错"
    );

    drop(db);
    let db = DB::open(o).unwrap();
    assert_eq!(
        db.get(b"ver").unwrap().as_deref(),
        Some(make(19).as_slice()),
        "GC + 重开后读错"
    );
}

/// P2-②：delta 选项校验与小值不编码。
#[test]
fn delta_option_is_validated_and_min_len_respected() {
    let d = TempDir::new("delta_validate");
    let mut o = delta_opts(d.path());
    o.vlog_delta = 2;
    assert!(DB::open(o).is_err(), "vlog_delta 只接受 0/1");

    let d = TempDir::new("delta_validate2");
    let mut o = delta_opts(d.path());
    o.vlog_delta_min_len = 63;
    assert!(DB::open(o).is_err(), "vlog_delta_min_len 下限 64");

    let d = TempDir::new("delta_validate3");
    let mut o = delta_opts(d.path());
    o.vlog_delta_min_len = 65537;
    assert!(DB::open(o).is_err(), "vlog_delta_min_len 上限 65536");

    // 值小于 min_len 时不走 delta（即使前后共享前缀）。
    let d = TempDir::new("delta_min_len");
    let mut o = delta_opts(d.path());
    o.vlog_delta_min_len = 4096;
    let db = DB::open(o).unwrap();
    let prefix = random_value(777, 1024);
    let mut v0 = prefix.clone();
    v0.extend_from_slice(&random_value(1, 1024));
    let mut v1 = prefix.clone();
    v1.extend_from_slice(&random_value(2, 1024));
    db.put(b"k", &v0).unwrap();
    db.put(b"k", &v1).unwrap();
    assert_eq!(db.stats().vlog_delta_values, 0, "小于 min_len 不应编码");
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(v1.as_slice()));
}

/// P1-①：源段还活着但引用条目已死时，陈旧 pin 要被精化清掉，目标段才可回收。
#[test]
fn stale_pin_is_refined_for_live_source_segment() {
    let d = TempDir::new("pin_refine");
    let mut o = dedup_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    // ① 段 S：先放一个一直存活的基准值 v0，再用唯一 8KB 值把 S 填满并顶到段 T。
    let base_val = value_of(4242, 4096);
    db.put(b"v0", &base_val).unwrap();
    let mut in_s_pad: Vec<String> = Vec::new();
    let mut n = 0u64;
    loop {
        let before = db.vlog_stats().segment_ids().len();
        let k = format!("pad{n:04}");
        db.put(k.as_bytes(), &random_value(50_000 + n, 8192))
            .unwrap();
        n += 1;
        let after = db.vlog_stats().segment_ids().len();
        if after == before {
            in_s_pad.push(k);
        }
        if after >= 2 {
            break;
        }
    }
    let s_seg = *db.vlog_stats().segment_ids().iter().min().unwrap();
    assert!(in_s_pad.len() >= 4, "S 段应已写入多条垃圾：{}", in_s_pad.len());

    // ② 段 T：写一条指向 S 里 v0 的整值引用 key `r`，再写入足够的唯一活值把 T 封段
    //    （T 非活跃，GC 时 pin 精化才会扫它；且 T 存活率高，自身不会被回收）。
    db.put(b"r", &base_val).unwrap();
    let keeps: Vec<(String, Vec<u8>)> = (0..4u64)
        .map(|i| {
            let k = format!("keep{i:04}");
            let v = random_value(60_000 + i, 8192);
            db.put(k.as_bytes(), &v).unwrap();
            (k, v)
        })
        .collect();
    let mut roll_keys: Vec<(String, Vec<u8>)> = Vec::new();
    let mut m = 0u64;
    loop {
        let k = format!("roll{m:04}");
        let v = random_value(70_000 + m, 8192);
        db.put(k.as_bytes(), &v).unwrap();
        roll_keys.push((k, v));
        m += 1;
        if db.vlog_stats().segment_ids().len() >= 3 {
            break;
        }
    }
    assert!(db.stats().vlog_dedup_refs >= 1, "r 应写成指向 S 的引用");

    // ③ 覆盖 `r`（T 里的引用条目变死）和 S 里的填充 key（把 S 变成高垃圾率段）。
    //    T 仍保有大量活值不会被回收 —— 没有 pin 精化时 S 会被这条死引用永久钉死。
    let r_new = random_value(99_999, 512);
    db.put(b"r", &r_new).unwrap();
    for (i, k) in in_s_pad.iter().enumerate() {
        db.put(k.as_bytes(), &random_value(80_000 + i as u64, 512))
            .unwrap();
    }
    db.flush().unwrap();

    let mut ran = 0;
    let mut collected_s = false;
    while let Some(out) = db.gc_once().unwrap() {
        ran += 1;
        if out.seg_id == s_seg {
            collected_s = true;
        }
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");
    assert!(
        collected_s,
        "陈旧 pin 清掉后段 {s_seg} 应被回收，当前 {:?}",
        db.vlog_stats().segment_ids()
    );

    assert_eq!(db.get(b"v0").unwrap().as_deref(), Some(base_val.as_slice()));
    assert_eq!(db.get(b"r").unwrap().as_deref(), Some(r_new.as_slice()));
    for (k, v) in &keeps {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后 {k} 读错"
        );
    }
    for (k, v) in &roll_keys {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后 {k} 读错"
        );
    }
    for (i, k) in in_s_pad.iter().enumerate() {
        let want = random_value(80_000 + i as u64, 512);
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(want.as_slice()),
            "GC 后 {k} 读错"
        );
    }
    drop(db);
    let db = DB::open(o).unwrap();
    assert_eq!(db.get(b"v0").unwrap().as_deref(), Some(base_val.as_slice()));
    assert_eq!(db.get(b"r").unwrap().as_deref(), Some(r_new.as_slice()));
    for (k, v) in &keeps {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "重开后 {k} 读错"
        );
    }
}

/// P1-①：CDC 分块表被覆盖后，块成为陈旧块；GC 应能回收只含陈旧块的段。
#[test]
fn stale_cdc_blocks_are_reclaimed() {
    let d = TempDir::new("cdc_stale_blocks");
    let mut o = cdc_opts(d.path());
    o.vlog_segment_bytes = 64 * 1024;
    o.target_file_bytes = 4 * 1024;
    let db = DB::open(o.clone()).unwrap();

    // ① 写一个 300KB 随机大值：切成约 300 个块写满好几个段，分块表落在末尾段。
    let big = random_value(424_242, 300 * 1024);
    db.put(b"big", &big).unwrap();
    assert!(db.stats().vlog_cdc_values >= 1, "大值应走分块表");

    // ② 再写一批唯一活值，把写有分块表的段顶满封段，并让含分块表的段保有活值
    //    （该段不会因为自身全垃圾先被回收，陈旧块只能靠精化后的块存活性统计回收）。
    let mut keeps: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..20u64 {
        let k = format!("keep{i:04}");
        let v = random_value(90_000 + i, 8192);
        db.put(k.as_bytes(), &v).unwrap();
        keeps.push((k, v));
    }
    db.flush().unwrap();

    let seg_bytes_before = vlog_dir_bytes(d.path());

    // ③ 覆盖 big：分块表条目变死 ⇒ 块不再被任何存活条目引用。
    let small = random_value(777_777, 200);
    db.put(b"big", &small).unwrap();
    db.flush().unwrap();

    let mut ran = 0;
    while let Some(_out) = db.gc_once().unwrap() {
        ran += 1;
        if ran > 100 {
            break;
        }
    }
    assert!(ran > 0, "应能选到垃圾段");
    let seg_bytes_after = vlog_dir_bytes(d.path());
    assert!(
        seg_bytes_before.saturating_sub(seg_bytes_after) >= 200 * 1024,
        "陈旧块应被回收：before={seg_bytes_before} after={seg_bytes_after}"
    );

    assert_eq!(db.get(b"big").unwrap().as_deref(), Some(small.as_slice()));
    for (k, v) in &keeps {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后 {k} 读错"
        );
    }
    drop(db);
    let db = DB::open(o).unwrap();
    assert_eq!(db.get(b"big").unwrap().as_deref(), Some(small.as_slice()));
    for (k, v) in &keeps {
        assert_eq!(
            db.get(k.as_bytes()).unwrap().as_deref(),
            Some(v.as_slice()),
            "重开后 {k} 读错"
        );
    }
}
