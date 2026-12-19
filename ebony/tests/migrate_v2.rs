//! 格式 v2 迁移（DD-128）：v1 目录 → v2 的端到端验证。
//!
//! 这里**手写**一个 v1 SST（entry 无逐条 seqno、footer `format_version=1`），
//! 再让 `ebony::migrate::to_v2` 原地重写：
//!
//! | 用例 | 断言 |
//! |---|---|
//! | 混合目录可读 | 迁移前 v2 引擎按文件级虚拟 seqno 读出全部值 |
//! | 迁移 | 文件被重写为 `format_version=2`，key 区间/条目数不变 |
//! | 迁移后读 | 值与迁移前一致，`verify` 的 seqno 区间自洽检查通过 |
//! | 幂等 | 再跑一次迁移不再重写（`migrated=0`） |
//! | 纯净策略 | `allow_v1_files_in_v2_dir=false` 时打开含 v1 文件的目录报 FORMAT_UNSUPPORTED |

mod common;

use common::TempDir;
use ebony::io::SyncIo;
use ebony::lsm::manifest::Manifest;
use ebony::lsm::sst::SstReader;
use ebony::lsm::version::Version;
use ebony::types::sst_block::{wrap_raw_block, BlockBuilder, BLOCK_TYPE_BLOOM, BLOCK_TYPE_META};
use ebony::types::sst_index::IndexBuilder;
use ebony::types::sst_meta::{
    BlockHandle, FileCounts, Footer, MetaBlock, SST_BLOCK_ALIGN, SST_MAGIC,
};
use ebony::types::version_edit::FileMeta;
use ebony::types::{bloom::BloomBuilder, ValueRef};
use ebony::{Error, ErrorCode, Options, DB};
use std::sync::Arc;

/// 手写一个 v1 SST，返回 (文件字节, 最小 key, 最大 key, 条目数)。
fn build_v1_sst(level: u8, seqno_min: u64, seqno_max: u64) -> (Vec<u8>, Vec<u8>, Vec<u8>, u64) {
    let entries: Vec<(Vec<u8>, Vec<u8>)> = (0..5)
        .map(|i| {
            (
                format!("k{i:02}").into_bytes(),
                format!("v{i:03}").into_bytes(),
            )
        })
        .collect();
    let smallest = entries.first().unwrap().0.clone();
    let largest = entries.last().unwrap().0.clone();

    let mut out = vec![0u8; SST_BLOCK_ALIGN];
    out[0..4].copy_from_slice(&SST_MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&1u16.to_le_bytes()); // format_version = 1
    out[6] = 0; // flags

    // data 块（v1：无 9B 头，无逐条 seqno）
    let mut b = BlockBuilder::new();
    for (k, v) in &entries {
        b.add(k, &ValueRef::inline(v.len() as u32), Some(v));
    }
    let data = b.finish();
    let data_off = out.len() as u64;
    let data_len = data.len() as u32;
    push_aligned(&mut out, &data);

    // index（v1：无 9B 头）
    let mut idx = IndexBuilder::new();
    idx.add(&largest, BlockHandle::new(data_off, data_len));
    let index = idx.finish();
    let index_handle = push_aligned(&mut out, &index);

    // bloom / meta
    let mut bloom = BloomBuilder::new(10);
    for (k, _) in &entries {
        bloom.add(k);
    }
    let bloom_handle = push_aligned(&mut out, &wrap_raw_block(bloom.finish(), BLOCK_TYPE_BLOOM));
    let meta = MetaBlock {
        min_key: smallest.clone(),
        max_key: largest.clone(),
        seqno_min,
        seqno_max,
        counts: FileCounts {
            puts: entries.len() as u32,
            deletes: 0,
            inline_bytes: entries.iter().map(|(_, v)| v.len() as u64).sum(),
            ref_count: 0,
        },
        vlog_refs: Vec::new(),
        level_hint: Some(level),
    };
    let meta_handle = push_aligned(&mut out, &wrap_raw_block(meta.encode(), BLOCK_TYPE_META));

    out.extend_from_slice(
        &Footer {
            format_version: 1,
            flags: 0,
            level,
            index: index_handle,
            bloom: bloom_handle,
            meta: meta_handle,
            entry_count: entries.len() as u32,
        }
        .encode(),
    );
    (out, smallest, largest, entries.len() as u64)
}

/// 4KB 对齐写入块，返回不含补齐的 handle。
fn push_aligned(out: &mut Vec<u8>, bytes: &[u8]) -> BlockHandle {
    assert_eq!(out.len() % SST_BLOCK_ALIGN, 0, "块起点必须 4KB 对齐");
    let off = out.len() as u64;
    out.extend_from_slice(bytes);
    let pad = (SST_BLOCK_ALIGN - bytes.len() % SST_BLOCK_ALIGN) % SST_BLOCK_ALIGN;
    out.resize(out.len() + pad, 0);
    BlockHandle::new(off, bytes.len() as u32)
}

/// 建一个只含一个 v1 SST 的库目录（manifest 用引擎自己的 `create`）。
fn make_v1_dir(tag: &str) -> TempDir {
    let d = TempDir::new(tag);
    let seqno_max = 200u64;
    let (bytes, smallest, largest, entry_count) = build_v1_sst(0, 100, seqno_max);
    std::fs::write(d.path().join("00000001.sst"), &bytes).unwrap();

    let mut v = Version::new();
    v.files.push(FileMeta {
        sst_id: 1,
        file_size: bytes.len() as u64,
        level: 0,
        flags: 0,
        smallest_key: smallest,
        largest_key: largest,
        seqno_min: 100,
        seqno_max,
        entry_count,
        deleted_count: 0,
        vlog_live_bytes: 0,
    });
    v.seqno = seqno_max;
    v.log_number = 1;
    v.next_sst_id = 2;
    let io: Arc<dyn ebony::io::IoBackend> = Arc::new(SyncIo::new());
    Manifest::create(io, d.path(), 1, &v).unwrap();
    d
}

fn test_io() -> Arc<dyn ebony::io::IoBackend> {
    Arc::new(SyncIo::new())
}

fn assert_all_keys_readable(db: &DB) {
    for i in 0..5 {
        let k = format!("k{i:02}");
        let v = db.get(k.as_bytes()).unwrap();
        assert_eq!(
            v.as_deref(),
            Some(format!("v{i:03}").as_bytes()),
            "迁移前后 {k} 必须可读且值不变"
        );
    }
}

#[test]
fn mixed_dir_is_readable_before_migration() {
    let d = make_v1_dir("migrate-mixed");
    let db = DB::open(Options::new(d.path())).unwrap();
    assert_all_keys_readable(&db);
    db.close().unwrap();
}

#[test]
fn migrate_to_v2_rewrites_files_and_keeps_contents() {
    let d = make_v1_dir("migrate-v2");
    // 迁移前：footer 是 v1。
    let (fv, _) = SstReader::read_format_version(&SyncIo::new(), &d.path().join("00000001.sst"))
        .expect("v1 footer 必须可读");
    assert_eq!(fv, 1);

    let report = ebony::migrate::to_v2(&test_io(), d.path()).unwrap();
    assert_eq!(report.migrated, 1);
    assert_eq!(report.already_v2, 0);

    // 迁移后：footer 是 v2，且 entry 带真实 seqno（= 原文件 seqno_range.max）。
    let (fv, _) =
        SstReader::read_format_version(&SyncIo::new(), &d.path().join("00000001.sst")).unwrap();
    assert_eq!(fv, ebony::FORMAT_VERSION);
    let reader = SstReader::open(&SyncIo::new(), &d.path().join("00000001.sst")).unwrap();
    assert!(reader.entries_have_seqno());
    assert_eq!(reader.meta().seqno_min, 200);
    assert_eq!(reader.meta().seqno_max, 200);

    // 迁移后照常打开，值不变；verify 的 seqno 区间检查通过。
    let db = DB::open(Options::new(d.path())).unwrap();
    assert_all_keys_readable(&db);
    let report = db.verify();
    assert!(report.ok(), "迁移后 verify 必须全 PASS：{report:?}");
    db.close().unwrap();

    // 幂等：再跑一次不再重写。
    let again = ebony::migrate::to_v2(&test_io(), d.path()).unwrap();
    assert_eq!(again.migrated, 0);
    assert_eq!(again.already_v2, 1);
}

#[test]
fn strict_option_rejects_v1_files() {
    let d = make_v1_dir("migrate-strict");
    let mut opts = Options::new(d.path());
    opts.allow_v1_files_in_v2_dir = false;
    let err = DB::open(opts).unwrap_err();
    assert_eq!(err.code(), ErrorCode::FormatUnsupported);
    assert!(
        matches!(err, Error::FormatUnsupported(_)),
        "必须是 FORMAT_UNSUPPORTED，实际 {err:?}"
    );
}
