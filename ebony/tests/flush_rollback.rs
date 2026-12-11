//! 02 篇 §11：**memtable switch 的回滚点**。
//!
//! flush 的时序是「写 SST → 提交 manifest（含 `SetLogNumber(new_log)`）→ 轮转 WAL
//! → 换新 memtable → 删旧 WAL」。其中任何一步失败，都必须保证：
//! **要么数据仍在旧 WAL/memtable 里（可重放），要么库明确 fail-stop（转只读）**，
//! 绝不能出现"manifest 说从 new_log 重放、但写实际落在旧 WAL"这种静默丢数据。
//!
//! | 回滚点 | 注入方式 | 期望 |
//! |---|---|---|
//! | 新 WAL 创建失败 | 在目标路径放一个**同名目录**（`open` 返回 EISDIR） | 转只读、不丢已 flush 的数据、重启后恢复 |
//! | 目录不可写 / 写失败 | `FaultyFs::pwrite_eio` | flush 报错、memtable 与旧 WAL **原样保留**、可重试成功 |
//!
//! （第三个回滚点「arena 分配失败」见 `readonly_on_alloc.rs`。）

use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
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
            std::env::temp_dir().join(format!("ebony-fr-{}-{}-{}", std::process::id(), tag, n));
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

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o
}

// ---------------------------------------------------------------------------
// 回滚点 1：新 WAL 创建失败
// ---------------------------------------------------------------------------

#[test]
fn wal_rotation_failure_marks_read_only_and_keeps_data() {
    let d = TempDir::new("walrot");
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..20u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }

    // 在目标路径放同名**目录**：`open(create)` 会失败（EISDIR），
    // 从而精确命中「轮转 WAL」这一步（而不是更早的 SST 写）。
    for log in 2..=16u64 {
        std::fs::create_dir_all(d.dir().join(format!("{log:08}.wal"))).unwrap();
    }

    let err = db.flush().expect_err("轮转 WAL 失败时 flush 必须报错");
    let msg = format!("{err}");
    assert!(
        msg.contains("只读") || msg.contains("WAL"),
        "错误应说明只读/WAL 轮转失败：{msg}"
    );

    // 已 flush 的数据必须仍然可读（SST 已提交）
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "flush 失败后 k{i:03} 仍应可读"
        );
    }

    // 必须 fail-stop：后续写立刻失败，不能落到旧 WAL（那会在重启后丢失）
    let e2 = db.put(b"after", b"x").expect_err("转只读后写入必须失败");
    assert!(format!("{e2}").contains("只读"), "应是只读错误：{e2}");
    assert_eq!(
        db.get(b"after").unwrap(),
        None,
        "被拒绝的写不应产生可见数据"
    );

    // 清掉阻塞目录后重启：数据完整、可继续写
    for log in 2..=16u64 {
        let _ = std::fs::remove_dir_all(d.dir().join(format!("{log:08}.wal")));
    }
    drop(db);
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "重启后 k{i:03} 必须完整"
        );
    }
    db.put(b"resumed", b"1").unwrap();
    assert_eq!(
        db.get(b"resumed").unwrap().as_deref(),
        Some(b"1".as_slice())
    );
}

// ---------------------------------------------------------------------------
// 回滚点 2：目录不可写 / 写失败（SST 落盘失败）
// ---------------------------------------------------------------------------

#[test]
fn flush_io_failure_keeps_memtable_and_wal_intact() {
    let d = TempDir::new("iofail");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let io: Arc<dyn IoBackend> = Arc::clone(&fs) as Arc<dyn IoBackend>;
    let db = DB::open_with_io(opts(d.dir()), io).unwrap();

    for i in 0..20u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }

    // 武装写故障：SST 落盘会失败（早于 manifest 提交 ⇒ 没有任何状态被改）
    fs.arm(FaultConfig {
        pwrite_eio: Some(1.0),
        ..FaultConfig::none()
    });
    let err = db.flush().expect_err("写故障下 flush 必须报错");
    assert!(!format!("{err}").is_empty());

    // memtable 与旧 WAL 原样保留：数据仍可读（此时读的是 memtable）
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "flush 失败后 k{i:03} 必须仍可读（memtable 未被清空）"
        );
    }

    // 解除故障后重试：必须成功（说明失败没有留下半截状态）
    fs.arm(FaultConfig::none());
    db.flush().expect("解除故障后 flush 应成功");
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "重试 flush 后 k{i:03} 必须完整"
        );
    }

    // 再重启校验一遍（manifest 与 SST 一致）
    db.close().unwrap();
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice()),
            "重启后 k{i:03} 必须完整"
        );
    }
}

#[test]
fn flush_io_failure_does_not_leave_orphan_sst_in_version() {
    // 回归：SST 写失败后，版本里不得出现"引用了不存在文件"的 AddFile
    let d = TempDir::new("orphan");
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let io: Arc<dyn IoBackend> = Arc::clone(&fs) as Arc<dyn IoBackend>;
    let db = DB::open_with_io(opts(d.dir()), io).unwrap();
    for i in 0..10u32 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }

    fs.arm(FaultConfig {
        pwrite_eio: Some(1.0),
        ..FaultConfig::none()
    });
    let _ = db.flush();

    let stats = db.stats();
    assert_eq!(
        stats.level_files.iter().sum::<usize>(),
        0,
        "SST 写失败后版本里不应有任何文件：{:?}",
        stats.level_files
    );

    // 库里也不能残留 .tmp
    let tmps = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(tmps, 0, "失败的 flush 不应残留 .tmp");
}
