//! 目录锁（DD-093）：两个句柄抢同一目录必须分出胜负，且只读/写互斥。
//!
//! `flock` 的锁挂在 open file description 上，**同进程的两个 fd 也会互斥**，
//! 因此这里不需要真的起两个进程就能覆盖生产上最危险的那条路径。

use ebony::{Error, Options, DB};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ebony-lock-test-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn open(dir: &Path) -> Result<DB, Error> {
    DB::open(Options::new(dir))
}

fn open_ro(dir: &Path) -> Result<DB, Error> {
    let mut o = Options::new(dir);
    o.read_only = true;
    DB::open(o)
}

#[test]
fn writer_blocks_writer_and_reader() {
    let d = tmp("exclusive");
    let a = open(&d).expect("首个写者应成功");

    assert!(
        matches!(open(&d), Err(Error::Locked(_))),
        "第二个写者必须被拒"
    );
    assert!(
        matches!(open_ro(&d), Err(Error::Locked(_))),
        "写者持锁时只读也必须被拒"
    );

    drop(a);
    // 写者关闭后，两种打开都应成功。
    let b = open(&d).expect("写者关闭后应能重新打开");
    drop(b);
    let c = open_ro(&d).expect("写者关闭后应能只读打开");
    drop(c);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn readers_share_but_block_writer() {
    let d = tmp("shared");
    // 先由写者把库建出来，否则只读打开会遇到"库不存在"。
    drop(open(&d).unwrap());

    let a = open_ro(&d).expect("第一个读者");
    let b = open_ro(&d).expect("第二个读者应与第一个共存");
    assert!(
        matches!(open(&d), Err(Error::Locked(_))),
        "读者持锁期间写者必须被拒"
    );
    drop(a);
    drop(b);
    open(&d).expect("读者全部关闭后写者应成功");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn timeout_polls_then_reports_locked() {
    let d = tmp("timeout");
    let _a = open(&d).unwrap();

    let mut o = Options::new(&d);
    o.lock_timeout = Duration::from_millis(60);
    let t = Instant::now();
    let r = DB::open(o);
    let waited = t.elapsed();
    assert!(matches!(r, Err(Error::Locked(_))), "{r:?}");
    assert!(
        waited >= Duration::from_millis(50),
        "应真的等过一段时间，实际 {waited:?}"
    );

    // 默认（lock_timeout = 0）必须立即失败，而不是静默卡住。
    let t2 = Instant::now();
    assert!(matches!(open(&d), Err(Error::Locked(_))));
    assert!(
        t2.elapsed() < Duration::from_millis(50),
        "默认必须 fail-fast，实际 {:?}",
        t2.elapsed()
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn missing_dir_without_create_is_io_not_corrupt() {
    let d = tmp("missing").join("nope");
    let mut o = Options::new(&d);
    o.create_if_missing = false;
    let err = DB::open(o).expect_err("不存在的库不应被创建");
    assert_eq!(err.code().as_i32(), 1, "应归类为 IO：{err}");
    assert!(!d.exists(), "create_if_missing=false 不得凭空建目录");
    let _ = std::fs::remove_dir_all(d.parent().unwrap());
}
