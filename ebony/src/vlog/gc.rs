//! vLog GC（05 篇 §6）：五阶段回收。
//!
//! ```text
//! ① 选段        按垃圾率选一个段（Active 除外）
//! ② 收集/探测    逐条读段内 entry，问 RefSink「这条 ref 还是最新的吗」
//! ③ 拷贝        存活的 value 追加到活跃段（可能触发滚动）
//! ④ ref 回写    把 (key, 新 ref) 交回 LSM 走标准写路径
//! ⑤ 回收        整段标死；调用方在 **manifest commit 之后**才 unlink
//! ```
//!
//! # 为什么第 ⑤ 步必须等 manifest commit
//!
//! 回写的 ref 先落到 memtable → flush 成 SST → manifest 记录。在这之前旧段仍是
//! 唯一可读来源；提前 unlink 会让"崩溃后重放 WAL 得到旧 ref"的读路径找不到文件
//! （05 篇 §6.4、DD-014）。
//!
//! # 幂等性
//!
//! 中途崩溃时：新 ref 可能已写进 memtable 也可能没有，但**旧段还在**，所以：
//!
//! - 新 ref 生效 → 读到新位置（正确）；
//! - 新 ref 丢失 → 读到旧位置（也正确）。
//!
//! 两种状态都能读出正确的 value，因此 GC 天然幂等，重跑一次即可收敛。
//!
//! # 逐条探测 vs 全 LSM 扫描
//!
//! 05 篇 §6.2 描述"按 key range 分批扫描 LSM 得到存活 offsets"。这里实现为
//! **逐条探测**：对段内每条 entry 问一次"这个 (key, ref) 是否仍是最新"。
//! 语义等价（都得到"该段存活集合"），但探测次数 = 段内 entry 数，适合 P3 的
//! 规模；P4 若 GC 成为热点，再换成"全 LSM 扫描 + bitmap"（05 篇的 P2 方案）。

use crate::types::value_ref::ValueRef;
use crate::vlog::reader::VlogReader;
use crate::vlog::stats::VlogStats;
use crate::vlog::writer::VlogWriter;
use crate::vlog::{RawEntry, VlogError};

/// GC 需要 LSM 侧提供的两个能力。
pub trait RefSink: Send + Sync {
    /// `(key, old_ref)` 是否仍是该 key 的最新引用。
    ///
    /// 返回 `false` 表示这条 value 已成垃圾（被覆盖或删除），可以直接丢弃。
    fn is_live(&self, key: &[u8], old_ref: ValueRef) -> Result<bool, String>;

    /// 批量回写新 ref（走标准写路径：WAL + memtable）。
    fn write_refs(&self, batch: &[(Vec<u8>, ValueRef)]) -> Result<(), String>;
}

/// GC 参数（05 篇 §6.1）。
#[derive(Debug, Clone)]
pub struct GcOptions {
    /// 单段垃圾率阈值。
    pub threshold_ratio: f64,
    /// 全局垃圾量触发底线。
    pub min_garbage_bytes: u64,
    /// 统计口径选不出候选时，是否对最老的 sealed 段做一次真实探测。
    ///
    /// 必须有这个兜底：`VlogStats` 的 `discardable` 只在「写路径能看到旧 ref」时
    /// 增长（memtable 命中）；一旦旧 value 所在条目已 flush 进 SST，覆盖写就
    /// **数不到**那段垃圾（DD-009 的保守口径，方向安全但会少估）。没有兜底时，
    /// 「覆盖写大 value」这类最典型的 KV 分离负载会永远选不到 GC 候选，空间不回收。
    pub probe_when_stale: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        GcOptions {
            threshold_ratio: 0.20,
            min_garbage_bytes: 512 * 1024 * 1024,
            probe_when_stale: true,
        }
    }
}

/// 一次 GC 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcOutcome {
    pub seg_id: u32,
    /// 段内 entry 总数。
    pub scanned_entries: u64,
    /// 搬迁的 entry 数。
    pub moved_entries: u64,
    /// 搬迁的字节数（value 部分）。
    pub moved_bytes: u64,
    /// 回收后释放的段字节数（= 该段 committed_len）。
    pub freed_bytes: u64,
    /// 该段是否已整段判死（可以 unlink）。
    pub dead: bool,
}

/// 阶段①：选段（Active 段通过 `exclude` 排除）。
pub fn select_segment(stats: &VlogStats, opts: &GcOptions, exclude: &[u32]) -> Option<u32> {
    stats.select_candidate(opts.threshold_ratio, opts.min_garbage_bytes, exclude)
}

/// 探测兜底：最老的 sealed 段（seg_id 最小、有已提交字节、未被排除）。
fn oldest_candidate(stats: &VlogStats, exclude: &[u32]) -> Option<u32> {
    stats
        .segment_ids()
        .into_iter()
        .find(|id| !exclude.contains(id))
}

/// 阶段②：把段内 entry 分成「存活」与「垃圾」。
///
/// 返回 `(存活条目, 垃圾字节数)`。`is_live` 由调用方提供 —— 这样 LSM 侧
/// 无论是 `RefSink` 还是 `&mut DB` 都能复用同一套分类逻辑。
pub fn classify<F>(
    reader: &VlogReader,
    seg_id: u32,
    committed_len: u64,
    mut is_live: F,
) -> Result<(Vec<RawEntry>, u64), VlogError>
where
    F: FnMut(&[u8], ValueRef) -> Result<bool, String>,
{
    let entries = reader.scan_segment(seg_id, committed_len)?;
    let mut live = Vec::new();
    let mut garbage_bytes = 0u64;
    for e in entries {
        // 必须用物理 `vlen` 构造旧 ref：压缩条目的逻辑值比落盘值区大。
        let old = e.old_ref(seg_id);
        let alive = is_live(&e.key, old)
            .map_err(|err| VlogError::Corrupt(format!("GC 探测失败: {err}")))?;
        if alive {
            live.push(e);
        } else {
            garbage_bytes += e.total_len as u64;
        }
    }
    Ok((live, garbage_bytes))
}

/// 阶段③：把存活条目搬到活跃段，返回 `(key, 新 ref)`。
pub fn copy_live(
    writer: &mut VlogWriter,
    live: &[RawEntry],
) -> Result<Vec<(Vec<u8>, ValueRef)>, VlogError> {
    let mut out = Vec::with_capacity(live.len());
    for e in live {
        let r = writer.append(&e.key, &e.value)?;
        out.push((e.key.clone(), r));
    }
    Ok(out)
}

/// 执行一轮 GC；没有合适候选时返回 `Ok(None)`。
///
/// `exclude` 通常包含当前 Active 段 id（它还在被追加，不能回收）。
pub fn gc_once(
    reader: &VlogReader,
    writer: &mut VlogWriter,
    stats: &mut VlogStats,
    exclude: &[u32],
    sink: &dyn RefSink,
    opts: &GcOptions,
) -> Result<Option<GcOutcome>, VlogError> {
    let selected = select_segment(stats, opts, exclude);
    let from_probe = selected.is_none();
    let seg_id = match selected {
        Some(s) => s,
        None if opts.probe_when_stale => match oldest_candidate(stats, exclude) {
            Some(s) => s,
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    let committed = stats.total_bytes(seg_id);
    let (live, garbage) = classify(reader, seg_id, committed, |k, r| sink.is_live(k, r))?;

    // 探测兜底选出的段必须用**实测**垃圾率把关，否则会白搬一遍数据。
    if from_probe {
        let ratio = if committed == 0 {
            0.0
        } else {
            garbage as f64 / committed as f64
        };
        if ratio < opts.threshold_ratio {
            return Ok(None);
        }
    }
    let scanned = live.len() as u64 + {
        // classify 只返回存活项，这里补上总数用于诊断
        let all = reader.scan_segment(seg_id, committed)?;
        all.len() as u64 - live.len() as u64
    };

    let new_refs = copy_live(writer, &live)?;
    // 搬迁量按**物理**字节统计：压缩条目重写后仍是压缩形态，用逻辑值会虚高。
    let moved_bytes: u64 = live.iter().map(|e| e.total_len as u64).sum();

    // 新位置必须落盘后才能回写 ref（否则崩溃会得到"指向未落盘位置"的引用）
    writer.sync()?;

    if !new_refs.is_empty() {
        sink.write_refs(&new_refs)
            .map_err(|e| VlogError::Corrupt(format!("GC ref 回写失败: {e}")))?;
    }

    // 整段标死：调用方在 manifest commit 后 unlink
    stats.mark_dead(seg_id);

    Ok(Some(GcOutcome {
        seg_id,
        scanned_entries: scanned,
        moved_entries: new_refs.len() as u64,
        moved_bytes,
        freed_bytes: committed,
        dead: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("ebony-gc-{}-{}-{}", std::process::id(), tag, n));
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

    /// 内存版 LSM：`key → 最新 ref`。
    #[derive(Default)]
    struct MemSink {
        live: Mutex<HashMap<Vec<u8>, ValueRef>>,
        writes: Mutex<u64>,
    }

    impl MemSink {
        fn set(&self, key: &[u8], r: ValueRef) {
            // LOCK-ORDER: L10 test-sink
            self.live.lock().unwrap().insert(key.to_vec(), r);
        }
        fn get(&self, key: &[u8]) -> Option<ValueRef> {
            // LOCK-ORDER: L10 test-sink
            self.live.lock().unwrap().get(key).copied()
        }
        fn write_count(&self) -> u64 {
            // LOCK-ORDER: L10 test-sink
            *self.writes.lock().unwrap()
        }
    }

    impl RefSink for MemSink {
        fn is_live(&self, key: &[u8], old_ref: ValueRef) -> Result<bool, String> {
            // LOCK-ORDER: L10 test-sink
            Ok(self.live.lock().unwrap().get(key).copied() == Some(old_ref))
        }
        fn write_refs(&self, batch: &[(Vec<u8>, ValueRef)]) -> Result<(), String> {
            // LOCK-ORDER: L10 test-sink
            let mut live = self.live.lock().unwrap();
            for (k, r) in batch {
                live.insert(k.clone(), *r);
            }
            // LOCK-ORDER: L10 test-sink
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn setup(dir: &Path) -> (VlogWriter, VlogReader, MemSink) {
        let w = VlogWriter::create(Arc::new(SyncIo::new()), dir, 1 << 20, 1);
        let r = VlogReader::new(Arc::new(SyncIo::new()), dir);
        (w, r, MemSink::default())
    }

    #[test]
    fn no_candidate_returns_none() {
        let d = TempDir::new("none");
        let (mut w, r, sink) = setup(&d.path);
        let mut stats = VlogStats::new();
        // 空统计 → 没有候选
        let out = gc_once(
            &r,
            &mut w,
            &mut stats,
            &[],
            &sink,
            &GcOptions {
                threshold_ratio: 0.2,
                min_garbage_bytes: 0,
                probe_when_stale: false,
            },
        )
        .unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn fully_garbage_segment_is_reclaimed_without_copying() {
        let d = TempDir::new("allgarbage");
        let (mut w, r, sink) = setup(&d.path);
        // 写 3 条，然后把它们全部"删除"（sink 里不存在）
        for i in 0..3u8 {
            w.append(format!("k{i}").as_bytes(), &[i; 100]).unwrap();
        }
        w.sync().unwrap();
        let seg = w.active_meta().unwrap();
        let mut stats = VlogStats::new();
        stats.set_total(seg.seg_id, seg.committed_len);
        stats.add_discardable(seg.seg_id, seg.committed_len); // 全垃圾

        let out = gc_once(
            &r,
            &mut w,
            &mut stats,
            &[],
            &sink,
            &GcOptions {
                threshold_ratio: 0.2,
                min_garbage_bytes: 0,
                probe_when_stale: false,
            },
        )
        .unwrap()
        .expect("应有候选");
        assert_eq!(out.seg_id, seg.seg_id);
        assert_eq!(out.moved_entries, 0, "全垃圾不需要搬");
        assert_eq!(out.scanned_entries, 3);
        assert!(out.dead);
        assert_eq!(sink.write_count(), 0, "没有新 ref 就不应回写");
        assert_eq!(stats.live_bytes(seg.seg_id), 0);
    }

    #[test]
    fn live_entries_are_moved_and_refs_rewritten() {
        let d = TempDir::new("partial");
        let (mut w, r, sink) = setup(&d.path);
        // 写 4 条，只有 k1/k3 仍存活
        let mut refs = Vec::new();
        for i in 0..4u8 {
            let rf = w.append(format!("k{i}").as_bytes(), &[i; 64]).unwrap();
            refs.push((format!("k{i}").as_bytes().to_vec(), rf));
        }
        w.sync().unwrap();
        let seg = w.active_meta().unwrap();
        for (i, (k, rf)) in refs.iter().enumerate() {
            if i % 2 == 1 {
                sink.set(k, *rf);
            }
        }
        let mut stats = VlogStats::new();
        stats.set_total(seg.seg_id, seg.committed_len);
        // 一半是垃圾
        stats.add_discardable(seg.seg_id, seg.committed_len / 2);

        let out = gc_once(
            &r,
            &mut w,
            &mut stats,
            &[],
            &sink,
            &GcOptions {
                threshold_ratio: 0.2,
                min_garbage_bytes: 0,
                probe_when_stale: false,
            },
        )
        .unwrap()
        .expect("应有候选");

        assert_eq!(out.moved_entries, 2, "只有 k1/k3 需要搬");
        assert_eq!(out.scanned_entries, 4);
        assert_eq!(sink.write_count(), 1, "应回写一次");

        // 搬移后 sink 里的 ref 必须指向新位置，且能读出原值
        for (i, (k, old)) in refs.iter().enumerate() {
            if i % 2 == 1 {
                let cur = sink.get(k).expect("存活项应仍有 ref");
                assert_ne!(cur.offset(), old.offset(), "存活项应被搬到新位置");
                let v = r.get(cur.seg_id(), cur.offset(), cur.len()).unwrap();
                assert_eq!(v, vec![i as u8; 64]);
            } else {
                assert!(sink.get(k).is_none(), "垃圾项不应被写入 sink");
            }
        }
    }

    #[test]
    fn active_segment_is_excluded() {
        let d = TempDir::new("exclude");
        let (mut w, r, sink) = setup(&d.path);
        w.append(b"k", b"value").unwrap();
        w.sync().unwrap();
        let seg = w.active_meta().unwrap();
        let mut stats = VlogStats::new();
        stats.set_total(seg.seg_id, seg.committed_len);
        stats.add_discardable(seg.seg_id, seg.committed_len);

        let out = gc_once(
            &r,
            &mut w,
            &mut stats,
            &[seg.seg_id], // 排除 Active
            &sink,
            &GcOptions {
                threshold_ratio: 0.2,
                min_garbage_bytes: 0,
                probe_when_stale: false,
            },
        )
        .unwrap();
        assert!(out.is_none(), "Active 段不能作为 GC 候选");
    }

    #[test]
    fn gc_is_idempotent() {
        let d = TempDir::new("idem");
        let (mut w, r, sink) = setup(&d.path);
        let rf = w.append(b"k", b"value").unwrap();
        w.sync().unwrap();
        sink.set(b"k", rf);
        let seg = w.active_meta().unwrap();
        let mut stats = VlogStats::new();
        stats.set_total(seg.seg_id, seg.committed_len);
        stats.add_discardable(seg.seg_id, seg.committed_len / 2);

        let opts = GcOptions {
            threshold_ratio: 0.2,
            min_garbage_bytes: 0,
            probe_when_stale: false,
        };
        let out1 = gc_once(&r, &mut w, &mut stats, &[], &sink, &opts)
            .unwrap()
            .expect("第一次应有候选");
        assert_eq!(out1.moved_entries, 1);
        // 段已标死，垃圾率 100% 但 live=0 → 再跑一次会把它当全垃圾段回收
        let out2 = gc_once(&r, &mut w, &mut stats, &[], &sink, &opts).unwrap();
        if let Some(o) = out2 {
            assert_eq!(o.moved_entries, 0, "第二次不应重复搬移");
        }
        // 数据仍然可读
        let cur = sink.get(b"k").unwrap();
        assert_eq!(
            r.get(cur.seg_id(), cur.offset(), cur.len()).unwrap(),
            b"value"
        );
    }
}
