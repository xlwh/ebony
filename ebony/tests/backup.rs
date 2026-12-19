//! 备份 / 恢复（M2 / DD-106）。
//!
//! 关键契约：
//! 1. 目录式备份产物是**可直接打开**的库，恢复后逐键一致；
//! 2. vLog 段必须物理拷贝：源库 GC 复用 `seg_id` 后，旧备份仍可恢复；
//! 3. 流式容器自描述，可脱离引擎独立解析（magic / version / file_count）；
//! 4. 恢复先校验 crc 再落盘：截断流 / 被改动的备份都失败，**且目标目录不出现**
//!    （只留 `.partial`），`open` 报"库不存在"。

use ebony::{Error, Options, WriteBatch, DB};
use std::path::Path;

mod common;
use common::TempDir;

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 大/小值都走 vLog：备份必须覆盖"段文件"这条路径。
    o.vlog_enabled = true;
    o.inline_max_bytes = 32;
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o
}

fn value_of(i: usize) -> Vec<u8> {
    // 100B / 4KB 交替，覆盖"块内存得下"与"跨块"两种 vLog 记录。
    let size = if i % 2 == 0 { 100 } else { 4096 };
    vec![(i % 251) as u8; size]
}

fn key_of(i: usize) -> Vec<u8> {
    format!("key-{i:06}").into_bytes()
}

fn fill(db: &DB, n: usize) {
    for chunk_start in (0..n).step_by(500) {
        let mut b = WriteBatch::new();
        for i in chunk_start..(chunk_start + 500).min(n) {
            b.put(&key_of(i), &value_of(i));
        }
        db.write_batch(&b).unwrap();
    }
}

fn verify_all(db: &DB, n: usize) {
    for i in 0..n {
        let got = db
            .get(&key_of(i))
            .unwrap()
            .unwrap_or_else(|| panic!("恢复后缺少 key-{i}"));
        assert_eq!(got, value_of(i), "key-{i} 的值不一致");
    }
}

#[test]
fn dir_backup_and_restore_roundtrip() {
    let src_td = TempDir::new("dir-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("dir-backups");
    let backups = backups_td.path().to_path_buf();
    let restored_td = TempDir::new("dir-restored");
    let restored = restored_td.path().to_path_buf();
    let n = 20_000;

    {
        let db = DB::open(opts(&src)).unwrap();
        fill(&db, n);
        let rep = db.backup_to(&backups).unwrap();
        assert!(rep.files >= 3, "至少 CURRENT + MANIFEST + SST：{rep:?}");
        assert!(rep.bytes_copied > 0, "vLog 段必须物理拷贝：{rep:?}");
        assert_eq!(rep.seqno, db.stats().seqno, "备份点 seqno 应等于库 seqno");
    }

    // 备份目录本身就是一个可打开的库。
    let backup_db = {
        let name = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| n.starts_with("ebony-"))
            .expect("备份目录不存在");
        backups.join(name)
    };
    {
        // 备份目录是**某一时刻的快照**：`BACKUP-MANIFEST` 记录的文件长度与 crc
        // 只对那一刻成立。以可写方式打开它会触发 compaction（DD-127 的 worker），
        // MANIFEST 随之增长，后面的 `restore_from_dir` 自然判定"备份已损坏"。
        // 所以这里用只读方式验证"备份产物可直接打开"。
        let mut o = Options::new(&backup_db);
        o.read_only = true;
        let db = DB::open(o).unwrap();
        verify_all(&db, n);
        assert_eq!(db.get(b"key-000000").unwrap(), Some(value_of(0)));
    }

    // 目录式恢复到新位置。
    let rep = DB::restore_from_dir(&backup_db, &restored).unwrap();
    assert!(rep.files > 0, "{rep:?}");
    let db = DB::open(Options::new(&restored)).unwrap();
    verify_all(&db, n);
    db.close().unwrap();
}

#[test]
fn vlog_segment_reuse_does_not_corrupt_old_backup() {
    let src_td = TempDir::new("gc-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("gc-backups");
    let backups = backups_td.path().to_path_buf();
    let restored_td = TempDir::new("gc-restored");
    let restored = restored_td.path().to_path_buf();
    let n = 2_000;

    let db = DB::open(opts(&src)).unwrap();
    fill(&db, n);
    let rep = db.backup_to(&backups).unwrap();
    let backup_dir = backups.join(format!("ebony-{}", rep.seqno));

    // 源库继续写 + GC：`seg_id` 会被复用、段 inode 被原地改写。
    for i in n..(n + 500) {
        db.put(&key_of(i), &value_of(i)).unwrap();
    }
    for _ in 0..8 {
        let _ = db.gc_once().unwrap();
    }
    // 源库自身仍然正确（否则本用例没测到 GC 之后的状态）。
    verify_all(&db, n);
    db.close().unwrap();

    // 旧备份必须逐键一致：这是"vLog 物理拷贝"的牙齿。
    let rep = DB::restore_from_dir(&backup_dir, &restored).unwrap();
    assert!(rep.bytes > 0);
    let db = DB::open(Options::new(&restored)).unwrap();
    verify_all(&db, n);
    assert!(
        db.get(&key_of(n + 1)).unwrap().is_none(),
        "备份点之后的写不能出现在备份里"
    );
}

#[test]
fn stream_container_is_self_describing_and_roundtrips() {
    let src_td = TempDir::new("stream-src");
    let src = src_td.path().to_path_buf();
    let restored_td = TempDir::new("stream-restored");
    let restored = restored_td.path().to_path_buf();
    let n = 1_000;

    let mut container = Vec::new();
    {
        let db = DB::open(opts(&src)).unwrap();
        fill(&db, n);
        let rep = db.backup_to_writer(&mut container).unwrap();
        assert_eq!(rep.seqno, db.stats().seqno);
    }

    // 独立解析：不依赖引擎。（magic/version/flags/seqno/file_count）
    assert_eq!(&container[0..4], b"EBAK");
    assert_eq!(u16::from_le_bytes(container[4..6].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(container[6..8].try_into().unwrap()), 0);
    let file_count = u32::from_le_bytes(container[16..20].try_into().unwrap());
    assert!(file_count >= 3, "file_count={file_count}");

    let mut r = std::io::Cursor::new(container);
    let rep = DB::restore_from_reader(&mut r, &restored).unwrap();
    assert!(rep.files >= 3 && rep.bytes > 0, "{rep:?}");

    let db = DB::open(Options::new(&restored)).unwrap();
    verify_all(&db, n);
    db.close().unwrap();
}

#[test]
fn restored_stream_backup_opens_read_only() {
    // 回归：备份流原先不带 `<log_number>.wal`，恢复出的目录一旦用**只读**打开
    // 就会报 `io open not_found path=...wal`（manifest 引用了该段）。
    // 备份点等于"已 flush"状态，段内记录全部 ≤ seqno，replay 会跳过；
    // 带上它是为了让恢复目录"打开即完整"。
    let src_td = TempDir::new("stream-ro-src");
    let src = src_td.path().to_path_buf();
    let restored_td = TempDir::new("stream-ro-restored");
    let restored = restored_td.path().to_path_buf();
    let n = 500;

    let mut container = Vec::new();
    {
        let db = DB::open(opts(&src)).unwrap();
        fill(&db, n);
        db.backup_to_writer(&mut container).unwrap();
    }
    let mut r = std::io::Cursor::new(container);
    DB::restore_from_reader(&mut r, &restored).unwrap();

    let mut o = Options::new(&restored);
    o.read_only = true;
    let db = DB::open(o).unwrap();
    assert_eq!(db.get(&key_of(0)).unwrap(), Some(value_of(0)));
    db.close().unwrap();
}

#[test]
fn truncated_stream_leaves_only_partial_and_db_does_not_exist() {
    let src_td = TempDir::new("trunc-src");
    let src = src_td.path().to_path_buf();
    let root_td = TempDir::new("trunc-root");
    let root = root_td.path().to_path_buf();
    let dst = root.join("restored");

    let mut container = Vec::new();
    {
        let db = DB::open(opts(&src)).unwrap();
        fill(&db, 500);
        db.backup_to_writer(&mut container).unwrap();
    }
    container.truncate(container.len() / 2);

    let mut r = std::io::Cursor::new(container);
    let err = DB::restore_from_reader(&mut r, &dst).unwrap_err();
    assert!(
        matches!(err, Error::Corrupt(_)),
        "截断的备份必须报 Corrupt，实际 {err:?}"
    );
    assert!(!dst.exists(), "恢复失败时目标目录不能出现");
    assert!(
        root.join(".restored.partial").exists(),
        "失败应留下 .partial，便于排查"
    );

    // open 必须报"库不存在"，不能把半成品当可用库。
    let mut o = Options::new(&dst);
    o.create_if_missing = false;
    let err = DB::open(o).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "实际 {err:?}");
}

#[test]
fn corrupted_dir_backup_is_rejected_before_landing() {
    let src_td = TempDir::new("corrupt-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("corrupt-backups");
    let backups = backups_td.path().to_path_buf();
    let root_td = TempDir::new("corrupt-root");
    let root = root_td.path().to_path_buf();
    let dst = root.join("restored");

    let backup_dir = {
        let db = DB::open(opts(&src)).unwrap();
        fill(&db, 200);
        let rep = db.backup_to(&backups).unwrap();
        backups.join(format!("ebony-{}", rep.seqno))
    };

    // 翻转一个 SST 的字节：清单里的 crc 立刻对不上。
    let sst = std::fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "sst").unwrap_or(false))
        .expect("备份里应有 SST");
    let mut bytes = std::fs::read(&sst).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&sst, &bytes).unwrap();

    let err = DB::restore_from_dir(&backup_dir, &dst).unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "实际 {err:?}");
    assert!(!dst.exists());
    // 目录式恢复在落盘**之前**就完成校验，因此连 `.partial` 都不会出现。
    assert!(!root.join(".restored.partial").exists());
}

#[test]
fn restore_refuses_non_empty_target() {
    let src_td = TempDir::new("occupied-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("occupied-backups");
    let backups = backups_td.path().to_path_buf();
    let dst_td = TempDir::new("occupied-dst");
    let dst = dst_td.path().to_path_buf();
    std::fs::write(dst.join("keep.txt"), b"x").unwrap();

    let backup_dir = {
        let db = DB::open(opts(&src)).unwrap();
        db.put(b"k", b"v").unwrap();
        let rep = db.backup_to(&backups).unwrap();
        backups.join(format!("ebony-{}", rep.seqno))
    };

    let err = DB::restore_from_dir(&backup_dir, &dst).unwrap_err();
    assert!(matches!(err, Error::InvalidOptions(_)), "实际 {err:?}");
    assert!(dst.join("keep.txt").exists(), "非空目标不能被清空");
}

#[test]
fn backup_on_read_only_db_is_rejected() {
    let src_td = TempDir::new("ro-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("ro-backups");
    let backups = backups_td.path().to_path_buf();
    {
        let db = DB::open(opts(&src)).unwrap();
        db.put(b"k", b"v").unwrap();
    }
    let mut o = Options::new(&src);
    o.read_only = true;
    let db = DB::open(o).unwrap();
    let err = db.backup_to(&backups).unwrap_err();
    assert!(matches!(err, Error::ReadOnly(_)), "实际 {err:?}");
}

/// P3 验证清单：开启 vLog 逐条压缩后，备份 → 只读打开备份 → 恢复到新目录，
/// 三步都要能读到原值（压缩条目跟着段文件一起被物理拷贝）。
#[test]
fn dir_backup_and_restore_roundtrip_with_compressed_vlog() {
    let src_td = TempDir::new("comp-src");
    let src = src_td.path().to_path_buf();
    let backups_td = TempDir::new("comp-backups");
    let backups = backups_td.path().to_path_buf();
    let restored_td = TempDir::new("comp-restored");
    let restored = restored_td.path().to_path_buf();
    let n = 4_000;

    {
        let mut o = opts(&src);
        o.vlog_compression = 1;
        o.vlog_compression_min_len = 64;
        let db = DB::open(o).unwrap();
        fill(&db, n);
        let st = db.stats();
        assert!(st.vlog_compressed_bytes > 0, "应产生压缩条目");
        assert!(
            st.vlog_uncompressed_bytes > st.vlog_compressed_bytes,
            "重复字节应压小：{} → {}",
            st.vlog_uncompressed_bytes,
            st.vlog_compressed_bytes
        );
        db.backup_to(&backups).unwrap();
    }

    let backup_db = {
        let name = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| n.starts_with("ebony-"))
            .expect("备份目录不存在");
        backups.join(name)
    };
    {
        let mut o = Options::new(&backup_db);
        o.read_only = true;
        let db = DB::open(o).unwrap();
        verify_all(&db, n);
    }

    DB::restore_from_dir(&backup_db, &restored).unwrap();
    let db = DB::open(Options::new(&restored)).unwrap();
    verify_all(&db, n);
    db.close().unwrap();
}
