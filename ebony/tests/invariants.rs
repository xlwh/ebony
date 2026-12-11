//! 05 篇 §1 的 **I1 / I2 / I4 / I6** 四条不变量（vLog 层可直接验证的部分）。
//!
//! - **I1**：只有 Active 段接受新 offset 分配；Sealed 段的长度冻结。
//! - **I2**：`committed_len ≤ total_bytes(reserved_len) ≤ seg_size`。
//! - **I4**：`live_bytes + discardable_bytes ≤ total_bytes`。
//! - **I6**：GC 拷贝出的新 entry 与旧 entry **逐字节一致**。
//!
//! I3（unlink 晚于 manifest 提交）与 I5（同一时刻最多一个 GcSource）在
//! `ebony/tests/vlog_invariants.rs` 里以 DB 层行为验证。

use ebony::io::SyncIo;
use ebony::vlog::reader::VlogReader;
use ebony::vlog::stats::VlogStats;
use ebony::vlog::writer::VlogWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-vinv-{}-{}-{}", std::process::id(), tag, n));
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

fn writer(dir: &Path, seg_size: u64) -> VlogWriter {
    VlogWriter::create(Arc::new(SyncIo::new()), dir, seg_size, 1)
}

/// I1：`seal_active()` 之后，被封段的长度**不再变化**，新写入全部落到新段。
///
/// 为什么重要：GC 扫描一段期间如果该段还能追加，扫出来的 live 集合立刻失效
/// （扫到一半又有新 entry 进来）—— 要么漏搬数据，要么搬了错的位置。
#[test]
fn i1_sealed_segment_is_frozen_and_new_writes_go_to_new_segment() {
    let d = TempDir::new("i1");
    let mut w = writer(d.dir(), 64 * 1024);

    // 写到触发滚动为止
    let mut refs = Vec::new();
    let mut rolled = false;
    for i in 0..200u32 {
        let r = w
            .append(format!("k{i:04}").as_bytes(), &[7u8; 1024])
            .unwrap();
        refs.push(r);
        if !w.sealed_segments().is_empty() {
            rolled = true;
            break;
        }
    }
    assert!(rolled, "64KB 段写入 1KB×200 必须触发滚动");

    let sealed_before = w.sealed_segments().to_vec();
    assert_eq!(sealed_before.len(), 1);
    let sealed_id = sealed_before[0].seg_id;

    // 继续写：必须全部落在**新**段，且新段 offset 从 0 重新开始
    let mut new_refs = Vec::new();
    for i in 0..50u32 {
        let r = w
            .append(format!("n{i:04}").as_bytes(), &[9u8; 512])
            .unwrap();
        assert_ne!(
            r.seg_id(),
            sealed_id,
            "封段之后不得再往旧段分配 offset（I1）"
        );
        new_refs.push(r);
    }
    // 新段的第一个 offset 必须是 0。注意"触发滚动的那条 append"本身就已经
    // 落在新段里（rotate 后再写），所以要跨 refs + new_refs 一起找第一条。
    let first_new = refs
        .iter()
        .chain(new_refs.iter())
        .find(|r| r.seg_id() != sealed_id)
        .expect("必然存在落在新段的引用");
    assert_eq!(
        first_new.offset(),
        0,
        "新段的第一个 offset 必须是 0（I1：只有 Active 段分配 offset）"
    );

    // 封段前后的元数据必须逐字段相同（长度冻结）
    let sealed_after = w.sealed_segments();
    assert_eq!(sealed_after.len(), 1, "不应再产生新的封段");
    assert_eq!(
        sealed_after[0].committed_len, sealed_before[0].committed_len,
        "封段的 committed_len 必须冻结（I1）"
    );
    assert_eq!(
        sealed_after[0].total_bytes, sealed_before[0].total_bytes,
        "封段的 reserved_len（total_bytes）必须冻结（I1）"
    );
}

/// I2：任何段的 `committed_len ≤ total_bytes ≤ seg_size`。
///
/// 违反任一侧都会导致读越界（读超出 reserved）或恢复错乱（committed 大于文件）。
#[test]
fn i2_committed_le_reserved_le_segment_size() {
    let d = TempDir::new("i2");
    let seg_size = 64 * 1024u64;
    let mut w = writer(d.dir(), seg_size);

    for i in 0..500u32 {
        let v = vec![(i % 251) as u8; 300];
        w.append(format!("k{i:05}").as_bytes(), &v).unwrap();
        if i % 37 == 0 {
            w.sync().unwrap();
        }
        // 每一步都检查活跃段
        if let Some(m) = w.active_meta() {
            assert!(
                m.committed_len <= m.total_bytes,
                "active: committed {} > reserved {}（I2）",
                m.committed_len,
                m.total_bytes
            );
            assert!(
                m.total_bytes <= seg_size,
                "active: reserved {} > seg_size {}（I2）",
                m.total_bytes,
                seg_size
            );
        }
    }
    // 再检查所有封段
    for m in w.sealed_segments() {
        assert!(
            m.committed_len <= m.total_bytes && m.total_bytes <= seg_size,
            "sealed {}: 违反 I2（committed={}, reserved={}, seg_size={}）",
            m.seg_id,
            m.committed_len,
            m.total_bytes,
            seg_size
        );
    }
    // 封段后再查一次（seal 会 sync，committed 应追平 reserved）
    if let Some(m) = w.seal_active().unwrap() {
        assert_eq!(
            m.committed_len, m.total_bytes,
            "seal 前必须 sync：封段时 committed 应等于 reserved（I2）"
        );
    }
}

/// I4：`live_bytes + discardable_bytes ≤ total_bytes`，即使上层**多报**垃圾。
///
/// 违反的后果是垃圾率 > 1，GC 会认为整段可回收，把活数据当垃圾清掉。
#[test]
fn i4_live_plus_discardable_never_exceeds_total() {
    let mut s = VlogStats::new();
    s.set_total(1, 1000);

    s.add_discardable(1, 400);
    assert_eq!(s.discardable_bytes(1), 400);
    assert_eq!(s.live_bytes(1), 600);
    assert!(s.live_bytes(1) + s.discardable_bytes(1) <= s.total_bytes(1));

    // 多报：总垃圾超过 total 时必须被夹住，而不是让 live 变负/垃圾率 > 1
    s.add_discardable(1, 5_000);
    assert_eq!(s.discardable_bytes(1), 1000, "discardable 必须被夹到 total");
    assert_eq!(s.live_bytes(1), 0, "live 不得下溢");
    assert!(s.live_bytes(1) + s.discardable_bytes(1) <= s.total_bytes(1));
    assert!(s.garbage_ratio(1) <= 1.0, "垃圾率不得超过 1（I4）");

    // set_discardable 同样要夹
    s.set_discardable(1, 9_999);
    assert!(s.discardable_bytes(1) <= s.total_bytes(1));
    assert!(s.live_bytes(1) + s.discardable_bytes(1) <= s.total_bytes(1));

    // total 变小（例如恢复时 committed_len 更小）也必须保持不变量
    s.set_total(1, 300);
    assert!(s.live_bytes(1) + s.discardable_bytes(1) <= s.total_bytes(1));

    // 未知段（没有 total）不得被凭空算成"有存活"
    s.add_discardable(2, 123);
    assert!(s.live_bytes(2) + s.discardable_bytes(2) <= s.total_bytes(2));
}

/// I6：读回的 entry 与写入**逐字节一致**（含空值、含 0 字节的二进制）。
///
/// 这条覆盖的是"编码/解码对称性"：GC 搬移时是"读旧 entry 的 key/value →
/// 原样写新 entry"，只要有一侧多做/少做了 padding 或截断，搬完就变值。
#[test]
fn i6_roundtrip_is_byte_identical() {
    let d = TempDir::new("i6");
    let mut w = writer(d.dir(), 256 * 1024);

    let cases: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"empty".to_vec(), Vec::new()),
        (b"one".to_vec(), vec![0xFF]),
        (b"zeros".to_vec(), vec![0u8; 64]),
        (b"binary".to_vec(), (0u8..=255).collect()),
        (b"big".to_vec(), vec![0xA5; 4096]),
        ("中文键".as_bytes().to_vec(), "中文值".as_bytes().to_vec()),
    ];
    let mut refs = Vec::new();
    for (k, v) in &cases {
        refs.push(w.append(k, v).unwrap());
    }
    w.sync().unwrap();
    let seg_id = w.active_seg_id().unwrap();
    let committed = w.active_meta().unwrap().committed_len;

    let r = VlogReader::new(Arc::new(SyncIo::new()), d.dir());
    for (i, (k, v)) in cases.iter().enumerate() {
        let rf = refs[i];
        // total 是**整条 entry** 的编码长度（含头与对齐填充）
        let total = ebony::types::vlog_entry::encoded_len(k.len(), v.len());
        let (gk, gv) = r
            .read_entry_raw(seg_id, rf.offset(), total)
            .unwrap_or_else(|e| panic!("读回失败（case {i}）: {e}"));
        assert_eq!(&gk, k, "key 必须逐字节一致（I6）");
        assert_eq!(&gv, v, "value 必须逐字节一致（I6，case {i}）");
    }

    // 扫描路径也必须给出同样的字节
    let mut scanned: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    r.scan_segment_streaming(seg_id, committed, |_off, k, v| {
        scanned.push((k.to_vec(), v.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(scanned.len(), cases.len(), "扫描条数必须与写入一致");
    for (i, (k, v)) in cases.iter().enumerate() {
        assert_eq!(&scanned[i].0, k, "扫描 key 必须一致（I6）");
        assert_eq!(&scanned[i].1, v, "扫描 value 必须一致（I6，case {i}）");
    }
}
