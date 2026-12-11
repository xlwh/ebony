//! WAL 上限与写缓冲的**不变量**回归测试（DD-085）。
//!
//! # 缺陷
//!
//! 默认 `write_buffer_bytes` = 256MB，而 WAL 单文件上限是硬编码的 128MB。
//! memtable 要 256MB 才触发 flush，但 WAL 在 128MB 就拒绝追加 ⇒
//! **memtable 永远填不满、WAL 先爆**。默认配置下任何累计写入超过 128MB 的
//! 负载都会失败。
//!
//! # 不变量
//!
//! 一个 WAL 文件只需要容纳**尚未 flush 的数据**，而 memtable 在
//! `write_buffer_bytes` 处就会 flush ⇒ 必须满足
//! **WAL 上限 ≥ 2 × write_buffer_bytes**（外加一道追加前的防御性 flush）。
//!
//! 这些用例在修复前**必须失败**，否则说明没测到真问题。

use ebony::{Options, DB};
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
            std::env::temp_dir().join(format!("ebony-wallim-{}-{}-{}", std::process::id(), tag, n));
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

const VAL: usize = 4096;
/// 写入总量约 200MB，**超过旧的 128MB 硬上限**。
const N: u32 = 50_000;

fn write_all(db: &DB) {
    let val = vec![b'v'; VAL];
    let mut ops: Vec<ebony::WriteOp> = Vec::with_capacity(256);
    for i in 0..N {
        ops.push((format!("k{i:08}").into_bytes(), Some(val.clone())));
        if ops.len() == 256 {
            db.write(&ops).expect("批量写必须成功（WAL 不应撞上限）");
            ops.clear();
        }
    }
    if !ops.is_empty() {
        db.write(&ops).expect("尾部批量写必须成功");
    }
}

/// 抽样校验：全部 key 都在，且值正确。
fn verify_sample(db: &DB) {
    let want = vec![b'v'; VAL];
    // 首尾 + 均匀抽样（全量读 200MB 会让用例变慢，抽样足够发现"数据丢失"）。
    let probes: Vec<u32> = (0..N).step_by((N / 100).max(1) as usize).collect();
    for i in probes {
        let k = format!("k{i:08}");
        let got = db.get(k.as_bytes()).expect("get 不应报错");
        assert_eq!(
            got.as_deref(),
            Some(want.as_slice()),
            "key {k} 丢失或值损坏（flush/WAL 轮转丢了数据）"
        );
    }
    // 最后一个 key 必须存在。
    let last = format!("k{:08}", N - 1);
    assert!(
        db.get(last.as_bytes()).unwrap().is_some(),
        "最后一个 key 丢失"
    );
}

/// **核心回归**：默认 Options 下写入 200MB 必须成功。
#[test]
fn default_options_survive_writes_beyond_wal_file_bytes() {
    let tmp = TempDir::new("default");
    let mut o = Options::new(tmp.dir());
    o.sync_writes = false; // 本用例测容量不变量，不测持久性
    let db = DB::open(o).expect("打开失败");

    write_all(&db);
    verify_sample(&db);
    db.close().expect("关闭失败");
}

/// 显式把写缓冲设成旧默认值 256MB 也必须成功 —— 验证"追加前的防御性 flush"
/// 而不是只靠调默认值蒙过去。
#[test]
fn explicit_large_write_buffer_still_works() {
    let tmp = TempDir::new("largebuf");
    let mut o = Options::new(tmp.dir());
    o.sync_writes = false;
    o.write_buffer_bytes = 256 * 1024 * 1024; // 旧默认值：远大于 WAL 上限
    let db = DB::open(o).expect("打开失败");

    write_all(&db);
    verify_sample(&db);
    db.close().expect("关闭失败");
}

/// 单批超过 WAL 上限时必须**明确拒绝**，而不是让调用方以为"总量超了"。
#[test]
fn single_batch_larger_than_wal_limit_is_rejected() {
    let tmp = TempDir::new("onebatch");
    let mut o = Options::new(tmp.dir());
    o.sync_writes = false;
    let db = DB::open(o).expect("打开失败");

    // 一批 200MB，超过 WAL 上限（自动推导为 512MB 时也可能不超；
    // 因此显式把 WAL 上限压到最小，构造"单批必然过大"的场景）。
    drop(db);
    let mut o2 = Options::new(tmp.dir());
    o2.sync_writes = false;
    o2.wal_file_bytes = 128 * 1024 * 1024; // 显式 128MB 上限
    let db2 = DB::open(o2).expect("打开失败");

    let val = vec![b'v'; 1024 * 1024]; // 1MB
    let mut ops: Vec<ebony::WriteOp> = Vec::with_capacity(200);
    for i in 0..200u32 {
        ops.push((format!("big{i:06}").into_bytes(), Some(val.clone())));
    }
    let err = db2
        .write(&ops)
        .expect_err("单批 200MB 超过 128MB 上限，必须报错");
    let msg = err.to_string();
    assert!(
        msg.contains("单批") || msg.contains("WAL"),
        "错误消息应指明 WAL/单批过大，实得：{msg}"
    );
}
