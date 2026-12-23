//! IO 抽象：上层只依赖 [`IoBackend`] / [`UnifiedFile`]（08 篇 §2、DD-021）。
//!
//! 设计约束：
//! - **同步语义**：`pread`/`pwrite` 一律阻塞式；异步后端（io_uring）内部自己提交/等待，
//!   对外仍是同步接口（12 篇 §6：core 不绑 async runtime）。
//! - **不隐藏重试**：trait 层不做自动重试，重试策略由调用方按 [`IoError::retryable`]
//!   决定（08 篇 §8 的表格），否则上层无法统计真实失败率。
//! - **不吞 fsync 错误**：`fsync` 失败必须原样上报，由调用方决定降级为只读还是 stall。
//!
//! 说明：`mmap_window`（vLog 热窗口）在 P3 随 vLog 一起加入本 trait（08 篇 §4），
//! 避免 P0 就引入 `unsafe` 的映射所有权模型。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// IO 错误分类。上层按类别决定后果（08 篇 §8 的失败后果表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoErrorKind {
    /// 被信号中断，可立即重试。
    Interrupted,
    /// 非阻塞 fd 暂时不可用，退避后重试。
    WouldBlock,
    /// 文件不存在。恢复期的语义见 06 篇 §6。
    NotFound,
    /// 空间不足。写入路径必须转只读，不允许静默丢数据。
    NoSpace,
    /// 其他内核错误（EIO 等），通常不可恢复。
    Io,
    /// 缓冲区或偏移不满足对齐要求（O_DIRECT 前置条件）。
    Unaligned,
    /// 短写：`pwrite` 返回值小于请求长度。
    ShortWrite,
    /// 权限/只读文件系统。
    PermissionDenied,
}

impl IoErrorKind {
    /// 是否值得原样重试。
    #[inline]
    pub fn retryable(self) -> bool {
        matches!(self, IoErrorKind::Interrupted | IoErrorKind::WouldBlock)
    }

    /// 该错误是否应导致数据库转只读（08 篇 §8）。
    #[inline]
    pub fn fatal_for_write(self) -> bool {
        matches!(
            self,
            IoErrorKind::NoSpace | IoErrorKind::Io | IoErrorKind::PermissionDenied
        )
    }
}

impl fmt::Display for IoErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            IoErrorKind::Interrupted => "interrupted",
            IoErrorKind::WouldBlock => "would_block",
            IoErrorKind::NotFound => "not_found",
            IoErrorKind::NoSpace => "no_space",
            IoErrorKind::Io => "io",
            IoErrorKind::Unaligned => "unaligned",
            IoErrorKind::ShortWrite => "short_write",
            IoErrorKind::PermissionDenied => "permission_denied",
        };
        f.write_str(s)
    }
}

/// IO 错误。带操作名与路径，便于日志与 `ebony-inspect` 定位。
#[derive(Debug, Clone)]
pub struct IoError {
    pub kind: IoErrorKind,
    /// 操作名，如 `pread` / `fsync` / `rename`。
    pub op: &'static str,
    pub path: Option<PathBuf>,
    /// 原始 errno（跨平台不可移植，仅用于日志）。
    pub raw_os: Option<i32>,
    pub detail: String,
}

impl IoError {
    pub fn new(kind: IoErrorKind, op: &'static str) -> Self {
        IoError {
            kind,
            op,
            path: None,
            raw_os: None,
            detail: String::new(),
        }
    }

    pub fn with_path(mut self, p: &Path) -> Self {
        self.path = Some(p.to_path_buf());
        self
    }

    pub fn with_detail(mut self, d: impl Into<String>) -> Self {
        self.detail = d.into();
        self
    }

    #[inline]
    pub fn retryable(&self) -> bool {
        self.kind.retryable()
    }

    /// 把 `std::io::Error` 归一化到本分类。
    pub fn from_std(op: &'static str, e: &std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        let kind = match e.kind() {
            K::Interrupted => IoErrorKind::Interrupted,
            K::WouldBlock => IoErrorKind::WouldBlock,
            K::NotFound => IoErrorKind::NotFound,
            K::PermissionDenied => IoErrorKind::PermissionDenied,
            K::InvalidInput => IoErrorKind::Unaligned,
            K::WriteZero => IoErrorKind::ShortWrite,
            _ => {
                // 不匹配 `ErrorKind::StorageFull`：它 1.83 才稳定，超出本 crate 的 MSRV；
                // 直接按 errno 28（ENOSPC，Linux/macOS 一致）兜底。
                if e.raw_os_error() == Some(28) {
                    IoErrorKind::NoSpace
                } else {
                    IoErrorKind::Io
                }
            }
        };
        IoError {
            kind,
            op,
            path: None,
            raw_os: e.raw_os_error(),
            detail: e.to_string(),
        }
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "io {} [{}]", self.op, self.kind)?;
        if let Some(p) = &self.path {
            write!(f, " path={}", p.display())?;
        }
        if let Some(c) = self.raw_os {
            write!(f, " errno={c}")?;
        }
        if !self.detail.is_empty() {
            write!(f, " ({})", self.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for IoError {}

pub type IoResult<T> = Result<T, IoError>;

/// fsync 语义。`Data` 对应 `fdatasync`，`Full` 对应 `fsync`。
///
/// 纪律（DD-008）：WAL 与 vLog 用 `Data`；manifest 与目录用 `Full`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    Data,
    Full,
}

/// 缓冲区对齐要求（O_DIRECT 前置条件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    /// 无要求（macOS / 普通 buffered IO）。
    None,
    /// 偏移与长度都必须 4KB 对齐。
    Bytes4K,
}

impl Align {
    /// 把 `len` 向上取整到对齐边界。
    #[inline]
    pub fn round_up(self, len: usize) -> usize {
        match self {
            Align::None => len,
            Align::Bytes4K => (len + 4095) & !4095,
        }
    }

    #[inline]
    pub fn is_aligned(self, off: u64, len: usize) -> bool {
        match self {
            Align::None => true,
            Align::Bytes4K => off % 4096 == 0 && len % 4096 == 0,
        }
    }
}

/// 打开文件的选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOpts {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub create_new: bool,
    pub truncate: bool,
    /// 追加写（vLog 热路径）。实现必须保证"偏移由文件自身维护"，
    /// 即 `append` 不需要调用方提供 offset。
    pub append: bool,
    pub align: Align,
    /// 是否尝试 O_DIRECT（不支持时静默降级并置 [`UnifiedFile::is_direct`] 为 false）。
    pub direct: bool,
}

impl Default for OpenOpts {
    fn default() -> Self {
        OpenOpts {
            read: true,
            write: false,
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            align: Align::None,
            direct: false,
        }
    }
}

impl OpenOpts {
    pub fn read_only() -> Self {
        OpenOpts::default()
    }

    pub fn read_write() -> Self {
        OpenOpts {
            write: true,
            ..OpenOpts::default()
        }
    }

    pub fn create_rw() -> Self {
        OpenOpts {
            read: true,
            write: true,
            create: true,
            ..OpenOpts::default()
        }
    }

    pub fn create_rw_direct() -> Self {
        OpenOpts {
            align: Align::Bytes4K,
            direct: true,
            ..OpenOpts::create_rw()
        }
    }

    pub fn append_only() -> Self {
        OpenOpts {
            read: true,
            write: true,
            create: true,
            append: true,
            ..OpenOpts::default()
        }
    }
}

/// 单个文件的统一接口。
///
/// 所有方法都不做重试；错误一律原样返回。
/// 只读内存映射（可选 IO 能力）。
///
/// # 为什么放在 trait 里而不是直接用 `memmap2`
///
/// `VlogReader` 只持有 `Arc<dyn IoBackend>`。若它绕过后端直接 mmap 真实文件，
/// 就会**同时绕过故障注入（`FaultyFs`）与限速（`IoRateLimiter`）** —— 那些测试
/// 会静默失效。所以把 mmap 也做成后端能力：支持的后端返回 `Some`，
/// 不支持（故障注入、io_uring）返回 `None`，调用方回退到 `pread`。
pub trait MappedBytes: Send + Sync {
    /// 映射覆盖的字节数。
    fn len(&self) -> usize;

    /// 映射是否为空（空映射的 `slice` 永远返回 `None`）。
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 取 `[off, off+len)`；越界或不足返回 `None`（调用方应回退到 `pread`）。
    fn slice(&self, off: usize, len: usize) -> Option<&[u8]>;
}

/// 只读映射（mmap）建立后施加的预读建议（S3，2026-12-19）。
///
/// 定义在 `io` 层（L1）而不是 `options` 层（L3）：`io`/`lsm`/`vlog` 都要用它，
/// 依赖方向只能自上而下（见 12 篇 §1.1）。对外仍从
/// [`ebony::options::MapAdvice`](crate::options::MapAdvice) 再导出。
///
/// 只影响**内核预读策略**，不影响数据可见性与正确性；后端不支持映射时全部忽略。
///
/// | 取值 | 内核行为 | 适用场景 |
/// |---|---|---|
/// | [`WillNeed`](Self::WillNeed) | `MADV_WILLNEED`，异步把整个文件读进页缓存 | 热数据、小文件（SST） |
/// | [`Random`](Self::Random) | `MADV_RANDOM`，关掉顺序预读 | 带宽受限、只碰少量 key |
/// | [`None`](Self::None) | 不施加任何建议，走内核默认 | 排查/对比实验 |
///
/// # 为什么需要这个开关（以及为什么默认不改成 `Random`）
///
/// vLog 段默认 512MB，整段 `MADV_WILLNEED` 会在首次读时把整段读进来：实测
/// （2026-12-19 口径 A，真实盘）4KB 点查每次从盘上读 37.3KB。改成 `MADV_RANDOM`
/// 后降到 7.7KB，但 `readrandom` 4,370 op/s vs 11,957 op/s（**−63%**）、p50 245µs
/// vs 4.8µs —— 单线程随机读时正是预读提供了并发度，关掉它等于把请求压成 QD1。
/// 所以默认仍是 `WillNeed`，`Random` 留给"读带宽是硬约束"的场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MapAdvice {
    /// 整文件 `MADV_WILLNEED`（默认，历史行为）。
    #[default]
    WillNeed,
    /// `MADV_RANDOM`：关闭内核顺序预读。
    Random,
    /// 不做任何建议。
    None,
}

impl MapAdvice {
    /// 从字符串解析（`"willneed"` / `"random"` / `"none"`，大小写不敏感）。
    ///
    /// 给 `/api/options` 这类外部入口用；非法取值返回 `None`。
    pub fn parse(s: &str) -> Option<MapAdvice> {
        match s.trim().to_ascii_lowercase().as_str() {
            "willneed" | "will_need" | "default" => Some(MapAdvice::WillNeed),
            "random" => Some(MapAdvice::Random),
            "none" | "off" => Some(MapAdvice::None),
            _ => None,
        }
    }

    /// 规范名字（与 [`parse`](Self::parse) 互逆）。
    pub fn as_str(&self) -> &'static str {
        match self {
            MapAdvice::WillNeed => "willneed",
            MapAdvice::Random => "random",
            MapAdvice::None => "none",
        }
    }
}

pub trait UnifiedFile: Send + Sync {
    /// 定位读。返回值长度可能小于 `len`（EOF），调用方用 [`Self::size`] 判断。
    fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>>;

    /// 定位读到调用方缓冲（不分配、不清零），返回实际读到的字节数（EOF 可短读）。
    ///
    /// 默认实现回退到 [`pread`](Self::pread)；真实文件后端应覆盖以免每次读都
    /// 分配并清零一整块缓冲。
    fn pread_into(&self, off: u64, buf: &mut [u8]) -> IoResult<usize> {
        let data = self.pread(off, buf.len())?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }

    /// 尝试建立**只读内存映射**（可选能力）。
    ///
    /// 默认返回 `None`：不支持的后端（故障注入、io_uring）让调用方回退到 `pread`，
    /// 这样行为与性能退化都是显式可见的，不会静默绕过 IO 抽象。
    fn map_readonly(&self) -> IoResult<Option<Arc<dyn MappedBytes>>> {
        Ok(None)
    }

    /// 同 [`map_readonly`](Self::map_readonly)，但指定预读建议（S3）。
    ///
    /// 默认实现忽略建议，直接调用 `map_readonly` —— 后端要么本来就靠
    /// `pread`，要么没有"预读"这个概念（内存后端），行为不变。
    fn map_readonly_advised(&self, advice: MapAdvice) -> IoResult<Option<Arc<dyn MappedBytes>>> {
        let _ = advice;
        self.map_readonly()
    }

    /// 读满 `len` 字节，EOF 视为错误（`NotFound` 之外的 `Io`）。
    ///
    /// 默认实现基于 `pread` 循环；后端若支持向量读应覆盖。
    fn pread_all(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        let mut cur = off;
        while out.len() < len {
            let chunk = self.pread(cur, len - out.len())?;
            if chunk.is_empty() {
                return Err(
                    IoError::new(IoErrorKind::Io, "pread_all").with_detail(format!(
                        "EOF: 需要 {len} 字节，off={off}，已得 {}",
                        out.len()
                    )),
                );
            }
            cur += chunk.len() as u64;
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// 定位写。返回实际写入字节数（短写必须由调用方处理）。
    fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize>;

    /// 写满全部字节，短写视为错误（08 篇 §8：短写不自动重试，直接上报）。
    fn pwrite_all(&self, off: u64, buf: &[u8]) -> IoResult<()> {
        // I2（08 篇 §1）：写入永不"部分成功"静默返回 —— 短写必须**续写至完成**，
        // 否则返回错误。§8 的错误处理表把上限定为 **3 次**重试。
        //
        // 为什么必须重试而不是直接报错：短写是**正常现象**（信号中断、某些文件系统
        // 的写上限、O_DIRECT 的块边界），把它当成失败会让一条正常的写入偶发失败，
        // 而上层只能整批重做。续写剩余部分才符合 `pwrite_all` 的语义（"all"）。
        const MAX_SHORT_RETRIES: u32 = 3;
        let mut written = 0usize;
        let mut retries = 0u32;
        while written < buf.len() {
            let n = self.pwrite(off + written as u64, &buf[written..])?;
            if n == 0 {
                return Err(
                    IoError::new(IoErrorKind::ShortWrite, "pwrite_all").with_detail(format!(
                        "写返回 0 字节（已写 {written}/{}，off={off}）",
                        buf.len()
                    )),
                );
            }
            written += n;
            if written < buf.len() {
                retries += 1;
                if retries > MAX_SHORT_RETRIES {
                    return Err(
                        IoError::new(IoErrorKind::ShortWrite, "pwrite_all").with_detail(format!(
                            "重试 {MAX_SHORT_RETRIES} 次后仍只写了 {written}/{} 字节，off={off}",
                            buf.len()
                        )),
                    );
                }
            }
        }
        Ok(())
    }

    /// 追加写，返回写入起始偏移。
    fn append(&self, buf: &[u8]) -> IoResult<u64>;

    /// 刷盘。`Data` 不保证元数据落盘（文件大小可能丢），`Full` 保证。
    fn fsync(&self, kind: SyncKind) -> IoResult<()>;

    /// 截断到 `len`。
    fn truncate(&self, len: u64) -> IoResult<()>;

    /// 预分配（不支持时返回 `Ok(false)`，调用方不视为失败）。
    fn preallocate(&self, _len: u64) -> IoResult<bool> {
        Ok(false)
    }

    /// 当前文件长度。
    fn size(&self) -> IoResult<u64>;

    /// 是否为真正的 O_DIRECT（不支持时为 false，见 [`OpenOpts::direct`]）。
    fn is_direct(&self) -> bool {
        false
    }

    /// 文件路径（日志用）。
    fn path(&self) -> &Path;
}

/// 目录级操作：打开文件、rename、删文件、fsync 目录、列目录。
///
/// 上层只依赖本 trait，因此 `FaultyFs` 可以在不改任何调用点的情况下注入故障。
/// 崩溃注入点（11 篇 §5 的 C1~C10）。
///
/// 放在 trait 层而不是 `faulty` 模块，是因为**生产代码也要在正确的时机调用**
/// [`IoBackend::crash_point`]；生产后端是空操作，零成本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// C1：vLog 数据已写、未 fsync。
    BeforeVlogSync,
    /// C2：vLog 已 fsync、WAL 未 fsync。
    AfterVlogSyncBeforeWalSync,
    /// C3：WAL 已 fsync（调用方已 ack）。
    AfterWalSync,
    /// C4：flush 进行中（SST 半写）。
    DuringFlush,
    /// C5：SST 已 rename、manifest 未提交。
    AfterSstRename,
    /// C6：manifest 已 fsync。
    AfterManifestSync,
    /// C7：compaction 进行中（输出未完成）。
    DuringCompaction,
    /// C8：manifest 快照滚动中（`CURRENT` 未切）。
    DuringSnapshotRoll,
    /// C9：GC 拷贝存活条目后、回写 ref 前。
    DuringGcCopy,
    /// C10：GC 已回写 ref、manifest 未提交 `DropSegment`。
    AfterGcRefRewrite,
}

impl CrashPoint {
    pub fn name(self) -> &'static str {
        match self {
            CrashPoint::BeforeVlogSync => "BeforeVlogSync",
            CrashPoint::AfterVlogSyncBeforeWalSync => "AfterVlogSyncBeforeWalSync",
            CrashPoint::AfterWalSync => "AfterWalSync",
            CrashPoint::DuringFlush => "DuringFlush",
            CrashPoint::AfterSstRename => "AfterSstRename",
            CrashPoint::AfterManifestSync => "AfterManifestSync",
            CrashPoint::DuringCompaction => "DuringCompaction",
            CrashPoint::DuringSnapshotRoll => "DuringSnapshotRoll",
            CrashPoint::DuringGcCopy => "DuringGcCopy",
            CrashPoint::AfterGcRefRewrite => "AfterGcRefRewrite",
        }
    }
}

pub trait IoBackend: Send + Sync {
    fn open(&self, path: &Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>>;

    /// 原子替换（同目录内）。`CURRENT` 切换与 `MANIFEST` 滚动依赖此语义（DD-013）。
    fn rename(&self, from: &Path, to: &Path) -> IoResult<()>;

    fn remove(&self, path: &Path) -> IoResult<()>;

    /// fsync 目录项。macOS 上返回 EINVAL，视为成功（08 篇 §3.2）。
    fn fsync_dir(&self, path: &Path) -> IoResult<()>;

    /// 列出目录下的普通文件名（不含 `.`/`..`）。
    fn list_dir(&self, path: &Path) -> IoResult<Vec<String>>;

    /// 原子读整个小文件（用于 `CURRENT`）。读到一半失败必须报错，不得返回截断内容。
    fn read_atomically(&self, path: &Path) -> IoResult<Vec<u8>> {
        let f = self.open(path, OpenOpts::read_only())?;
        let size = f.size()?;
        f.pread_all(0, size as usize)
    }

    fn exists(&self, path: &Path) -> bool {
        self.open(path, OpenOpts::read_only()).is_ok()
    }

    /// 崩溃点钩子（11 篇 §5、DD-028）。
    ///
    /// 生产后端（`SyncIo` / `UringIo`）**不实现**它 —— 默认空操作，编译期内联掉。
    /// `FaultyFs` 按 `crash_at` 配置在这里返回错误，模拟"此刻掉电"。
    ///
    /// 调用点必须是"语义上的原子边界"：调用失败后，磁盘上只能留下该点之前
    /// 已经确认落盘的内容。
    fn crash_point(&self, _point: CrashPoint) -> IoResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_rounding() {
        assert_eq!(Align::None.round_up(1), 1);
        assert_eq!(Align::Bytes4K.round_up(1), 4096);
        assert_eq!(Align::Bytes4K.round_up(4096), 4096);
        assert_eq!(Align::Bytes4K.round_up(4097), 8192);
        assert!(Align::Bytes4K.is_aligned(8192, 4096));
        assert!(!Align::Bytes4K.is_aligned(8192, 100));
        assert!(!Align::Bytes4K.is_aligned(1, 4096));
    }

    #[test]
    fn error_classification() {
        assert!(IoErrorKind::Interrupted.retryable());
        assert!(IoErrorKind::WouldBlock.retryable());
        assert!(!IoErrorKind::ShortWrite.retryable());
        assert!(IoErrorKind::NoSpace.fatal_for_write());
        assert!(!IoErrorKind::NotFound.fatal_for_write());

        let e = std::io::Error::from_raw_os_error(28); // ENOSPC
        assert_eq!(IoError::from_std("pwrite", &e).kind, IoErrorKind::NoSpace);

        let e = std::io::Error::from(std::io::ErrorKind::Interrupted);
        assert!(IoError::from_std("pread", &e).retryable());
    }

    #[test]
    fn open_opts_constructors() {
        assert!(OpenOpts::read_write().write);
        assert!(!OpenOpts::read_only().write);
        assert!(OpenOpts::create_rw().create);
        assert_eq!(OpenOpts::create_rw_direct().align, Align::Bytes4K);
        assert!(OpenOpts::append_only().append);
    }
}
