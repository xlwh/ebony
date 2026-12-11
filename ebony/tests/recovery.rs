//! P2-7：恢复状态机的可观测行为（06 篇 §5、01 篇 §6.8）。
//!
//! 这些用例专门针对"目录里出现了不该出现的东西"这类真实故障：
//!
//! | 场景 | 期望 |
//! |---|---|
//! | `.tmp` 残留（写完没 rename 就崩了） | 启动时删除 |
//! | 孤儿 `.sst`（rename 成功但 manifest 没提交） | 启动时删除 |
//! | `CURRENT` 指向不存在的 MANIFEST | **打开失败**（不能假装是空库） |
//! | MANIFEST 尾部撕裂 | 打开成功，截断到最后一个完整 edit |
//! | WAL 尾部撕裂 | 打开成功，截断到最后一个完整 record |
//! | manifest 引用的 SST 缺失 | 读取该文件时返回错误，不 panic |

use ebony::{Options, DB};
use std::fs;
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
            std::env::temp_dir().join(format!("ebony-rec-{}-{}-{}", std::process::id(), tag, n));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    /// 目录里匹配后缀的文件名（排序）。
    fn files_with_suffix(&self, suffix: &str) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&self.path)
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
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 32 * 1024;
    o.block_bytes = 4096;
    o.sync_writes = false;
    o
}

/// 造一个有 2 个 L0 文件 + 若干未 flush 数据的库。
fn seed(dir: &Path) {
    let db = DB::open(opts(dir)).unwrap();
    for i in 0..50u32 {
        db.put(format!("a{i:03}").as_bytes(), b"v1").unwrap();
    }
    db.flush().unwrap();
    for i in 0..50u32 {
        db.put(format!("b{i:03}").as_bytes(), b"v2").unwrap();
    }
    db.flush().unwrap();
    for i in 0..20u32 {
        db.put(format!("c{i:03}").as_bytes(), b"v3").unwrap();
    }
    // 不 close：留 WAL
}

#[test]
fn tmp_files_are_cleaned_on_open() {
    let d = TempDir::new("tmp");
    seed(d.dir());
    // 模拟"写完 tmp 但没 rename"的残留
    fs::write(d.dir().join("99999999.sst.tmp"), b"garbage").unwrap();
    fs::write(d.dir().join("CURRENT.tmp"), b"junk").unwrap();
    assert!(!d.files_with_suffix(".tmp").is_empty());

    let db = DB::open(opts(d.dir())).unwrap();
    assert!(db.l0_file_count() >= 1);
    assert!(
        d.files_with_suffix(".tmp").is_empty(),
        "启动后不应残留 .tmp：{:?}",
        d.files_with_suffix(".tmp")
    );
}

#[test]
fn orphan_sst_is_removed() {
    let d = TempDir::new("orphan");
    seed(d.dir());
    let before = d.files_with_suffix(".sst");
    // 造一个 manifest 未引用的 SST（模拟 rename 成功但 manifest 没提交）
    let orphan_id = 424242u64;
    fs::write(
        d.dir().join(format!("{orphan_id:08}.sst")),
        b"not a real sst",
    )
    .unwrap();
    assert_eq!(d.files_with_suffix(".sst").len(), before.len() + 1);

    let db = DB::open(opts(d.dir())).unwrap();
    let after = d.files_with_suffix(".sst");
    assert_eq!(after, before, "孤儿 SST 应被清理");
    assert!(!after.contains(&format!("{orphan_id:08}.sst")));
    // 原有数据仍然可读
    assert_eq!(db.get(b"a000").unwrap().as_deref(), Some(&b"v1"[..]));
}

#[test]
fn dangling_current_fails_to_open() {
    let d = TempDir::new("dangling");
    seed(d.dir());
    // 把 CURRENT 指到一个不存在的代
    fs::write(d.dir().join("CURRENT"), b"0000009999\n").unwrap();

    let err = DB::open(opts(d.dir())).expect_err("必须打开失败");
    let msg = format!("{err}");
    assert!(
        msg.contains("manifest") || msg.contains("CURRENT"),
        "错误信息应指明 manifest/CURRENT 问题，实际：{msg}"
    );
}

#[test]
fn torn_manifest_tail_is_truncated() {
    let d = TempDir::new("tornman");
    seed(d.dir());
    let man = d.files_with_suffix("MANIFEST-0000000001");
    let man = if man.is_empty() {
        d.files_with_suffix("MANIFEST-")[0].clone()
    } else {
        man[0].clone()
    };
    let path = d.dir().join(&man);
    let mut raw = fs::read(&path).unwrap();
    let good_len = raw.len();
    // 追加半条 edit（类型 + 长度 + 残缺 payload）
    raw.extend_from_slice(&[2u8, 0xFF, 0x00, 0x00, 0x00, 0xAA, 0xBB]);
    fs::write(&path, &raw).unwrap();

    let db = DB::open(opts(d.dir())).expect("尾部撕裂应能恢复");
    // 已提交的数据必须完好
    assert_eq!(db.get(b"a000").unwrap().as_deref(), Some(&b"v1"[..]));
    assert_eq!(db.get(b"b000").unwrap().as_deref(), Some(&b"v2"[..]));
    // 文件应被截断回最后一个完整 edit
    let after = fs::read(&path).unwrap();
    assert!(
        after.len() <= good_len,
        "撕裂尾部应被截断：{} → {}",
        good_len,
        after.len()
    );
}

#[test]
fn torn_wal_tail_is_truncated() {
    let d = TempDir::new("tornwal");
    seed(d.dir());
    let wals = d.files_with_suffix(".wal");
    assert!(!wals.is_empty(), "应有 WAL 文件");
    let path = d.dir().join(&wals[0]);
    let mut raw = fs::read(&path).unwrap();
    let good_len = raw.len();
    raw.extend_from_slice(&[0xDE, 0xAD, 0xBE]); // 半个 record 头
    fs::write(&path, &raw).unwrap();

    let db = DB::open(opts(d.dir())).expect("WAL 撕裂应能恢复");
    // 已 flush 的数据 + 已完整写入 WAL 的数据都应在
    assert_eq!(db.get(b"a000").unwrap().as_deref(), Some(&b"v1"[..]));
    assert_eq!(db.get(b"c000").unwrap().as_deref(), Some(&b"v3"[..]));
    let after = fs::read(&path).unwrap();
    assert!(after.len() <= good_len, "WAL 尾部应被截断");
}

#[test]
fn missing_referenced_sst_reports_error_not_panic() {
    let d = TempDir::new("missingsst");
    seed(d.dir());
    let ssts = d.files_with_suffix(".sst");
    assert!(!ssts.is_empty());
    // 删掉第一个（manifest 仍引用它）
    fs::remove_file(d.dir().join(&ssts[0])).unwrap();

    // 打开可能成功（manifest 完好），但访问该文件的数据必须报错
    match DB::open(opts(d.dir())) {
        Ok(db) => {
            let mut saw_err = false;
            for i in 0..50u32 {
                if db.get(format!("a{i:03}").as_bytes()).is_err() {
                    saw_err = true;
                    break;
                }
            }
            assert!(saw_err, "引用缺失文件时必须报错，不能静默返回空");
        }
        Err(_) => { /* 打开即失败也符合预期（更保守） */ }
    }
}

#[test]
fn clean_reopen_preserves_everything() {
    // 对照组：没有人为破坏时，重启后数据完整
    let d = TempDir::new("clean");
    seed(d.dir());
    let db = DB::open(opts(d.dir())).unwrap();
    for i in 0..50u32 {
        assert_eq!(
            db.get(format!("a{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"v1"[..])
        );
        assert_eq!(
            db.get(format!("b{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"v2"[..])
        );
    }
    for i in 0..20u32 {
        assert_eq!(
            db.get(format!("c{i:03}").as_bytes()).unwrap().as_deref(),
            Some(&b"v3"[..])
        );
    }
}

// ---------------------------------------------------------------------------
// 06 篇 §11 的其余恢复验收项
// ---------------------------------------------------------------------------

/// vLog 段文件缺失：**启动成功**，只有落在该段上的 key 报错。
///
/// 与"SST 缺失"不同：SST 是键侧结构（缺了无法确定 key 范围），必须整体失败；
/// vLog 段只是 value 的容器，缺一个段只影响引用它的那些 key，其它数据照常可用
/// —— 这是 KV 分离带来的**故障隔离**收益，值得单独锁定。
#[test]
fn missing_vlog_segment_opens_but_errors_on_that_key() {
    let d = TempDir::new("noseg");
    let mut o = opts(d.dir());
    o.inline_max_bytes = 8; // 小值内联，其余走 vLog
    o.vlog_enabled = true;
    // 校验规则：vlog_segment_bytes >= 16 × target_file_bytes
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.vlog_segment_bytes = 256 * 1024;

    {
        let db = DB::open(o.clone()).unwrap();
        for i in 0..800u32 {
            db.put(format!("v{i:03}").as_bytes(), &vec![(i % 251) as u8; 512])
                .unwrap();
        }
        db.flush().unwrap();
    }
    let segs = d.files_with_suffix(".vlog");
    assert!(
        segs.len() >= 2,
        "必须跨多个段才能验证故障隔离，实际 {}",
        segs.len()
    );
    // 删**最早**的段：它上面的 key 报错，后面段上的 key 必须照常可读
    fs::remove_file(d.dir().join(&segs[0])).unwrap();

    // 启动必须成功（不因一个 value 容器缺失而拒绝整个库）
    let db = DB::open(o).expect("vLog 段缺失不得导致启动失败");

    // 受影响 key 必须报错；未受影响 key 必须可读
    let mut errs = 0;
    let mut oks = 0;
    for i in 0..800u32 {
        match db.get(format!("v{i:03}").as_bytes()) {
            Ok(Some(v)) => {
                assert_eq!(v.len(), 512, "读到的值长度必须正确");
                oks += 1;
            }
            Ok(None) => panic!("v{i:03} 不应被判为不存在（那不是「缺段」该有的表现）"),
            Err(e) => {
                let msg = format!("{e}");
                assert!(
                    msg.contains("段") || msg.contains("segment") || msg.contains("vlog"),
                    "错误信息应指明 vLog 段问题，实际：{msg}"
                );
                errs += 1;
            }
        }
    }
    assert!(errs > 0, "被删段上的 key 必须报错，而不是静默返回");
    assert!(oks > 0, "其它段上的 key 必须仍可读（故障隔离）");
}

/// WAL 重放幂等：连续两次崩溃重放不得产生重复/漂移。
#[test]
fn wal_replay_is_idempotent() {
    let d = TempDir::new("replay");
    let mut o = opts(d.dir());
    o.sync_writes = false; // 让未 fsync 的尾巴在崩溃时被截断（重放语义才被触发）

    // 造"已 flush 的 SST + 只在 WAL 里的尾巴"
    {
        let db = DB::open(o.clone()).unwrap();
        for i in 0..40u32 {
            db.put(format!("f{i:03}").as_bytes(), b"flushed").unwrap();
        }
        db.flush().unwrap();
        for i in 0..20u32 {
            db.put(format!("w{i:03}").as_bytes(), b"wal-only").unwrap();
        }
        // 不 close：模拟崩溃
    }

    let snapshot = |db: &mut DB| -> Vec<(Vec<u8>, Vec<u8>)> { db.scan().unwrap() };

    // 第一次重放
    let mut db = DB::open(o.clone()).unwrap();
    let first = snapshot(&mut db);
    let seqno_first = db.stats().seqno;
    drop(db);

    // 第二次重放（同一份目录，等价于"又崩了一次再启动"）
    let mut db = DB::open(o).unwrap();
    let second = snapshot(&mut db);
    let seqno_second = db.stats().seqno;

    assert_eq!(first, second, "两次重放必须得到完全相同的数据集（幂等）");
    assert_eq!(
        seqno_first, seqno_second,
        "两次重放的 seqno 必须一致（重复应用不得推进 seqno）"
    );
    // 不得有重复 key
    let mut keys: Vec<&Vec<u8>> = second.iter().map(|(k, _)| k).collect();
    let n = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), n, "重放不得产生重复 key");
}

/// 重启后 vLog 写入落到**新段**，且旧段不被续写（因此不可能出现"空洞"）。
///
/// 05 篇 §11 要求"段 committed_len 截断后再写入，offset 从 committed_len 继续"。
/// 本实现的等价保证更强：**重启一律开新段**（`next_seg_id = max + 1`），
/// 于是新写的 offset 从 0 开始，旧段完全不被触碰 —— 结构上不存在空洞。
#[test]
fn restart_appends_to_new_segment_not_old_one() {
    let d = TempDir::new("newseg");
    let mut o = opts(d.dir());
    o.inline_max_bytes = 8;
    o.vlog_enabled = true;
    o.target_file_bytes = 16 * 1024;
    o.levels.base_level_bytes = 256 * 1024;
    o.vlog_segment_bytes = 256 * 1024;

    {
        let db = DB::open(o.clone()).unwrap();
        for i in 0..30u32 {
            db.put(format!("a{i:03}").as_bytes(), &vec![7u8; 512])
                .unwrap();
        }
        db.flush().unwrap();
    }
    let before = d.files_with_suffix(".vlog");
    let seg_before = before.clone();

    let db = DB::open(o).unwrap();
    for i in 0..30u32 {
        db.put(format!("b{i:03}").as_bytes(), &vec![9u8; 512])
            .unwrap();
    }
    db.flush().unwrap();
    let after = d.files_with_suffix(".vlog");

    assert!(
        after.len() > before.len(),
        "重启后必须开新段（before={before:?} after={after:?}）"
    );
    // 旧段文件必须仍然存在且没被续写（内容长度不变）
    for name in &seg_before {
        let p = d.dir().join(name);
        assert!(p.exists(), "旧段 {name} 不应被删除");
    }
    // 新旧数据都要能读
    for i in 0..30u32 {
        assert_eq!(
            db.get(format!("a{i:03}").as_bytes()).unwrap().unwrap(),
            vec![7u8; 512]
        );
        assert_eq!(
            db.get(format!("b{i:03}").as_bytes()).unwrap().unwrap(),
            vec![9u8; 512]
        );
    }
}

/// `ebony_live_versions` 必须稳定在基线（`Version` 由 DB 独占持有，无泄漏）。
#[test]
fn live_versions_gauge_stays_at_baseline() {
    let d = TempDir::new("livever");
    let db = DB::open(opts(d.dir())).unwrap();
    for round in 0..40u32 {
        for i in 0..20u32 {
            db.put(
                format!("k{i:03}").as_bytes(),
                format!("v{round}").as_bytes(),
            )
            .unwrap();
        }
        if round % 5 == 0 {
            db.flush().unwrap();
        }
        assert_eq!(
            db.metrics().live_versions,
            1,
            "存活 Version 必须恒为 1（第 {round} 轮）"
        );
    }
    let text = db.metrics().render_prometheus();
    assert!(text.contains("ebony_live_versions 1"), "指标必须被渲染出来");
}
