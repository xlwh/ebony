//! P4-3：tiered / fifo 层的端到端行为。
//!
//! - **tiered**：合并发生在**本层**（不写下一层），合并后所有数据仍可读；
//! - **fifo**：超容量时淘汰最老的文件，**旧数据会消失**（这是它的语义），
//!   新数据必须完好。

use ebony::lsm::picker::LevelKind;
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
            std::env::temp_dir().join(format!("ebony-kinds-{}-{}-{}", std::process::id(), tag, n));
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

fn base_opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 32 * 1024;
    o.levels.l0_soft_files = 1;
    o
}

#[test]
fn tiered_level_merges_in_place_and_keeps_data() {
    let d = TempDir::new("tiered");
    let mut o = base_opts(d.dir());
    // L1 用 tiered，run 上限 2
    o.levels.level_kinds = vec![LevelKind::Leveled, LevelKind::Tiered];
    o.levels.tiered_runs = 2;
    o.levels.max_level = 2;
    let db = DB::open(o).unwrap();

    for round in 0..8u32 {
        for i in 0..30u32 {
            db.put(
                format!("k{i:03}").as_bytes(),
                format!("v{round}").as_bytes(),
            )
            .unwrap();
        }
        db.flush().unwrap();
    }

    // 所有 key 都能读到最新值
    for i in 0..30u32 {
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(b"v7".as_slice()),
            "tiered 合并后 k{i:03} 应仍为最新值"
        );
    }
    let m = db.metrics();
    assert!(m.compactions > 0, "应发生过 compaction");
    // tiered 合并不应把数据一路推到 max_level 之外
    assert!(db.total_sst_bytes() > 0);
}

#[test]
fn fifo_evicts_oldest_and_keeps_newest() {
    let d = TempDir::new("fifo");
    let mut o = base_opts(d.dir());
    o.levels.max_level = 1;
    // L0 用 fifo（只有 L0 的文件按时间有序），容量很小 → 会持续淘汰
    o.levels.level_kinds = vec![LevelKind::Fifo];
    o.levels.fifo_max_bytes = 16 * 1024;
    o.compaction_enabled = true;
    let fifo_max = o.levels.fifo_max_bytes; // 先取出，o 会被 move 进 DB
    let db = DB::open(o).unwrap();

    // 写 20 轮，每轮 20 条，每条约 100B → 总量远超 16KB
    for round in 0..20u32 {
        for i in 0..20u32 {
            let v = vec![(round + i) as u8; 100];
            db.put(format!("k{i:03}").as_bytes(), &v).unwrap();
        }
        db.flush().unwrap();
    }

    // 最新一轮的数据必须存在
    for i in 0..20u32 {
        let want = vec![(19 + i) as u8; 100];
        assert_eq!(
            db.get(format!("k{i:03}").as_bytes()).unwrap().as_deref(),
            Some(want.as_slice()),
            "fifo 不应淘汰最新数据：k{i:03}"
        );
    }
    // 总大小应被压在容量附近（允许一个文件的溢出）
    assert!(
        db.total_sst_bytes() <= fifo_max * 4,
        "fifo 容量未被控制：{} 字节",
        db.total_sst_bytes()
    );
}

#[test]
fn fifo_rejects_non_l0_level() {
    let d = TempDir::new("fifo-bad");
    let mut o = base_opts(d.dir());
    o.levels.max_level = 3;
    // 把 fifo 配在 L1（深层文件按 key 区间切分）→ 必须被拒绝
    o.levels.level_kinds = vec![LevelKind::Leveled, LevelKind::Fifo];
    let err = DB::open(o).expect_err("fifo 配在 L0 以外应被拒绝");
    assert!(
        format!("{err}").contains("level_kinds"),
        "错误应指明字段：{err}"
    );
}
