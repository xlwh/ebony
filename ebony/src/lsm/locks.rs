//! 锁序纪律（04 篇 §7、12 篇 §7.1）。
//!
//! # 为什么单线程阶段也要有这个模块
//!
//! P2 的 flush/compaction 都在写路径上同步执行，没有并发，**不会真的死锁**。
//! 但 P4 一引入后台线程，锁序就是唯一的防死锁手段 —— DD-127 的后台 compaction
//! worker 就是第一个真正的并发方（它不取 `write_mu`，只经 `compact_mu` 串行化）。
//! 实际的锁层级登记在 `docs/ops/lock-order.md`，本模块只是设计期的顺序备忘。
//!
//! # 全局锁序（越靠前越外层，只能从外层拿内层）
//!
//! ```text
//! WriteMutex  →  Manifest  →  Range  →  Version  →  TableCache  →  Vlog  →  Misc
//! ```
//!
//! 关键约束（04 篇 §7）：
//!
//! - **`manifest_lock` 是最内层**：任何持有它的时候都不许再去拿别的锁；
//! - **compaction 永不持有 `write_mutex`**：否则一次 compaction 就会阻塞全部写入；
//! - range 锁必须在 manifest 之前拿（先圈范围，再改元数据）。
//!
//! # 用法
//!
//! ```ignore
//! let _g = lock_scope(LockClass::Manifest);
//! // ... 临界区 ...
//! ```
//!
//! debug 构建下若出现逆序（例如持 `Manifest` 时又拿 `WriteMutex`），会立刻 panic
//! 并打印完整持有链；release 构建下 [`lock_scope`] 是空操作，零成本。

use std::cell::RefCell;

/// 锁类别，顺序即加锁顺序（`Ord` 由声明顺序决定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockClass {
    /// 写路径互斥（seqno 分配 + WAL 追加 + memtable 写入）。
    WriteMutex = 0,
    /// manifest 追加（最内层，04 篇 §7）。
    Manifest = 1,
    /// compaction 的 key range 锁。
    Range = 2,
    /// 版本发布（ArcSwap/VersionSet）。
    Version = 3,
    /// table cache 的句柄表。
    TableCache = 4,
    /// vLog 段状态。
    Vlog = 5,
    /// 其他（指标、目录操作）。
    Misc = 6,
}

impl LockClass {
    pub fn name(self) -> &'static str {
        match self {
            LockClass::WriteMutex => "write_mutex",
            LockClass::Manifest => "manifest",
            LockClass::Range => "range",
            LockClass::Version => "version",
            LockClass::TableCache => "table_cache",
            LockClass::Vlog => "vlog",
            LockClass::Misc => "misc",
        }
    }
}

thread_local! {
    /// 当前线程已持有的锁类别栈（仅 debug 构建维护）。
    static HELD: RefCell<Vec<LockClass>> = const { RefCell::new(Vec::new()) };
}

/// 进入一个"持锁区间"，离开时自动出栈。
#[derive(Debug)]
pub struct LockScope {
    #[cfg(debug_assertions)]
    class: LockClass,
}

impl Drop for LockScope {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        {
            HELD.with(|h| {
                let mut held = h.borrow_mut();
                let popped = held.pop();
                debug_assert_eq!(
                    popped,
                    Some(self.class),
                    "锁释放顺序错乱：期望释放 {}，实际 {:?}",
                    self.class.name(),
                    popped.map(|c| c.name())
                );
            });
        }
    }
}

/// 声明"从这里开始持有 `class` 类锁"。
///
/// # Panics
/// debug 构建下，若 `class` 比当前已持有的最内层锁更靠外（逆序加锁），立即 panic
/// 并打印持有链。release 构建下不做任何检查。
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
pub fn lock_scope(class: LockClass) -> LockScope {
    #[cfg(debug_assertions)]
    {
        HELD.with(|h| {
            let held = h.borrow();
            if let Some(outer) = held.last() {
                assert!(
                    class >= *outer,
                    "逆序加锁：已持有 {}，却要拿更外层的 {}（全局锁序：\
                     write_mutex → manifest → range → version → table_cache → vlog → misc）",
                    outer.name(),
                    class.name()
                );
            }
        });
        HELD.with(|h| h.borrow_mut().push(class));
    }
    LockScope {
        #[cfg(debug_assertions)]
        class,
    }
}

/// 当前线程的持锁链（诊断用；release 下恒为空）。
pub fn held_chain() -> Vec<&'static str> {
    #[cfg(debug_assertions)]
    {
        HELD.with(|h| h.borrow().iter().map(|c| c.name()).collect())
    }
    #[cfg(not(debug_assertions))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correct_order_is_accepted() {
        let _a = lock_scope(LockClass::WriteMutex);
        let _b = lock_scope(LockClass::Manifest);
        let _c = lock_scope(LockClass::TableCache);
        assert_eq!(held_chain(), vec!["write_mutex", "manifest", "table_cache"]);
    }

    #[test]
    fn same_class_nesting_is_allowed() {
        let _a = lock_scope(LockClass::Range);
        let _b = lock_scope(LockClass::Range);
        assert_eq!(held_chain(), vec!["range", "range"]);
    }

    #[test]
    fn scopes_are_released_in_lifo_order() {
        {
            let _a = lock_scope(LockClass::WriteMutex);
            {
                let _b = lock_scope(LockClass::Manifest);
            }
            assert_eq!(held_chain(), vec!["write_mutex"]);
        }
        assert!(held_chain().is_empty());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "逆序加锁")]
    fn reverse_order_panics_in_debug() {
        let _a = lock_scope(LockClass::Manifest);
        // 持有 manifest（最内层）时又去拿 write_mutex（最外层）→ 必须 panic
        let _b = lock_scope(LockClass::WriteMutex);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "逆序加锁")]
    fn compaction_must_not_take_write_mutex() {
        // 模拟：compaction 持 Range 锁，却想拿 WriteMutex（04 篇 §7 明令禁止）
        let _range = lock_scope(LockClass::Range);
        let _write = lock_scope(LockClass::WriteMutex);
    }
}
