//! P4-8：`ebony-inspect` 的命令行行为。
//!
//! 通过 `CARGO_BIN_EXE_ebony-inspect` 直接跑真实二进制（不 mock），
//! 断言的是"退出码 + 关键输出"，因为这才是运维实际看到的东西。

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
            "ebony-inspect-{}-{}-{}",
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ebony-inspect")
}

fn run(args: &[&str]) -> (i32, String) {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("启动 ebony-inspect 失败");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// 造一个健康的库：两个 L0 文件 + 未 flush 的 WAL 数据。
fn seed(dir: &Path) {
    use ebony::{Options, DB};
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 1024 * 1024;
    o.levels.l0_soft_files = 4;
    o.compaction_enabled = false; // 保持多个 L0 文件，便于检查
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
    // 不 close：留 WAL
}

#[test]
fn verify_passes_on_healthy_db() {
    let d = TempDir::new("healthy");
    seed(d.dir());
    let (code, out) = run(&["verify", d.dir().to_str().unwrap()]);
    assert_eq!(code, 0, "健康库应返回 0，输出：\n{out}");
    assert!(out.contains("[PASS] manifest 可解析"), "{out}");
    assert!(out.contains("[PASS] SST 文件齐全"), "{out}");
    assert!(out.contains("[PASS] SST block 可读"), "{out}");
    assert!(out.contains("[PASS] WAL 可解析"), "{out}");
    assert!(out.contains("0 项失败"), "{out}");
}

#[test]
fn verify_fails_when_sst_missing() {
    let d = TempDir::new("missing");
    seed(d.dir());
    // 删掉一个被 manifest 引用的 SST
    let victim = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.ends_with(".sst"))
        .expect("应有 SST");
    std::fs::remove_file(d.dir().join(&victim)).unwrap();

    let (code, out) = run(&["verify", d.dir().to_str().unwrap()]);
    assert_eq!(code, 1, "缺文件应返回 1，输出：\n{out}");
    assert!(out.contains("[FAIL] SST 文件齐全"), "{out}");
}

#[test]
fn verify_fails_on_corrupted_block() {
    let d = TempDir::new("corrupt");
    seed(d.dir());
    // 找到第一个 SST，翻转数据块内的一个字节（4096 之后是 block 0 的内容）
    let victim = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.ends_with(".sst"))
        .expect("应有 SST");
    let path = d.dir().join(&victim);
    let mut raw = std::fs::read(&path).unwrap();
    if raw.len() > 4096 + 20 {
        raw[4096 + 20] ^= 0xFF;
        std::fs::write(&path, &raw).unwrap();
    }

    let (code, out) = run(&["verify", d.dir().to_str().unwrap()]);
    assert_eq!(code, 1, "block 损坏应返回 1，输出：\n{out}");
    assert!(
        out.contains("[FAIL] SST block 可读") || out.contains("[FAIL] SST 可打开"),
        "{out}"
    );
}

#[test]
fn stats_and_manifest_and_segments_print() {
    let d = TempDir::new("info");
    seed(d.dir());
    let dir = d.dir().to_str().unwrap();

    let (code, out) = run(&["stats", dir]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("SST 文件:"), "{out}");
    assert!(out.contains("vLog 段:"), "{out}");

    let (code, out) = run(&["manifest", dir]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("L0:"), "{out}");

    let (code, out) = run(&["segments", dir]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn sst_subcommand_dumps_footer() {
    let d = TempDir::new("sstdump");
    seed(d.dir());
    let name = std::fs::read_dir(d.dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.ends_with(".sst"))
        .expect("应有 SST");
    let id = name.trim_end_matches(".sst").to_string();

    let (code, out) = run(&["sst", d.dir().to_str().unwrap(), &id]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("footer:"), "{out}");
    assert!(out.contains("meta:"), "{out}");
    assert!(out.contains("块数:"), "{out}");
}

#[test]
fn usage_error_returns_2() {
    let (code, out) = run(&[]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("用法"), "{out}");
}
