//! WAL：写入、fsync 时序、重放（02 篇 §4、01 篇 §4）。
//!
//! 职责边界：
//! - 本模块只管**字节层**：按 32KB block 切分、追加、`fdatasync`、顺序重放；
//! - seqno 分配、group commit 攒批、stall 交互属 P1 的写路径（`ebony-lsm::write`）；
//! - 恢复期的"重放 → memtable → flush → manifest"编排属 P2（`ebony::recovery`）。
//!
//! 关键纪律（DD-008）：**ack 必须晚于 fsync**。因此 [`WalWriter::sync`] 是唯一
//! 的持久化承诺点，调用方在它返回 `Ok` 之前不得向用户确认写入。

pub mod reader;
pub mod writer;

pub use reader::{replay, ReplayResult, WalReader};
pub use writer::{SingleOp, WalWriter};

use crate::io::IoError;
use crate::types::DecodeError;
use std::fmt;

/// WAL 层错误。
#[derive(Debug)]
pub enum WalError {
    /// 底层 IO 失败。写失败通常意味着数据库必须转只读（08 篇 §8）。
    Io(IoError),
    /// 格式解析失败（重放期遇到即视为未提交尾部）。
    Decode(DecodeError),
    /// 重放发现**文件中间**存在损坏记录（损坏点之后仍有可解析记录）。
    ///
    /// 与"尾部撕裂"不同：尾部撕裂是崩溃的正常残留，可以截断；中间损坏意味着
    /// 已 ack 的数据被破坏，截断会**静默丢数据**，因此必须拒绝打开并交给人工处置。
    Corrupt(String),
    /// WAL 文件长度超过上限（累计偏移越界）—— 调用方应先 flush 轮转。
    TooLarge { size: u64, limit: u64 },
    /// **单个批次**本身就超过 WAL 上限 —— flush 也没用，只能减小批次。
    ///
    /// 与 [`WalError::TooLarge`] 分开是为了让错误消息能指出真正的原因：
    /// 前者是"总量超了，先 flush 就行"，后者是"这一批根本装不下"。
    BatchTooLarge { size: u64, limit: u64 },
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalError::Io(e) => write!(f, "wal io: {e}"),
            WalError::Decode(e) => write!(f, "wal 格式错误: {e}"),
            WalError::Corrupt(d) => write!(f, "wal 中间损坏（拒绝截断）: {d}"),
            WalError::TooLarge { size, limit } => {
                write!(f, "WAL 超过上限: {size} > {limit}（应先 flush 轮转）")
            }
            WalError::BatchTooLarge { size, limit } => {
                write!(
                    f,
                    "单批过大: {size} > {limit}（flush 无济于事，请减小批次）"
                )
            }
        }
    }
}

impl std::error::Error for WalError {}

impl From<IoError> for WalError {
    fn from(e: IoError) -> Self {
        WalError::Io(e)
    }
}

impl From<DecodeError> for WalError {
    fn from(e: DecodeError) -> Self {
        WalError::Decode(e)
    }
}

/// WAL 文件上限的**下限**（即使写缓冲很小也不低于它）。
pub const WAL_FILE_BYTES_MIN: u64 = 128 << 20;

/// 兼容旧名：默认上限。
pub const WAL_FILE_BYTES: u64 = WAL_FILE_BYTES_MIN;

/// 由写缓冲推导 WAL 单文件上限（DD-085）。
///
/// # 不变量（这是本函数的全部意义）
///
/// 一个 WAL 文件只需要容纳**尚未 flush 的数据**，而 memtable 在
/// `write_buffer_bytes` 处就会触发 flush。因此必须满足：
///
/// ```text
/// WAL 上限 ≥ 2 × write_buffer_bytes
/// ```
///
/// 旧实现把上限硬编码成 128MB，而 `write_buffer_bytes` 默认 256MB ⇒
/// memtable 永远填不满、WAL 先撞上限，默认配置下写入超过 128MB 必然失败。
pub fn wal_limit_for(write_buffer_bytes: usize) -> u64 {
    (write_buffer_bytes as u64)
        .saturating_mul(2)
        .max(WAL_FILE_BYTES_MIN)
}

/// 由 `log_number` 生成 WAL 文件名（`%08u64.wal`，01 篇 §4.1）。
pub fn wal_file_name(log_number: u64) -> String {
    format!("{log_number:08}.wal")
}

/// 从文件名解析 `log_number`；不是 WAL 文件则返回 `None`。
pub fn parse_wal_file_name(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".wal")?;
    if stem.len() != 8 {
        return None;
    }
    stem.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_roundtrip() {
        for n in [0u64, 1, 42, 9999_9999] {
            let name = wal_file_name(n);
            assert_eq!(name.len(), 12, "{name}");
            assert_eq!(parse_wal_file_name(&name), Some(n));
        }
        assert_eq!(parse_wal_file_name("00000001.sst"), None);
        assert_eq!(parse_wal_file_name("1.wal"), None);
        assert_eq!(parse_wal_file_name("0000000a.wal"), None);
    }
}
