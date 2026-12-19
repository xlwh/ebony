//! 运行时热调参数（对齐 RocksDB 的 `DB::SetOptions`）。
//!
//! # 只开放"改了之后不用迁移数据"的子集
//!
//! RocksDB 的 `SetOptions` 同样只能改一部分：能改的必须满足两个条件 ——
//! ① 新值对**已经写入的数据**语义不变（不需要重写 SST / manifest）；
//! ② 读路径的格式契约不变。所以下面这几个可以热调：
//!
//! | 键 | 作用 | 立即影响 |
//! |---|---|---|
//! | `l0_soft_files` | 触发 compaction 的 L0 文件数 | 下一轮 pick |
//! | `l0_slow_files` | 开始按 Slow 拖慢写入 | 下一次写 |
//! | `l0_stop_files` | 写满即等（或拒绝） | 下一次写 |
//! | `slow_delay_us` | Slow 每多 1 个文件的延迟 | 下一次写 |
//! | `io_rate_limit_bytes_per_sec` | 后台 compaction/GC 的 IO 限速（0 = 不限） | 下一次取额度 |
//!
//! 明确**不在**这里的能力（要改必须重开库）：`block_bytes`、
//! `bloom_bits_per_key`、`level_compression`（SST 格式与 bloom 内容已经写进
//! 文件）、`block_cache_bytes`（缓存分片在打开时定死）、`sync_writes`
//! （写在多处热路径上分叉，收益不抵复杂度）。
//!
//! # 一致性
//!
//! 三个水位必须满足 `soft <= slow < stop`（与 `options::validate` 同口径），
//! 否则现网一个笔误就能让写入永久卡在 Stop。校验失败整批不改（原子性：
//! 先全部校验，再逐个 store）。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::db::{Error, Options};

/// 可在运行时调整的参数集合（打开库时按 `Options` 初始化一次）。
#[derive(Debug)]
pub struct RuntimeTunables {
    pub l0_soft_files: AtomicUsize,
    pub l0_slow_files: AtomicUsize,
    pub l0_stop_files: AtomicUsize,
    pub slow_delay_us: AtomicU64,
    pub io_rate_limit_bytes_per_sec: AtomicU64,
}

impl RuntimeTunables {
    /// 按打开时的 `Options` 初始化（之后只经 [`Self::apply`] 变更）。
    pub fn from_options(o: &Options) -> Arc<Self> {
        Arc::new(RuntimeTunables {
            l0_soft_files: AtomicUsize::new(o.levels.l0_soft_files),
            l0_slow_files: AtomicUsize::new(o.levels.l0_slow_files),
            l0_stop_files: AtomicUsize::new(o.levels.l0_stop_files),
            slow_delay_us: AtomicU64::new(o.slow_delay_us),
            io_rate_limit_bytes_per_sec: AtomicU64::new(o.io_rate_limit_bytes_per_sec),
        })
    }

    #[inline]
    pub fn l0_soft(&self) -> usize {
        self.l0_soft_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn l0_slow(&self) -> usize {
        self.l0_slow_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn l0_stop(&self) -> usize {
        self.l0_stop_files.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn slow_delay(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.slow_delay_us.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn rate_bytes_per_sec(&self) -> u64 {
        self.io_rate_limit_bytes_per_sec.load(Ordering::Relaxed)
    }

    /// 批量应用，**先校验后写入**：任何一项非法则整批不改。
    pub fn apply(&self, kv: &[(&str, u64)]) -> Result<(), Error> {
        if kv.is_empty() {
            return Err(Error::InvalidOptions("set_options 至少给一项".into()));
        }
        // ① 全部校验（在副本上算，避免改了一半）
        let mut soft = self.l0_soft();
        let mut slow = self.l0_slow();
        let mut stop = self.l0_stop();
        let mut delay_us = self.slow_delay_us.load(Ordering::Relaxed);
        let mut rate = self.rate_bytes_per_sec();
        for (k, v) in kv {
            let v = *v;
            match *k {
                "l0_soft_files" | "l0_slow_files" | "l0_stop_files" => {
                    if v == 0 || v > 4096 {
                        return Err(Error::InvalidOptions(format!(
                            "{k}={v} 越界（1..=4096 个文件）"
                        )));
                    }
                    let v = v as usize;
                    match *k {
                        "l0_soft_files" => soft = v,
                        "l0_slow_files" => slow = v,
                        _ => stop = v,
                    }
                }
                "slow_delay_us" => {
                    if v > 1_000_000 {
                        return Err(Error::InvalidOptions(format!(
                            "slow_delay_us={v} 越界（<= 1000000，即 1s）"
                        )));
                    }
                    delay_us = v;
                }
                "io_rate_limit_bytes_per_sec" => {
                    // 与打开时 [`crate::options::validate`] 同口径：0 = 关闭，
                    // 否则不得低于 8MB/s（过严会让后台完全饿死）。
                    if v != 0 && v < 8 * 1024 * 1024 {
                        return Err(Error::InvalidOptions(format!(
                            "io_rate_limit_bytes_per_sec={v} 要么为 0（关闭），\
                             要么至少 8MB/s；过严会让后台完全饿死"
                        )));
                    }
                    rate = v;
                }
                other => {
                    return Err(Error::InvalidOptions(format!(
                        "不支持的运行时选项 {other}（可改：l0_soft_files / l0_slow_files / \
                         l0_stop_files / slow_delay_us / io_rate_limit_bytes_per_sec）"
                    )))
                }
            }
        }
        // ② 交叉校验：soft <= slow < stop（否则写入会永久卡在 Stop）
        if !(soft <= slow) {
            return Err(Error::InvalidOptions(format!(
                "要求 l0_soft_files({soft}) <= l0_slow_files({slow})"
            )));
        }
        if !(slow < stop) {
            return Err(Error::InvalidOptions(format!(
                "要求 l0_slow_files({slow}) < l0_stop_files({stop})"
            )));
        }
        // ③ 写入（每项一次 release store，读侧 relaxed load）
        self.l0_soft_files.store(soft, Ordering::Release);
        self.l0_slow_files.store(slow, Ordering::Release);
        self.l0_stop_files.store(stop, Ordering::Release);
        self.slow_delay_us.store(delay_us, Ordering::Release);
        self.io_rate_limit_bytes_per_sec.store(rate, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> Arc<RuntimeTunables> {
        RuntimeTunables::from_options(&Options::new(std::env::temp_dir().join("ebony-rt")))
    }

    #[test]
    fn reads_defaults_from_options() {
        let r = rt();
        assert_eq!(r.l0_soft(), 8);
        assert_eq!(r.l0_slow(), 20);
        assert_eq!(r.l0_stop(), 36);
        assert_eq!(r.slow_delay(), std::time::Duration::from_micros(50));
        assert_eq!(r.rate_bytes_per_sec(), 256 * 1024 * 1024);
    }

    #[test]
    fn apply_updates_all_supported_keys() {
        let r = rt();
        r.apply(&[
            ("l0_soft_files", 4),
            ("l0_slow_files", 12),
            ("l0_stop_files", 24),
            ("slow_delay_us", 200),
            ("io_rate_limit_bytes_per_sec", 0),
        ])
        .unwrap();
        assert_eq!(r.l0_soft(), 4);
        assert_eq!(r.l0_slow(), 12);
        assert_eq!(r.l0_stop(), 24);
        assert_eq!(r.slow_delay(), std::time::Duration::from_micros(200));
        assert_eq!(r.rate_bytes_per_sec(), 0);
    }

    #[test]
    fn invalid_batch_changes_nothing() {
        let r = rt();
        // stop 比 slow 小 ⇒ 整批拒绝，前面合法的一项也不能落地
        assert!(r
            .apply(&[("l0_soft_files", 4), ("l0_stop_files", 10)])
            .is_err());
        assert_eq!(r.l0_soft(), 8, "校验失败必须整批不改");
        assert_eq!(r.l0_stop(), 36);
        assert!(r.apply(&[("no_such_option", 1)]).is_err());
        assert!(r.apply(&[]).is_err(), "空列表没有意义，直接报错");
        // 限速值与打开时同口径：不许 1MB/s 这种"后台饿死"的配置
        assert!(r
            .apply(&[("io_rate_limit_bytes_per_sec", 1024 * 1024)])
            .is_err());
        assert_eq!(r.rate_bytes_per_sec(), 256 * 1024 * 1024);
    }
}