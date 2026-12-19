//! 读水位注册表（DD-130 / DD-131）。
//!
//! 快照与 watch 都靠"钉住一个 seqno"阻止 flush / compaction / vLog GC 回收
//! 仍然需要的历史版本。注册表是**多引用计数**的：同一个 seqno 可以被多个
//! 快照/watch 同时钉住，最后一个释放时才从表里消失。
//!
//! `min_retained_seqno()` 就是"所有活跃水位的最小值"——低于它的版本可以放心丢。
//! 没有活跃水位时返回 `None`，由调用方兜底为"当前 seqno"（= 没有历史读者）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// 按 seqno 计数的水位注册表。
#[derive(Debug, Default)]
pub(crate) struct WatermarkRegistry {
    inner: Mutex<BTreeMap<u64, usize>>,
}

impl WatermarkRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 钉住 `seqno`，返回一个 `Drop` 时自动释放的凭证。
    pub(crate) fn pin(self: &Arc<Self>, seqno: u64) -> WatermarkPin {
        // LOCK-ORDER: L9 read-watermark
        let mut g = self.lock();
        *g.entry(seqno).or_insert(0) += 1;
        WatermarkPin {
            reg: Arc::clone(self),
            seqno,
        }
    }

    fn unpin(&self, seqno: u64) {
        // LOCK-ORDER: L9 read-watermark
        let mut g = self.lock();
        if let Some(n) = g.get_mut(&seqno) {
            *n -= 1;
            if *n == 0 {
                g.remove(&seqno);
            }
        }
    }

    /// 活跃水位的下界；`None` 表示当前没有任何读者钉住历史。
    pub(crate) fn min(&self) -> Option<u64> {
        // LOCK-ORDER: L9 read-watermark
        self.lock().keys().next().copied()
    }

    /// 活跃水位个数（`DbStats::snapshot_count` + `watcher_count` 的口径）。
    pub(crate) fn count(&self) -> usize {
        // LOCK-ORDER: L9 read-watermark
        self.lock().values().sum()
    }

    /// 互斥锁中毒时继续使用内部数据：水位只丢一个计数，不该让整个读路径 panic。
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, usize>> {
        // LOCK-ORDER: L9 read-watermark
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 水位凭证：`Clone` 增计数、`Drop` 减计数。
///
/// 它**不需要**回指 `Core`：只要注册表还在（`Arc`），DB 关闭后快照仍可安全释放。
#[derive(Debug)]
pub(crate) struct WatermarkPin {
    reg: Arc<WatermarkRegistry>,
    seqno: u64,
}

impl WatermarkPin {
    pub(crate) fn seqno(&self) -> u64 {
        self.seqno
    }
}

impl Clone for WatermarkPin {
    fn clone(&self) -> Self {
        self.reg.pin(self.seqno)
    }
}

impl Drop for WatermarkPin {
    fn drop(&mut self) {
        self.reg.unpin(self.seqno);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_unpin_tracks_min_and_count() {
        let reg = Arc::new(WatermarkRegistry::new());
        assert_eq!(reg.min(), None);
        assert_eq!(reg.count(), 0);

        let a = reg.pin(10);
        let b = reg.pin(5);
        assert_eq!(reg.min(), Some(5));
        assert_eq!(reg.count(), 2);

        let b2 = b.clone();
        assert_eq!(reg.count(), 3);
        drop(b);
        assert_eq!(reg.min(), Some(5), "还有 b2 钉住 5");
        drop(b2);
        assert_eq!(reg.min(), Some(10));
        drop(a);
        assert_eq!(reg.min(), None);
        assert_eq!(reg.count(), 0);
    }

    #[test]
    fn same_seqno_counts_multiple_pins() {
        let reg = Arc::new(WatermarkRegistry::new());
        let a = reg.pin(7);
        let b = reg.pin(7);
        assert_eq!(reg.min(), Some(7));
        assert_eq!(reg.count(), 2);
        drop(a);
        assert_eq!(reg.min(), Some(7), "b 还钉着 7");
        drop(b);
        assert_eq!(reg.count(), 0);
    }
}
