//! 03 篇 §11：**memtable 分配失败 ⇒ 库转只读，而不是崩溃**。
//!
//! 真实 OOM 无法在测试里稳定复现，用 `Options::arena_limit_bytes`（故障演练开关）
//! 显式设一个很小的上限来触发分配失败。
//!
//! 契约（按重要性排序）：
//! 1. **不崩溃**：返回 `Error::ReadOnly`，进程继续活着；
//! 2. **读仍然可用**：已写入的数据照常能读；
//! 3. **写快速失败**：转只读后再写立刻报错，不再反复尝试分配；
//! 4. **不丢数据**：失败前已 ack 的写在重启后必须能恢复（WAL 先于 memtable 落盘）。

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
            std::env::temp_dir().join(format!("ebony-ro-{}-{}-{}", std::process::id(), tag, n));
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

/// `arena_limit` 为 `None` 时不限制（用于重启后恢复）。
fn opts(dir: &Path, arena_limit: Option<usize>) -> Options {
    let mut o = Options::new(dir);
    // 写缓冲设得很大：避免自动 flush 把 memtable 换掉（那样就不会触发分配失败）
    o.write_buffer_bytes = 64 * 1024 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = true; // 让"已 ack"有意义
                          // 规则 5：base_level >= 2 × write_buffer（这里 write_buffer 64MB）
    o.levels.base_level_bytes = 128 * 1024 * 1024;
    o.arena_limit_bytes = arena_limit;
    o
}

#[test]
fn alloc_failure_turns_db_read_only_without_crash() {
    let d = TempDir::new("basic");
    // 上限很小：写不了多少就会分配失败
    let db = DB::open(opts(d.dir(), Some(16 * 1024))).unwrap();

    let mut ok_keys: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut first_err = None;
    for i in 0..10_000u32 {
        let k = format!("k{i:06}").into_bytes();
        let v = vec![(i % 251) as u8; 200];
        match db.put(&k, &v) {
            Ok(()) => ok_keys.push((k, v)),
            Err(e) => {
                first_err = Some(e);
                break;
            }
        }
    }

    // 1) 不崩溃，且错误类型正确
    let err = first_err.expect("小上限下必然触发分配失败");
    let msg = format!("{err}");
    assert!(
        msg.contains("只读") || msg.contains("ReadOnly") || msg.contains("分配失败"),
        "应是只读/分配失败类错误：{msg}"
    );
    assert!(!ok_keys.is_empty(), "失败前应已成功写入一些 key");

    // 2) 读仍然可用
    for (k, v) in &ok_keys {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "转只读后已写入的数据必须仍可读"
        );
    }

    // 3) 写快速失败（错误信息应表明库已只读，而不是又一次分配失败）
    let e2 = db.put(b"after", b"x").expect_err("转只读后写入必须失败");
    assert!(
        format!("{e2}").contains("只读"),
        "转只读后的错误应明确说明只读：{e2}"
    );

    // 4) 重启后（不设上限）数据完整：WAL 先于 memtable 落盘 ⇒ 不丢
    let expect = ok_keys.clone();
    drop(db);
    let db = DB::open(opts(d.dir(), None)).unwrap();
    for (k, v) in &expect {
        assert_eq!(
            db.get(k).unwrap().as_deref(),
            Some(v.as_slice()),
            "重启后 {:?} 必须由 WAL 恢复",
            String::from_utf8_lossy(k)
        );
    }
    // 恢复后可以正常写
    db.put(b"new", b"1").unwrap();
    assert_eq!(db.get(b"new").unwrap().as_deref(), Some(b"1".as_slice()));
}

#[test]
fn alloc_failure_during_replay_fails_open_rather_than_partial_state() {
    let d = TempDir::new("replay");
    // 先正常写入一批
    {
        let db = DB::open(opts(d.dir(), None)).unwrap();
        for i in 0..200u32 {
            db.put(format!("k{i:04}").as_bytes(), &[7u8; 200]).unwrap();
        }
        db.close().unwrap();
    }
    // 重开时把上限设成极小：重放中途必然分配失败
    let r = DB::open(opts(d.dir(), Some(4096)));
    match r {
        Ok(db) => {
            // 若上限恰好够用，也不能出错——数据必须完整
            for i in 0..200u32 {
                assert!(
                    db.get(format!("k{i:04}").as_bytes()).unwrap().is_some(),
                    "重放成功时数据必须完整"
                );
            }
        }
        Err(e) => {
            // 正确行为：明确报错，而不是"重放出半个状态"
            let msg = format!("{e}");
            assert!(
                msg.contains("只读") || msg.contains("分配失败"),
                "重放期分配失败应报只读/分配失败：{msg}"
            );
        }
    }
}

#[test]
fn normal_config_is_not_affected() {
    // 回归：不设上限时行为完全不变
    let d = TempDir::new("normal");
    let db = DB::open(opts(d.dir(), None)).unwrap();
    for i in 0..1000u32 {
        db.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
    }
    for i in 0..1000u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice())
        );
    }
}
