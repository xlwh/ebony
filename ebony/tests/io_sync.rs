//! 08 篇 §3.2：`fsync_dir` 在 macOS/APFS 上返回 EINVAL 时必须被视为**成功**。
//!
//! 这条不需要故障注入，所以单独成文件 —— 否则整个文件都要挂 `fault-inject` feature，
//! 默认 `cargo test` 就一条都跑不到了。

use ebony::io::{IoBackend, OpenOpts, SyncIo};

mod common;
use common::TempDir;

/// 验收项 3：`fsync_dir` 在 macOS 上对目录 `sync_all()` 会返回 EINVAL，
/// 必须被视为**成功**（08 篇 §3.2）；否则每次 flush 都会误报失败。
#[test]
fn fsync_dir_treats_einval_as_success() {
    let d = TempDir::new("dirsync");
    let io = SyncIo::new();
    // macOS/APFS 不支持目录 fsync；实现必须吞掉 EINVAL
    io.fsync_dir(d.path())
        .expect("目录 fsync 的 EINVAL 必须被视为成功");

    // 真实语义验证：新建文件 + fsync 内容 + fsync 目录后，文件必须可见可读
    let p = d.path().join("x.bin");
    {
        let f = io.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"hello").unwrap();
        f.fsync(ebony::io::SyncKind::Full).unwrap();
    }
    io.fsync_dir(d.path()).unwrap();
    assert!(io.exists(&p));
    let f = io.open(&p, OpenOpts::read_only()).unwrap();
    assert_eq!(f.pread(0, 5).unwrap(), b"hello");
}
