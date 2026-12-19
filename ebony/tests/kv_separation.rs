//! P3 端到端：KV 分离（大 value 走 vLog）与 GC。
//!
//! 覆盖 05 篇的核心语义：
//!
//! - `value.len() > inline_max_bytes` 的值写进 vLog，LSM 里只留 16B `ValueRef`；
//! - 读路径能跨"memtable / SST / vLog"还原 value；
//! - 覆盖写产生的垃圾能被 GC 回收，**回收后所有存活数据仍可读**；
//! - 重启后 vLog 段元数据从 manifest 恢复，读路径照常工作；
//! - 段滚动（多个段）与段内 entry 跨段边界都正确。

use ebony::{Options, DB};
use std::collections::BTreeMap;
use std::path::Path;

mod common;
use common::TempDir;

/// 目录下以 `suffix` 结尾的文件数。
fn count_files(dir: &Path, suffix: &str) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(suffix))
        .count()
}

/// 开启 KV 分离的小参数配置。
fn vlog_opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.vlog_enabled = true;
    o.inline_max_bytes = 64; // 超过 64B 走 vLog
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.sync_writes = false;
    o.target_file_bytes = 8 * 1024; // 必须 >= block_bytes
                                    // 规则 8 要求 >= 16×target_file_bytes = 128KB，取最小值便于在测试里触发滚动
    o.vlog_segment_bytes = 128 * 1024;
    o.vlog_gc_threshold = 0.20;
    o.vlog_gc_min_bytes = 0; // 测试里允许立即触发
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 2;
    o
}

fn big_value(i: u64, len: usize) -> Vec<u8> {
    let mut v = vec![(i % 251) as u8; len];
    v[..8].copy_from_slice(&i.to_le_bytes());
    v
}

#[test]
fn large_values_go_to_vlog_and_read_back() {
    let d = TempDir::new("basic");
    let db = DB::open(vlog_opts(d.path())).unwrap();

    db.put(b"small", b"tiny").unwrap(); // 内联
    let large = big_value(1, 4096);
    db.put(b"large", &large).unwrap(); // 走 vLog

    assert_eq!(db.get(b"small").unwrap().as_deref(), Some(&b"tiny"[..]));
    assert_eq!(db.get(b"large").unwrap().as_deref(), Some(&large[..]));

    // vLog 里应有数据（live > 0）
    assert!(
        db.vlog_stats().global_live() > 0,
        "大 value 应写进 vLog，实际 live={}",
        db.vlog_stats().global_live()
    );
    assert_eq!(count_files(d.path(), ".vlog"), 1, "应只有一个活跃段");

    // flush 之后（值只在 SST 的 ref 里）仍然可读
    db.flush().unwrap();
    assert_eq!(db.get(b"large").unwrap().as_deref(), Some(&large[..]));

    // 重启后从 manifest 恢复段元数据，读路径照常
    drop(db);
    let db = DB::open(vlog_opts(d.path())).unwrap();
    assert_eq!(db.get(b"large").unwrap().as_deref(), Some(&large[..]));
    assert_eq!(db.get(b"small").unwrap().as_deref(), Some(&b"tiny"[..]));
}

#[test]
fn small_values_stay_inline() {
    let d = TempDir::new("inline");
    let db = DB::open(vlog_opts(d.path())).unwrap();
    for i in 0..50u64 {
        db.put(format!("k{i:03}").as_bytes(), b"short").unwrap();
    }
    // 全部内联 → vLog 里没有数据
    assert_eq!(db.vlog_stats().global_live(), 0, "小 value 不应进 vLog");
    assert_eq!(count_files(d.path(), ".vlog"), 0);
    for i in 0..50u64 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"short"[..])
        );
    }
}

#[test]
fn segment_rollover_keeps_all_values_readable() {
    let d = TempDir::new("rollover");
    let db = DB::open(vlog_opts(d.path())).unwrap();
    // 段 64KB，每条 4KB → 约 16 条/段；写 60 条 → 多段
    let mut expect = BTreeMap::new();
    for i in 0..60u64 {
        let v = big_value(i, 4096);
        db.put(format!("k{i:03}").as_bytes(), &v).unwrap();
        expect.insert(format!("k{i:03}").into_bytes(), v);
    }
    assert!(
        count_files(d.path(), ".vlog") >= 2,
        "应滚动出多个段，实际 {}",
        count_files(d.path(), ".vlog")
    );
    for (k, v) in &expect {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "key 丢失"
        );
    }
}

#[test]
fn gc_reclaims_garbage_and_keeps_live_data() {
    let d = TempDir::new("gc");
    let db = DB::open(vlog_opts(d.path())).unwrap();

    // 同一批 key 反复覆盖 → 大量垃圾
    for round in 0..5u64 {
        for i in 0..10u64 {
            db.put(
                format!("k{i:03}").as_bytes(),
                &big_value(round * 100 + i, 4096),
            )
            .unwrap();
        }
    }
    // 最新值
    let mut expect = BTreeMap::new();
    for i in 0..10u64 {
        expect.insert(
            format!("k{i:03}").into_bytes(),
            big_value(4 * 100 + i, 4096),
        );
    }
    for (k, v) in &expect {
        assert_eq!(db.get(k).unwrap().as_deref(), Some(v.as_slice()));
    }

    let before_live = db.vlog_stats().global_live();
    let before_files = count_files(d.path(), ".vlog");
    assert!(before_files >= 1);

    // 跑一轮 GC
    let out = db.gc_once().unwrap();
    let out = out.expect("有垃圾应能选到候选段");
    assert!(out.scanned_entries > 0);
    assert!(out.dead);

    // GC 之后所有存活数据仍可读
    for (k, v) in &expect {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后 {k:?} 读错"
        );
    }
    // 段文件数不应增加（搬移可能新增活跃段，但被回收的段已删除）
    assert!(
        count_files(d.path(), ".vlog") <= before_files + 1,
        "GC 后段数异常：{} → {}",
        before_files,
        count_files(d.path(), ".vlog")
    );
    // live 字节数应保持在合理范围（不会因为搬移而暴涨）
    let after_live = db.vlog_stats().global_live();
    assert!(
        after_live <= before_live * 2 + 8192,
        "GC 后 live 异常增长：{before_live} → {after_live}"
    );
}

#[test]
fn gc_probes_oldest_segment_when_stats_undercount() {
    // 这是「覆盖写大 value」的最典型形态：旧 value 的 ref 早已随 flush 进了 SST，
    // 写路径再也看不见它，于是 VlogStats 的 discardable 不增长（DD-009 的保守
    // 口径）。若 GC 只信统计，这里会永远选不到候选、空间只增不减。
    let d = TempDir::new("gc-probe");
    let db = DB::open(vlog_opts(d.path())).unwrap();

    // 第一轮：写 + flush，让这批 ref 离开 memtable
    // （每条约 4KB，段 128KB ⇒ 必须写到 60 条以上才会滚出第二个段，
    //  否则唯一活跃段被 exclude，没有可探测的 sealed 段）
    for i in 0..60u64 {
        db.put(format!("k{i:03}").as_bytes(), &big_value(i, 4096))
            .unwrap();
    }
    db.flush().unwrap();
    // 再写一批并 flush，把 memtable 清空
    for i in 60..120u64 {
        db.put(format!("k{i:03}").as_bytes(), &big_value(i, 4096))
            .unwrap();
    }
    db.flush().unwrap();

    // 第二轮：覆盖前 10 个 key → 它们的旧 value 变成垃圾，但统计数不到
    for i in 0..10u64 {
        db.put(format!("k{i:03}").as_bytes(), &big_value(1000 + i, 4096))
            .unwrap();
    }
    db.flush().unwrap();

    let mut reclaimed = 0usize;
    for _ in 0..8 {
        if db.gc_once().unwrap().is_some() {
            reclaimed += 1;
        }
    }
    assert!(
        reclaimed > 0,
        "统计口径低估垃圾时，探测兜底必须仍能回收（否则空间永不回收）"
    );

    // 回收之后所有存活数据必须完好
    for i in 0..10u64 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(big_value(1000 + i, 4096).as_slice()),
            "探测兜底回收后 k{i:03} 读错"
        );
    }
    for i in 10..120u64 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(big_value(i, 4096).as_slice()),
            "探测兜底不应误删未覆盖的 k{i:03}"
        );
    }
}

#[test]
fn gc_repeated_rounds_do_not_lose_data() {
    let d = TempDir::new("gcloop");
    let db = DB::open(vlog_opts(d.path())).unwrap();
    let mut expect: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    for round in 0..8u64 {
        for i in 0..6u64 {
            let k = format!("k{i:02}").into_bytes();
            let v = big_value(round * 10 + i, 2048);
            db.put(&k, &v).unwrap();
            expect.insert(k, v);
        }
        // 每轮都尝试 GC
        let _ = db.gc_once().unwrap();
        for (k, v) in &expect {
            assert_eq!(
                db.get(k).unwrap().as_deref(),
                Some(v.as_slice()),
                "round={round} key={:?} 读错",
                String::from_utf8_lossy(k)
            );
        }
    }
}

#[test]
fn reopen_after_gc_keeps_manifest_consistent() {
    let d = TempDir::new("reopen");
    {
        let db = DB::open(vlog_opts(d.path())).unwrap();
        for round in 0..4u64 {
            for i in 0..8u64 {
                db.put(
                    format!("k{i:02}").as_bytes(),
                    &big_value(round * 10 + i, 3000),
                )
                .unwrap();
            }
        }
        let _ = db.gc_once().unwrap();
        db.flush().unwrap();
    }
    // 重启：manifest 里的段元数据必须与磁盘一致，读路径正常
    let db = DB::open(vlog_opts(d.path())).unwrap();
    for i in 0..8u64 {
        let want = big_value(3 * 10 + i, 3000);
        assert_eq!(
            db.get(format!("k{i:02}").as_bytes()).unwrap().as_deref(),
            Some(want.as_slice()),
            "重启后 k{i:02} 读错"
        );
    }
}

#[test]
fn mixed_workload_matches_model_with_vlog() {
    let d = TempDir::new("diff");
    let db = DB::open(vlog_opts(d.path())).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    // 确定性伪随机
    let mut x: u64 = 0x1234_5678_9ABC_DEF0;
    let mut next = || {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    for step in 0..300u64 {
        let k = format!("k{:02}", next() % 12).into_bytes();
        match next() % 10 {
            0..=6 => {
                // 大小混合：小值内联、大值走 vLog
                let len = if next() % 3 == 0 {
                    8
                } else {
                    1024 + (next() % 3000) as usize
                };
                let v = big_value(step, len);
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            }
            7..=8 => {
                db.delete(&k).unwrap();
                model.remove(&k);
            }
            _ => {
                db.flush().unwrap();
            }
        }
        if step % 25 == 0 {
            let _ = db.gc_once().unwrap();
        }
        if step % 40 == 0 {
            for (k, v) in &model {
                assert_eq!(
                    db.get(k).unwrap().as_deref(),
                    Some(v.as_slice()),
                    "step={step} key={k:?}"
                );
            }
        }
    }

    // 最终全量比对
    let rows = db.scan().unwrap();
    let expect: Vec<(Vec<u8>, Vec<u8>)> = model.into_iter().collect();
    assert_eq!(rows.len(), expect.len(), "条目数不一致");
    assert_eq!(rows, expect, "最终全量不一致");
}

/// P2：逐条压缩开启后，覆盖写产生的垃圾仍能被 GC 正确回收，存活数据不丢。
///
/// 这里专门盯「判活 / 计量用物理长度」这条不变式：压缩条目的 `ValueRef.len`
/// 是压缩后的物理长度，若 GC 用逻辑长度比 ref 会把存活条目判成垃圾。
#[test]
fn compressed_vlog_survives_gc_and_reopen() {
    let d = TempDir::new("comp_gc");
    let mut o = vlog_opts(d.path());
    o.vlog_compression = 1;
    o.vlog_compression_min_len = 256;

    // 一半随机 + 一半重复：可压缩但只有 ~2x，保证物理字节足以滚段。
    fn mixed_value(seed: u64, len: usize) -> Vec<u8> {
        let mut s = (seed as u32) | 1;
        let mut v: Vec<u8> = (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect();
        v[len / 2..].fill((seed % 251) as u8);
        v
    }

    let db = DB::open(o.clone()).unwrap();
    // 同一批 key 反复覆盖 → 大量垃圾
    let rounds = 10u64;
    for round in 0..rounds {
        for i in 0..10u64 {
            db.put(
                format!("k{i:03}").as_bytes(),
                &mixed_value(round * 100 + i, 4096),
            )
            .unwrap();
        }
    }
    let mut expect = BTreeMap::new();
    for i in 0..10u64 {
        expect.insert(
            format!("k{i:03}").into_bytes(),
            mixed_value((rounds - 1) * 100 + i, 4096),
        );
    }
    let st = db.stats();
    assert!(
        st.vlog_compressed_bytes > 0,
        "应观察到压缩条目：{:?}",
        st.vlog_compression_ratio
    );
    assert!(
        st.vlog_uncompressed_bytes > st.vlog_compressed_bytes,
        "重复字节应压小：{} → {}",
        st.vlog_uncompressed_bytes,
        st.vlog_compressed_bytes
    );

    let out = db.gc_once().unwrap().expect("有垃圾应能选到候选段");
    assert!(out.dead);
    for (k, v) in &expect {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "GC 后读错"
        );
    }

    // 重开：段元数据里的 `vlog_format` 必须让读路径继续解压
    drop(db);
    let db = DB::open(o).unwrap();
    for (k, v) in &expect {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "重开后读错"
        );
    }
}
