//! 11 篇 §5 的 **C8：manifest 快照滚动中（`CURRENT` 未切）**。
//!
//! 为什么单独放在 lsm 层：`roll()` 要累积 `EDITS_PER_SNAPSHOT = 1024` 条 edit
//! 才会触发，在 DB 层跑要写几百次 flush；这里直接在 manifest 层构造，
//! 既精确又快。
//!
//! 期望（11 篇 §5）：崩溃后**用旧 `MANIFEST-n` + 旧日志恢复** —— 新 MANIFEST
//! 已经写完整但 `CURRENT` 还没指过去，属于"无人引用的孤儿"，不得被采用。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::lsm::manifest::{recover, Manifest, EDITS_PER_SNAPSHOT};
use ebony::lsm::version::Version;
use ebony::types::version_edit::{FileMeta, VersionEdit};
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
            std::env::temp_dir().join(format!("ebony-c8-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    fn manifests(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("MANIFEST-"))
            .collect();
        v.sort();
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn file_meta(sst_id: u64) -> FileMeta {
    FileMeta {
        sst_id,
        file_size: 4096,
        level: 0,
        flags: 0,
        smallest_key: format!("k{sst_id:04}").into_bytes(),
        largest_key: format!("k{sst_id:04}").into_bytes(),
        seqno_min: sst_id,
        seqno_max: sst_id,
        entry_count: 1,
        deleted_count: 0,
        vlog_live_bytes: 0,
    }
}

fn faulty(point: CrashPoint) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            crash_at: Some(point),
            ..FaultConfig::none()
        },
    ))
}

fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

#[test]
fn c8_during_snapshot_roll_old_manifest_used() {
    let d = TempDir::new("c8");
    let fs = faulty(CrashPoint::DuringSnapshotRoll);
    let io: Arc<dyn IoBackend> = Arc::clone(&fs) as Arc<dyn IoBackend>;

    // 建库（建库时的初始快照不注入崩溃点）
    let mut v = Version::new();
    let mut m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
    assert_eq!(m.number(), 1);

    // 累积到触发滚动的阈值
    for i in 0..EDITS_PER_SNAPSHOT {
        let fm = file_meta(i);
        let edit = VersionEdit::AddFile(fm.clone());
        m.append(&edit).unwrap();
        v.apply(&edit);
    }
    assert!(m.should_roll(), "应已达到滚动阈值");

    // 滚动到一半崩溃：新 MANIFEST 已写、CURRENT 未切
    let err = m.roll(&v).unwrap_err();
    assert!(
        format!("{err}").contains("injected_crash") || format!("{err}").contains("crash point"),
        "应看到注入的崩溃：{err}"
    );
    drop(m);
    fs.simulate_crash().unwrap();

    // 恢复：必须用**旧** MANIFEST-1（CURRENT 仍指向它）
    let r = recover(&*clean(), d.dir())
        .unwrap()
        .expect("应能恢复到旧世代");
    assert_eq!(r.number, 1, "CURRENT 未切 ⇒ 必须回到旧 MANIFEST");
    assert_eq!(
        r.version.level_file_count(0),
        EDITS_PER_SNAPSHOT as usize,
        "旧 MANIFEST 里的文件元数据必须完整"
    );
    // 文件名是 10 位零填充（`MANIFEST-0000000001`）
    assert!(
        d.manifests()
            .iter()
            .any(|n| n == &format!("MANIFEST-{:010}", 1)),
        "旧 MANIFEST 必须还在：{:?}",
        d.manifests()
    );

    // 恢复后还能继续写（不会因为残留的 MANIFEST-2 就罢工）
    let mut m2 = Manifest::open_existing(clean(), d.dir(), r.number).unwrap();
    m2.append(&VersionEdit::SetSeqno(7)).unwrap();
}

#[test]
fn c8_roll_completes_without_crash() {
    // 对照：不注入时滚动必须成功，且 CURRENT 指向新世代
    let d = TempDir::new("c8-ok");
    let io = clean();
    let mut v = Version::new();
    let mut m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
    for i in 0..EDITS_PER_SNAPSHOT {
        let fm = file_meta(i);
        let edit = VersionEdit::AddFile(fm);
        m.append(&edit).unwrap();
        v.apply(&edit);
    }
    m.roll(&v).unwrap();
    assert_eq!(m.number(), 2);
    drop(m);

    let r = recover(&*io, d.dir()).unwrap().expect("应能恢复");
    assert_eq!(r.number, 2, "滚动成功 ⇒ CURRENT 指向新世代");
    assert_eq!(r.version.level_file_count(0), EDITS_PER_SNAPSHOT as usize);
}
