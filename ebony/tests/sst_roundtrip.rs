//! P1-4/P1-5：SST 写出与读回的端到端验证。
//!
//! 覆盖点（对应 01 篇 §6）：
//!
//! - data/index/bloom/meta/footer 全部可回读，点查命中与不命中都正确；
//! - 每个 block 起点 4KB 对齐（`handle.offset % 4096 == 0`）；
//! - `finish` 之后只留 `.sst`、没有 `.tmp`；`abort` 只留空目录；
//! - footer 的 `entry_count` 与 meta 的 counts 一致；
//! - 大 value 会切出多个 block，仍能全部读回。

use ebony::io::{IoBackend, SyncIo};
use ebony::lsm::sst::{SstReader, SstWriteOptions, SstWriter};
use ebony::types::value_ref::ValueRef;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-sst-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn key(i: usize) -> Vec<u8> {
    format!("key{i:08}").into_bytes()
}

#[test]
fn write_then_read_all_entries() {
    let d = TempDir::new("basic");
    let io = SyncIo::new();
    let opts = SstWriteOptions {
        block_bytes: 4096,
        bloom_bits_per_key: 10,
        level: 0,
        ..SstWriteOptions::default()
    };
    let n = 1000usize;
    let info = {
        let mut w = SstWriter::create(&io, d.dir(), 1, opts).unwrap();
        for i in 0..n {
            let (r, inline) = if i % 3 == 0 {
                (ValueRef::vlog(1, (i as u64) * 4096, 4096), None)
            } else if i % 7 == 0 {
                (ValueRef::TOMBSTONE, None)
            } else {
                (ValueRef::inline(5), Some(&b"hello"[..]))
            };
            w.add(&key(i), r, inline, i as u64).unwrap();
        }
        w.finish().unwrap()
    };

    assert_eq!(info.entry_count, n as u64);
    assert_eq!(info.smallest_key, key(0));
    assert_eq!(info.largest_key, key(n - 1));
    assert_eq!(info.seqno_min, 0);
    assert_eq!(info.seqno_max, (n - 1) as u64);

    let path = d.dir().join("00000001.sst");
    assert!(path.exists(), "finish 后应存在最终文件");
    assert!(!d.dir().join("00000001.sst.tmp").exists(), "不应残留 .tmp");

    let r = SstReader::open(&io, &path).unwrap();
    assert_eq!(r.entry_count(), n as u64);
    assert_eq!(r.meta().min_key, key(0));
    assert_eq!(r.meta().max_key, key(n - 1));
    assert_eq!(r.meta().counts.puts + r.meta().counts.deletes, n as u32);
    assert_eq!(r.footer().level, 0);

    // 全部命中且内容一致
    for i in 0..n {
        let v = r.get(&key(i)).unwrap().unwrap_or_else(|| {
            panic!("第 {i} 条应命中");
        });
        if i % 3 == 0 {
            assert_eq!(v.value_ref, ValueRef::vlog(1, (i as u64) * 4096, 4096));
            assert!(v.inline.is_none());
        } else if i % 7 == 0 {
            assert!(v.value_ref.is_tombstone(), "第 {i} 条应为墓碑");
        } else {
            assert_eq!(v.inline.as_deref(), Some(&b"hello"[..]));
        }
    }

    // 不存在的 key：bloom 或 block 判定为 None（两种都合法）
    for probe in ["key99999999", "aaa", "zzz", "key00000000x"] {
        assert!(r.get(probe.as_bytes()).unwrap().is_none(), "{probe}");
    }
}

#[test]
fn blocks_are_4k_aligned() {
    let d = TempDir::new("align");
    let io = SyncIo::new();
    let opts = SstWriteOptions {
        block_bytes: 4096,
        ..SstWriteOptions::default()
    };
    let info = {
        let mut w = SstWriter::create(&io, d.dir(), 2, opts).unwrap();
        for i in 0..500usize {
            w.add(&key(i), ValueRef::inline(64), Some(&[7u8; 64]), i as u64)
                .unwrap();
        }
        w.finish().unwrap()
    };
    let r = SstReader::open(&io, &d.dir().join("00000002.sst")).unwrap();
    assert!(r.block_count() > 1, "应切出多个 block");
    for idx in 0..r.block_count() {
        let entries = r.read_block_entries(idx).unwrap();
        assert!(!entries.is_empty(), "block {idx} 不应为空");
    }
    // 文件大小是 4KB 的倍数（最后是 footer，64B，故整体不是 4K 倍数；验证 footer 位置）
    assert!(info.file_size >= 4096);
    // 通过读回验证对齐：footer 里的 index handle offset
    assert_eq!(r.footer().index.offset % 4096, 0, "index block 未对齐");
    assert_eq!(r.footer().bloom.offset % 4096, 0, "bloom block 未对齐");
    assert_eq!(r.footer().meta.offset % 4096, 0, "meta block 未对齐");
}

#[test]
fn abort_leaves_no_files() {
    let d = TempDir::new("abort");
    let io = SyncIo::new();
    let mut w = SstWriter::create(&io, d.dir(), 3, SstWriteOptions::default()).unwrap();
    w.add(&key(0), ValueRef::inline(3), Some(b"abc"), 1)
        .unwrap();
    w.abort();
    let files = io.list_dir(d.dir()).unwrap();
    assert!(files.is_empty(), "abort 后应无残留，实际 {files:?}");
}

#[test]
fn large_values_span_multiple_blocks() {
    let d = TempDir::new("large");
    let io = SyncIo::new();
    let opts = SstWriteOptions {
        block_bytes: 4096,
        ..SstWriteOptions::default()
    };
    // 每条 1KB inline，20 条 → 远超单块
    let payload = vec![0xABu8; 1024];
    {
        let mut w = SstWriter::create(&io, d.dir(), 4, opts).unwrap();
        for i in 0..20usize {
            w.add(&key(i), ValueRef::inline(1024), Some(&payload), i as u64)
                .unwrap();
        }
        w.finish().unwrap();
    }
    let r = SstReader::open(&io, &d.dir().join("00000004.sst")).unwrap();
    assert!(r.block_count() >= 4, "20KB 数据应切出 ≥4 块");
    for i in 0..20usize {
        let v = r.get(&key(i)).unwrap().unwrap();
        assert_eq!(v.inline.as_deref(), Some(&payload[..]), "第 {i} 条内容不符");
    }
}

#[test]
fn empty_sst_is_valid() {
    let d = TempDir::new("empty");
    let io = SyncIo::new();
    let info = SstWriter::create(&io, d.dir(), 5, SstWriteOptions::default())
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(info.entry_count, 0);
    let r = SstReader::open(&io, &d.dir().join("00000005.sst")).unwrap();
    assert_eq!(r.block_count(), 0);
    assert!(r.get(b"anything").unwrap().is_none());
}

#[test]
fn corrupt_data_block_is_detected_by_crc() {
    let d = TempDir::new("corrupt");
    let io = SyncIo::new();
    {
        let mut w = SstWriter::create(&io, d.dir(), 6, SstWriteOptions::default()).unwrap();
        for i in 0..50usize {
            w.add(&key(i), ValueRef::inline(4), Some(b"data"), i as u64)
                .unwrap();
        }
        w.finish().unwrap();
    }
    let path = d.dir().join("00000006.sst");
    // 第一个 data block 从 offset 4096 开始（header 占 1 个 4KB 块）。
    // 注意：**不能**随便翻转文件中段字节 —— block 之间的 4KB 补齐区不在任何 CRC
    // 覆盖域内，翻那里不会、也不应该报错。这里精确翻转 block 0 的 payload。
    let mut raw = std::fs::read(&path).unwrap();
    raw[4096 + 20] ^= 0xFF;
    std::fs::write(&path, &raw).unwrap();

    let r = SstReader::open(&io, &path).expect("footer/index 未损坏，应能打开");
    let err = r.get(&key(0)).expect_err("block 内 CRC 必须检出损坏");
    assert!(
        matches!(err, ebony::lsm::sst::SstError::Decode(_)),
        "应为格式错误，实际 {err:?}"
    );
}

#[test]
fn truncated_file_is_rejected() {
    let d = TempDir::new("trunc");
    let io = SyncIo::new();
    {
        let mut w = SstWriter::create(&io, d.dir(), 7, SstWriteOptions::default()).unwrap();
        w.add(&key(0), ValueRef::inline(4), Some(b"data"), 1)
            .unwrap();
        w.finish().unwrap();
    }
    let path = d.dir().join("00000007.sst");
    let raw = std::fs::read(&path).unwrap();
    std::fs::write(&path, &raw[..raw.len() - 10]).unwrap();
    assert!(SstReader::open(&io, &path).is_err(), "截断文件必须打开失败");
}
