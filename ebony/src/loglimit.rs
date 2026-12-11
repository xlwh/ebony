//! 日志限流（10 篇 §11）：同类错误刷屏必须被压住，否则日志本身会变成故障。
//!
//! 设计取向：
//!
//! - **引擎不持有 logger**（库不该替调用方决定输出到哪），只提供**可复用的限流器**
//!   与**结构化渲染**（如 [`crate::lsm::stall::StallEvent::to_log_line`]）；
//! - 限流按**窗口计数**而不是按时间戳：调用方在窗口边界调用
//!   [`LogLimiter::advance_window`]，限流器本身不读时钟 —— 这样测试完全确定，
//!   也不会因为系统时钟回拨而"放行一整屏"。

/// 窗口式日志限流器。
///
/// 每个窗口最多放行 `max_per_window` 条，其余计入 `suppressed`；
/// 窗口切换时把上一窗口的抑制数带出去，便于打一条"另有 N 条被抑制"的汇总。
#[derive(Debug, Clone)]
pub struct LogLimiter {
    max_per_window: u64,
    emitted: u64,
    suppressed: u64,
}

impl LogLimiter {
    pub fn new(max_per_window: u64) -> Self {
        assert!(max_per_window > 0, "限额必须 > 0");
        LogLimiter {
            max_per_window,
            emitted: 0,
            suppressed: 0,
        }
    }

    /// 尝试放行一条。`true` = 应该打印，`false` = 被限流。
    pub fn try_emit(&mut self) -> bool {
        if self.emitted < self.max_per_window {
            self.emitted += 1;
            true
        } else {
            self.suppressed += 1;
            false
        }
    }

    /// 进入下一个窗口，返回上一窗口被抑制的条数（调用方可用它打一条汇总）。
    pub fn advance_window(&mut self) -> u64 {
        let s = self.suppressed;
        self.emitted = 0;
        self.suppressed = 0;
        s
    }

    pub fn emitted(&self) -> u64 {
        self.emitted
    }

    pub fn suppressed(&self) -> u64 {
        self.suppressed
    }

    pub fn max_per_window(&self) -> u64 {
        self.max_per_window
    }
}
