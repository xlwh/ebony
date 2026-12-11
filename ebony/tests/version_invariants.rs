//! 04 篇 §1 的 **L2 / L3** 两条不变量（在 `Version` 层可直接验证的部分）。
//!
//! - **L2**：L0 文件之间可重叠；同一 key 的多版本按"成功 flush 顺序"决定新旧，
//!   读侧以 **seqno 最大者**为准，**不依赖文件在 `files` 向量里的顺序**。
//! - **L3**：一个 `Version` 一旦发布即**不可变**；任何修改都产出新 `Version`。
//!
//! L1（层内不重叠）见 `ebony/tests/l1_invariant.rs`，L4/L6 见
//! `ebony/tests/l_invariants.rs`，L5 在本 API 形态下不适用（DD-058）。

use ebony::lsm::version::Version;
use ebony::types::version_edit::{FileMeta, VersionEdit};

fn meta(sst_id: u64, seqno_max: u64) -> FileMeta {
    FileMeta {
        sst_id,
        file_size: 1024,
        level: 0,
        flags: 0,
        smallest_key: format!("k{sst_id:03}").into_bytes(),
        largest_key: format!("k{sst_id:03}z").into_bytes(),
        seqno_min: seqno_max.saturating_sub(1),
        seqno_max,
        entry_count: 1,
        deleted_count: 0,
        vlog_live_bytes: 0,
    }
}

/// L2：`l0_sorted()` 必须按 `seqno_max` 降序，**与插入顺序无关**。
///
/// 这条是 DD-015 的直接后果：SST entry 不含 seqno，读路径靠"先查谁"决定新鲜度。
/// 如果排序依赖插入顺序（而不是 seqno），那么 manifest 回放顺序、compaction
/// 产出的文件顺序一变，读就可能拿到旧值 —— 而且是**静默错值**。
#[test]
fn l2_l0_order_is_by_seqno_not_insertion_order() {
    let cases: Vec<Vec<(u64, u64)>> = vec![
        // (sst_id, seqno_max)，三种插入顺序
        vec![(1, 10), (2, 30), (3, 20)],
        vec![(3, 20), (1, 10), (2, 30)],
        vec![(2, 30), (3, 20), (1, 10)],
    ];
    for (idx, files) in cases.iter().enumerate() {
        let mut v = Version::new();
        for (id, seq) in files {
            v.apply(&VersionEdit::AddFile(meta(*id, *seq)));
        }
        let got: Vec<u64> = v.l0_sorted().iter().map(|f| f.sst_id).collect();
        assert_eq!(
            got,
            vec![2, 3, 1],
            "第 {idx} 种插入顺序下 l0_sorted 必须仍按 seqno 降序（30, 20, 10）"
        );
    }
}

/// L2：`seqno_max` 相同时用 `sst_id` 降序兜底（后分配 id 的文件更新）。
#[test]
fn l2_ties_broken_by_sst_id_desc() {
    let mut v = Version::new();
    v.apply(&VersionEdit::AddFile(meta(5, 42)));
    v.apply(&VersionEdit::AddFile(meta(9, 42)));
    let got: Vec<u64> = v.l0_sorted().iter().map(|f| f.sst_id).collect();
    assert_eq!(got, vec![9, 5], "seqno 相同时后写的 sst_id 必须排在前面");
}

/// L3：对 `Version` 的修改只作用于自身，**已发布的克隆快照不受影响**。
#[test]
fn l3_published_version_snapshot_is_immutable() {
    let mut v = Version::new();
    v.apply(&VersionEdit::AddFile(meta(1, 10)));
    v.apply(&VersionEdit::AddFile(meta(2, 20)));
    let published = v.clone();

    // 继续改 v（模拟 flush / compaction 提交）
    v.apply(&VersionEdit::AddFile(meta(3, 30)));
    v.apply(&VersionEdit::DelFile {
        level: 0,
        sst_id: 1,
    });

    assert_eq!(published.files.len(), 2, "已发布快照的文件数不得变化");
    assert_eq!(
        published.files.iter().map(|f| f.sst_id).collect::<Vec<_>>(),
        vec![1, 2],
        "已发布快照的文件集合不得变化"
    );
    assert_eq!(
        v.files.iter().map(|f| f.sst_id).collect::<Vec<_>>(),
        vec![2, 3],
        "新版本应包含新增文件并去掉被删文件"
    );
}

/// L3 的补充：同一个 edit 重复应用必须**幂等**（崩溃后重复回放的场景）。
#[test]
fn l3_replaying_same_edit_is_idempotent() {
    let mut v = Version::new();
    let e = VersionEdit::AddFile(meta(7, 70));
    v.apply(&e);
    let once = v.clone();
    v.apply(&e);
    assert_eq!(once, v, "重复 AddFile 同一文件不得改变状态");

    let del = VersionEdit::DelFile {
        level: 0,
        sst_id: 7,
    };
    v.apply(&del);
    let after_del = v.clone();
    v.apply(&del);
    assert_eq!(after_del, v, "重复 DelFile 不存在的文件不得报错或改变状态");
}
