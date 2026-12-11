//! `FaultyFs`：故障注入后端（08 篇 §9）。
//!
//! 设计目标：让"每个 IO 边界的失败"都能在**普通单元测试**里确定性复现，
//! 不需要真实断电、不需要 root、不需要 FUSE。
//!
//! | 字段 | 语义 |
//! |---|---|
//! | `pwrite_short` | 按概率只写一半（触发 `pwrite_all` 的短写检测） |
//! | `pwrite_eio` | 按概率返回 EIO |
//! | `drop_fsync` | 按概率"假装 fsync 成功"（数据留在缓存里，掉电即丢） |
//! | `drop_fsync_after_n` | 前 n 次正常，之后全部丢弃 |
//! | `fsync_eio` | 按概率让 `fsync` 返回 EIO（真实失败，而不是"假装成功"） |
//! | `drop_rename` | 按概率"假装 rename 成功"（文件仍在旧路径） |
//! | `drop_dir_sync` | 按概率跳过目录 fsync |
//! | `corrupt_on_read` | 读过 `after_bytes` 后按概率翻转一个字节（模拟位翻转） |
//! | `truncate_fail` | `truncate` 一律失败 |
//! | `enospc_after_bytes` | 累计写入超过阈值后返回 `NoSpace` |
//! | `crash_at` | 由调用方在语义位置显式 [`FaultyFs::crash`]，命中即返回错误 |
//!
//! # DD-028：`crash_at` 为什么不 abort
//!
//! 08 篇原文写"到点直接进程 abort（模拟断电）"。在 `cargo test` 进程内 abort 会杀掉
//! 整个测试运行器，无法写断言。落地为两个等价能力：
//!
//! 1. [`FaultyFs::crash`]：在调用方指定的语义位置返回 `InjectedCrash` 错误，用于
//!    "错误传播路径"的断言；
//! 2. [`FaultyFs::simulate_crash`]：把所有已打开文件**截断到最后一次成功 fsync 的长度**，
//!    然后丢弃后续写入 —— 这正是掉电后磁盘上的真实内容边界，用于"重启后可恢复性"的断言。
//!
//! 两者合起来覆盖了 abort 方案能验证的全部语义（未 fsync 的尾部丢失、已 fsync 的
//! 必须存活），且可确定性重放。
//!
//! # 概率与确定性
//!
//! 概率字段用**内置 xorshift 种子**（[`FaultyFs::with_seed`]），因此同一 seed + 同一
//! 操作序列必然产生同一故障序列；测试用 `Some(1.0)` 表示"必定发生"，避免依赖运气。

use crate::io::traits::{
    IoBackend, IoError, IoErrorKind, IoResult, OpenOpts, SyncKind, UnifiedFile,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use crate::io::traits::CrashPoint;

/// 故障配置。默认全关。
#[derive(Debug, Clone, Default)]
pub struct FaultConfig {
    pub pwrite_short: Option<f64>,
    pub pwrite_eio: Option<f64>,
    pub drop_fsync: Option<f64>,
    pub drop_fsync_after_n: Option<u64>,
    /// 让 `fsync` **返回 EIO**（与 `drop_fsync` 的"假装成功"相反）。
    ///
    /// 两种故障的后果完全不同：
    /// - `drop_fsync`：数据没落盘，但调用方以为成功了 → 掉电后丢；
    /// - `fsync_eio`：调用方立刻知道失败 → 必须 fail-stop（02 篇 §11 第 4 项）。
    pub fsync_eio: Option<f64>,
    pub drop_rename: Option<f64>,
    pub drop_dir_sync: Option<f64>,
    /// `(after_bytes, probability)`
    pub corrupt_on_read: Option<(u64, f64)>,
    pub truncate_fail: bool,
    pub enospc_after_bytes: Option<u64>,
    pub crash_at: Option<CrashPoint>,
}

impl FaultConfig {
    pub fn none() -> Self {
        FaultConfig::default()
    }
}

/// 全局共享的计数器与随机源。
///
/// **必须跨文件共享**：否则 `FaultyFs::short_writes()` 之类的观测接口永远读到 0，
/// 测试就无法断言"故障确实被注入了"。
#[derive(Debug)]
struct Counters {
    rng: AtomicU64,
    fsync_count: AtomicU64,
    written_bytes: AtomicU64,
    read_bytes: AtomicU64,
    short_writes: AtomicU64,
}

impl Counters {
    fn new(seed: u64) -> Self {
        Counters {
            rng: AtomicU64::new(seed | 1),
            fsync_count: AtomicU64::new(0),
            written_bytes: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            short_writes: AtomicU64::new(0),
        }
    }

    /// xorshift64*，线程安全。
    fn next_u64(&self) -> u64 {
        let mut cur = self.rng.load(Ordering::Relaxed);
        loop {
            let mut x = cur;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let next = x;
            match self
                .rng
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return next.wrapping_mul(0x2545_F491_4F6C_DD1D),
                Err(actual) => cur = actual,
            }
        }
    }

    /// 概率判定。`p >= 1.0` 恒真，`p <= 0` 恒假。
    fn hit(&self, p: Option<f64>) -> bool {
        match p {
            None => false,
            Some(p) if p <= 0.0 => false,
            Some(p) if p >= 1.0 => true,
            Some(p) => {
                let r = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
                r < p
            }
        }
    }

    /// 是否丢弃本次 fsync。
    fn should_drop_fsync(&self, cfg: &FaultConfig) -> bool {
        let count = self.fsync_count.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(n) = cfg.drop_fsync_after_n {
            if count > n {
                return true;
            }
        }
        self.hit(cfg.drop_fsync)
    }
}

/// 单个文件的同步状态（`simulate_crash` 用）。
#[derive(Debug)]
struct FileState {
    /// 最后一次成功 fsync 时的文件长度。
    synced_len: AtomicU64,
    /// 是否成功 fsync 过（决定 `synced_len` 是否可信）。
    ever_synced: AtomicBool,
}

/// 故障注入后端。
pub struct FaultyFs {
    inner: Arc<dyn IoBackend>,
    /// 可替换的故障配置：测试经常需要"先让库正常建好，再武装故障"，
    /// 否则连 `CURRENT` / 初始 manifest 都写不出来，根本进不到可测状态。
    cfg: Arc<Mutex<Arc<FaultConfig>>>,
    counters: Arc<Counters>,
    /// `path -> state`：`simulate_crash` 要按路径重新打开文件截断。
    ///
    /// **每个路径只有一个状态**（DD-070）。持久性是**文件**的属性，不是句柄的：
    /// 若每次 `open` 都新建状态，同一文件会被多个历史句柄各记一个 `synced_len`，
    /// `simulate_crash` 取到最旧的那个就会把**已经 fsync 过的数据**也截掉 ——
    /// 那是假阳性，会把正确的实现误判成"已 ack 数据丢失"。
    files: Mutex<HashMap<PathBuf, Arc<FileState>>>,
}

// `Arc<dyn IoBackend>` 不实现 Debug，手写一个只暴露配置的实现。
impl std::fmt::Debug for FaultyFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultyFs")
            .field("cfg", &self.cfg)
            .field(
                "files",
                // LOCK-ORDER: L0 faulty-config
                &self.files.lock().map(|v| v.len()).unwrap_or_default(),
            )
            .finish_non_exhaustive()
    }
}

impl FaultyFs {
    pub fn new(inner: Arc<dyn IoBackend>, cfg: FaultConfig) -> Self {
        Self::with_seed(inner, cfg, 0x5DEE_CE66_D1CE_4F00)
    }

    pub fn with_seed(inner: Arc<dyn IoBackend>, cfg: FaultConfig, seed: u64) -> Self {
        FaultyFs {
            inner,
            cfg: Arc::new(Mutex::new(Arc::new(cfg))),
            counters: Arc::new(Counters::new(seed)),
            files: Mutex::new(HashMap::new()),
        }
    }

    /// 打开之后**再武装**故障（测试用）。
    ///
    /// 典型用法：先用 `FaultConfig::none()` 打开库（让建库/manifest 正常完成），
    /// 再 `arm()` 注入写路径故障，这样断言才落在"运行期"而不是"建库期"。
    pub fn arm(&self, cfg: FaultConfig) {
        // LOCK-ORDER: L0 faulty-config
        *self.cfg.lock().expect("faulty cfg 锁中毒") = Arc::new(cfg);
    }

    /// 取当前配置的快照（`FaultConfig` 全是 Copy 字段，克隆很便宜）。
    fn cfg(&self) -> Arc<FaultConfig> {
        // LOCK-ORDER: L0 faulty-config
        Arc::clone(&self.cfg.lock().expect("faulty cfg 锁中毒"))
    }

    pub fn config(&self) -> Arc<FaultConfig> {
        self.cfg()
    }

    /// 已发生的短写次数。
    pub fn short_writes(&self) -> u64 {
        self.counters.short_writes.load(Ordering::Relaxed)
    }

    /// 已发生的 fsync 调用次数（含被丢弃的）。
    pub fn fsync_calls(&self) -> u64 {
        self.counters.fsync_count.load(Ordering::Relaxed)
    }

    /// 已通过 `pwrite` 写出的字节数（含被短写/被丢弃的部分）。
    ///
    /// 用来断言"某条路径**一个字节都没写**"——比如 trivial move 只改元数据，
    /// 用它比断言 `outcome.output_bytes == 0` 更强：后者只说明"统计为 0"，
    /// 前者说明"IO 层真的没发生写"。
    pub fn written_bytes(&self) -> u64 {
        self.counters.written_bytes.load(Ordering::Relaxed)
    }

    /// 已通过 `pread` 读入的字节数。
    pub fn read_bytes(&self) -> u64 {
        self.counters.read_bytes.load(Ordering::Relaxed)
    }

    /// 在调用方指定的语义位置触发崩溃注入（DD-028）。
    pub fn crash(&self, point: CrashPoint) -> IoResult<()> {
        if self.cfg().crash_at == Some(point) {
            return Err(IoError::new(IoErrorKind::Io, "injected_crash")
                .with_detail(format!("crash point {}", point.name())));
        }
        Ok(())
    }

    /// 模拟掉电：所有文件截断到最后一次成功 fsync 的长度（DD-028）。
    ///
    /// 从未 fsync 过的文件截断为 0（对新建文件成立：其内容从未被确认落盘）。
    /// 文件已被删除（正常场景，例如 WAL 轮转）则跳过。
    /// 返回被截断的文件数。
    pub fn simulate_crash(&self) -> IoResult<usize> {
        let entries: Vec<(PathBuf, Arc<FileState>)> = {
            // LOCK-ORDER: L0 faulty-config
            let files = self.files.lock().expect("faulty files 锁中毒");
            files
                .iter()
                .map(|(p, s)| (p.clone(), Arc::clone(s)))
                .collect()
        };
        let mut truncated = 0;
        for (path, st) in entries {
            let target = if st.ever_synced.load(Ordering::Acquire) {
                st.synced_len.load(Ordering::Acquire)
            } else {
                0
            };
            let f = match self.inner.open(&path, OpenOpts::read_write()) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let size = f.size()?;
            if size > target {
                f.truncate(target)?;
                f.fsync(SyncKind::Full)?;
                truncated += 1;
            }
        }
        Ok(truncated)
    }
}

impl IoBackend for FaultyFs {
    /// 11 篇 §5 的崩溃点钩子：按 `crash_at` 配置在语义原子边界返回错误。
    fn crash_point(&self, point: crate::io::traits::CrashPoint) -> IoResult<()> {
        self.crash(point)
    }

    fn open(&self, path: &Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>> {
        let inner = self.inner.open(path, opts)?;
        let size = inner.size().unwrap_or(0);
        let st = {
            // LOCK-ORDER: L0 faulty-config
            let mut files = self.files.lock().expect("faulty files 锁中毒");
            match files.get(path) {
                // 同一文件被再次打开：沿用既有状态，**不要**重置 synced_len。
                // 只做一件事：若文件比记录的"已落盘长度"还短（被外部截断/重建），
                // 就把 synced_len 收敛到实际大小，避免声称比磁盘更多的持久性。
                Some(st) => {
                    let synced = st.synced_len.load(Ordering::Acquire);
                    if size < synced {
                        st.synced_len.store(size, Ordering::Release);
                    }
                    if size > 0 {
                        st.ever_synced.store(true, Ordering::Release);
                    }
                    Arc::clone(st)
                }
                None => {
                    let st = Arc::new(FileState {
                        synced_len: AtomicU64::new(size),
                        // 已存在且非空的文件视为此前落过盘（否则 simulate_crash 会误删历史数据）。
                        ever_synced: AtomicBool::new(size > 0),
                    });
                    files.insert(path.to_path_buf(), Arc::clone(&st));
                    st
                }
            }
        };
        Ok(Box::new(FaultyFile {
            inner,
            state: st,
            cfg: Arc::clone(&self.cfg),
            counters: Arc::clone(&self.counters),
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> IoResult<()> {
        if self.counters.hit(self.cfg().drop_rename) {
            // 假装成功：文件仍在旧路径，重启后由"孤儿/临时文件清理"处理（06 篇）。
            return Ok(());
        }
        self.inner.rename(from, to)?;
        // 路径迁移：登记新路径，避免 simulate_crash 找不到文件。
        // LOCK-ORDER: L0 faulty-config
        let mut files = self.files.lock().expect("faulty files 锁中毒");
        if let Some(st) = files.remove(from) {
            files.insert(to.to_path_buf(), st);
        }
        Ok(())
    }

    fn remove(&self, path: &Path) -> IoResult<()> {
        self.inner.remove(path)
    }

    fn fsync_dir(&self, path: &Path) -> IoResult<()> {
        if self.counters.hit(self.cfg().drop_dir_sync) {
            return Ok(());
        }
        self.inner.fsync_dir(path)
    }

    fn list_dir(&self, path: &Path) -> IoResult<Vec<String>> {
        self.inner.list_dir(path)
    }
}

/// 被注入故障的文件句柄。
struct FaultyFile {
    inner: Box<dyn UnifiedFile>,
    state: Arc<FileState>,
    /// **共享**配置单元（不是快照）：`FaultyFs::arm()` 之后，已打开的文件也要立刻
    /// 用上新配置，否则"先建库、再武装故障"的测试全部失效。
    cfg: Arc<Mutex<Arc<FaultConfig>>>,
    counters: Arc<Counters>,
}

impl FaultyFile {
    fn cfg(&self) -> Arc<FaultConfig> {
        // LOCK-ORDER: L0 faulty-config
        Arc::clone(&self.cfg.lock().expect("faulty cfg 锁中毒"))
    }
}

// `Box<dyn UnifiedFile>` 不实现 Debug，手写一个只暴露路径的实现。
impl std::fmt::Debug for FaultyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultyFile")
            .field("path", &self.inner.path())
            .finish_non_exhaustive()
    }
}

impl UnifiedFile for FaultyFile {
    fn pread(&self, off: u64, len: usize) -> IoResult<Vec<u8>> {
        let mut buf = self.inner.pread(off, len)?;
        // **无条件**计数（DD-071）：原先只在配置 `corrupt_on_read` 时才累加。
        let seen = self
            .counters
            .read_bytes
            .fetch_add(buf.len() as u64, Ordering::AcqRel);
        if let Some((after, p)) = self.cfg().corrupt_on_read {
            if seen + buf.len() as u64 >= after && !buf.is_empty() && self.counters.hit(Some(p)) {
                let idx = (self.counters.next_u64() as usize) % buf.len();
                buf[idx] ^= 0xFF;
            }
        }
        Ok(buf)
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> IoResult<usize> {
        // **无条件**计数（DD-071）：原先只在配置了 `enospc_after_bytes` 时才累加，
        // 于是 `written_bytes()` 在正常配置下恒为 0 —— 用它断言"零 pwrite"
        // （04 篇 trivial move）就是空转。字节计数必须在任何配置下都成立。
        let total = self
            .counters
            .written_bytes
            .fetch_add(buf.len() as u64, Ordering::AcqRel)
            + buf.len() as u64;
        if let Some(limit) = self.cfg().enospc_after_bytes {
            if total > limit {
                return Err(IoError::new(IoErrorKind::NoSpace, "pwrite")
                    .with_detail(format!("注入 ENOSPC: {total} > {limit}")));
            }
        }
        if self.counters.hit(self.cfg().pwrite_eio) {
            return Err(IoError::new(IoErrorKind::Io, "pwrite").with_detail("注入 EIO"));
        }
        if self.counters.hit(self.cfg().pwrite_short) {
            let half = buf.len() / 2;
            if half > 0 {
                self.counters.short_writes.fetch_add(1, Ordering::Relaxed);
                return self.inner.pwrite(off, &buf[..half]);
            }
        }
        self.inner.pwrite(off, buf)
    }

    fn append(&self, buf: &[u8]) -> IoResult<u64> {
        // 与 `pwrite` 同理：**无条件**计数（DD-071）。
        let total = self
            .counters
            .written_bytes
            .fetch_add(buf.len() as u64, Ordering::AcqRel)
            + buf.len() as u64;
        if let Some(limit) = self.cfg().enospc_after_bytes {
            if total > limit {
                return Err(IoError::new(IoErrorKind::NoSpace, "append")
                    .with_detail(format!("注入 ENOSPC: {total} > {limit}")));
            }
        }
        self.inner.append(buf)
    }

    fn fsync(&self, kind: SyncKind) -> IoResult<()> {
        if self.counters.hit(self.cfg().fsync_eio) {
            return Err(IoError::new(IoErrorKind::Io, "fsync")
                .with_detail("注入 fsync EIO（真实失败，不是假装成功）"));
        }
        if self.counters.should_drop_fsync(&self.cfg()) {
            // 假装成功：不调用内核，也不更新 synced_len（掉电后这段会丢）。
            return Ok(());
        }
        self.inner.fsync(kind)?;
        let size = self.inner.size()?;
        self.state.synced_len.store(size, Ordering::Release);
        self.state.ever_synced.store(true, Ordering::Release);
        Ok(())
    }

    fn truncate(&self, len: u64) -> IoResult<()> {
        if self.cfg().truncate_fail {
            return Err(IoError::new(IoErrorKind::Io, "truncate").with_detail("注入 truncate 失败"));
        }
        self.inner.truncate(len)?;
        self.state.synced_len.store(len, Ordering::Release);
        self.state.ever_synced.store(true, Ordering::Release);
        Ok(())
    }

    fn preallocate(&self, len: u64) -> IoResult<bool> {
        self.inner.preallocate(len)
    }

    fn size(&self) -> IoResult<u64> {
        self.inner.size()
    }

    fn is_direct(&self) -> bool {
        self.inner.is_direct()
    }

    fn path(&self) -> &Path {
        self.inner.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::sync_io::SyncIo;
    use std::sync::atomic::AtomicU32;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-faulty-{}-{}-{}",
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

    fn faulty(cfg: FaultConfig) -> Arc<FaultyFs> {
        Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), cfg))
    }

    #[test]
    fn no_faults_behaves_like_sync_io() {
        let d = TempDir::new("clean");
        let fs = faulty(FaultConfig::none());
        let p = d.join("a.dat");
        let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"hello").unwrap();
        f.fsync(SyncKind::Data).unwrap();
        assert_eq!(f.pread(0, 5).unwrap(), b"hello");
        assert_eq!(fs.simulate_crash().unwrap(), 0, "全部已同步，无需截断");
        assert_eq!(f.pread(0, 5).unwrap(), b"hello");
    }

    #[test]
    fn short_write_is_detected_by_pwrite_all() {
        let d = TempDir::new("short");
        let fs = faulty(FaultConfig {
            pwrite_short: Some(1.0),
            ..FaultConfig::none()
        });
        let f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
        // 每次都只写一半 → pwrite_all **续写至完成**（I2），最多重试 3 次；
        // 重试耗尽仍不完整 → 报 ShortWrite（08 篇 §8 的错误处理表）。
        let want = b"0123456789";
        let e = f.pwrite_all(0, want).unwrap_err();
        assert_eq!(e.kind, IoErrorKind::ShortWrite);
        assert!(
            fs.short_writes() > 1,
            "续写会多次触发短写，实际 {} 次（若为 1 说明根本没重试）",
            fs.short_writes()
        );

        // 关键不变量（I2）：失败时**已落盘的部分必须是正确的字首**，
        // 不能出现错位/错值；也绝不能"写了一半却返回成功"。
        let size = f.size().unwrap() as usize;
        assert!(size < want.len(), "不完整时不得声称写完（size={size}）");
        let landed = f.pread(0, size).unwrap();
        assert_eq!(
            &landed[..],
            &want[..size],
            "已落盘字节必须是原数据的字首（短写不得写错位置）"
        );
    }

    #[test]
    fn eio_propagates() {
        let d = TempDir::new("eio");
        let fs = faulty(FaultConfig {
            pwrite_eio: Some(1.0),
            ..FaultConfig::none()
        });
        let f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
        let e = f.pwrite(0, b"x").unwrap_err();
        assert_eq!(e.kind, IoErrorKind::Io);
        assert!(e.detail.contains("EIO"));
    }

    #[test]
    fn enospc_after_threshold() {
        let d = TempDir::new("enospc");
        let fs = faulty(FaultConfig {
            enospc_after_bytes: Some(10),
            ..FaultConfig::none()
        });
        let f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"0123456789").unwrap();
        let e = f.pwrite_all(10, b"x").unwrap_err();
        assert_eq!(e.kind, IoErrorKind::NoSpace);
        assert!(e.kind.fatal_for_write(), "ENOSPC 必须触发只读降级");
    }

    #[test]
    fn drop_fsync_loses_unsynced_tail() {
        let d = TempDir::new("dropfsync");
        let fs = faulty(FaultConfig {
            drop_fsync: Some(1.0),
            ..FaultConfig::none()
        });
        let p = d.join("a.dat");
        {
            let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"aaaa").unwrap();
            f.fsync(SyncKind::Data).unwrap(); // 被丢弃
            f.pwrite_all(4, b"bbbb").unwrap();
            f.fsync(SyncKind::Data).unwrap(); // 被丢弃
        }
        fs.simulate_crash().unwrap();
        let f = fs.open(&p, OpenOpts::read_only()).unwrap();
        assert_eq!(f.size().unwrap(), 0, "未 fsync 的内容必须消失");
    }

    #[test]
    fn drop_fsync_after_n_keeps_earlier_data() {
        let d = TempDir::new("dropafter");
        let fs = faulty(FaultConfig {
            drop_fsync_after_n: Some(1),
            ..FaultConfig::none()
        });
        let p = d.join("a.dat");
        {
            let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"synced").unwrap();
            f.fsync(SyncKind::Data).unwrap(); // 第 1 次：正常
            f.pwrite_all(6, b"lost!!").unwrap();
            f.fsync(SyncKind::Data).unwrap(); // 第 2 次：丢弃
        }
        fs.simulate_crash().unwrap();
        let f = fs.open(&p, OpenOpts::read_only()).unwrap();
        assert_eq!(f.size().unwrap(), 6, "只保留第一次 fsync 的长度");
        assert_eq!(f.pread(0, 6).unwrap(), b"synced");
    }

    #[test]
    fn drop_rename_keeps_old_path() {
        let d = TempDir::new("droprename");
        let fs = faulty(FaultConfig {
            drop_rename: Some(1.0),
            ..FaultConfig::none()
        });
        let a = d.join("a.tmp");
        let b = d.join("a.dat");
        {
            let f = fs.open(&a, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"x").unwrap();
        }
        fs.rename(&a, &b).unwrap(); // 假装成功
        assert!(fs.exists(&a), "rename 被丢弃后旧路径必须仍存在");
        assert!(!fs.exists(&b));
    }

    #[test]
    fn successful_rename_tracks_new_path_for_crash() {
        let d = TempDir::new("renameok");
        let fs = faulty(FaultConfig::none());
        let a = d.join("a.tmp");
        let b = d.join("a.dat");
        {
            let f = fs.open(&a, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"data").unwrap();
            // 不 fsync：崩溃后应被截断为 0，且必须作用在**新路径**上
        }
        fs.rename(&a, &b).unwrap();
        assert_eq!(fs.simulate_crash().unwrap(), 1);
        let f = fs.open(&b, OpenOpts::read_only()).unwrap();
        assert_eq!(f.size().unwrap(), 0);
    }

    #[test]
    fn corrupt_on_read_flips_exactly_one_byte() {
        let d = TempDir::new("corrupt");
        let fs = faulty(FaultConfig {
            corrupt_on_read: Some((0, 1.0)),
            ..FaultConfig::none()
        });
        let p = d.join("a.dat");
        let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"0123456789").unwrap();
        let got = f.pread(0, 10).unwrap();
        assert_eq!(got.len(), 10);
        assert_ne!(got, b"0123456789", "应注入位翻转");
        let diff = got
            .iter()
            .zip(b"0123456789")
            .filter(|(a, b)| *a != *b)
            .count();
        assert_eq!(diff, 1);
    }

    #[test]
    fn corrupt_on_read_respects_threshold() {
        let d = TempDir::new("corruptthr");
        let fs = faulty(FaultConfig {
            corrupt_on_read: Some((100, 1.0)),
            ..FaultConfig::none()
        });
        let p = d.join("a.dat");
        let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"0123456789").unwrap();
        // 前 100 字节以内不注入
        assert_eq!(f.pread(0, 10).unwrap(), b"0123456789");
    }

    #[test]
    fn truncate_fail_injects_error() {
        let d = TempDir::new("truncfail");
        let fs = faulty(FaultConfig {
            truncate_fail: true,
            ..FaultConfig::none()
        });
        let f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
        f.pwrite_all(0, b"abc").unwrap();
        assert!(f.truncate(0).is_err());
    }

    #[test]
    fn crash_point_only_fires_when_matched() {
        let d = TempDir::new("crash");
        let fs = faulty(FaultConfig {
            crash_at: Some(CrashPoint::AfterWalSync),
            ..FaultConfig::none()
        });
        let _f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
        fs.crash(CrashPoint::AfterSstRename).unwrap();
        fs.crash(CrashPoint::DuringFlush).unwrap();
        let e = fs.crash(CrashPoint::AfterWalSync).unwrap_err();
        assert!(e.detail.contains("AfterWalSync"));
    }

    #[test]
    fn simulate_crash_is_idempotent() {
        let d = TempDir::new("idem");
        let fs = faulty(FaultConfig::none());
        let p = d.join("a.dat");
        {
            let f = fs.open(&p, OpenOpts::create_rw()).unwrap();
            f.pwrite_all(0, b"abc").unwrap();
            f.fsync(SyncKind::Full).unwrap();
        }
        assert_eq!(fs.simulate_crash().unwrap(), 0);
        assert_eq!(fs.simulate_crash().unwrap(), 0);
        let f = fs.open(&p, OpenOpts::read_only()).unwrap();
        assert_eq!(f.pread(0, 3).unwrap(), b"abc");
    }

    #[test]
    fn deterministic_with_same_seed() {
        let run = |seed: u64| {
            let d = TempDir::new("det");
            let fs = Arc::new(FaultyFs::with_seed(
                Arc::new(SyncIo::new()),
                FaultConfig {
                    pwrite_short: Some(0.5),
                    ..FaultConfig::none()
                },
                seed,
            ));
            let f = fs.open(&d.join("a.dat"), OpenOpts::create_rw()).unwrap();
            let mut pattern = Vec::new();
            for i in 0..20u64 {
                pattern.push(
                    f.pwrite(i * 16, &[0u8; 16])
                        .map(|n| n == 16)
                        .unwrap_or(false),
                );
            }
            pattern
        };
        assert_eq!(run(42), run(42), "同一 seed 必须产生同一故障序列");
    }
}
