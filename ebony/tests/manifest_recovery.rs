//! 06 篇 §11 的四条验收项（manifest / 恢复）：
//!
//! 1. **先 fsync 后发布**：fsync 被丢弃时，崩溃后该 edit 不得可见；
//! 2. **snapshot 滚动等价**：1024 条触发滚动后，回放结果与连续追加等价；
//! 3. **`CURRENT` 缺失**：能从目录扫描恢复，多个 `MANIFEST-n` 时选**最大可校验者**；
//! 4. **尾部撕裂可启动 / 中间空洞必须失败**。
//!
//! 其余恢复项（SST 缺失、WAL 重放、段长度截断）在 `ebony/tests/recovery.rs`。

use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::lsm::manifest::{manifest_file_name, read_current, recover, write_current, Manifest};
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
            std::env::temp_dir().join(format!("ebony-mrec-{}-{}-{}", std::process::id(), tag, n));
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

fn file_meta(sst_id: u64) -> FileMeta {
    FileMeta {
        sst_id,
        file_size: 4096,
        level: 0,
        flags: 0,
        smallest_key: format!("k{sst_id:05}").into_bytes(),
        largest_key: format!("k{sst_id:05}").into_bytes(),
        seqno_min: sst_id,
        seqno_max: sst_id,
        entry_count: 1,
        deleted_count: 0,
        vlog_live_bytes: 0,
    }
}

fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

// ---------------------------------------------------------------------------
// 1) 先 fsync 后发布
// ---------------------------------------------------------------------------

/// `append()` 的顺序必须是 **pwrite → fsync → 才算提交**。
///
/// 手段：先正常落一条 edit（fsync 成功），然后让**之后所有 fsync 都被丢弃**，
/// 再落一条，最后模拟掉电（截断到最后一个成功 fsync 的长度）。
/// 断言：第一条可见，第二条**不可见** —— 若实现把"发布"放在 fsync 之前，
/// 第二条就会带着未落盘的状态被恢复出来（脏状态）。
#[test]
fn edit_visible_only_after_fsync() {
    let d = TempDir::new("fsync");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let io: Arc<dyn IoBackend> = Arc::clone(&fs) as Arc<dyn IoBackend>;

    let v = Version::new();
    let mut m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
    m.append(&VersionEdit::AddFile(file_meta(1))).unwrap();

    // 从这里开始 fsync 全部被丢弃
    fs.arm(FaultConfig {
        drop_fsync_after_n: Some(0),
        ..FaultConfig::none()
    });
    m.append(&VersionEdit::AddFile(file_meta(2))).unwrap();
    drop(m);

    fs.simulate_crash().unwrap();

    let r = recover(&*clean(), d.dir()).unwrap().expect("应能恢复");
    assert!(
        r.version.file(1).is_some(),
        "fsync 成功的那条 edit 必须可见"
    );
    assert!(
        r.version.file(2).is_none(),
        "fsync 被丢弃的 edit 在掉电后**不得可见**（先 fsync 后发布）"
    );
}

// ---------------------------------------------------------------------------
// 2) snapshot 滚动等价
// ---------------------------------------------------------------------------

/// 1024 条 edit 触发滚动后，恢复结果必须与"连续追加 1200 条"完全等价。
///
/// 滚动会把"当前全量状态"写成快照 + 重新计数；只要快照少写/多写一条 edit，
/// 两边版本就会不等 —— 这类偏差在真实库里表现为"重启后少几个文件"。
#[test]
fn snapshot_roll_equals_continuous_appends() {
    const TOTAL: u64 = 1200;

    // A：单个 manifest 连续追加，不滚动
    let da = TempDir::new("noroll");
    {
        let io = clean();
        let mut v = Version::new();
        let mut m = Manifest::create(Arc::clone(&io), da.dir(), 1, &v).unwrap();
        for i in 0..TOTAL {
            let e = VersionEdit::AddFile(file_meta(i + 1));
            m.append(&e).unwrap();
            v.apply(&e);
        }
    }
    let a = recover(&*clean(), da.dir()).unwrap().unwrap();

    // B：同一串 edit，但在达到阈值时滚动一次
    let db = TempDir::new("roll");
    {
        let io = clean();
        let mut v = Version::new();
        let mut m = Manifest::create(Arc::clone(&io), db.dir(), 1, &v).unwrap();
        for i in 0..TOTAL {
            let e = VersionEdit::AddFile(file_meta(i + 1));
            m.append(&e).unwrap();
            v.apply(&e);
            if m.should_roll() {
                m.roll(&v).unwrap();
            }
        }
    }
    let b = recover(&*clean(), db.dir()).unwrap().unwrap();

    assert_ne!(a.number, b.number, "B 应确实滚动过（否则本用例没测到滚动）");
    assert_eq!(
        a.version, b.version,
        "滚动后的回放结果必须与连续追加完全等价"
    );
    assert_eq!(a.version.level_file_count(0), TOTAL as usize);
}

// ---------------------------------------------------------------------------
// 3) CURRENT 缺失 → 目录扫描
// ---------------------------------------------------------------------------

/// `CURRENT` 缺失时，从目录里挑**最大且可解析**的 `MANIFEST-n`，并修好 `CURRENT`。
#[test]
fn missing_current_recovers_largest_valid_manifest() {
    let d = TempDir::new("nocurrent");
    let io = clean();

    // 造两代：MANIFEST-1（5 个文件）与 MANIFEST-7（3 个文件）
    let mut v1 = Version::new();
    for i in 1..=5u64 {
        v1.apply(&VersionEdit::AddFile(file_meta(i)));
    }
    let _m1 = Manifest::create(Arc::clone(&io), d.dir(), 1, &v1).unwrap();
    let mut v7 = Version::new();
    for i in 1..=3u64 {
        v7.apply(&VersionEdit::AddFile(file_meta(i)));
    }
    let _m7 = Manifest::create(Arc::clone(&io), d.dir(), 7, &v7).unwrap();
    drop(_m1);
    drop(_m7);

    // 删掉 CURRENT，模拟"目录被部分复制/清理脚本误删"
    std::fs::remove_file(d.dir().join("CURRENT")).unwrap();
    assert_eq!(read_current(&*io, d.dir()).unwrap(), None);

    let r = recover(&*io, d.dir())
        .unwrap()
        .expect("CURRENT 缺失时应能靠扫描恢复");
    assert_eq!(r.number, 7, "必须选**最大**的一代（DD-061）");
    assert_eq!(r.version.level_file_count(0), 3);
    assert_eq!(
        read_current(&*io, d.dir()).unwrap(),
        Some(7),
        "恢复后必须把 CURRENT 修好，避免每次打开都扫描"
    );
}

/// 最大的一代**不可解析**时必须跳过它，退回次大者。
///
/// 现实场景：滚动到一半崩溃，`MANIFEST-9` 只写了个坏头。
#[test]
fn unparsable_largest_manifest_is_skipped() {
    let d = TempDir::new("skipbad");
    let io = clean();

    let mut v1 = Version::new();
    for i in 1..=4u64 {
        v1.apply(&VersionEdit::AddFile(file_meta(i)));
    }
    let _m1 = Manifest::create(Arc::clone(&io), d.dir(), 1, &v1).unwrap();
    drop(_m1);
    // 造一个"编号更大但坏掉"的 MANIFEST-9
    std::fs::write(d.dir().join(manifest_file_name(9)), b"\x00\x01\x02broken").unwrap();
    std::fs::remove_file(d.dir().join("CURRENT")).unwrap();

    let r = recover(&*io, d.dir())
        .unwrap()
        .expect("应跳过坏的那代，退回可解析的 MANIFEST-1");
    assert_eq!(r.number, 1, "必须选**可校验**的最大代，而不是单纯最大编号");
    assert_eq!(r.version.level_file_count(0), 4);
}

/// 一个 manifest 都没有时，`recover` 必须返回 `None`（空库），而不是报错。
#[test]
fn no_manifest_at_all_is_empty_db() {
    let d = TempDir::new("empty");
    let io = clean();
    assert!(recover(&*io, d.dir()).unwrap().is_none());
}

// ---------------------------------------------------------------------------
// 4) 尾部撕裂 vs 中间空洞
// ---------------------------------------------------------------------------

/// 尾部半条 edit（崩溃常态）→ 允许截断并启动，`had_tail_error = true`。
#[test]
fn torn_tail_is_truncated_and_openable() {
    let d = TempDir::new("torn");
    let io = clean();
    {
        let mut v = Version::new();
        let mut m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
        for i in 0..8u64 {
            let e = VersionEdit::AddFile(file_meta(i + 1));
            m.append(&e).unwrap();
            v.apply(&e);
        }
    }
    // 砍掉最后 3 字节，模拟"写到一半掉电"
    let p = d.dir().join(manifest_file_name(1));
    let data = std::fs::read(&p).unwrap();
    std::fs::write(&p, &data[..data.len() - 3]).unwrap();

    let r = recover(&*io, d.dir())
        .unwrap()
        .expect("尾部撕裂必须仍能启动");
    assert!(r.had_tail_error, "应标记出尾部错误以便上层截断");
    assert!(
        r.version.level_file_count(0) >= 7,
        "截断点之前的 edit 必须全部生效，实际 {}",
        r.version.level_file_count(0)
    );
    assert!(r.valid_end < data.len() as u64, "valid_end 必须落在截断点");
}

/// 中间空洞（损坏点之后还有有效记录）→ 必须 `RecoveryFailed`。
///
/// 若这里静默截断，就会丢掉损坏点**之后**已提交的 edit —— 静默数据丢失。
#[test]
fn middle_hole_fails_recovery() {
    let d = TempDir::new("hole");
    let io = clean();
    {
        let mut v = Version::new();
        let mut m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
        for i in 0..10u64 {
            let e = VersionEdit::AddFile(file_meta(i + 1));
            m.append(&e).unwrap();
            v.apply(&e);
        }
    }
    // 在第 5 条记录的 payload 中间翻一个字节（CRC 必然不符），后面仍有有效记录
    let p = d.dir().join(manifest_file_name(1));
    let mut data = std::fs::read(&p).unwrap();
    let header = 8usize; // MANIFEST_HEADER
                         // 前 4 条记录的总长（每条 = 1 + 4 + payload + 4）
    let mut off = header;
    for _ in 0..4 {
        let len = u32::from_le_bytes([data[off + 1], data[off + 2], data[off + 3], data[off + 4]])
            as usize;
        off += 5 + len + 4;
    }
    // 现在 off 指向第 5 条记录起点；改它 payload 里的一个字节
    let payload_at = off + 5 + 3;
    data[payload_at] ^= 0xFF;
    std::fs::write(&p, &data).unwrap();

    let err = recover(&*io, d.dir()).expect_err("中间空洞必须恢复失败");
    let msg = format!("{err}");
    assert!(
        msg.contains("中间") || msg.contains("损坏") || msg.contains("manifest"),
        "错误信息应指明中间损坏，实际：{msg}"
    );
}

/// `CURRENT` 存在但指向不存在的文件 → 必须报错，**不得**回退到更老的代。
///
/// 回退等于静默丢掉 CURRENT 之后提交的全部 edit。
#[test]
fn dangling_current_does_not_fall_back() {
    let d = TempDir::new("dangling");
    let io = clean();
    let mut v = Version::new();
    v.apply(&VersionEdit::AddFile(file_meta(1)));
    let _m = Manifest::create(Arc::clone(&io), d.dir(), 1, &v).unwrap();
    drop(_m);

    write_current(&*io, d.dir(), 42).unwrap(); // 指向不存在的代
    let err = recover(&*io, d.dir()).expect_err("CURRENT 指向缺失文件必须报错");
    let msg = format!("{err}");
    assert!(
        msg.contains("CURRENT") || msg.contains("不存在"),
        "错误信息应指明 CURRENT 问题，实际：{msg}"
    );
}
