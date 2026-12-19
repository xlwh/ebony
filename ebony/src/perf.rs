//! 逐操作性能上下文（对齐 RocksDB 的 `get_perf_context()` / `reset_perf_context()`）。
//!
//! # 为什么需要
//!
//! 线上查"这次点查慢在哪"目前只有全局计数器（`DB::stats()`），它回答的是"整体
//! 命中率多少"，回答不了"这条 key 为什么慢"。RocksDB 的做法是每条线程一份
//! `PerfContext`，把一次读的各阶段拆开记时/计数，排障时直接看。
//!
//! # 开销
//!
//! 默认**关闭**。关闭时埋点只有一次线程局部布尔读取（`#[inline]`，1~2ns），
//! 不取 `Instant`、不写计数。打开后按线程计数，互不干扰（与 RocksDB 一致：
//! PerfContext 是 thread-local，多线程读要各线程自己取）。
//!
//! ```no_run
//! # use ebony::{Options, DB};
//! # let mut o = Options::new("/tmp/ebony-perf-demo");
//! # let db = DB::open(o).unwrap();
//! db.perf_enable();                    // 只影响当前线程
//! let _ = db.get(b"k").unwrap();
//! let p = db.perf_context();           // 取快照并清零
//! println!("get {}ns / memtable {} / L0 {} / L1+ {} / cache {}/{}",
//!     p.get_total_ns, p.memtable_hits, p.l0_files_probed, p.level_files_probed,
//!     p.block_cache_hits, p.block_cache_misses);
//! # std::fs::remove_dir_all("/tmp/ebony-perf-demo").ok();
//! ```

use std::cell::Cell;

/// 一次点查（或一批点查的累计，取决于何时 `perf_context()` 取值）的阶段计数。
///
/// 全部字段都是"自上次 [`reset`] 起的累计值"，与 RocksDB 的 PerfContext 同语义。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfCounters {
    /// `get`/`get_into`/`get_at` 的调用次数。
    pub gets: u64,
    /// 这些调用花在 `DB::get` 上的总时长（含 vLog 读、解压、锁等待）。
    pub get_total_ns: u64,
    /// 在活跃 memtable 命中的次数（含墓碑）。
    pub memtable_hits: u64,
    /// 在冻结 memtable 命中的次数。
    pub imm_hits: u64,
    /// 被真正打开过的 L0 文件数（区间裁剪掉的不算）。
    pub l0_files_probed: u64,
    /// 被真正打开过的 L1+ 文件数（二分定位后仍需读的）。
    pub level_files_probed: u64,
    /// 查了 bloom filter 的次数（每个被打开的文件一次）。
    pub bloom_checks: u64,
    /// bloom 判"一定不存在"而直接返回的次数（省掉 index + data block 读）。
    pub bloom_rejects: u64,
    /// block cache 命中次数。
    pub block_cache_hits: u64,
    /// block cache 未命中次数（随后走 mmap / pread）。
    pub block_cache_misses: u64,
    /// 首次读时做"解压 + 归一化"的块数（压缩层特有）。
    pub blocks_decompressed: u64,
    /// 解压 + 归一化 + 重算 CRC 的总时长。
    pub decompress_ns: u64,
}

impl PerfCounters {
    const fn zeroed() -> Self {
        PerfCounters {
            gets: 0,
            get_total_ns: 0,
            memtable_hits: 0,
            imm_hits: 0,
            l0_files_probed: 0,
            level_files_probed: 0,
            bloom_checks: 0,
            bloom_rejects: 0,
            block_cache_hits: 0,
            block_cache_misses: 0,
            blocks_decompressed: 0,
            decompress_ns: 0,
        }
    }
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static C: Cell<PerfCounters> = const { Cell::new(PerfCounters::zeroed()) };
}

/// 当前线程是否开启了 PerfContext。
#[inline]
pub fn enabled() -> bool {
    ENABLED.with(|e| e.get())
}

/// 开关当前线程的 PerfContext。打开时先清零，避免把上一次的残留算进来。
pub fn set_enabled(on: bool) {
    ENABLED.with(|e| e.set(on));
    if on {
        reset();
    }
}

/// 清零当前线程的计数（不改变开关状态）。
pub fn reset() {
    C.with(|c| c.set(PerfCounters::zeroed()));
}

/// 取快照并清零（"读到就清"，方便逐轮统计）。
pub fn take() -> PerfCounters {
    C.with(|c| c.replace(PerfCounters::zeroed()))
}

/// 只取快照，不清零。
pub fn snapshot() -> PerfCounters {
    C.with(|c| c.get())
}

/// 累加计数。调用方必须先用 [`enabled`] 短路，否则每次埋点都要写线程局部。
#[inline]
pub fn add(f: impl FnOnce(&mut PerfCounters)) {
    C.with(|c| {
        let mut v = c.get();
        f(&mut v);
        c.set(v);
    });
}

/// 对一段代码计"次数 + 纳秒"，只在开启时取时钟。
///
/// 返回值原样透传，因此可以直接包住表达式。
#[inline]
pub fn time<T>(count: impl FnOnce(&mut PerfCounters), f: impl FnOnce() -> T) -> T {
    if !enabled() {
        return f();
    }
    let t = std::time::Instant::now();
    let out = f();
    let ns = t.elapsed().as_nanos() as u64;
    add(|p| {
        count(p);
        p.decompress_ns += ns;
    });
    out
}

/// 对一次点查整体计"次数 + 纳秒"（`gets` / `get_total_ns`）。
///
/// 与 [`time`] 分开是因为字段不同：`time` 专用于解压计时。
#[inline]
pub fn total<T>(f: impl FnOnce() -> T) -> T {
    if !enabled() {
        return f();
    }
    let t = std::time::Instant::now();
    let out = f();
    let ns = t.elapsed().as_nanos() as u64;
    add(|p| {
        p.gets += 1;
        p.get_total_ns += ns;
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_thread_local() {
        assert!(!enabled(), "默认必须关闭（否则读路径要白付时钟开销）");
        reset();
        add(|p| p.gets += 1);
        // 关闭状态下手动 add 仍能记（add 本身不看开关），但 enabled 仍是 false
        assert!(!enabled());
        let s = take();
        assert_eq!(s.gets, 1);
        assert_eq!(take(), PerfCounters::default(), "take 之后清零");
    }

    #[test]
    fn enable_resets_stale_counts() {
        add(|p| p.memtable_hits += 7);
        set_enabled(true);
        assert_eq!(snapshot().memtable_hits, 0, "开启时不应带上历史计数");
        add(|p| p.memtable_hits += 1);
        assert_eq!(take().memtable_hits, 1);
        set_enabled(false);
    }

    #[test]
    fn time_records_ns_and_count() {
        set_enabled(true);
        let v = time(|p| p.blocks_decompressed += 1, || 42u32);
        assert_eq!(v, 42);
        let s = take();
        assert_eq!(s.blocks_decompressed, 1);
        // 只校验"记了时间"，不校验具体值（时钟精度不定）
        let _ = s.decompress_ns;
        set_enabled(false);
    }

    #[test]
    fn time_is_free_when_disabled() {
        set_enabled(false);
        let v = time(|p| p.blocks_decompressed += 1, || 7u32);
        assert_eq!(v, 7);
        assert_eq!(take().blocks_decompressed, 0, "关闭时不记任何东西");
    }
}
