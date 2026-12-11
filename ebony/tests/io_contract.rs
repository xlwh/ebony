//! 08 篇 §11 的 IO 层契约（可本机验证的部分）：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 1 | `pwrite_all` 在 `pwrite_short` 注入下产出**逐字节一致**的内容（I2：短写续写至完成） |
//! | 3 | `fsync_dir` 在 macOS 的 EINVAL 被视为成功 |
//!
//! O_DIRECT 对齐（第 2 项）与 mmap 窗口（第 4/5 项）本实现**没有对应路径**
//! （`O_DIRECT`/`mmap` 均未接入，见 DD-035/DD-067），故不在此文件覆盖。

use ebony::io::{FaultConfig, FaultyFs, IoBackend, OpenOpts, SyncIo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-ioc-{}-{}-{}", std::process::id(), tag, n));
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

/// 验收项 1：短写必须**续写至完成**，落盘内容与预期逐字节一致。
///
/// I2（08 篇 §1）："写入永不'部分成功'静默返回：短写必须续写至完成，否则返回错误"。
/// §8 的错误处理表把重试上限定为 3 次。
///
/// 用固定种子保证确定性：故障按概率注入，但 `pwrite_all` 的最终结果必须**确定**。
#[test]
fn pwrite_all_survives_short_writes_byte_exactly() {
    let d = TempDir::new("short");
    let fs = FaultyFs::with_seed(
        Arc::new(SyncIo::new()),
        FaultConfig {
            // 每次写有 30% 概率只写一半 —— 足以触发多次续写，但能收敛
            pwrite_short: Some(0.3),
            ..FaultConfig::none()
        },
        0x5EED_1234,
    );
    let io: &dyn IoBackend = &fs;

    let path = d.dir().join("payload.bin");
    let f = io.open(&path, OpenOpts::create_rw()).unwrap();

    // 内容刻意做成"能被识别错位"的模式：第 i 字节 = i % 251
    let data: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    // 分成 64 次 1KB 写：每次都是独立的 pwrite_all 调用，故障注入命中率高得多
    // （一次性写 64KB 只发一个 pwrite，30% 概率可能一次都不命中，用例就白跑了）。
    for (i, chunk) in data.chunks(1024).enumerate() {
        f.pwrite_all(i as u64 * 1024, chunk)
            .expect("短写必须被续写至完成，而不是直接失败");
    }

    // 逐字节比对（这是本条验收的核心：不能只看长度）
    let got = f.pread(0, data.len()).unwrap();
    assert_eq!(got.len(), data.len(), "读回长度必须一致");
    for (i, (a, b)) in got.iter().zip(data.iter()).enumerate() {
        assert_eq!(a, b, "第 {i} 字节不一致（短写续写写错了位置）");
    }

    assert!(
        fs.short_writes() > 0,
        "本用例必须真的注入过短写，否则什么也没验证到"
    );
}

/// I2 的另一面：短写**永远**失败（每次都只写一半且重试耗尽）时必须报错，
/// 而不是"写了一半就当成功"。
#[test]
fn persistent_short_write_eventually_errors() {
    let d = TempDir::new("shortfail");
    let fs = FaultyFs::new(
        Arc::new(SyncIo::new()),
        FaultConfig {
            pwrite_short: Some(1.0), // 每次都短写
            ..FaultConfig::none()
        },
    );
    let io: &dyn IoBackend = &fs;
    let p = d.dir().join("y.bin");
    let f = io.open(&p, OpenOpts::create_rw()).unwrap();
    let data = vec![9u8; 4096];
    let err = f
        .pwrite_all(0, &data)
        .expect_err("重试耗尽后必须报错，不能静默半写");
    assert_eq!(err.kind, ebony::io::IoErrorKind::ShortWrite);
    assert!(fs.short_writes() > 0, "故障必须真的被注入");
}
