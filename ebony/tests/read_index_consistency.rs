//! DD-091 集成级回归：`Version` 的 `by_level` 预排序索引必须与
//! 旧口径（`files_at_level`/`l0_sorted` 逐次 filter+sort）完全一致，
//! 且经过真实的 flush/compaction（AddFile/DelFile 交错）后读路径仍然正确。
//!
//! 背景：`Core::lookup_inner` 曾对每层每次 get 都重建+排序+克隆文件列表，
//! 未命中读 ~28% 耗在这上面；修复后走预排序索引（零分配、零排序、零克隆）。
//! 本测试锁死两件事：索引序不漂移、索引内容不与 `files` 失同步。

use ebony::lsm::version::Version;
use ebony::types::version_edit::{FileMeta, VersionEdit};
use ebony::{Options, DB};

fn meta(sst_id: u64, level: u8, seqno_max: u64, smallest: &str) -> FileMeta {
    FileMeta {
        sst_id,
        file_size: 1024,
        level,
        flags: 0,
        smallest_key: smallest.as_bytes().to_vec(),
        largest_key: smallest.as_bytes().to_vec(),
        seqno_min: 1,
        seqno_max,
        entry_count: 10,
        deleted_count: 0,
        vlog_live_bytes: 0,
    }
}

/// **牙齿**：Add/Del 交错后，索引序必须与逐次计算的旧口径一致。
/// 任何一侧排序口径漂移、或 DelFile 后索引失同步，本测试都会变红。
#[test]
fn level_idx_stays_consistent_through_add_del_churn() {
    let mut v = Version::new();
    // 乱序写 L0（seqno 各异）与 L1/L3（smallest_key 乱序）
    for (id, seq) in [(5u64, 30u64), (2, 90), (9, 60), (4, 90)] {
        v.apply(&VersionEdit::AddFile(meta(id, 0, seq, "k")));
    }
    for (id, k) in [(11u64, "m"), (12, "a"), (13, "z")] {
        v.apply(&VersionEdit::AddFile(meta(id, 1, 5, k)));
    }
    v.apply(&VersionEdit::AddFile(meta(30, 3, 5, "b")));
    v.apply(&VersionEdit::AddFile(meta(31, 3, 5, "c")));

    // 删掉再添加，模拟 compaction 的 DelFile+AddFile 交错
    v.apply(&VersionEdit::DelFile {
        level: 0,
        sst_id: 2,
    });
    v.apply(&VersionEdit::AddFile(meta(40, 0, 200, "k")));

    for level in 0u8..=4 {
        let legacy: Vec<u64> = if level == 0 {
            v.l0_sorted().iter().map(|f| f.sst_id).collect()
        } else {
            v.files_at_level(level).iter().map(|f| f.sst_id).collect()
        };
        let via_idx: Vec<u64> = v
            .level_idx(level)
            .iter()
            .map(|&i| v.file_at(i).sst_id)
            .collect();
        assert_eq!(legacy, via_idx, "层 {level} 的索引序与旧口径不一致");
    }

    // L0 的语义不变：新文件（seqno_max 最大）在前
    let l0: Vec<u64> = v
        .level_idx(0)
        .iter()
        .map(|&i| v.file_at(i).sst_id)
        .collect();
    // seq 200 的 40 最新；seq 90 有 4 和 2（2 已删）；同号 sst_id 降序 ⇒ 4 在 9 前
    assert_eq!(
        l0,
        vec![40, 4, 9, 5],
        "L0 应按 seqno_max 降序（同号 sst_id 降序）"
    );
}

/// **端到端**：真实 DB 上多轮 flush 与 compaction 之后，全部键仍可读回
/// ——覆盖 AddFile/DelFile 驱动的索引重建在真实序列下的正确性。
#[test]
fn reads_survive_index_rebuild_across_flush_and_compaction() {
    let dir = std::env::temp_dir().join(format!("ebony-dd091-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.write_buffer_bytes = 64 * 1024; // 极小 memtable：几批就 flush、快速造出 L0 文件
    o.levels.l0_soft_files = 2; // 触发 compaction，制造 Add/Del 交错
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 6;
    let db = DB::open(o).expect("open");

    // 三轮，每轮 200 键 × 256B：跨多轮 flush，层级结构反复变化
    for round in 0..3u64 {
        for i in 0..200u64 {
            let k = format!("r{round:02}-k{i:06}");
            db.put(k.as_bytes(), &vec![b'x'; 256]).unwrap();
        }
        db.flush().unwrap();
    }
    // 手动再压一轮区间，制造更多 DelFile+AddFile
    db.compact_range(b"r", b"z").unwrap();

    // 全量读回：任何一个键丢了/错了都会暴露索引失同步
    for round in 0..3u64 {
        for i in 0..200u64 {
            let k = format!("r{round:02}-k{i:06}");
            let got = db.get(k.as_bytes()).expect("get 不应报错");
            assert_eq!(
                got.as_deref().map(|v| v.len()),
                Some(256usize),
                "键 {k} 读取失败 —— 索引与文件集失同步"
            );
        }
    }
    // 未命中路径也验证一次（level_idx 遍历到底不 panic）
    assert!(db.get(b"zzz-missing").unwrap().is_none());

    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
