//! Linux io_uring 后端与后端选择（08 篇 §3、P4-6）。
//!
//! # 职责划分
//!
//! | 操作 | 走 io_uring | 理由 |
//! |---|---|---|
//! | `pread` / `pwrite`（SST block、vLog 大 value） | ✅ | 批量 IO 的主战场 |
//! | `fsync` | ✅（`IORING_OP_FSYNC`） | 减少一次独立系统调用 |
//! | `open` / `rename` / `remove` / `fsync_dir` / `list_dir` | ❌ | 元数据操作频次极低，走 `std` 更简单 |
//! | `truncate` / `size` / `preallocate` | ❌ | 同上 |
//!
//! # 降级契约（08 篇 §3）
//!
//! [`open_backend`] 优先尝试 io_uring；**任何**失败（未编译进来、内核 < 5.1、
//! 容器 seccomp 拦掉 `io_uring_setup` 返回 `ENOSYS`/`EPERM`）都自动降级到
//! [`SyncIo`]，并把 [`fallback_count`] 加一。降级对上层完全透明——上层只拿到
//! 一个 `Box<dyn IoBackend>`，唯一区别是可观测的 [`BackendKind`]。
//!
//! 这条降级路径是**唯一能在 macOS 上验证的部分**，因此它被刻意设计成不依赖
//! 任何 Linux 代码：`try_uring()` 在非 Linux / 未开 feature 时直接返回错误。

use crate::io::sync_io::SyncIo;
use crate::io::traits::IoBackend;
use std::sync::atomic::{AtomicU64, Ordering};

/// 实际生效的后端类型。降级对上层透明，但通过它可观测（指标/日志用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// `pread`/`pwrite`（全平台兜底）。
    Sync,
    /// Linux io_uring。
    Uring,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Sync => "sync",
            BackendKind::Uring => "io_uring",
        }
    }
}

/// 降级次数（对应指标 `ebony_io_backend_fallback_total`，08 篇 §3）。
static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// 累计降级次数。
pub fn fallback_count() -> u64 {
    FALLBACKS.load(Ordering::Relaxed)
}

/// 清零降级计数（仅测试用）。
pub fn reset_fallback_count() {
    FALLBACKS.store(0, Ordering::Relaxed);
}

/// 打开后端：优先 io_uring，失败自动降级 `SyncIo`。
///
/// 返回的 `Box<dyn IoBackend>` 交给上层；`BackendKind` 只用于观测。
pub fn open_backend() -> (Box<dyn IoBackend>, BackendKind) {
    match imp::try_uring() {
        Ok(b) => (b, BackendKind::Uring),
        Err(_e) => {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            (Box::new(SyncIo::new()), BackendKind::Sync)
        }
    }
}

/// 显式要求同步后端（测试与 `miri-friendly` 特性用）。
pub fn open_sync_backend() -> (Box<dyn IoBackend>, BackendKind) {
    (Box::new(SyncIo::new()), BackendKind::Sync)
}

// ---------------------------------------------------------------------------
// 非 Linux / 未启用 feature：只保留降级路径
// ---------------------------------------------------------------------------

#[cfg(not(all(target_os = "linux", feature = "io-uring")))]
mod imp {
    use super::*;
    use crate::io::traits::{IoError, IoErrorKind, IoResult};

    /// 当前平台（或编译特性）不提供 io_uring：一律走降级。
    pub fn try_uring() -> IoResult<Box<dyn IoBackend>> {
        Err(IoError::new(IoErrorKind::Io, "io_uring_setup")
            .with_detail("当前平台或编译特性未启用 io_uring，降级到 pread/pwrite"))
    }
}

// ---------------------------------------------------------------------------
// Linux + feature io-uring
// ---------------------------------------------------------------------------

#[cfg(all(target_os = "linux", feature = "io-uring"))]
mod imp {
    use super::*;
    use crate::io::traits::{IoError, IoErrorKind, IoResult, OpenOpts, SyncKind, UnifiedFile};
    use io_uring::{opcode, types, IoUring};
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// 队列深度（08 篇 §3：queue depth 64）。
    const QUEUE_DEPTH: u32 = 64;

    /// 尝试建 ring。内核不支持 / 被 seccomp 拦掉时返回错误，由调用方降级。
    pub fn try_uring() -> IoResult<Box<dyn IoBackend>> {
        let ring =
            IoUring::new(QUEUE_DEPTH).map_err(|e| IoError::from_std("io_uring_setup", &e))?;
        Ok(Box::new(UringIo {
            ring: Arc::new(Mutex::new(ring)),
            fallback: SyncIo::new(),
        }))
    }

    /// io_uring 后端。
    ///
    /// 一个 `UringIo` 共享一个 ring；并发提交由 `Mutex` 串行化。v1 选择"每次操作
    /// 提交一个 SQE 并等待一个 CQE"（同步语义，符合 trait 契约）；批量提交
    /// （预取）留给读路径缓存层按需扩展。
    pub struct UringIo {
        ring: Arc<Mutex<IoUring>>,
        /// 元数据操作委派给 `SyncIo`（不重复实现目录语义）。
        fallback: SyncIo,
    }

    impl IoBackend for UringIo {
        fn open(&self, path: &Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>> {
            let mut o = OpenOptions::new();
            o.read(opts.read)
                .write(opts.write)
                .create(opts.create)
                .create_new(opts.create_new)
                .truncate(opts.truncate);
            let file = o
                .open(path)
                .map_err(|e| IoError::from_std("open", &e).with_path(path))?;
            let size = file
                .metadata()
                .map_err(|e| IoError::from_std("metadata", &e).with_path(path))?
                .len();
            Ok(Box::new(UringFile {
                file,
                path: path.to_path_buf(),
                ring: Arc::clone(&self.ring),
                append_cursor: AtomicU64::new(size),
            }))
        }

        fn rename(&self, from: &Path, to: &Path) -> IoResult<()> {
            self.fallback.rename(from, to)
        }

        fn remove(&self, path: &Path) -> IoResult<()> {
            self.fallback.remove(path)
        }

        fn fsync_dir(&self, path: &Path) -> IoResult<()> {
            self.fallback.fsync_dir(path)
        }

        fn list_dir(&self, path: &Path) -> IoResult<Vec<String>> {
            self.fallback.list_dir(path)
        }
    }

    struct UringFile {
        file: File,
        path: PathBuf,
        ring: Arc<Mutex<IoUring>>,
        append_cursor: AtomicU64,
    }

    impl UringFile {
        /// 提交一个 SQE 并等待其 CQE，返回内核返回值（已做负 errno 转换）。
        fn submit_and_wait(
            &self,
            entry: io_uring::squeue::Entry,
            op: &'static str,
        ) -> IoResult<i32> {
            // LOCK-ORDER: L7 uring
            let mut ring = match self.ring.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            // SAFETY: 传给内核的 SQE 只含本函数调用期间存活的缓冲区指针
            // （由调用方保证），且 `submit_and_wait` 返回前 CQE 必已回收，
            // 内核不会在之后访问该缓冲区。
            unsafe {
                ring.submission()
                    .push(&entry)
                    .map_err(|_| IoError::new(IoErrorKind::Io, op).with_detail("提交队列已满"))?;
            }
            ring.submitter()
                .submit_and_wait(1)
                .map_err(|e| IoError::from_std(op, &e).with_path(&self.path))?;
            let cqe = ring
                .completion()
                .next()
                .ok_or_else(|| IoError::new(IoErrorKind::Io, op).with_detail("没有完成事件"))?;
            let ret = cqe.result();
            if ret < 0 {
                let e = std::io::Error::from_raw_os_error(-ret);
                Err(IoError::from_std(op, &e).with_path(&self.path))
            } else {
                Ok(ret)
            }
        }

        fn ring_read(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
            let mut buf = vec![0u8; len];
            if len == 0 {
                return Ok(buf);
            }
            let entry = opcode::Read::new(
                types::Fd(self.file.as_raw_fd()),
                buf.as_mut_ptr(),
                len as u32,
            )
            .offset(off)
            .build();
            let n = self.submit_and_wait(entry, "pread")? as usize;
            buf.truncate(n.min(len));
            Ok(buf)
        }

        fn ring_write(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let entry = opcode::Write::new(
                types::Fd(self.file.as_raw_fd()),
                buf.as_ptr(),
                buf.len() as u32,
            )
            .offset(off)
            .build();
            Ok(self.submit_and_wait(entry, "pwrite")? as usize)
        }
    }

    impl UnifiedFile for UringFile {
        fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
            self.ring_read(off, len)
        }

        fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
            self.ring_write(off, buf)
        }

        fn append(&self, buf: &[u8]) -> IoResult<u64> {
            // 与 SyncIo 一致：内部原子游标预留偏移，再定位写。
            let off = self
                .append_cursor
                .fetch_add(buf.len() as u64, Ordering::AcqRel);
            let n = self.ring_write(off, buf)?;
            if n != buf.len() {
                // 短写：把游标退回去，避免留下空洞。
                self.append_cursor
                    .fetch_sub((buf.len() - n) as u64, Ordering::AcqRel);
                return Err(IoError::new(IoErrorKind::ShortWrite, "append")
                    .with_path(&self.path)
                    .with_detail(format!("期望 {} 字节，实际 {n}", buf.len())));
            }
            Ok(off)
        }

        fn fsync(&self, kind: SyncKind) -> IoResult<()> {
            let mut op = opcode::Fsync::new(types::Fd(self.file.as_raw_fd()));
            if kind == SyncKind::Data {
                op = op.flags(types::FsyncFlags::DATASYNC);
            }
            self.submit_and_wait(op.build(), "fsync")?;
            Ok(())
        }

        fn truncate(&self, len: u64) -> IoResult<()> {
            self.file
                .set_len(len)
                .map_err(|e| IoError::from_std("truncate", &e).with_path(&self.path))?;
            self.append_cursor.store(len, Ordering::Release);
            Ok(())
        }

        fn size(&self) -> IoResult<u64> {
            self.file
                .metadata()
                .map(|m| m.len())
                .map_err(|e| IoError::from_std("metadata", &e).with_path(&self.path))
        }

        fn is_direct(&self) -> bool {
            false
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::traits::{OpenOpts, SyncKind};

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "ebony-uring-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn open_backend_always_yields_working_backend() {
        // 关键契约：无论 uring 是否可用，返回的后端都必须能正常读写。
        let (io, kind) = open_backend();
        let d = tmpdir("factory");
        let f = io
            .open(&d.join("a.bin"), OpenOpts::create_rw())
            .expect("open 应成功");
        f.pwrite_all(0, b"hello ebony").unwrap();
        f.fsync(SyncKind::Full).unwrap();
        assert_eq!(f.pread_all(0, 11).unwrap(), b"hello ebony");
        assert_eq!(f.size().unwrap(), 11);
        assert_eq!(
            kind.as_str(),
            if kind == BackendKind::Uring {
                "io_uring"
            } else {
                "sync"
            }
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn fallback_is_counted_and_transparent() {
        reset_fallback_count();
        let (_io, kind) = open_backend();
        // 非 Linux（或未开 feature）必然降级；Linux 上若内核支持则不降级。
        if kind == BackendKind::Sync {
            assert_eq!(fallback_count(), 1, "降级必须被计数");
        } else {
            assert_eq!(fallback_count(), 0, "未降级不应计数");
        }
    }

    #[test]
    fn sync_backend_explicit_choice() {
        let (io, kind) = open_sync_backend();
        assert_eq!(kind, BackendKind::Sync);
        let d = tmpdir("explicit");
        let f = io
            .open(&d.join("b.bin"), OpenOpts::create_rw())
            .expect("open 应成功");
        f.pwrite_all(0, b"x").unwrap();
        assert_eq!(f.pread(0, 1).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }
}
