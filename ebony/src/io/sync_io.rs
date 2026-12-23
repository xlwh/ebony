//! `pread`/`pwrite` 后端（08 篇 §3.1）。
//!
//! 这是**所有平台的兜底实现**，也是 macOS 上唯一的实现（无 io_uring / O_DIRECT）。
//! 语义要点：
//!
//! - `pread` 遇 EOF 返回短缓冲（不报错），`pread_all` 才把 EOF 当错误；
//! - `pwrite` 返回实际写入字节数，短写由调用方处理（`pwrite_all` 直接报错）；
//! - `append` 用**内部原子游标**预留偏移再 `pwrite_at`，因此并发 `append` 安全
//!   且每个调用拿到的偏移唯一（不依赖 `O_APPEND` 的"隐式偏移"）；
//! - `fsync(Data)` → `sync_data`，`fsync(Full)` → `sync_all`（DD-008 的调用纪律）；
//! - `fsync_dir` 在 macOS 上返回 `EINVAL`，视为成功（08 篇 §3.2）；
//! - `direct` 请求在 macOS 上静默降级（`is_direct()` 返回 false），真正的
//!   `F_NOCACHE`/`O_DIRECT` 在 P4 随性能调优接入。

use crate::io::traits::{
    Align, IoBackend, IoError, IoErrorKind, IoResult, MappedBytes, OpenOpts, SyncKind, UnifiedFile,
};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// EINVAL：macOS 上对目录 `fsync` 会返回它。
const EINVAL: i32 = 22;

/// `pread`/`pwrite` 后端（无状态，可随意 clone/共享）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SyncIo;

impl SyncIo {
    pub fn new() -> Self {
        SyncIo
    }
}

impl IoBackend for SyncIo {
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
        Ok(Box::new(SyncFile {
            file,
            path: path.to_path_buf(),
            append_cursor: AtomicU64::new(size),
            align: opts.align,
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> IoResult<()> {
        std::fs::rename(from, to).map_err(|e| IoError::from_std("rename", &e).with_path(from))
    }

    fn remove(&self, path: &Path) -> IoResult<()> {
        std::fs::remove_file(path).map_err(|e| IoError::from_std("remove", &e).with_path(path))
    }

    fn fsync_dir(&self, path: &Path) -> IoResult<()> {
        let f = File::open(path).map_err(|e| IoError::from_std("open_dir", &e).with_path(path))?;
        match f.sync_all() {
            Ok(()) => Ok(()),
            // macOS/APFS 不支持对目录 fsync，EINVAL 视为已完成（08 篇 §3.2）。
            Err(e) if e.raw_os_error() == Some(EINVAL) => Ok(()),
            Err(e) => Err(IoError::from_std("fsync_dir", &e).with_path(path)),
        }
    }

    fn list_dir(&self, path: &Path) -> IoResult<Vec<String>> {
        let rd = std::fs::read_dir(path)
            .map_err(|e| IoError::from_std("read_dir", &e).with_path(path))?;
        let mut names = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| IoError::from_std("read_dir", &e).with_path(path))?;
            if entry
                .file_type()
                .map_err(|e| IoError::from_std("file_type", &e).with_path(path))?
                .is_file()
            {
                if let Some(name) = entry.file_name().to_str() {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }
}

/// `SyncIo` 打开的文件。
#[derive(Debug)]
struct SyncFile {
    file: File,
    path: PathBuf,
    /// 追加游标：`append` 用它原子预留偏移。
    append_cursor: AtomicU64,
    align: Align,
}

impl SyncFile {
    fn err(&self, op: &'static str, e: &std::io::Error) -> IoError {
        IoError::from_std(op, e).with_path(&self.path)
    }
}

/// `SyncFile` 的只读映射（`memmap2`）。
struct SyncMapped {
    m: memmap2::Mmap,
}

impl MappedBytes for SyncMapped {
    fn len(&self) -> usize {
        self.m.len()
    }

    fn slice(&self, off: usize, len: usize) -> Option<&[u8]> {
        // `get` 自动处理越界（返回 None），调用方据此回退到 pread。
        self.m.get(off..off.checked_add(len)?)
    }
}

impl UnifiedFile for SyncFile {
    /// 建立只读映射（N1，见 DD-087）。
    ///
    /// # Safety
    ///
    /// `memmap2::Mmap::map` 是 unsafe 的：**若映射期间文件被截断，访问映射页
    /// 会触发 SIGBUS**。本库的 vLog 段是**只追加**的（`append`/`pwrite` 只增长，
    /// 从不 truncate），段回收走 `unlink`（unlink 不会让已有映射失效，
    /// 已映射页仍有效直到 munmap）。因此本用法下不存在截断路径。
    /// 这一点在 [`crate::vlog::segment`] 的段状态机里有对应约束。
    fn map_readonly(&self) -> IoResult<Option<Arc<dyn MappedBytes>>> {
        self.map_readonly_advised(crate::io::MapAdvice::WillNeed)
    }

    /// 建立映射并按 `advice` 施加预读建议（S3）。
    ///
    /// # Safety
    ///
    /// 同 [`map_readonly`](Self::map_readonly)：vLog 段只追加、不截断，
    /// unlink 不影响已映射页。
    fn map_readonly_advised(
        &self,
        advice: crate::io::MapAdvice,
    ) -> IoResult<Option<Arc<dyn MappedBytes>>> {
        let len = self
            .file
            .metadata()
            .map_err(|e| self.err("metadata", &e))?
            .len();
        if len == 0 {
            // 空文件无法 mmap（部分平台直接报错），交给 pread 路径。
            return Ok(None);
        }
        // SAFETY: 见本方法文档 —— vLog 段只追加、不截断，unlink 不影响已映射页。
        let m = unsafe { memmap2::Mmap::map(&self.file) }.map_err(|e| self.err("mmap", &e))?;
        match advice {
            // **预取页表**（关键）：随机访问大段时，若不预取，每次读都在触碰一个
            // 尚未进入本进程页表的新页 ⇒ 每次一个 minor page fault（~0.5-1µs），
            // 会把 mmap 相对 pread 的优势吃掉大半（实测只省下 291ns 而非 959ns）。
            // `MADV_WILLNEED` 让内核异步预取，代价远低于逐页 touch。
            crate::io::MapAdvice::WillNeed => {
                let _ = m.advise(memmap2::Advice::WillNeed);
            }
            // 大文件（vLog 段）随机点查：整段预读会把 4KB 的读放大成几十 KB，
            // `MADV_RANDOM` 让内核按单次请求取页（实测读放大 37.3KB → 7.7KB，
            // 但单线程吞吐掉 63%，所以默认不用，见 `MapAdvice` 文档）。
            crate::io::MapAdvice::Random => {
                let _ = m.advise(memmap2::Advice::Random);
            }
            crate::io::MapAdvice::None => {}
        }
        Ok(Some(Arc::new(SyncMapped { m })))
    }

    fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            match self.file.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => break, // EOF
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.err("pread", &e)),
            }
        }
        buf.truncate(done);
        Ok(buf)
    }

    fn pread_into(&self, off: u64, buf: &mut [u8]) -> IoResult<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            match self.file.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => break, // EOF
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.err("pread_into", &e)),
            }
        }
        Ok(done)
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
        if !self.align.is_aligned(off, buf.len()) {
            return Err(
                IoError::new(IoErrorKind::Unaligned, "pwrite").with_detail(format!(
                    "off={off} len={} 不满足 {:?}",
                    buf.len(),
                    self.align
                )),
            );
        }
        let mut done = 0usize;
        while done < buf.len() {
            match self.file.write_at(&buf[done..], off + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.err("pwrite", &e)),
            }
        }
        Ok(done)
    }

    fn append(&self, buf: &[u8]) -> IoResult<u64> {
        // 先原子预留偏移，再定位写：并发 append 各拿各的区间，不会互相覆盖。
        let off = self
            .append_cursor
            .fetch_add(buf.len() as u64, Ordering::AcqRel);
        let written = self.pwrite(off, buf)?;
        if written != buf.len() {
            return Err(IoError::new(IoErrorKind::ShortWrite, "append")
                .with_detail(format!("off={off} 期望 {} 实际 {written}", buf.len())));
        }
        Ok(off)
    }

    fn fsync(&self, kind: SyncKind) -> IoResult<()> {
        let r = match kind {
            SyncKind::Data => self.file.sync_data(),
            SyncKind::Full => self.file.sync_all(),
        };
        r.map_err(|e| self.err("fsync", &e))
    }

    fn truncate(&self, len: u64) -> IoResult<()> {
        self.file
            .set_len(len)
            .map_err(|e| self.err("truncate", &e))?;
        // 截断后追加游标不能超过新长度。
        // 用 compare_exchange 循环而不是 `try_update`：后者 1.95 才稳定，超出本 crate 的 MSRV。
        loop {
            let cur = self.append_cursor.load(Ordering::Acquire);
            if cur <= len {
                break;
            }
            if self
                .append_cursor
                .compare_exchange(cur, len, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
        Ok(())
    }

    fn preallocate(&self, _len: u64) -> IoResult<bool> {
        // macOS 无 fallocate；用 ftruncate 预占空间语义不同（会真的产生 0 洞），
        // 由上层决定是否接受，故此处明确回报"不支持"（08 篇 §5）。
        Ok(false)
    }

    fn size(&self) -> IoResult<u64> {
        Ok(self
            .file
            .metadata()
            .map_err(|e| self.err("metadata", &e))?
            .len())
    }

    fn is_direct(&self) -> bool {
        false
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// 极简临时目录（避免为测试引入 `tempfile` 依赖）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-io-test-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn write_read_roundtrip() {
        let d = TempDir::new("rw");
        let p = d.join("a.dat");
        let io = SyncIo::new();
        let f = io.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"hello world").unwrap();
        assert_eq!(f.size().unwrap(), 11);
        assert_eq!(f.pread(0, 11).unwrap(), b"hello world");
        assert_eq!(f.pread(6, 100).unwrap(), b"world", "EOF 处返回短缓冲");
        assert!(f.pread(11, 10).unwrap().is_empty());
    }

    #[test]
    fn append_offsets_are_unique_and_ordered() {
        let d = TempDir::new("append");
        let p = d.join("log.dat");
        let io = SyncIo::new();
        let f = io.open(&p, OpenOpts::append_only()).unwrap();
        assert_eq!(f.append(b"abc").unwrap(), 0);
        assert_eq!(f.append(b"de").unwrap(), 3);
        assert_eq!(f.append(b"").unwrap(), 5);
        assert_eq!(f.size().unwrap(), 5);
        assert_eq!(f.pread(0, 5).unwrap(), b"abcde");
    }

    #[test]
    fn append_resumes_from_existing_size() {
        let d = TempDir::new("resume");
        let p = d.join("log.dat");
        let io = SyncIo::new();
        {
            let f = io.open(&p, OpenOpts::append_only()).unwrap();
            f.append(b"12345").unwrap();
            f.fsync(SyncKind::Data).unwrap();
        }
        let f = io.open(&p, OpenOpts::append_only()).unwrap();
        assert_eq!(f.append(b"67").unwrap(), 5, "重开后游标应从文件长度续上");
        assert_eq!(f.pread(0, 7).unwrap(), b"1234567");
    }

    #[test]
    fn concurrent_appends_do_not_overlap() {
        use std::sync::Arc;
        use std::thread;
        let d = TempDir::new("conc");
        let p = d.join("log.dat");
        let io = SyncIo::new();
        let f = Arc::new(io.open(&p, OpenOpts::append_only()).unwrap());
        let mut handles = Vec::new();
        for t in 0..4u8 {
            let f = Arc::clone(&f);
            handles.push(thread::spawn(move || {
                let mut offs = Vec::new();
                for i in 0..50u8 {
                    let payload = [t, i, t, i];
                    offs.push((f.append(&payload).unwrap(), payload));
                }
                offs
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().unwrap());
        }
        // 每个偏移唯一，且该偏移处内容正是自己写的那 4 字节。
        all.sort_by_key(|(off, _)| *off);
        for (i, (off, payload)) in all.iter().enumerate() {
            assert_eq!(*off, (i * 4) as u64, "偏移必须连续无重叠");
            assert_eq!(f.pread(*off, 4).unwrap(), payload, "off={off} 内容被覆盖");
        }
    }

    #[test]
    fn truncate_shrinks_and_resets_cursor() {
        let d = TempDir::new("trunc");
        let p = d.join("a.dat");
        let io = SyncIo::new();
        let f = io.open(&p, OpenOpts::append_only()).unwrap();
        f.append(b"0123456789").unwrap();
        f.truncate(4).unwrap();
        assert_eq!(f.size().unwrap(), 4);
        assert_eq!(f.append(b"XY").unwrap(), 4, "截断后追加应从新长度开始");
        assert_eq!(f.pread(0, 6).unwrap(), b"0123XY");
    }

    #[test]
    fn fsync_and_reopen_preserves_data() {
        let d = TempDir::new("sync");
        let p = d.join("a.dat");
        let io = SyncIo::new();
        {
            let f = io.open(&p, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"persist").unwrap();
            f.fsync(SyncKind::Full).unwrap();
        }
        let f = io.open(&p, OpenOpts::read_only()).unwrap();
        assert_eq!(f.pread(0, 7).unwrap(), b"persist");
    }

    #[test]
    fn rename_remove_list_and_fsync_dir() {
        let d = TempDir::new("dir");
        let io = SyncIo::new();
        let a = d.join("a.tmp");
        let b = d.join("a.dat");
        let f = io.open(&a, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"x").unwrap();
        f.fsync(SyncKind::Data).unwrap();
        drop(f);
        io.rename(&a, &b).unwrap();
        assert!(io.exists(&b));
        assert!(!io.exists(&a));
        io.fsync_dir(&d.path).unwrap(); // macOS 上 EINVAL 应被视为成功
        let names = io.list_dir(&d.path).unwrap();
        assert_eq!(names, vec!["a.dat".to_string()]);
        io.remove(&b).unwrap();
        assert!(io.list_dir(&d.path).unwrap().is_empty());
    }

    #[test]
    fn read_atomically_reads_whole_small_file() {
        let d = TempDir::new("atomic");
        let p = d.join("CURRENT");
        let io = SyncIo::new();
        {
            let f = io.open(&p, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"0000000001\n").unwrap();
        }
        assert_eq!(io.read_atomically(&p).unwrap(), b"0000000001\n");
    }

    #[test]
    fn missing_file_is_not_found() {
        let d = TempDir::new("missing");
        let io = SyncIo::new();
        let e = io
            .open(&d.join("nope"), OpenOpts::read_only())
            .err()
            .expect("应返回 NotFound");
        assert_eq!(e.kind, IoErrorKind::NotFound);
        assert!(!io.exists(&d.join("nope")));
    }

    #[test]
    fn unaligned_write_rejected_when_align_required() {
        let d = TempDir::new("align");
        let p = d.join("a.dat");
        let io = SyncIo::new();
        let f = io
            .open(
                &p,
                OpenOpts {
                    align: Align::Bytes4K,
                    ..OpenOpts::create_rw()
                },
            )
            .unwrap();
        let e = f.pwrite(0, b"short").unwrap_err();
        assert_eq!(e.kind, IoErrorKind::Unaligned);
        // 对齐后成功
        let buf = vec![7u8; 4096];
        f.pwrite_all(0, &buf).unwrap();
        assert_eq!(f.size().unwrap(), 4096);
    }

    #[test]
    fn pread_all_detects_eof() {
        let d = TempDir::new("preadall");
        let p = d.join("a.dat");
        let io = SyncIo::new();
        let f = io.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"abc").unwrap();
        assert_eq!(f.pread_all(0, 3).unwrap(), b"abc");
        assert!(f.pread_all(0, 4).is_err());
    }
}
