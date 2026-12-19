//! 11 篇 §3 的 P1 属性测试：**每个磁盘结构的 `encode → decode` 必须幂等**。
//!
//! 单元测试用手挑的样例，属性测试用随机输入覆盖"长度/边界/特殊值"的组合爆炸
//! ——两者互补。这里覆盖 01 篇的全部磁盘结构：
//!
//! | 结构 | 属性 |
//! |---|---|
//! | `ValueRef` | 16B 编解码回环；kind 语义保持 |
//! | internal key | 编解码回环；排序 = (user_key ASC, seqno DESC, kind ASC) |
//! | WAL 物理记录 | 单条回环；分片后能逐条解析回来 |
//! | vLog entry | 回环；`encoded_len` 与 4B 对齐一致 |
//! | SST data block | builder → parse → iter 回环且有序 |
//! | bloom | **无假阴性**：加过的 key 一定 `may_contain` |
//! | `BlockHandle` | 紧凑形式 10B 回环 |
//! | SST index | build → parse 回环；`upper_bound` 落在正确块 |
//! | `VersionEdit` | 9 种变体全部回环 |
//! | `ManifestSnapshot` | 快照回环 |
//! | WAL `WriteBatch` payload | 回环 |

use ebony::types::bloom::{BloomBuilder, BloomFilter};
use ebony::types::internal_key::{self, ValueKind};
use ebony::types::sst_block::{Block, BlockBuilder};
use ebony::types::sst_index::{parse_index, upper_bound, IndexBuilder};
use ebony::types::sst_meta::BlockHandle;
use ebony::types::value_ref::{RefKind, ValueRef};
use ebony::types::version_edit::{
    CompactionProgress, FileMeta, ManifestSnapshot, SegmentMeta, SegmentState, VersionEdit,
};
use ebony::types::vlog_entry::{append_entry, encoded_len, padding_for, parse_entry};
use ebony::types::wal_record::{
    append_phys_record, parse_phys_record, RecordType, WalOp, WalValue, WriteBatch, WAL_MAX_PAYLOAD,
};
use proptest::collection::vec;
use proptest::prelude::*;

// ---------------------------------------------------------------------------
// ValueRef
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn value_ref_roundtrip(
        seg_id in any::<u32>(),
        offset in 0u64..(1u64 << 48),
        // vLog 引用必须指向非空实体（01 篇 §3 的校验规则，DD-054）
        len in 1u32..(1u32 << 24),
        migrated in any::<bool>(),
    ) {
        let r = if migrated {
            ValueRef::vlog_migrated(seg_id, offset, len)
        } else {
            ValueRef::vlog(seg_id, offset, len)
        };
        let bytes = r.encode();
        let back = ValueRef::decode(&bytes).expect("解码应成功");
        prop_assert_eq!(back, r);
        prop_assert_eq!(back.seg_id(), seg_id);
        prop_assert_eq!(back.offset(), offset);
        prop_assert_eq!(back.len(), len);
        // `vlog()` 的 kind 是 `Value`；`VLog` 只表示"这条 ref 被 GC 搬迁过"
        let want_kind = if migrated { RefKind::VLog } else { RefKind::Value };
        prop_assert_eq!(back.kind(), want_kind);
    }

    #[test]
    fn value_ref_inline_and_tombstone_roundtrip(len in any::<u32>()) {
        let inline = ValueRef::inline(len);
        prop_assert_eq!(ValueRef::decode(&inline.encode()).unwrap(), inline);
        prop_assert_eq!(inline.kind(), RefKind::Inline);

        let tomb = ValueRef::TOMBSTONE;
        prop_assert_eq!(ValueRef::decode(&tomb.encode()).unwrap(), tomb);
        prop_assert!(tomb.is_tombstone());
    }
}

// ---------------------------------------------------------------------------
// internal key
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn internal_key_roundtrip(
        user_key in vec(any::<u8>(), 0..48),
        seqno in any::<u64>(),
        kind in prop_oneof![Just(ValueKind::Value), Just(ValueKind::Deletion)],
    ) {
        let ikey = internal_key::encode(&user_key, seqno, kind);
        prop_assert_eq!(ikey.len(), internal_key::ikey_len(user_key.len()));
        let parsed = internal_key::parse(&ikey).expect("解析应成功");
        prop_assert_eq!(parsed.user_key, user_key.as_slice());
        prop_assert_eq!(parsed.seqno, seqno);
        prop_assert_eq!(parsed.kind, kind);
        prop_assert_eq!(internal_key::user_key_of(&ikey), user_key.as_slice());
    }

    #[test]
    fn internal_key_order_is_key_asc_seqno_desc(
        k1 in vec(any::<u8>(), 1..16),
        k2 in vec(any::<u8>(), 1..16),
        s1 in any::<u64>(),
        s2 in any::<u64>(),
    ) {
        let a = internal_key::encode(&k1, s1, ValueKind::Value);
        let b = internal_key::encode(&k2, s2, ValueKind::Value);
        // 期望顺序：user_key 升序；同 key 时 seqno 降序（新的在前）
        let want = k1.cmp(&k2).then_with(|| s2.cmp(&s1));
        prop_assert_eq!(internal_key::compare(&a, &b), want);
    }
}

// ---------------------------------------------------------------------------
// WAL 物理记录
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn wal_phys_record_roundtrip(payload in vec(any::<u8>(), 0..WAL_MAX_PAYLOAD)) {
        let mut buf = Vec::new();
        let n = append_phys_record(&mut buf, RecordType::Full, &payload);
        prop_assert_eq!(n, buf.len());
        let rec = parse_phys_record(&buf, 0).expect("解析应成功").expect("应有记录");
        prop_assert_eq!(rec.payload, payload.as_slice());
        prop_assert_eq!(rec.rec_type, RecordType::Full);
    }

    #[test]
    fn wal_fragments_reassemble(
        payload in vec(any::<u8>(), 1..(WAL_MAX_PAYLOAD * 2 + 100)),
    ) {
        // 按 plan_fragments 切开，逐条写成物理记录，再用 LogicalAssembler 拼回来
        let plan = ebony::types::wal_record::plan_fragments(payload.len(), 0);
        let total: usize = plan
            .iter()
            .map(|p| match p {
                ebony::types::wal_record::PlanPiece::ZeroPad(_) => 0,
                ebony::types::wal_record::PlanPiece::Record { payload_len, .. } => *payload_len,
            })
            .sum();
        prop_assert_eq!(total, payload.len(), "分片长度之和必须等于原长");

        let mut buf = Vec::new();
        let mut off = 0usize;
        // 记录每条物理 record 的起始偏移（PhysRecord 不暴露自身长度，自己记账）
        let mut starts: Vec<usize> = Vec::new();
        for piece in &plan {
            match piece {
                ebony::types::wal_record::PlanPiece::ZeroPad(n) => {
                    buf.extend(std::iter::repeat(0u8).take(*n));
                }
                ebony::types::wal_record::PlanPiece::Record {
                    rec_type,
                    payload_len,
                } => {
                    starts.push(buf.len());
                    append_phys_record(&mut buf, *rec_type, &payload[off..off + payload_len]);
                    off += payload_len;
                }
            }
        }
        prop_assert_eq!(off, payload.len());

        let mut asm = ebony::types::wal_record::LogicalAssembler::new();
        let mut done = None;
        for at in starts {
            let rec = parse_phys_record(&buf, at)
                .expect("解析应成功")
                .expect("该偏移应是一条记录");
            if let Some(p) = asm.push(rec).expect("拼装应成功") {
                done = Some(p);
            }
        }
        prop_assert_eq!(done.as_deref(), Some(payload.as_slice()));
    }
}

// ---------------------------------------------------------------------------
// vLog entry
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn vlog_entry_roundtrip(
        key in vec(any::<u8>(), 0..64),
        value in vec(any::<u8>(), 0..4096),
        meta in any::<u8>(),
    ) {
        let mut buf = Vec::new();
        let n = append_entry(&mut buf, &key, &value, meta);
        prop_assert_eq!(n, buf.len());
        prop_assert_eq!(buf.len(), encoded_len(key.len(), value.len()));
        prop_assert_eq!(buf.len() % 4, 0, "entry 必须 4B 对齐");
        prop_assert_eq!(
            buf.len(),
            11 + key.len() + value.len() + padding_for(key.len(), value.len())
        );

        let parsed = parse_entry(&buf, 0).expect("解析应成功");
        prop_assert_eq!(parsed.key, key.as_slice());
        prop_assert_eq!(parsed.value, value.as_slice());
        prop_assert_eq!(parsed.meta, meta);
    }
}

// ---------------------------------------------------------------------------
// SST data block
// ---------------------------------------------------------------------------

/// 生成**严格递增**的 key 序列（BlockBuilder 要求输入有序）。
fn sorted_keys(range: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Vec<u8>>> {
    vec(vec(any::<u8>(), 1..12), range).prop_map(|mut ks| {
        ks.sort();
        ks.dedup();
        ks
    })
}

proptest! {
    #[test]
    fn sst_block_roundtrip(keys in sorted_keys(1..40), val_len in 0usize..256) {
        let mut b = BlockBuilder::new();
        for k in &keys {
            b.add(k, &ValueRef::inline(val_len as u32), Some(&vec![7u8; val_len]));
        }
        let raw = b.finish();
        let block = Block::parse(&raw).expect("解析应成功");

        let mut it = block.iter();
        let mut got = Vec::new();
        while let Some(e) = it.next_entry().expect("迭代不应出错") {
            got.push(e.key.to_vec());
        }
        prop_assert_eq!(&got, &keys);

        // 每个 key 都能定位到
        for k in &keys {
            prop_assert!(block.get(k).expect("查找不应出错").is_some(), "块内应能找到 key");
        }
    }
}

// ---------------------------------------------------------------------------
// bloom
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn bloom_has_no_false_negative(
        keys in vec(vec(any::<u8>(), 1..24), 1..200),
        bits in 1u8..25,
    ) {
        let mut b = BloomBuilder::new(bits);
        for k in &keys {
            b.add(k);
        }
        let raw = b.finish();
        let parsed = BloomFilter::parse(&raw).expect("解析应成功");
        for k in &keys {
            prop_assert!(parsed.may_contain(k), "加过的 key 不能漏（假阴性）");
        }
    }
}

// ---------------------------------------------------------------------------
// BlockHandle / SST index
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn block_handle_compact_roundtrip(offset in 0u64..(1u64 << 48), len in any::<u32>()) {
        let h = BlockHandle::new(offset, len);
        let enc = h.encode_compact();
        prop_assert_eq!(enc.len(), 10);
        prop_assert_eq!(BlockHandle::decode_compact(&enc).unwrap(), h);
    }

    #[test]
    fn sst_index_roundtrip(keys in sorted_keys(1..30)) {
        let mut b = IndexBuilder::new();
        for (i, k) in keys.iter().enumerate() {
            b.add(k, BlockHandle::new((i as u64) * 4096, 4096));
        }
        let raw = b.finish();
        let idx = parse_index(&raw).expect("解析应成功");
        prop_assert_eq!(idx.len(), keys.len());
        for (i, k) in keys.iter().enumerate() {
            prop_assert_eq!(&idx[i].0, k);
        }
        // upper_bound：任意目标都应落在"最后一个 >= target"的块上
        for k in &keys {
            let pos = upper_bound(&idx, k).expect("应能定位");
            prop_assert!(idx[pos].0.as_slice() >= k.as_slice());
            if pos > 0 {
                prop_assert!(idx[pos - 1].0.as_slice() < k.as_slice());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VersionEdit / ManifestSnapshot
// ---------------------------------------------------------------------------

fn file_meta(sst_id: u64, level: u8) -> FileMeta {
    FileMeta {
        sst_id,
        file_size: sst_id.wrapping_add(4096),
        level,
        flags: 0,
        smallest_key: vec![b'a', (sst_id % 251) as u8],
        largest_key: vec![b'z', (sst_id % 251) as u8],
        seqno_min: sst_id,
        seqno_max: sst_id.wrapping_add(100),
        entry_count: 42,
        deleted_count: 1,
        vlog_live_bytes: 1024,
    }
}

fn all_edits(seed: u64) -> Vec<VersionEdit> {
    vec![
        VersionEdit::SetSeqno(seed),
        VersionEdit::AddFile(file_meta(seed, (seed % 7) as u8)),
        VersionEdit::DelFile {
            level: (seed % 7) as u8,
            sst_id: seed,
        },
        VersionEdit::AddSegment(SegmentMeta {
            seg_id: seed as u32,
            committed_len: seed.wrapping_mul(2),
            total_bytes: seed.wrapping_mul(3),
            discardable_bytes: seed / 2,
            live_bytes: seed,
            state: SegmentState::Sealed,
            vlog_format: 0,
        }),
        VersionEdit::UpdateSegment {
            seg_id: seed as u32,
            committed_len: seed.wrapping_add(1),
            discardable_bytes: seed / 3,
        },
        VersionEdit::DropSegment(seed as u32),
        VersionEdit::SetLogNumber(seed.wrapping_add(7)),
        VersionEdit::CompactionProgress(CompactionProgress {
            level: (seed % 7) as u8,
            start_key: vec![b'a'; (seed % 5) as usize],
            end_key: vec![b'z'; (seed % 9) as usize],
            done_bytes: seed.wrapping_mul(11),
        }),
        VersionEdit::SnapshotMarker { end: seed % 2 == 0 },
    ]
}

proptest! {
    #[test]
    fn version_edit_roundtrip_all_variants(seed in any::<u64>()) {
        for e in all_edits(seed) {
            let out = e.encode_record();
            let (back, used) = VersionEdit::decode_record(&out, 0).expect("解码应成功");
            prop_assert_eq!(&back, &e, "变体 {:?} 回环失败", e);
            prop_assert_eq!(used, out.len(), "应恰好消费完");
        }
    }

    #[test]
    fn manifest_snapshot_roundtrip(seed in any::<u64>(), n in 0usize..12) {
        let files: Vec<FileMeta> = (0..n as u64)
            .map(|i| file_meta(seed.wrapping_add(i), (i % 7) as u8))
            .collect();
        let segments: Vec<SegmentMeta> = (0..n as u32)
            .map(|i| SegmentMeta {
                seg_id: i + 1,
                committed_len: (i as u64 + 1) * 1024,
                total_bytes: (i as u64 + 1) * 1024,
                discardable_bytes: i as u64,
                live_bytes: (i as u64 + 1) * 1024 - i as u64,
                state: SegmentState::Sealed,
                vlog_format: 0,
            })
            .collect();
        let snap = ManifestSnapshot { seq: seed, files, segments };
        let raw = snap.encode();
        let back = ManifestSnapshot::decode(&raw).expect("解码应成功");
        prop_assert_eq!(back.seq, snap.seq);
        prop_assert_eq!(back.files, snap.files);
        prop_assert_eq!(back.segments, snap.segments);
    }
}

// ---------------------------------------------------------------------------
// WAL WriteBatch payload
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn wal_write_batch_roundtrip(
        seq in any::<u64>(),
        n in 0usize..20,
        inline_len in 0usize..200,
    ) {
        let mut b = WriteBatch::new(seq);
        for i in 0..n {
            let k = format!("k{i}").into_bytes();
            if i % 3 == 0 {
                b.delete(k);
            } else if i % 3 == 1 {
                b.put(k, WalValue::Inline(vec![1u8; inline_len]));
            } else {
                b.put(k, WalValue::Ref(ValueRef::vlog(i as u32, i as u64 * 8, 64)));
            }
        }
        let payload = b.encode();
        let back = WriteBatch::decode(&payload).expect("解码应成功");
        prop_assert_eq!(back.seq, b.seq);
        prop_assert_eq!(back.ops.len(), b.ops.len());
        for (a, c) in back.ops.iter().zip(b.ops.iter()) {
            match (a, c) {
                (WalOp::Put { key: k1, value: v1 }, WalOp::Put { key: k2, value: v2 }) => {
                    prop_assert_eq!(k1, k2);
                    prop_assert_eq!(v1, v2);
                }
                (WalOp::Delete { key: k1 }, WalOp::Delete { key: k2 }) => prop_assert_eq!(k1, k2),
                _ => prop_assert!(false, "op 类型不匹配"),
            }
        }
    }
}
