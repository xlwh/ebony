//! 纯内存 IO 后端（M6）。
//!
//! # 用途
//!
//! - 测试与压测：不落盘，避免 CI 磁盘抖动；
//! - 嵌入式/短生命周期场景：进程退出即丢弃（**没有任何持久化承诺**）；
//! - 故障恢复测试的"干净基线"：与 `FaultyFs` 共享同一套上层代码。
//!
//! # 语义边界（必须如实理解）
//!
//! - **进程内共享**：同一个 `MemIo`（`Arc`）打开的同一路径共享一份字节；
//!   不同 `MemIo` 之间**互不可见**。
//! - `fsync` 是空操作 —— 内存里的字节不会因为掉电保留，"落盘"这个概念不存在。
//! - **目录是隐式的**：不建模 inode，`create` 隐含 `mkdir -p`，`list_dir` 对
//!   任何路径都返回"该路径下的文件"（没有就是空），`fsync_dir` 恒成功。
//!   这是故意与真实文件系统**不同**的地方：上层 open 流程依赖"目录已存在"，
//!   而内存模式不会真的去建目录。
//! - 文件级错误仍然如实上报：不存在、`create_new` 撞车、只读句柄写入都会报错。
//! - 不支持 `map_readonly`（默认返回 `None`），调用方回退到 `pread`。

use super::traits::{IoBackend, IoError, IoErrorKind, IoResult, OpenOpts, SyncKind, UnifiedFile};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// 一个内存文件的内容。
#[derive(Debug, Default)]
struct MemFile {
    data: RwLock<Vec<u8>>,
}

impl MemFile {
    fn new() -> Self {
        MemFile::default()
    }
}

/// 纯内存后端。
#[derive(Debug, Default)]
pub struct MemIo {
    files: Arc<RwLock<HashMap<PathBuf, Arc<MemFile>>>>,
}

impl MemIo {
    pub fn new() -> Self {
        MemIo::default()
    }

    /// 已占用的总字节数（测试/诊断用）。
    pub fn bytes_used(&self) -> u64 {
        let files = self.files.read().unwrap();
        files
            .values()
            .map(|f| f.data.read().unwrap().len() as u64)
            .sum()
    }

    /// 当前文件数（测试/诊断用）。
    pub fn file_count(&self) -> usize {
        self.files.read().unwrap().len()
    }
}

/// 内存文件句柄。与 `SyncIo` 一致：句柄只借用注册表里的共享字节。
struct MemHandle {
    file: Arc<MemFile>,
    path: PathBuf,
    /// 本句柄的写权限（同一文件可以被不同句柄以不同权限打开，与 fd 语义一致）。
    writable: bool,
    direct: bool,
}

impl MemHandle {
    fn check_writable(&self, op: &'static str) -> IoResult<()> {
        if self.writable {
            return Ok(());
        }
        Err(IoError::new(IoErrorKind::PermissionDenied, op)
            .with_path(&self.path)
            .with_detail("以只读方式打开"))
    }
}

impl UnifiedFile for MemHandle {
    fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
        let data = self.file.data.read().unwrap();
        let start = off as usize;
        if start >= data.len() {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(len).min(data.len());
        Ok(data[start..end].to_vec())
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
        self.check_writable("pwrite")?;
        let mut data = self.file.data.write().unwrap();
        let start = off as usize;
        if start > data.len() {
            // 稀疏洞：只有真正的空洞才需要补零。
            data.resize(start, 0);
        }
        if start == data.len() {
            // 纯追加（WAL/SST 写路径的绝大多数调用）：直接 extend，
            // 不要走 `resize(end, 0)` —— 那会先把待写区间清零再覆盖，
            // 等于每个字节多写一遍（400MB 负载实测白烧 800MB 的 memset）。
            data.extend_from_slice(buf);
        } else {
            let end = start + buf.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[start..end].copy_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> IoResult<u64> {
        self.check_writable("append")?;
        // 与 O_APPEND 一致：永远写在实际末尾（而不是某次写留下的游标），
        // 否则 pwrite 之后 append 会覆盖已有字节。
        let mut data = self.file.data.write().unwrap();
        let off = data.len() as u64;
        data.extend_from_slice(buf);
        Ok(off)
    }

    fn fsync(&self, _kind: SyncKind) -> IoResult<()> {
        // 内存后端没有"落盘"概念：真实文件上 `fsync` 对只读 fd 也是成功的，
        // 因此这里不做写权限校验，避免上层把"只读句柄 fsync"误判为失败。
        Ok(())
    }

    fn truncate(&self, len: u64) -> IoResult<()> {
        self.check_writable("truncate")?;
        let mut data = self.file.data.write().unwrap();
        data.resize(len as usize, 0);
        Ok(())
    }

    fn size(&self) -> IoResult<u64> {
        Ok(self.file.data.read().unwrap().len() as u64)
    }

    fn is_direct(&self) -> bool {
        self.direct
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl IoBackend for MemIo {
    fn open(&self, path: &Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>> {
        let mut files = self.files.write().unwrap();
        let existing = files.get(path).cloned();
        let file = match existing {
            Some(f) => {
                if opts.create_new {
                    return Err(IoError::new(IoErrorKind::Io, "open")
                        .with_path(path)
                        .with_detail("文件已存在（create_new）"));
                }
                f
            }
            None => {
                if opts.create || opts.create_new {
                    let f = Arc::new(MemFile::new());
                    files.insert(path.to_path_buf(), Arc::clone(&f));
                    f
                } else {
                    return Err(IoError::new(IoErrorKind::NotFound, "open")
                        .with_path(path)
                        .with_detail("内存后端里没有该文件"));
                }
            }
        };

        if opts.truncate && opts.write {
            file.data.write().unwrap().clear();
        }

        Ok(Box::new(MemHandle {
            file,
            path: path.to_path_buf(),
            writable: opts.write,
            direct: false,
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> IoResult<()> {
        let mut files = self.files.write().unwrap();
        let f = files.remove(from).ok_or_else(|| {
            IoError::new(IoErrorKind::NotFound, "rename")
                .with_path(from)
                .with_detail("源文件不存在")
        })?;
        // 与 POSIX 一致：目标存在则覆盖。已打开的旧句柄仍指向同一份字节。
        files.insert(to.to_path_buf(), f);
        Ok(())
    }

    fn remove(&self, path: &Path) -> IoResult<()> {
        let mut files = self.files.write().unwrap();
        files.remove(path).map(|_| ()).ok_or_else(|| {
            IoError::new(IoErrorKind::NotFound, "remove")
                .with_path(path)
                .with_detail("文件不存在")
        })
    }

    fn fsync_dir(&self, _path: &Path) -> IoResult<()> {
        // 目录是隐式存在的，见模块文档：这里恒成功。
        Ok(())
    }

    fn list_dir(&self, path: &Path) -> IoResult<Vec<String>> {
        let files = self.files.read().unwrap();
        let mut out: Vec<String> = files
            .keys()
            .filter(|p| p.parent() == Some(path))
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        out.sort();
        // 目录隐式存在：没有文件就是空目录（不报 NotFound）。
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn write_read_append_and_size() {
        let io = MemIo::new();
        let f = io.open(&p("/m/a.sst"), OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"hello").unwrap();
        f.pwrite_all(2, b"LL").unwrap();
        assert_eq!(f.pread(0, 5).unwrap(), b"heLLo");
        assert_eq!(f.size().unwrap(), 5);
        assert_eq!(f.append(b"!").unwrap(), 5);
        assert_eq!(f.pread(0, 10).unwrap(), b"heLLo!");
        assert!(io.bytes_used() == 6);
    }

    #[test]
    fn truncate_shortens_and_pads() {
        let io = MemIo::new();
        let f = io.open(&p("/m/t"), OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"abcdef").unwrap();
        f.truncate(3).unwrap();
        assert_eq!(f.pread(0, 10).unwrap(), b"abc");
        f.truncate(5).unwrap();
        assert_eq!(f.pread(0, 10).unwrap(), b"abc\0\0");
    }

    #[test]
    fn missing_file_is_not_found() {
        let io = MemIo::new();
        // `Box<dyn UnifiedFile>` 没有 Debug，故用 `.err()`（unwrap_err 需要 Ok 侧 Debug）。
        let e = io
            .open(&p("/m/none"), OpenOpts::read_only())
            .err()
            .expect("打开不存在的文件应失败");
        assert_eq!(e.kind, IoErrorKind::NotFound);
        assert!(!io.exists(&p("/m/none")));
    }

    #[test]
    fn create_new_rejects_existing() {
        let io = MemIo::new();
        io.open(&p("/m/x"), OpenOpts::create_rw()).unwrap();
        let mut o = OpenOpts::create_rw();
        o.create_new = true;
        assert!(io.open(&p("/m/x"), o).is_err());
    }

    #[test]
    fn rename_and_remove_and_list() {
        let io = MemIo::new();
        let f = io.open(&p("/m/1"), OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"v1").unwrap();
        io.rename(&p("/m/1"), &p("/m/CURRENT")).unwrap();
        // 旧句柄与路径解耦：仍能读到同一份字节（与 POSIX 一致）。
        assert_eq!(f.pread(0, 2).unwrap(), b"v1");
        let again = io.open(&p("/m/CURRENT"), OpenOpts::read_only()).unwrap();
        assert_eq!(again.pread(0, 2).unwrap(), b"v1");
        assert_eq!(io.list_dir(&p("/m")).unwrap(), vec!["CURRENT".to_string()]);
        io.remove(&p("/m/CURRENT")).unwrap();
        assert!(!io.exists(&p("/m/CURRENT")));
        assert!(io.remove(&p("/m/CURRENT")).is_err());
        // 目录里已经没有文件，但 list_dir 不应报 "目录不存在"（曾有过文件）。
        assert!(io.list_dir(&p("/m")).unwrap().is_empty());
    }

    #[test]
    fn read_only_handles_reject_writes() {
        let io = MemIo::new();
        io.open(&p("/m/r"), OpenOpts::create_rw()).unwrap();
        let r = io.open(&p("/m/r"), OpenOpts::read_only()).unwrap();
        assert_eq!(
            r.pwrite(0, b"x").unwrap_err().kind,
            IoErrorKind::PermissionDenied
        );
        assert_eq!(
            r.append(b"x").unwrap_err().kind,
            IoErrorKind::PermissionDenied
        );
        assert_eq!(
            r.truncate(0).unwrap_err().kind,
            IoErrorKind::PermissionDenied
        );
    }

    #[test]
    fn backends_are_isolated() {
        let a = MemIo::new();
        let b = MemIo::new();
        a.open(&p("/m/k"), OpenOpts::create_rw()).unwrap();
        assert!(b.open(&p("/m/k"), OpenOpts::read_only()).is_err());
        assert_eq!(a.file_count(), 1);
        assert_eq!(b.file_count(), 0);
    }
}
