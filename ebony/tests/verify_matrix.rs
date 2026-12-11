//! 10 篇 §11：`ebony-inspect verify` 必须在**每一类**人为损坏上都报出来，
//! 且在健康库上**零误报**。
//!
//! 为什么值得单列一个矩阵：`verify` 是运维唯一的"离线体检"入口。它漏报一类损坏，
//! 就等于那类损坏永远无人发现；它误报，就会让人不敢信它。两类错误代价都很高。
//!
//! 覆盖的 9 类（设计只要求 8 类，多覆盖了 manifest 尾部撕裂与 vLog 长度不一致）：
//!
//! | # | 损坏 | 期望 |
//! |---|---|---|
//! | 1 | manifest 尾部撕裂（可截断修复） | FAIL「manifest 尾部」 |
//! | 2 | manifest 中间空洞 | FAIL「manifest 可解析」 |
//! | 3 | `CURRENT` 缺失（可扫描恢复） | **PASS**（零误报） |
//! | 4 | `CURRENT` 指向缺失的代 | FAIL「manifest 可解析」 |
//! | 5 | manifest 引用的 SST 缺失 | FAIL「SST 文件齐全」 |
//! | 6 | SST data block CRC 损坏 | FAIL「SST block 可读」/「SST 可打开」 |
//! | 7 | SST bloom 块被清零 | FAIL「SST bloom 完整」 |
//! | 8 | vLog 段文件缺失 | FAIL「vLog 段齐全」 |
//! | 9 | vLog `committed_len` > 文件大小 | FAIL「vLog 长度自洽」 |

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ebony-vmatrix-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    fn files_with_suffix(&self, suffix: &str) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(suffix))
            .collect();
        v.sort();
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_verify(dir: &Path) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ebony-inspect"))
        .args(["verify", dir.to_str().unwrap()])
        .output()
        .expect("启动 ebony-inspect 失败");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// 健康库（小值内联，2 个 L0 文件 + 未 flush 的 WAL）。
fn seed(dir: &Path) {
    use ebony::{Options, DB};
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 1024 * 1024;
    o.levels.l0_soft_files = 4;
    o.compaction_enabled = false;
    let db = DB::open(o).unwrap();
    for i in 0..40u32 {
        db.put(format!("k{i:03}").as_bytes(), b"value").unwrap();
    }
    db.flush().unwrap();
    for i in 40..80u32 {
        db.put(format!("k{i:03}").as_bytes(), b"value2").unwrap();
    }
    db.flush().unwrap();
    for i in 80..90u32 {
        db.put(format!("k{i:03}").as_bytes(), b"wal-only").unwrap();
    }
}

/// 带 vLog 的库（大 value 走 vLog，便于构造段缺失/长度不一致）。
fn seed_vlog(dir: &Path) {
    use ebony::{Options, WriteBatch, DB};
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 4;
    o.compaction_enabled = false;
    o.inline_max_bytes = 8;
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 256 * 1024;
    o.io_rate_limit_bytes_per_sec = 0;
    let db = DB::open(o).unwrap();
    let mut b = WriteBatch::new();
    for i in 0..800u32 {
        b.put(format!("v{i:04}").as_bytes(), &vec![(i % 251) as u8; 512]);
    }
    db.write_batch(&b).unwrap();
    db.flush().unwrap();
}

/// 找到一个 SST 文件路径。
fn one_sst(dir: &Path) -> PathBuf {
    let name = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.ends_with(".sst"))
        .expect("应有 SST");
    dir.join(name)
}

fn manifest_path(dir: &Path) -> PathBuf {
    let name = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.starts_with("MANIFEST-"))
        .expect("应有 MANIFEST");
    dir.join(name)
}

// ---------------------------------------------------------------------------
// 零误报基线
// ---------------------------------------------------------------------------

#[test]
fn zero_false_positives_on_healthy_db() {
    let d = TempDir::new("healthy");
    seed(d.dir());
    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 0, "健康库必须返回 0：\n{out}");
    assert!(out.contains("0 项失败"), "健康库不得有任何 FAIL：\n{out}");
    assert!(!out.contains("[FAIL]"), "健康库不得出现 FAIL 行：\n{out}");
}

// ---------------------------------------------------------------------------
// 1) manifest 尾部撕裂
// ---------------------------------------------------------------------------

#[test]
fn class1_torn_manifest_tail_is_reported() {
    let d = TempDir::new("mtorn");
    seed(d.dir());
    let p = manifest_path(d.dir());
    let data = std::fs::read(&p).unwrap();
    std::fs::write(&p, &data[..data.len() - 3]).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "尾部撕裂应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] manifest 尾部"), "{out}");
}

// ---------------------------------------------------------------------------
// 2) manifest 中间空洞
// ---------------------------------------------------------------------------

#[test]
fn class2_middle_hole_in_manifest_is_reported() {
    let d = TempDir::new("mhole");
    seed(d.dir());
    let p = manifest_path(d.dir());
    let mut data = std::fs::read(&p).unwrap();
    // 翻掉**中间**某个字节：后面仍有有效记录 ⇒ 属于中间空洞而非尾部撕裂
    let mid = 8 + (data.len() - 8) / 2;
    data[mid] ^= 0xFF;
    std::fs::write(&p, &data).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "中间空洞应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] manifest 可解析"), "{out}");
}

// ---------------------------------------------------------------------------
// 3) CURRENT 缺失（可恢复，不得误报）
// ---------------------------------------------------------------------------

#[test]
fn class3_missing_current_is_recovered_not_reported() {
    let d = TempDir::new("nocurt");
    seed(d.dir());
    std::fs::remove_file(d.dir().join("CURRENT")).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 0, "CURRENT 缺失可由目录扫描恢复，不应报失败：\n{out}");
    assert!(out.contains("[PASS] manifest 可解析"), "{out}");
}

// ---------------------------------------------------------------------------
// 4) CURRENT 指向缺失的代
// ---------------------------------------------------------------------------

#[test]
fn class4_dangling_current_is_reported() {
    let d = TempDir::new("dangcur");
    seed(d.dir());
    std::fs::write(d.dir().join("CURRENT"), b"0000009999\n").unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "CURRENT 指向缺失文件应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] manifest 可解析"), "{out}");
}

// ---------------------------------------------------------------------------
// 5) SST 缺失
// ---------------------------------------------------------------------------

#[test]
fn class5_missing_sst_is_reported() {
    let d = TempDir::new("nosst");
    seed(d.dir());
    std::fs::remove_file(one_sst(d.dir())).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "SST 缺失应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] SST 文件齐全"), "{out}");
}

// ---------------------------------------------------------------------------
// 6) SST data block CRC 损坏
// ---------------------------------------------------------------------------

#[test]
fn class6_corrupted_data_block_is_reported() {
    let d = TempDir::new("blkbad");
    seed(d.dir());
    let p = one_sst(d.dir());
    let mut raw = std::fs::read(&p).unwrap();
    assert!(raw.len() > 4096 + 20, "SST 应至少有 1 个 block");
    raw[4096 + 20] ^= 0xFF; // 4KB header 之后的第一个 data block 内
    std::fs::write(&p, &raw).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "block CRC 损坏应报 FAIL：\n{out}");
    assert!(
        out.contains("[FAIL] SST block 可读") || out.contains("[FAIL] SST 可打开"),
        "{out}"
    );
}

// ---------------------------------------------------------------------------
// 7) bloom 块被清零（DD-057 的新增检查）
// ---------------------------------------------------------------------------

#[test]
fn class7_corrupted_bloom_is_reported() {
    let d = TempDir::new("blombad");
    seed(d.dir());
    let p = one_sst(d.dir());
    let mut raw = std::fs::read(&p).unwrap();
    let footer = &raw[raw.len() - 64..];
    // footer 里 bloom handle：offset u48@20，len u32@26
    let mut off_bytes = [0u8; 8];
    off_bytes[..6].copy_from_slice(&footer[20..26]);
    let bloom_off = u64::from_le_bytes(off_bytes) as usize;
    let bloom_len = u32::from_le_bytes([footer[26], footer[27], footer[28], footer[29]]) as usize;
    assert!(bloom_len > 14, "bloom 块应含 payload");
    // 把 payload 清零（保留 14B trailer 之外的部分被破坏 ⇒ CRC 必然不符）
    for b in &mut raw[bloom_off..bloom_off + bloom_len - 14] {
        *b = 0;
    }
    std::fs::write(&p, &raw).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "bloom 损坏应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] SST bloom 完整"), "{out}");
}

// ---------------------------------------------------------------------------
// 8) vLog 段缺失
// ---------------------------------------------------------------------------

#[test]
fn class8_missing_vlog_segment_is_reported() {
    let d = TempDir::new("noseg");
    seed_vlog(d.dir());
    let segs = d.files_with_suffix(".vlog");
    assert!(!segs.is_empty(), "应产生 vLog 段");
    std::fs::remove_file(d.dir().join(&segs[0])).unwrap();

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "vLog 段缺失应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] vLog 段齐全"), "{out}");
}

// ---------------------------------------------------------------------------
// 9) vLog committed_len 大于文件大小
// ---------------------------------------------------------------------------

#[test]
fn class9_vlog_len_inconsistent_is_reported() {
    let d = TempDir::new("seglen");
    seed_vlog(d.dir());
    let segs = d.files_with_suffix(".vlog");
    assert!(!segs.is_empty(), "应产生 vLog 段");
    let p = d.dir().join(&segs[0]);
    // 把段文件截短到 manifest 记录的 committed_len 之下
    let len = std::fs::metadata(&p).unwrap().len();
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.set_len(len / 2).unwrap();
    drop(f);

    let (code, out) = run_verify(d.dir());
    assert_eq!(code, 1, "committed_len 超过文件大小应报 FAIL：\n{out}");
    assert!(out.contains("[FAIL] vLog 长度自洽"), "{out}");
}
