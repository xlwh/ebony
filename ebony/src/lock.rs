//! 目录独占锁（DD-093）。
//!
//! # 为什么必须有
//!
//! 两个进程同时打开同一目录会**静默写坏**库：各自的 memtable 都以为自己是
//! 唯一写者，manifest 交替提交、WAL 互相覆盖、`cleanup_dir` 还会把对方正在写的
//! 文件当孤儿删掉。bbolt 用 `flock`、badger 用 `LOCK` 文件，本库此前两者都没有。
//!
//! # 语义
//!
//! | 打开方式 | 锁 | 与其它读者 | 与写者 |
//! |---|---|---|---|
//! | 写（默认） | `LOCK_EX` | 互斥 | 互斥 |
//! | 只读 | `LOCK_SH` | 共存 | 互斥 |
//!
//! 抢锁失败时按 `Options::lock_timeout` 轮询（默认 0 = 立即失败，见
//! [`crate::Options`] 的说明）。锁随句柄关闭自动释放，不依赖显式解锁 ——
//! 进程崩溃时内核也会释放，不存在"崩溃后留下死锁文件"。
//!
//! # 为什么用 `flock` 而不是 pid 文件
//!
//! pid 文件在崩溃后会留下过期内容，需要额外的存活检测（且 pid 会复用）；
//! `flock` 是内核维护的，随 fd 关闭自动消失。macOS 与 Linux 的 `flock` 语义一致。

use crate::io::IoError;
use crate::Error;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 锁文件名（固定，不随版本变化）。
pub const LOCK_FILE_NAME: &str = "LOCK";

/// 抢锁方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// 写者独占。
    Exclusive,
    /// 只读者共享（仅用于 `read_only` 打开）。
    Shared,
}

/// 持有的目录锁。**Drop 即释放**（`flock` 随 fd 关闭自动解除）。
#[derive(Debug)]
pub struct DirLock {
    _file: File,
}

/// `LOCK` 文件路径。
pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join(LOCK_FILE_NAME)
}

/// 抢目录锁；失败返回 [`Error::Locked`]（可重试）或 [`Error::Io`]。
pub fn acquire(dir: &Path, mode: LockMode, timeout: Duration) -> Result<DirLock, Error> {
    let path = lock_path(dir);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| {
            Error::Io(
                IoError::from_std("open", &e)
                    .with_path(&path)
                    .with_detail(format!("打开锁文件 {} 失败: {e}", path.display())),
            )
        })?;

    let started = Instant::now();
    loop {
        match try_lock(&file, mode) {
            Ok(true) => return Ok(DirLock { _file: file }),
            Ok(false) => {}
            Err(e) => {
                return Err(Error::Io(
                    IoError::from_std("flock", &e)
                        .with_path(&path)
                        .with_detail(format!("加锁 {} 失败: {e}", path.display())),
                ))
            }
        }
        if timeout.is_zero() {
            return Err(locked_err(&path, mode));
        }
        let wait = if timeout == Duration::MAX {
            Duration::from_millis(5)
        } else {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(locked_err(&path, mode));
            }
            (timeout - elapsed).min(Duration::from_millis(5))
        };
        std::thread::sleep(wait);
    }
}

fn locked_err(path: &Path, mode: LockMode) -> Error {
    let who = match mode {
        LockMode::Exclusive => "已有写者或读者打开",
        LockMode::Shared => "已有写者打开",
    };
    Error::Locked(format!(
        "{} 被占用（{who}）；等对方关闭后重试，或调大 lock_timeout",
        path.display()
    ))
}

#[cfg(unix)]
fn try_lock(file: &File, mode: LockMode) -> std::io::Result<bool> {
    use std::os::raw::c_int;
    use std::os::unix::io::AsRawFd;

    // Linux 与 macOS 的取值一致（`sys/file.h`）。
    const LOCK_SH: c_int = 1;
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;

    extern "C" {
        fn flock(fd: c_int, operation: c_int) -> c_int;
    }

    loop {
        let op = match mode {
            LockMode::Exclusive => LOCK_EX | LOCK_NB,
            LockMode::Shared => LOCK_SH | LOCK_NB,
        };
        // SAFETY: `file` 持有有效的 fd，`flock` 只操作该 fd 的锁状态。
        let rc = unsafe { flock(file.as_raw_fd(), op) };
        if rc == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::WouldBlock => return Ok(false),
            // 被信号打断：立即重试，不算失败。
            std::io::ErrorKind::Interrupted => continue,
            _ => return Err(e),
        }
    }
}

#[cfg(not(unix))]
fn try_lock(_file: &File, _mode: LockMode) -> std::io::Result<bool> {
    // 非 unix 平台没有 flock：这里**显式拒绝**而不是静默放行 ——
    // "以为有锁其实没有"正是本模块要消灭的那类事故。
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持 flock，无法保证目录独占",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "ebony-lock-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn exclusive_blocks_exclusive_and_shared() {
        let d = tmp("excl");
        let a = acquire(&d, LockMode::Exclusive, Duration::ZERO).unwrap();
        assert!(matches!(
            acquire(&d, LockMode::Exclusive, Duration::ZERO),
            Err(Error::Locked(_))
        ));
        assert!(matches!(
            acquire(&d, LockMode::Shared, Duration::ZERO),
            Err(Error::Locked(_))
        ));
        drop(a);
        acquire(&d, LockMode::Exclusive, Duration::ZERO).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shared_readers_coexist() {
        let d = tmp("shared");
        let a = acquire(&d, LockMode::Shared, Duration::ZERO).unwrap();
        let b = acquire(&d, LockMode::Shared, Duration::ZERO).unwrap();
        assert!(matches!(
            acquire(&d, LockMode::Exclusive, Duration::ZERO),
            Err(Error::Locked(_))
        ));
        drop(a);
        drop(b);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn timeout_waits_then_fails() {
        let d = tmp("timeout");
        let _a = acquire(&d, LockMode::Exclusive, Duration::ZERO).unwrap();
        let t = Instant::now();
        let r = acquire(&d, LockMode::Exclusive, Duration::from_millis(80));
        assert!(matches!(r, Err(Error::Locked(_))));
        assert!(
            t.elapsed() >= Duration::from_millis(70),
            "{:?}",
            t.elapsed()
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
