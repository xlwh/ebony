//! 02 篇 §11 的持久性验收：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 1 | 任意时刻崩溃：**已 ack 集合 ⊆ 已过 WAL fsync（且 vLog 已 fsync）集合** |
//! | 4 | vLog fsync 失败后：在途写返回 Err、DB 转只读、重启可正常打开 |
//! | 8 | `SyncMode::Always`（`sync_writes=true`）下"崩溃于 fsync 前"，已 ack 数据零丢失 |
//!
//! 第 1 条是**整个引擎的持久性承诺**（DD-008）：`put` 返回 `Ok` 就意味着数据
//! 已经落在稳定介质上。它一旦破，上层所有"先写日志再回复客户端"的设计都不成立。
//!
//! 第 3 项（commit 队列满无死锁）与第 8 项的 `SyncMode::Group` 在本实现下不适用：
//! 没有 commit 队列（DD-047 `write_async` 未实现）、没有 Group 提交（DD-039）。

use ebony::io::{CrashPoint, FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, WriteBatch, DB};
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
            std::env::temp_dir().join(format!("ebony-dur-{}-{}-{}", std::process::id(), tag, n));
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

/// 带 vLog 的配置：`sync_writes=true`（= `SyncMode::Always`）。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 128 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 4;
    o.levels.l0_slow_files = 8;
    o.levels.l0_stop_files = 16;
    o.inline_max_bytes = 64; // 大 value 走 vLog，小 value 内联 —— 两条路径都要覆盖
    o.vlog_enabled = true;
    o.vlog_segment_bytes = 1024 * 1024;
    o.sync_writes = true; // SyncMode::Always
    o.io_rate_limit_bytes_per_sec = 0;
    o
}

fn faulty(cfg: FaultConfig) -> Arc<FaultyFs> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), cfg))
}

fn as_backend(fs: &Arc<FaultyFs>) -> Arc<dyn IoBackend> {
    Arc::clone(fs) as Arc<dyn IoBackend>
}

fn clean() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

// ---------------------------------------------------------------------------
// 项 1 + 项 8：已 ack ⊆ 已 fsync
// ---------------------------------------------------------------------------

/// **已 ack 的数据一条都不能丢**：崩溃发生在某次写的"vLog fsync 之前"时，
/// 那次写返回 `Err`（不算 ack），而**之前所有返回 `Ok` 的写必须全部存活**。
///
/// 这条同时覆盖 `SyncMode::Always`（`sync_writes=true`）—— 因为 Always 的定义就是
/// "返回 Ok 之前 WAL 已 fsync"，而 vLog 的 fsync 又严格早于 WAL（DD-008）。
#[test]
fn acked_writes_never_lost_when_crash_before_fsync() {
    let d = TempDir::new("ack");
    let fs = faulty(FaultConfig::none());

    let mut acked: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let failed_key;
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        // 先正常写一批（大小混合：内联 + vLog 两条路径）
        for i in 0..60u32 {
            let k = format!("k{i:03}").into_bytes();
            let v = if i % 2 == 0 {
                vec![(i % 251) as u8; 32] // 内联
            } else {
                vec![(i % 251) as u8; 2048] // vLog
            };
            db.put(&k, &v).unwrap();
            acked.push((k, v));
        }

        // 从这里开始：下一次写的"vLog 数据已写、未 fsync"处崩溃
        fs.arm(FaultConfig {
            crash_at: Some(CrashPoint::BeforeVlogSync),
            ..FaultConfig::none()
        });
        let mut hit = None;
        for i in 60..80u32 {
            let k = format!("k{i:03}").into_bytes();
            let v = vec![7u8; 2048]; // 必须走 vLog，否则不会经过 BeforeVlogSync
            match db.put(&k, &v) {
                Ok(()) => acked.push((k, v)),
                Err(e) => {
                    hit = Some((k, e));
                    break;
                }
            }
        }
        let (k, e) = hit.expect("崩溃必须被注入");
        failed_key = k;
        assert!(
            format!("{e}").contains("crash") || format!("{e}").contains("injected"),
            "应看到注入的崩溃：{e}"
        );
    }
    fs.simulate_crash().unwrap();

    // 重启：所有 ack 过的 key 必须**值正确**地存在
    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for (k, v) in &acked {
        let got = db.get(k).unwrap().unwrap_or_else(|| {
            panic!(
                "{} 已 ack 却丢失（破坏 DD-008）",
                String::from_utf8_lossy(k)
            )
        });
        assert_eq!(
            &got,
            v,
            "{} 的值必须与 ack 时一致",
            String::from_utf8_lossy(k)
        );
    }
    // 那次失败的写不可见（它没有 ack）
    assert_eq!(db.get(&failed_key).unwrap(), None, "未 ack 的写不应可见");
}

/// `sync_writes=false` 时**不做**这个承诺：允许丢尾部未 fsync 的写，
/// 但**已 fsync 过的**（通过显式 `flush` 落盘的）必须还在。
///
/// 这条把"两种模式的差别"钉住，避免有人把 `sync_writes=false` 当 Always 用。
#[test]
fn relaxed_mode_loses_only_unsynced_tail() {
    let d = TempDir::new("relaxed");
    let fs = faulty(FaultConfig::none());
    let mut flushed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    {
        let mut o = opts(d.dir());
        o.sync_writes = false;
        let db = DB::open_with_io(o.clone(), as_backend(&fs)).unwrap();
        for i in 0..40u32 {
            let k = format!("f{i:03}").into_bytes();
            let v = vec![(i % 251) as u8; 2048];
            db.put(&k, &v).unwrap();
            flushed.push((k, v));
        }
        db.flush().unwrap(); // 显式落盘 ⇒ 此后必须持久
                             // 再写一批"只进页缓存"的
        for i in 0..40u32 {
            db.put(format!("u{i:03}").as_bytes(), &vec![9u8; 2048])
                .unwrap();
        }
        // 不 flush，直接掉电
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    for (k, v) in &flushed {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "{} 已经 flush 过，必须存活",
            String::from_utf8_lossy(k)
        );
    }
}

// ---------------------------------------------------------------------------
// 项 4：vLog fsync 失败 → Err + 只读 + 重启可开
// ---------------------------------------------------------------------------

/// vLog `fsync` **真实失败**（不是"假装成功"）时：
/// ① 在途写返回 Err；② DB 转只读（后续写快速失败）；③ 读仍可用；④ 重启能正常打开。
///
/// 为什么必须 fail-stop：vLog fsync 失败意味着"WAL 里的 ref 可能指向未落盘的
/// vLog 位置"（DD-008 要求 vLog 严格先于 WAL 落盘）。继续写只会制造更多悬挂引用。
#[test]
fn vlog_fsync_failure_is_fail_stop() {
    let d = TempDir::new("vlogfsync");
    let fs = faulty(FaultConfig::none());
    let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();

    // 先写几条正常数据（走 vLog）
    let mut good = Vec::new();
    for i in 0..5u32 {
        let k = format!("g{i:03}").into_bytes();
        let v = vec![(i % 251) as u8; 2048];
        db.put(&k, &v).unwrap();
        good.push((k, v));
    }

    // 让之后所有 fsync 真实失败
    fs.arm(FaultConfig {
        fsync_eio: Some(1.0),
        ..FaultConfig::none()
    });

    let err = db
        .put(b"boom", &vec![7u8; 2048])
        .expect_err("vLog fsync 失败必须让写入返回 Err");
    let msg = format!("{err}");
    assert!(
        msg.contains("fsync") || msg.contains("io"),
        "错误信息应指明 fsync/IO 失败：{msg}"
    );

    // ② 转只读：后续写快速失败（不再走 IO）
    let e2 = db
        .put(b"boom2", &vec![7u8; 2048])
        .expect_err("fsync 失败后必须转只读");
    assert!(
        format!("{e2}").contains("只读") || format!("{e2}").contains("ReadOnly"),
        "后续写应被快速拒绝为只读：{e2}"
    );

    // ③ 读仍可用
    for (k, v) in &good {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "只读状态下 {} 必须仍可读",
            String::from_utf8_lossy(k)
        );
    }
    drop(db);

    // ④ 重启：干净后端下必须能正常打开，已写入的数据正确
    let db = DB::open_with_io(opts(d.dir()), clean()).expect("重启必须能正常打开");
    for (k, v) in &good {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "重启后 {} 必须仍可读",
            String::from_utf8_lossy(k)
        );
    }
    // 重启后写入恢复正常
    db.put(b"after_restart", b"ok").unwrap();
    assert_eq!(
        db.get(b"after_restart").unwrap().as_deref(),
        Some(b"ok".as_ref())
    );
}

// ---------------------------------------------------------------------------
// 项 8 的补充：批量提交下的 ack 语义
// ---------------------------------------------------------------------------

/// 一个 `WriteBatch` 是**一个 ack 单位**：要么整批返回 `Ok`（全部持久），
/// 要么返回 `Err`（整批不可见）。不允许"批内一半可见"。
#[test]
fn batch_is_one_ack_unit() {
    let d = TempDir::new("batch");
    let fs = faulty(FaultConfig::none());
    {
        let db = DB::open_with_io(opts(d.dir()), as_backend(&fs)).unwrap();
        // 正常提交一批
        let mut b = WriteBatch::new();
        for i in 0..10u32 {
            b.put(format!("b{i:03}").as_bytes(), &vec![1u8; 2048]);
        }
        db.write_batch(&b).unwrap();

        // 第二批：注入崩溃，整批必须不可见
        fs.arm(FaultConfig {
            crash_at: Some(CrashPoint::BeforeVlogSync),
            ..FaultConfig::none()
        });
        let mut b2 = WriteBatch::new();
        for i in 0..10u32 {
            b2.put(format!("c{i:03}").as_bytes(), &vec![2u8; 2048]);
        }
        assert!(db.write_batch(&b2).is_err(), "崩溃必须被注入");
    }
    fs.simulate_crash().unwrap();

    let db = DB::open_with_io(opts(d.dir()), clean()).unwrap();
    // 第一批全在
    for i in 0..10u32 {
        assert!(
            db.get(format!("b{i:03}").as_bytes()).unwrap().is_some(),
            "b{i:03} 属于已 ack 的批，必须存活"
        );
    }
    // 第二批全不在（不许"一半可见"）
    let mut visible = 0;
    for i in 0..10u32 {
        if db.get(format!("c{i:03}").as_bytes()).unwrap().is_some() {
            visible += 1;
        }
    }
    assert_eq!(
        visible, 0,
        "未 ack 的批必须整批不可见，实际有 {visible} 条可见"
    );
}

// ---------------------------------------------------------------------------
// DD-074：`sync_writes=false` 不得每 put fsync vLog
// ---------------------------------------------------------------------------

/// `sync_writes` 必须真的控制"是否 fsync vLog"。
///
/// 修复前的缺陷：写路径里 `vlog_writer.sync()` 是**无条件**的，只有 WAL 的 sync 受
/// `sync_writes` 控制。于是 `sync_writes=false`（文档语义："返回 Ok 只代表进了页缓存"）
/// 仍然每个带 vLog 的 put 都 fdatasync 一次 —— 实测 4KB×2 万只有 3094 ops/s，
/// 而同数据全内联是 15856 ops/s。
///
/// 本用例用 `FaultyFs::fsync_calls()` 直接数 fsync：不依赖耗时（耗时在 CI 上不稳定）。
#[test]
fn relaxed_mode_does_not_fsync_vlog_per_put() {
    use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};

    fn run(sync: bool) -> (u64, u64) {
        let d = TempDir::new(if sync { "fsync-on" } else { "fsync-off" });
        let mut o = opts(d.dir());
        o.sync_writes = sync;
        o.vlog_enabled = true;
        o.inline_max_bytes = 64; // 4KB 的 value 走 vLog
        o.vlog_segment_bytes = 4 * 1024 * 1024;
        let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
        let db = DB::open_with_io(o, Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();
        let before = fs.fsync_calls();
        let n = 200u32;
        for i in 0..n {
            db.put(format!("k{i:04}").as_bytes(), &vec![7u8; 4096])
                .unwrap();
        }
        (fs.fsync_calls() - before, n as u64)
    }

    let (off, n) = run(false);
    let (on, _) = run(true);

    assert!(
        off <= 2,
        "sync_writes=false 时写 {n} 条不该产生逐条 fsync，实际 fsync {off} 次（DD-074 回归）"
    );
    assert!(
        on >= n,
        "sync_writes=true 时每条都该 fsync（vLog + WAL），实际只有 {on} 次"
    );
}
