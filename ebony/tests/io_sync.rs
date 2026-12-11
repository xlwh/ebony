//! 08 篇 §3.2：`fsync_dir` 在 macOS/APFS 上返回 EINVAL 时必须被视为**成功**。
//!
//! 这条不需要故障注入，所以单独成文件 —— 否则整个文件都要挂 `fault-inject` feature，
//! 默认 `cargo test` 就一条都跑不到了。

use ebony::io::{IoBackend, OpenOpts, SyncIo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-iosync-{}-{}-{}", std::process::id(), tag, n));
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

/// 验收项 3：`fsync_dir` 在 macOS 上对目录 `sync_all()` 会返回 EINVAL，
/// 必须被视为**成功**（08 篇 §3.2）；否则每次 flush 都会误报失败。
#[test]
fn fsync_dir_treats_einval_as_success() {
    let d = TempDir::new("dirsync");
    let io = SyncIo::new();
    // macOS/APFS 不支持目录 fsync；实现必须吞掉 EINVAL
    io.fsync_dir(d.dir())
        .expect("目录 fsync 的 EINVAL 必须被视为成功");

    // 真实语义验证：新建文件 + fsync 内容 + fsync 目录后，文件必须可见可读
    let p = d.dir().join("x.bin");
    {
        let f = io.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"hello").unwrap();
        f.fsync(ebony::io::SyncKind::Full).unwrap();
    }
    io.fsync_dir(d.dir()).unwrap();
    assert!(io.exists(&p));
    let f = io.open(&p, OpenOpts::read_only()).unwrap();
    assert_eq!(f.pread(0, 5).unwrap(), b"hello");
}
