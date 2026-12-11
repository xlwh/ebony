//! WAL 读取与重放（02 篇 §5、01 篇 §4.3）。
//!
//! 重放语义（06 篇 DD-014 之后的顺序）：
//!
//! - **幂等**：同一文件重复重放产生同样的 batch 序列；调用方把结果写进 memtable
//!   时按 `seqno` 去重，因此"重放两遍"与"重放一遍"结果相同。
//! - **尾部不可信**：遇到 CRC 错、长度越界、非法 tag、逻辑记录撕裂，一律**停止**
//!   并把 `valid_end` 停在最后一个成功解析的物理记录末尾 —— 恢复流程据此
//!   `truncate`（01 篇 §4.3）。绝不跳过坏记录继续往后解析，否则会把垃圾当数据。
//! - **Fragment 与零填充不是错误**：`rec_type=0` 与 block 尾部的全零是正常填充，
//!   跳到下一 block 边界继续。
//! - **`min_seqno` 过滤**：只返回"最后一条 seqno > min_seqno"的批（manifest 里已
//!   持久化的部分不再重放）。

use super::{wal_file_name, WalError};
use crate::io::{IoBackend, OpenOpts};
use crate::types::wal_record::{
    is_zeroed, parse_phys_record, LogicalAssembler, WriteBatch, WAL_PHYS_HEADER_SIZE,
};
use std::path::{Path, PathBuf};

/// 重放结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayResult {
    /// 按文件顺序保留的批（已按 `min_seqno` 过滤）。
    pub batches: Vec<WriteBatch>,
    /// 最后一个成功解析的物理记录结束位置；恢复流程据此截断未提交尾部。
    pub valid_end: u64,
    /// 尾部是否存在无法解析的内容（需要截断）。
    pub had_tail_error: bool,
    /// 保留批中的最大 seqno（无批时为 `None`）。
    pub max_seqno: Option<u64>,
    /// 文件总长度。
    pub file_size: u64,
}

impl ReplayResult {
    /// 是否需要把文件截断到 `valid_end`。
    #[inline]
    pub fn needs_truncate(&self) -> bool {
        self.file_size > self.valid_end
    }
}

/// 只读 WAL 读取器（P0 只用于重放；增量 tail 跟随在 P1 引入）。
#[derive(Debug)]
pub struct WalReader {
    path: PathBuf,
    log_number: u64,
}

impl WalReader {
    pub fn new(dir: &Path, log_number: u64) -> Self {
        WalReader {
            path: dir.join(wal_file_name(log_number)),
            log_number,
        }
    }

    pub fn log_number(&self) -> u64 {
        self.log_number
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 重放指定 WAL 文件。
///
/// `min_seqno`：manifest 中已持久化的最大 seqno。`None` 表示全部重放；
/// `Some(m)` 表示只保留"最后一条 seqno > m"的批。
///
/// 用 `Option` 而不是用 0 表示"无下界"：seqno 0 是合法值，`0 > 0` 会把第 1 条批误丢。
pub fn replay(
    io: &dyn IoBackend,
    dir: &Path,
    log_number: u64,
    min_seqno: Option<u64>,
) -> Result<ReplayResult, WalError> {
    let path = dir.join(wal_file_name(log_number));
    let file = match io.open(&path, OpenOpts::read_only()) {
        Ok(f) => f,
        // 文件不存在：空结果（新建库或已被清理）。
        Err(e) if e.kind == crate::io::IoErrorKind::NotFound => {
            return Ok(ReplayResult {
                batches: Vec::new(),
                valid_end: 0,
                had_tail_error: false,
                max_seqno: None,
                file_size: 0,
            })
        }
        Err(e) => return Err(WalError::Io(e)),
    };
    let size = file.size()?;
    let data = file.pread(0, size as usize)?;

    let mut batches = Vec::new();
    let mut assembler = LogicalAssembler::new();
    let mut valid_end = 0u64;
    let mut had_tail_error = false;
    let mut off = 0usize;
    let mut max_seqno: Option<u64> = None;
    // 尾部全零是预分配填充（01 篇 §4.3）。先定位"最后一个非零字节之后"，
    // 该位置之后一律视为填充：否则零区的 crc=0 会被误判成 CRC 损坏。
    let data_end = data
        .iter()
        .rposition(|&b| b != 0)
        .map(|i| i + 1)
        .unwrap_or(0);

    while off < data.len() {
        if off >= data_end {
            break; // 纯零填充，正常结束
        }
        // 剩余不足一个 record 头（且该区非全零）→ 撕裂尾部。
        if data.len() - off < WAL_PHYS_HEADER_SIZE {
            had_tail_error = true;
            break;
        }
        match parse_phys_record(&data, off) {
            Ok(Some(rec)) => {
                let rec_end = off + WAL_PHYS_HEADER_SIZE + rec.payload.len();
                match assembler.push(rec) {
                    Ok(Some(payload)) => match WriteBatch::decode(&payload) {
                        Ok(b) => {
                            // 只有完整解出的逻辑记录才推进可信任边界。
                            valid_end = rec_end as u64;
                            if let Some(last) = last_seqno(&b) {
                                let keep = match min_seqno {
                                    Some(m) => last > m,
                                    None => true,
                                };
                                if keep {
                                    max_seqno = Some(max_seqno.map_or(last, |m: u64| m.max(last)));
                                    batches.push(b);
                                }
                            }
                        }
                        Err(_) => {
                            had_tail_error = true;
                            break;
                        }
                    },
                    // 中间片：本记录完整，但逻辑记录还没结束，不推进 valid_end。
                    Ok(None) => {}
                    Err(_) => {
                        had_tail_error = true;
                        break;
                    }
                }
                off = rec_end;
            }
            Ok(None) => {
                // 理论上不会走到（上面已判长度），保守处理。
                had_tail_error = !is_zeroed(&data, off);
                break;
            }
            Err(_) => {
                had_tail_error = true;
                break;
            }
        }
    }

    // 结尾仍处于"拼接中" ⇒ 逻辑记录被撕裂。
    if assembler.in_progress() {
        had_tail_error = true;
    }
    // 若尾部有非零残余（预分配零区之外），也算需要截断。
    if !had_tail_error && (valid_end as usize) < data_end {
        had_tail_error = true;
    }

    Ok(ReplayResult {
        batches,
        valid_end,
        had_tail_error,
        max_seqno,
        file_size: size,
    })
}

/// 批内最后一个 seqno（批内第 i 条为 `seq + i`）。
#[inline]
fn last_seqno(b: &WriteBatch) -> Option<u64> {
    if b.ops.is_empty() {
        None
    } else {
        Some(b.seq + b.ops.len() as u64 - 1)
    }
}

/// 列出目录下全部 WAL 文件并按 `log_number` 升序返回。
pub fn list_wal_files(io: &dyn IoBackend, dir: &Path) -> Result<Vec<u64>, WalError> {
    let mut out: Vec<u64> = io
        .list_dir(dir)?
        .iter()
        .filter_map(|n| super::parse_wal_file_name(n))
        .collect();
    out.sort_unstable();
    Ok(out)
}

/// 顺序重放多个 WAL 文件（`log_number` 升序）。
pub fn replay_all(
    io: &dyn IoBackend,
    dir: &Path,
    from_log: u64,
    min_seqno: Option<u64>,
) -> Result<(Vec<WriteBatch>, Option<u64>, u64), WalError> {
    let mut all = Vec::new();
    let mut max_seqno = min_seqno;
    let mut last_log = from_log;
    for log in list_wal_files(io, dir)? {
        if log < from_log {
            continue;
        }
        let r = replay(io, dir, log, max_seqno)?;
        if let Some(m) = r.max_seqno {
            max_seqno = Some(max_seqno.map_or(m, |x: u64| x.max(m)));
        }
        all.extend(r.batches);
        last_log = log;
    }
    Ok((all, max_seqno, last_log))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::lsm::wal::writer::WalWriter;
    use crate::types::wal_record::{append_phys_record, RecordType, WalValue};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-walr-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn batch(seq: u64, key: &[u8]) -> WriteBatch {
        let mut b = WriteBatch::new(seq);
        b.put(key.to_vec(), WalValue::Inline(b"v".to_vec()));
        b
    }

    /// 写 n 个批，seqno 从 `start_seq` 起（真实场景 seqno 全局单调，跨文件不重置）。
    fn write_n(io: &SyncIo, dir: &Path, log: u64, start_seq: u64, n: u64) {
        let mut w = WalWriter::create(io, dir, log).unwrap();
        for i in 0..n {
            let seq = start_seq + i;
            w.add_batch(&batch(seq, format!("k{seq}").as_bytes()))
                .unwrap();
        }
        w.sync().unwrap();
    }

    #[test]
    fn missing_file_is_empty_result() {
        let d = TempDir::new("missing");
        let r = replay(&SyncIo::new(), &d.path, 99, None).unwrap();
        assert!(r.batches.is_empty());
        assert!(!r.had_tail_error);
        assert!(!r.needs_truncate());
    }

    #[test]
    fn replay_is_idempotent() {
        let d = TempDir::new("idem");
        let io = SyncIo::new();
        write_n(&io, &d.path, 1, 0, 20);
        let a = replay(&io, &d.path, 1, None).unwrap();
        let b = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.batches.len(), 20);
    }

    #[test]
    fn torn_tail_is_detected_and_truncatable() {
        let d = TempDir::new("torn");
        let io = SyncIo::new();
        write_n(&io, &d.path, 1, 0, 5);
        // 追加一条"半个物理记录"（头写全、payload 截断）。
        let path = d.path.join(wal_file_name(1));
        let mut raw = std::fs::read(&path).unwrap();
        let good_len = raw.len();
        let mut scratch = Vec::new();
        append_phys_record(&mut scratch, RecordType::Full, &[0xAB; 100]);
        raw.extend_from_slice(&scratch[..50]); // 只写一半
        std::fs::write(&path, &raw).unwrap();

        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 5, "坏尾部不能影响前面的批");
        assert!(r.had_tail_error);
        assert_eq!(r.valid_end, good_len as u64);
        assert!(r.needs_truncate());
    }

    #[test]
    fn corrupt_crc_stops_replay() {
        let d = TempDir::new("crc");
        let io = SyncIo::new();
        write_n(&io, &d.path, 1, 0, 3);
        let path = d.path.join(wal_file_name(1));
        let mut raw = std::fs::read(&path).unwrap();
        // 翻转最后一条记录 payload 的某字节
        let n = raw.len();
        raw[n - 1] ^= 0xFF;
        std::fs::write(&path, &raw).unwrap();

        let r = replay(&io, &d.path, 1, None).unwrap();
        assert!(r.had_tail_error);
        assert_eq!(r.batches.len(), 2, "最后一条应被判为未提交");
    }

    #[test]
    fn zero_filled_tail_is_not_an_error() {
        let d = TempDir::new("zero");
        let io = SyncIo::new();
        write_n(&io, &d.path, 1, 0, 3);
        let path = d.path.join(wal_file_name(1));
        let mut raw = std::fs::read(&path).unwrap();
        let good = raw.len() as u64;
        // 模拟预分配：尾部补 8KB 零
        raw.extend(std::iter::repeat(0u8).take(8192));
        std::fs::write(&path, &raw).unwrap();

        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 3);
        assert!(!r.had_tail_error, "全零尾部是正常填充");
        assert_eq!(r.valid_end, good);
    }

    #[test]
    fn list_and_replay_multiple_files_in_order() {
        let d = TempDir::new("multi");
        let io = SyncIo::new();
        write_n(&io, &d.path, 1, 0, 2);
        write_n(&io, &d.path, 2, 2, 3);
        write_n(&io, &d.path, 5, 5, 1);
        assert_eq!(list_wal_files(&io, &d.path).unwrap(), vec![1, 2, 5]);

        let (batches, max_seq, last) = replay_all(&io, &d.path, 1, None).unwrap();
        assert_eq!(batches.len(), 6);
        assert_eq!(max_seq, Some(5), "seqno 全局单调，跨文件累积");
        assert_eq!(last, 5);

        // 从 log 2 开始
        let (batches, _, last) = replay_all(&io, &d.path, 2, None).unwrap();
        assert_eq!(batches.len(), 4);
        assert_eq!(last, 5);
    }

    #[test]
    fn fragment_and_full_mixed() {
        // 手工构造：一条跨 block 的大记录（First+Last），随后一条 Full。
        let d = TempDir::new("frag");
        let io = SyncIo::new();
        let mut big = WriteBatch::new(0);
        for i in 0..10u8 {
            big.put(vec![b'k', i], WalValue::Inline(vec![i; 4096]));
        }
        let mut small = WriteBatch::new(100);
        small.put(b"z".to_vec(), WalValue::Inline(b"end".to_vec()));

        let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
        w.add_batch(&big).unwrap();
        w.add_batch(&small).unwrap();
        w.sync().unwrap();
        drop(w);

        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches, vec![big, small]);
        assert!(!r.had_tail_error);
    }

    #[test]
    fn partial_file_header_only() {
        // 文件只有 3 字节（不足一个头）且非零 → 撕裂尾部。
        let d = TempDir::new("short");
        let io = SyncIo::new();
        let path = d.path.join(wal_file_name(1));
        std::fs::write(&path, [1u8, 2, 3]).unwrap();
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert!(r.had_tail_error);
        assert_eq!(r.valid_end, 0);
        assert!(r.batches.is_empty());
    }
}
