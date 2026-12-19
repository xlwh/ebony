//! flush：MemTable → L0 SST（03 篇 §7、01 篇 §6.8）。
//!
//! 交接纪律（03 篇 §7 的 7 步，这里落在实现上）：
//!
//! 1. **单 flusher FIFO**（DD-015 R2）：同一时刻只有一个 memtable 在 flush，
//!    且按"先 immutable 先 flush"的顺序。P1 用同步 flush 天然满足；P2 引入后台
//!    线程时必须用单消费者队列保证。
//! 2. **保留策略**（DD-130）：仍在活跃水位以上的版本全部写出（快照要读它们），
//!    水位以下只额外保留最旧的 N 条兜底（防止更深的旧版本"复活"）。
//! 3. **先落盘再改 manifest**：`SstWriter::finish` 内部已完成
//!    `fdatasync → rename → fsync(dir)`，调用方此后才允许写 `AddFile`（06 篇）。

use crate::io::IoBackend;
use crate::lsm::memtable::MemTable;
use crate::lsm::sst::{SstError, SstInfo, SstWriteOptions, SstWriter};
use std::path::Path;

/// 把 `mem` 压成一个 L0 SST。
///
/// `min_seqno`：仍在活跃水位以上的版本下界（低于它的版本可以被回收）；
/// `extra_old`：水位以下**额外保留**的最旧版本条数（默认 1 = 最新版本兜底）。
///
/// 空 memtable（或全部条目都被回收）返回 `Ok(None)`（不写空文件）。
pub fn flush_memtable(
    io: &dyn IoBackend,
    dir: &Path,
    mem: &MemTable,
    sst_id: u64,
    opts: SstWriteOptions,
    min_seqno: u64,
    extra_old: usize,
) -> Result<Option<SstInfo>, SstError> {
    if mem.is_empty() {
        return Ok(None);
    }
    let mut w = SstWriter::create(io, dir, sst_id, opts)?;
    let mut written = 0usize;
    // `mem.iter()` 按 (user_key 升序, seqno 降序) 输出，因此同 key 的版本是连续的：
    // 逐 key 分组截断即可，不需要额外缓冲。
    let mut cur_key: Vec<u8> = Vec::new();
    let mut old_kept = 0usize;
    for e in mem.iter() {
        let key = e.user_key();
        if key != cur_key.as_slice() {
            cur_key.clear();
            cur_key.extend_from_slice(key);
            old_kept = 0;
        }
        if e.seqno() < min_seqno {
            if old_kept >= extra_old {
                continue; // 水位以下且兜底额度已用完
            }
            old_kept += 1;
        }
        // `e.inline` 与 `e.value_ref` 由 SkipList 的 flags 位严格区分（含 16B inline）。
        w.add(key, e.value_ref, e.inline, e.seqno())?;
        written += 1;
    }
    if written == 0 {
        return Ok(None);
    }
    Ok(Some(w.finish()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::lsm::memtable::MemPayload;
    use crate::lsm::sst::SstReader;
    use crate::types::value_ref::ValueRef;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-flush-{}-{}-{}",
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

    #[test]
    fn flush_writes_only_newest_version_per_key() {
        let d = TempDir::new("dedup");
        let io = SyncIo::new();
        let m = MemTable::new(1);
        // k1 三个版本，k2 一个，k3 墓碑
        m.put(1, b"k1", MemPayload::Inline(b"v1")).unwrap();
        m.put(2, b"k1", MemPayload::Inline(b"v2")).unwrap();
        m.put(3, b"k1", MemPayload::Inline(b"v3")).unwrap();
        m.put(4, b"k2", MemPayload::Ref(ValueRef::vlog(1, 4096, 100)))
            .unwrap();
        m.delete(5, b"k3").unwrap();

        let info = flush_memtable(&io, &d.path, &m, 1, SstWriteOptions::default(), u64::MAX, 1)
            .unwrap()
            .unwrap();
        assert_eq!(info.entry_count, 3, "每个 key 只留一条");
        assert_eq!(info.deleted_count, 1);
        assert_eq!(info.seqno_min, 3, "k1 只留 seq=3 的版本");
        assert_eq!(info.seqno_max, 5);

        let r = SstReader::open(&io, &d.path.join("00000001.sst")).unwrap();
        assert_eq!(
            r.get(b"k1").unwrap().unwrap().inline.as_deref(),
            Some(&b"v3"[..])
        );
        assert!(r.get(b"k3").unwrap().unwrap().value_ref.is_tombstone());
        assert_eq!(r.get(b"k2").unwrap().unwrap().value_ref.seg_id(), 1);
    }

    #[test]
    fn empty_memtable_produces_no_file() {
        let d = TempDir::new("empty");
        let io = SyncIo::new();
        let m = MemTable::new(1);
        assert!(
            flush_memtable(&io, &d.path, &m, 1, SstWriteOptions::default(), u64::MAX, 1)
                .unwrap()
                .is_none()
        );
        assert!(io.list_dir(&d.path).unwrap().is_empty());
    }

    #[test]
    fn flush_handles_many_keys_in_order() {
        let d = TempDir::new("many");
        let io = SyncIo::new();
        let m = MemTable::new(1);
        // 故意乱序插入，flush 必须按 key 升序写出
        for i in (0..500u64).rev() {
            m.put(
                i + 1,
                format!("key{i:06}").as_bytes(),
                MemPayload::Inline(b"v"),
            )
            .unwrap();
        }
        let info = flush_memtable(
            &io,
            &d.path,
            &m,
            2,
            SstWriteOptions {
                block_bytes: 4096,
                ..SstWriteOptions::default()
            },
            u64::MAX,
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.entry_count, 500);
        assert_eq!(info.smallest_key, b"key000000".to_vec());
        assert_eq!(info.largest_key, b"key000499".to_vec());

        let r = SstReader::open(&io, &d.path.join("00000002.sst")).unwrap();
        assert!(r.block_count() > 1);
        for i in 0..500u64 {
            assert!(
                r.get(format!("key{i:06}").as_bytes()).unwrap().is_some(),
                "第 {i} 条应可读回"
            );
        }
    }
}
