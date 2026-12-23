//! WAL 写入器（02 篇 §4.2、01 篇 §4）。
//!
//! 写入流程（一个 `WriteBatch` = 一条逻辑记录）：
//!
//! 1. `batch.encode()` 得到逻辑 payload；
//! 2. 按当前 `offset % 32KB` 用 [`plan_fragments`] 规划物理切分；
//! 3. 逐片 `pwrite_all`（不经 `append`：WAL 必须自己掌控精确偏移，
//!    否则 block 边界与 `ZeroPad` 无法对齐）；
//! 4. 累计 `offset`；**不在此处 fsync** —— 持久化由 [`WalWriter::sync`] 统一承诺，
//!    以便 P1 做 group commit（多个 batch 共享一次 fdatasync）。
//!
//! `sync()` 之后才更新 `synced_len`，它就是崩溃恢复时"可信任的字节边界"。

use super::{wal_file_name, WalError, WAL_FILE_BYTES, WAL_FILE_BYTES_MIN};
use crate::io::{IoBackend, OpenOpts, SyncKind, UnifiedFile};
use crate::types::coding::{crc32c, put_u16, put_u32};
use crate::types::value_ref::ValueRef;
use crate::types::wal_record::WAL_BLOCK_SIZE;
use crate::types::wal_record::{
    append_phys_record, plan_fragments, PlanPiece, RecordType, WriteBatch, OP_DELETE, OP_PUT,
    WAL_PHYS_HEADER_SIZE,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 快路径单条 WAL 记录（借用形态，不分配 key/value 副本）。
pub enum SingleOp<'a> {
    /// value 在 vLog：写 16B 引用。
    PutRef { key: &'a [u8], value_ref: ValueRef },
    /// 内联值（含可选 TTL 前缀）。
    PutInline {
        key: &'a [u8],
        value: &'a [u8],
        expire_ms: Option<u64>,
    },
    Delete { key: &'a [u8] },
}

impl SingleOp<'_> {
    #[inline]
    fn key(&self) -> &[u8] {
        match self {
            SingleOp::PutRef { key, .. }
            | SingleOp::PutInline { key, .. }
            | SingleOp::Delete { key } => key,
        }
    }

    #[inline]
    fn entry_len(&self) -> usize {
        match self {
            SingleOp::PutRef { key, .. } => 1 + 2 + 4 + key.len() + 16,
            SingleOp::PutInline { key, value, .. } => {
                1 + 2 + 4 + key.len() + 16 + value.len() + if self.has_expire() { 8 } else { 0 }
            }
            SingleOp::Delete { key } => 1 + 2 + key.len(),
        }
    }

    #[inline]
    fn has_expire(&self) -> bool {
        matches!(
            self,
            SingleOp::PutInline {
                expire_ms: Some(_),
                ..
            }
        )
    }

    fn encode_entry(&self, out: &mut Vec<u8>) {
        let key = self.key();
        match self {
            SingleOp::PutRef { value_ref, .. } => {
                out.push(OP_PUT);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&value_ref.len().to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&value_ref.encode());
            }
            SingleOp::PutInline {
                value, expire_ms, ..
            } => {
                let r = match expire_ms {
                    Some(ms) => {
                        let mut v = Vec::with_capacity(8 + value.len());
                        v.extend_from_slice(&ms.to_le_bytes());
                        v.extend_from_slice(value);
                        let r = ValueRef::expire_inline(v.len() as u32);
                        out.push(OP_PUT);
                        out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                        out.extend_from_slice(&r.len().to_le_bytes());
                        out.extend_from_slice(key);
                        out.extend_from_slice(&r.encode());
                        out.extend_from_slice(&v);
                        return;
                    }
                    None => ValueRef::inline(value.len() as u32),
                };
                out.push(OP_PUT);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(&r.len().to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&r.encode());
                out.extend_from_slice(value);
            }
            SingleOp::Delete { .. } => {
                out.push(OP_DELETE);
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(key);
            }
        }
    }
}

/// WAL 写入器。
pub struct WalWriter {
    /// 用 `Arc` 持有：组提交（DD-132）的 leader 需要在**不持有 `Core` 写锁**的
    /// 情况下对同一个 fd 调 `fdatasync`，因此要把句柄克隆出去。
    file: Arc<dyn UnifiedFile>,
    path: PathBuf,
    log_number: u64,
    /// 下一条记录的写入偏移（= 当前文件长度）。
    offset: u64,
    /// 最后一次成功 fsync 时的偏移。
    synced_len: u64,
    /// 单文件上限（DD-085）。由 `Options::wal_limit()` 推导，保证
    /// **WAL ≥ 2 × write_buffer_bytes**，否则 memtable 还没填满 WAL 就先爆。
    limit: u64,
    /// **写缓冲**（M3/P1，见 docs/plans/2026-12-09-extreme-perf-plan.md）：
    /// 追加先进用户态缓冲，攒够 [`WAL_BUF_FLUSH_BYTES`] 再一次 pwrite。
    ///
    /// # 为什么安全
    ///
    /// WAL **不在任何读路径上**（只在崩溃恢复时被读），缓冲不影响可见性。
    /// 唯一的持久化承诺点 [`Self::sync`] 先刷缓冲再 fdatasync，语义不变：
    /// `sync_writes=true` 时每批先落盘再 ack；`false` 时缓冲未落盘的批
    /// 本就未 ack，崩溃丢失与"页缓存未 fsync 丢失"等价。
    ///
    /// flush 轮转时旧 WAL 被整体替换（无 Drop、无 sync）：此刻它缓冲的批
    /// 对应的 memtable 已落 SST，批已过时，丢弃正确。
    ///
    /// 实测动机：fillseq 每 op 两次 pwrite（WAL ~30B + vLog 4KB），
    /// WAL 侧 200k 次小 pwrite 全是 syscall 开销，攒批后降到 ~十几次。
    buf: Vec<u8>,
    /// `buf` 在文件里的起点。不变式：`flushed + buf.len() == offset`。
    flushed: u64,
    /// 批次逻辑 payload 的复用缓冲：4KB×256 的批约 1MB，逐批新分配会触发
    /// mmap/缺页，成本摊到每个 op 上。
    payload: Vec<u8>,
}

/// WAL 缓冲的攒批阈值：达到即一次 pwrite 落盘（不 fsync）。
const WAL_BUF_FLUSH_BYTES: usize = 512 * 1024;

impl std::fmt::Debug for WalWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalWriter")
            .field("path", &self.path)
            .field("log_number", &self.log_number)
            .field("offset", &self.offset)
            .field("synced_len", &self.synced_len)
            .field("limit", &self.limit)
            .finish()
    }
}

impl WalWriter {
    /// 创建（或打开已存在的）WAL 文件。
    ///
    /// 已存在时从文件末尾继续追加（恢复期续写场景）。
    pub fn create(io: &dyn IoBackend, dir: &Path, log_number: u64) -> Result<Self, WalError> {
        Self::create_with_limit(io, dir, log_number, WAL_FILE_BYTES)
    }

    /// 创建 WAL 写入器并指定**单文件上限**（DD-085）。
    ///
    /// 生产路径必须用这个版本：上限由 `Options::wal_limit()` 推导，
    /// 保证 `WAL ≥ 2 × write_buffer_bytes`。
    pub fn create_with_limit(
        io: &dyn IoBackend,
        dir: &Path,
        log_number: u64,
        limit: u64,
    ) -> Result<Self, WalError> {
        let path = dir.join(wal_file_name(log_number));
        let file = io.open(&path, OpenOpts::create_rw())?;
        let offset = file.size()?;
        // 新建（空）文件必须把目录项落盘：否则掉电后 WAL 文件可能"不存在"，
        // 而它承载的写入已经 ack。续写已有文件不需要。
        if offset == 0 {
            io.fsync_dir(dir)?;
        }
        Ok(WalWriter {
            file: Arc::from(file),
            path,
            log_number,
            offset,
            // 已有内容视为已同步（它是上次运行 fsync 过的），避免误判可丢边界。
            synced_len: offset,
            limit: limit.max(WAL_FILE_BYTES_MIN),
            buf: Vec::new(),
            flushed: offset,
            payload: Vec::new(),
        })
    }

    /// 只读打开（DD-093）：**不 create、不 truncate、不 append**。
    ///
    /// 只读库仍然需要这个句柄 —— `Core` 的字段是无条件存在的，而且
    /// `offset()`/`log_number()` 对诊断有用。所有写入入口在只读库上会提前
    /// 返回 `Error::ReadOnly`，因此这里的 fd 永远不会被写。
    pub fn open_read_only(
        io: &dyn IoBackend,
        dir: &Path,
        log_number: u64,
    ) -> Result<Self, WalError> {
        let path = dir.join(wal_file_name(log_number));
        let file = io.open(&path, OpenOpts::read_only())?;
        let offset = file.size()?;
        Ok(WalWriter {
            file: Arc::from(file),
            path,
            log_number,
            offset,
            synced_len: offset,
            limit: WAL_FILE_BYTES_MIN,
            buf: Vec::new(),
            flushed: offset,
            payload: Vec::new(),
        })
    }

    /// 单文件上限（生效值）。
    pub fn limit(&self) -> u64 {
        self.limit
    }

    pub fn log_number(&self) -> u64 {
        self.log_number
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 当前写入偏移（未 fsync 的部分也在内）。
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// 共享文件句柄（组提交 leader 在锁外 fsync 用，DD-132）。
    pub fn file_handle(&self) -> Arc<dyn UnifiedFile> {
        Arc::clone(&self.file)
    }

    /// 把用户态缓冲 pwrite 到页缓存，**不 fsync**。
    ///
    /// `write_async` 的语义是"已写 WAL 但未 fsync"：返回前必须让字节离开
    /// 本进程缓冲，否则进程被杀时页缓存里也没有这批数据。
    pub fn flush_to_os(&mut self) -> Result<(), WalError> {
        self.flush_buf()
    }

    /// 最后一次成功 fsync 的偏移。
    pub fn synced_len(&self) -> u64 {
        self.synced_len
    }

    /// 追加一个 batch。返回该 batch 的首个 seqno（由 `batch.seq` 给出）。
    ///
    /// 不 fsync：调用方攒够一批后调用 [`Self::sync`]。
    pub fn add_batch(&mut self, batch: &WriteBatch) -> Result<u64, WalError> {
        // 先按"逻辑长度"做上限校验，避免为注定失败的批分配/编码。
        let payload_len = batch.encoded_len();
        // 两种情况必须区分开（否则调用方会误以为"总量超了"，而实际是单批太大）：
        //   a) 单批本身就超过上限 ⇒ 无论怎么 flush 都写不进去，只能报错；
        //   b) 累计偏移超过上限 ⇒ 调用方应先 flush（写路径已自动处理）。
        if payload_len as u64 > self.limit {
            return Err(WalError::BatchTooLarge {
                size: payload_len as u64,
                limit: self.limit,
            });
        }
        if self.offset + payload_len as u64 > self.limit {
            return Err(WalError::TooLarge {
                size: self.offset + payload_len as u64,
                limit: self.limit,
            });
        }
        // 编码进复用缓冲（换出来用，避免与 `self.buf` 的可变借用冲突）。
        let mut payload = std::mem::take(&mut self.payload);
        batch.encode_into(&mut payload);
        debug_assert_eq!(payload.len(), payload_len);
        let block_off = (self.offset % WAL_BLOCK_SIZE as u64) as usize;
        let plan = plan_fragments(payload.len(), block_off);
        let mut cursor = 0usize;
        let start = self.buf.len();
        // 直接往攒批缓冲里写，不经中间 `scratch`：4KB×256 的批约 1MB，
        // 多一次中转就多一次全量 memcpy（实测占该负载约 1/8 的写时间）。
        for piece in plan {
            match piece {
                PlanPiece::ZeroPad(n) => {
                    self.buf.resize(self.buf.len() + n, 0);
                }
                PlanPiece::Record {
                    rec_type,
                    payload_len,
                } => {
                    append_phys_record(
                        &mut self.buf,
                        rec_type,
                        &payload[cursor..cursor + payload_len],
                    );
                    cursor += payload_len;
                }
            }
        }
        debug_assert_eq!(cursor, payload.len(), "切分未覆盖全部 payload");
        self.payload = payload;
        self.offset += (self.buf.len() - start) as u64;
        if self.buf.len() >= WAL_BUF_FLUSH_BYTES {
            self.flush_buf()?;
        }
        Ok(batch.seq)
    }

    /// 追加单条记录（快路径专用，Pn=1）。
    ///
    /// 与 [`Self::add_batch`] 产出**逐字节相同**的 WAL 逻辑记录（seq + count=1 +
    /// 一条 entry），但借用 key/value、直接编码进 `self.buf`，不做 `WalOp`/`Vec`
    /// 分配；仅当记录跨 32KB block 边界时回退到复用 `payload` 的切分路径。
    pub fn add_single(&mut self, seq: u64, op: SingleOp<'_>) -> Result<u64, WalError> {
        let key = op.key();
        assert!(
            key.len() <= u16::MAX as usize,
            "WAL key 超长: {} > 65535",
            key.len()
        );
        let payload_len = 12 + op.entry_len();
        if payload_len as u64 > self.limit {
            return Err(WalError::BatchTooLarge {
                size: payload_len as u64,
                limit: self.limit,
            });
        }
        if self.offset + payload_len as u64 > self.limit {
            return Err(WalError::TooLarge {
                size: self.offset + payload_len as u64,
                limit: self.limit,
            });
        }
        let block_off = (self.offset % WAL_BLOCK_SIZE as u64) as usize;
        let space = WAL_BLOCK_SIZE - block_off;
        let start = self.buf.len();
        if space > WAL_PHYS_HEADER_SIZE && WAL_PHYS_HEADER_SIZE + payload_len <= space {
            // 常见路径：记录完整落在当前 block 内，直接写进缓冲（无中转拷贝）。
            self.buf.resize(start + WAL_PHYS_HEADER_SIZE, 0);
            self.buf.extend_from_slice(&seq.to_le_bytes());
            self.buf.extend_from_slice(&1u32.to_le_bytes());
            op.encode_entry(&mut self.buf);
            debug_assert_eq!(self.buf.len(), start + WAL_PHYS_HEADER_SIZE + payload_len);
            put_u16(&mut self.buf, start + 4, payload_len as u16);
            self.buf[start + 6] = RecordType::Full.as_u8();
            let crc = crc32c(&self.buf[start + 4..start + WAL_PHYS_HEADER_SIZE + payload_len]);
            put_u32(&mut self.buf, start, crc);
        } else {
            let mut payload = std::mem::take(&mut self.payload);
            payload.clear();
            payload.extend_from_slice(&seq.to_le_bytes());
            payload.extend_from_slice(&1u32.to_le_bytes());
            op.encode_entry(&mut payload);
            debug_assert_eq!(payload.len(), payload_len);
            let plan = plan_fragments(payload.len(), block_off);
            let mut cursor = 0usize;
            for piece in plan {
                match piece {
                    PlanPiece::ZeroPad(n) => {
                        self.buf.resize(self.buf.len() + n, 0);
                    }
                    PlanPiece::Record {
                        rec_type,
                        payload_len,
                    } => {
                        append_phys_record(
                            &mut self.buf,
                            rec_type,
                            &payload[cursor..cursor + payload_len],
                        );
                        cursor += payload_len;
                    }
                }
            }
            debug_assert_eq!(cursor, payload.len(), "切分未覆盖全部 payload");
            self.payload = payload;
        }
        self.offset += (self.buf.len() - start) as u64;
        if self.buf.len() >= WAL_BUF_FLUSH_BYTES {
            self.flush_buf()?;
        }
        Ok(seq)
    }

    /// 把缓冲的字节一次 pwrite 落盘（**不 fsync**——fsync 只属于 [`Self::sync`]）。
    fn flush_buf(&mut self) -> Result<(), WalError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        debug_assert_eq!(
            self.flushed + self.buf.len() as u64,
            self.offset,
            "缓冲不变式被破坏"
        );
        self.file.pwrite_all(self.flushed, &self.buf)?;
        self.flushed += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }

    /// `fdatasync` 并推进 `synced_len`。
    ///
    /// **这是唯一的持久化承诺点**（DD-008）：返回 `Ok` 之前，调用方不得向用户 ack。
    pub fn sync(&mut self) -> Result<(), WalError> {
        // 缓冲必须先落盘：fdatasync 只对已 write 的字节生效。
        self.flush_buf()?;
        if self.synced_len == self.offset {
            // 没有新内容：省掉一次 syscall（高频 group commit 下收益明显）。
            return Ok(());
        }
        self.file.fsync(SyncKind::Data)?;
        self.synced_len = self.offset;
        Ok(())
    }

    /// 截断到 `len`（恢复期清理未提交尾部用）。
    pub fn truncate(&mut self, len: u64) -> Result<(), WalError> {
        // 恢复期调用时缓冲必然为空（新开的 writer）；防御性刷一下再截。
        self.flush_buf()?;
        self.file.truncate(len)?;
        self.offset = len;
        // `flushed` 必须跟着回到截断点：否则不变式 `flushed + buf.len() == offset`
        // 会被永久破坏（截到比已刷位置更短时 `flushed > offset`），后续任何
        // flush 都会触发断言/写错偏移。
        self.flushed = len;
        if self.synced_len > len {
            self.synced_len = len;
        }
        Ok(())
    }

    /// 关闭前刷盘。
    pub fn close(mut self) -> Result<(), WalError> {
        self.sync()
    }
}

impl Drop for WalWriter {
    /// **必须把缓冲刷进页缓存**（M3 写缓冲的配套，不做不行）。
    ///
    /// 引擎的既定契约（见  的文档）：**直接 drop 不做 flush，
    /// 未 flush 的数据靠 WAL 重放恢复**。旧实现每批立即 pwrite，drop 时数据
    /// 都在页缓存里、可被重放；加了用户态缓冲后若不在 drop 里刷，这批数据
    /// 就凭空消失 ——  抓到的正是这个。
    ///
    /// 这里只刷页缓存、**不 fsync**：与旧行为（已 pwrite 未 fdatasync）等价，
    ///  的丢失窗口不变。
    ///
    /// best-effort：drop 里无法上报错误（fd 失效等极端场景只能丢弃）。
    fn drop(&mut self) {
        let _ = self.flush_buf();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::lsm::wal::reader::replay;
    use crate::types::value_ref::ValueRef;
    use crate::types::wal_record::WalValue;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-wal-{}-{}-{}",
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

    fn batch(seq: u64, key: &[u8], val: &[u8]) -> WriteBatch {
        let mut b = WriteBatch::new(seq);
        b.put(key.to_vec(), WalValue::Inline(val.to_vec()));
        b
    }

    #[test]
    fn write_then_replay() {
        let d = TempDir::new("basic");
        let io = SyncIo::new();
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            for i in 0..10u64 {
                w.add_batch(&batch(i * 2, format!("k{i}").as_bytes(), b"v"))
                    .unwrap();
            }
            w.sync().unwrap();
        }
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 10);
        assert!(!r.had_tail_error);
        assert_eq!(r.max_seqno, Some(18));
        assert_eq!(r.batches[0].seq, 0);
        assert_eq!(r.batches[9].seq, 18);
    }

    /// **牙齿（M3 写缓冲）**：攒批期间 `offset` 必须立即推进（写路径的
    /// 90% 防御性 flush 检查依赖它），`synced_len` 不动；`sync` 后缓冲
    /// 落盘、全部记录可按序重放。若 `sync` 忘了 `flush_buf`，本测试立刻变红。
    #[test]
    fn buffered_batches_replay_in_order_after_sync() {
        let d = TempDir::new("m3buf");
        let io = SyncIo::new();
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            let start = w.offset();
            let before = w.synced_len();
            // 三批都远小于 512KB 攒批阈值 ⇒ 全部只进用户态缓冲、尚未 pwrite
            for i in 0..3u64 {
                w.add_batch(&batch(i * 2, format!("k{i}").as_bytes(), b"v"))
                    .unwrap();
                // offset 必须即时反映缓冲字节（防御性 flush 的水位判断依赖它）
                assert!(w.offset() > start, "offset 应在 add_batch 后立即推进");
            }
            // 未 sync 之前，synced_len 不动
            assert_eq!(w.synced_len(), before, "synced_len 在 sync 前不应推进");
            w.sync().unwrap();
            assert_eq!(w.synced_len(), w.offset(), "sync 后应推进到 offset");
        }
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 3, "缓冲的批次在 sync 后必须全部可重放");
        assert!(!r.had_tail_error);
        assert_eq!(r.max_seqno, Some(4));
        assert_eq!(r.batches[0].seq, 0);
        assert_eq!(r.batches[2].seq, 4);
    }

    #[test]
    fn sync_is_noop_when_nothing_new() {
        let d = TempDir::new("noop");
        let io = SyncIo::new();
        let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
        w.add_batch(&batch(0, b"a", b"1")).unwrap();
        w.sync().unwrap();
        let after_first = w.synced_len();
        w.sync().unwrap();
        assert_eq!(w.synced_len(), after_first);
    }

    #[test]
    fn reopen_appends_after_existing_content() {
        let d = TempDir::new("reopen");
        let io = SyncIo::new();
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            w.add_batch(&batch(0, b"a", b"1")).unwrap();
            w.sync().unwrap();
        }
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            assert!(w.offset() > 0, "重开应续写而不是清空");
            w.add_batch(&batch(1, b"b", b"2")).unwrap();
            w.sync().unwrap();
        }
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 2);
    }

    #[test]
    fn large_batch_crosses_blocks_and_replays() {
        let d = TempDir::new("cross");
        let io = SyncIo::new();
        let mut big = WriteBatch::new(100);
        // 20 × 4KB ≈ 80KB，必然跨 32KB block
        for i in 0..20u8 {
            big.put(vec![b'k', i], WalValue::Inline(vec![i; 4096]));
        }
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            w.add_batch(&big).unwrap();
            w.sync().unwrap();
            assert!(w.offset() > 80_000);
        }
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 1);
        assert_eq!(r.batches[0], big);
    }

    #[test]
    fn many_small_batches_stay_within_blocks() {
        let d = TempDir::new("many");
        let io = SyncIo::new();
        let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
        for i in 0..2000u64 {
            w.add_batch(&batch(i, format!("key{i:06}").as_bytes(), b"value"))
                .unwrap();
        }
        w.sync().unwrap();
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 2000);
        assert!(!r.had_tail_error, "多批小记录不应产生尾部错误");
    }

    #[test]
    fn vlog_ref_batch_roundtrip() {
        let d = TempDir::new("vlogref");
        let io = SyncIo::new();
        let mut b = WriteBatch::new(7);
        b.put(
            b"big".to_vec(),
            WalValue::Ref(ValueRef::vlog(3, 1 << 20, 65536)),
        );
        b.delete(b"gone".to_vec());
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            w.add_batch(&b).unwrap();
            w.sync().unwrap();
        }
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches, vec![b]);
    }

    #[test]
    fn truncate_resets_offset() {
        let d = TempDir::new("trunc");
        let io = SyncIo::new();
        let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
        w.add_batch(&batch(0, b"a", b"1")).unwrap();
        w.sync().unwrap();
        let good = w.offset();
        w.add_batch(&batch(1, b"b", b"2")).unwrap();
        w.truncate(good).unwrap();
        assert_eq!(w.offset(), good);
        w.sync().unwrap();
        let r = replay(&io, &d.path, 1, None).unwrap();
        assert_eq!(r.batches.len(), 1, "被截断的尾部必须消失");
    }

    #[test]
    fn min_seqno_filters_replayed_batches() {
        let d = TempDir::new("filter");
        let io = SyncIo::new();
        {
            let mut w = WalWriter::create(&io, &d.path, 1).unwrap();
            for i in 0..5u64 {
                w.add_batch(&batch(i, format!("k{i}").as_bytes(), b"v"))
                    .unwrap();
            }
            w.sync().unwrap();
        }
        // 只重放 seq > 2 的批
        let r = replay(&io, &d.path, 1, Some(2)).unwrap();
        assert_eq!(r.batches.len(), 2);
        assert_eq!(r.batches[0].seq, 3);
    }
}
