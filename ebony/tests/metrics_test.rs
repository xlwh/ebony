//! P4-5：指标采集的端到端验证。
//!
//! 断言的是"计数与真实操作对应"，而不是某个具体数字：
//! 计数器漏加、重复加、gauge 不刷新，都会在这里暴露。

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
        let path = std::env::temp_dir().join(format!(
            "ebony-metrics-{}-{}-{}",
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

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 8192;
    o.sync_writes = false;
    o.levels.base_level_bytes = 1024 * 1024;
    o.levels.l0_soft_files = 2;
    o.vlog_segment_bytes = 128 * 1024;
    o
}

#[test]
fn counters_track_operations() {
    let d = TempDir::new("counters");
    let db = DB::open(opts(d.dir())).unwrap();

    for i in 0..10u32 {
        db.put(format!("k{i}").as_bytes(), b"value").unwrap();
    }
    db.delete(b"k0").unwrap();
    for i in 0..5u32 {
        let _ = db.get(format!("k{i}").as_bytes()).unwrap();
    }
    let _ = db.scan().unwrap();
    db.flush().unwrap();

    let m = db.metrics();
    assert_eq!(m.puts, 10, "put 计数");
    assert_eq!(m.deletes, 1, "delete 计数");
    assert_eq!(m.gets, 5, "get 计数");
    assert_eq!(m.scans, 1, "scan 计数");
    assert_eq!(m.flushes, 1, "flush 计数");
    // 写入字节 = 10 次 put 的 **key + value**（delete 不计）
    //
    // 口径见 DD-065：`bytes_written` 是"逻辑写入字节"，必须含 key —— 否则
    // `write_amp()` 的分母偏小、与代价模型（按 key+value 记账）不可比。
    // 这里 key 是 "k0".."k9"（2B），value 5B。
    assert_eq!(m.bytes_written, 10 * (2 + 5));
    // gauge 反映当前状态
    assert_eq!(m.l0_files, 1);
    assert!(m.sst_bytes > 0);
    // flush 之后 memtable 被换成一个全新的（Arena 懒分配）→ 容量为 0 才是正确的
    assert_eq!(
        m.memtable_bytes, 0,
        "flush 后的新 memtable 不应预先占块（Arena 懒分配）"
    );
}

#[test]
fn compaction_counters_and_write_amp() {
    let d = TempDir::new("compaction");
    let db = DB::open(opts(d.dir())).unwrap();
    // 造多批 flush 触发 compaction
    for round in 0..6u32 {
        for i in 0..40u32 {
            db.put(
                format!("k{i:03}").as_bytes(),
                format!("v{round}").as_bytes(),
            )
            .unwrap();
        }
        db.flush().unwrap();
    }
    let m = db.metrics();
    assert!(m.compactions > 0, "应发生 compaction");
    assert!(m.compaction_input_bytes > 0);
    assert!(m.compaction_output_bytes > 0);
    let wa = m.compaction_write_amp();
    assert!(wa > 0.0 && wa < 10.0, "compaction 写放大量级异常: {wa}");
}

#[test]
fn vlog_gauges_reflect_live_and_garbage() {
    let d = TempDir::new("vlog");
    let mut o = opts(d.dir());
    o.vlog_enabled = true;
    o.inline_max_bytes = 64;
    o.vlog_gc_min_bytes = 0;
    let db = DB::open(o).unwrap();

    // 覆盖同一批 key → 产生垃圾。
    // 注意：数据量必须**超过一个段**（128KB），否则所有数据都在 Active 段里，
    // 而 Active 段被 GC 排除 → 永远没有候选。
    for round in 0..4u32 {
        for i in 0..12u32 {
            let mut v = vec![round as u8; 4096];
            v[0] = i as u8;
            db.put(format!("k{i:02}").as_bytes(), &v).unwrap();
        }
    }
    let m = db.metrics();
    assert!(m.vlog_live_bytes > 0, "应有存活 vLog 数据");
    assert!(m.vlog_garbage_bytes > 0, "覆盖写应产生垃圾");

    let before_garbage = m.vlog_garbage_bytes;
    let _ = db.gc_once().unwrap();
    let after = db.metrics();
    assert!(after.gc_runs >= 1, "GC 计数");
    // 选中的段可能"整段全垃圾"（搬移 0 字节但直接回收），也可能有存活数据要搬。
    // 两种都算 GC 生效，因此断言"搬了数据 或 垃圾变少"。
    assert!(
        after.vlog_gc_moved_bytes > 0
            || after.vlog_garbage_bytes < before_garbage
            || after.vlog_garbage_bytes == 0,
        "GC 应搬移数据或减少垃圾：before={before_garbage}, after={}, moved={}",
        after.vlog_garbage_bytes,
        after.vlog_gc_moved_bytes
    );
}

#[test]
fn prometheus_output_is_well_formed() {
    let d = TempDir::new("prom");
    let db = DB::open(opts(d.dir())).unwrap();
    db.put(b"a", b"1").unwrap();
    let text = db.metrics().render_prometheus();
    assert!(text.contains("# TYPE ebony_puts_total counter"));
    assert!(text.contains("ebony_puts_total 1"));
    // 每行要么是注释、要么是 "name value"
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts.len(), 2, "格式错误: {line}");
        assert!(
            parts[0].starts_with("ebony_"),
            "指标名应以 ebony_ 开头: {line}"
        );
        assert!(parts[1].parse::<u64>().is_ok(), "值应为整数: {line}");
    }
}

#[test]
fn stall_events_are_counted_when_watermark_hit() {
    let d = TempDir::new("stall");
    let mut o = opts(d.dir());
    // 把水位压到极低，任何 L0 文件都会触发
    o.levels.l0_soft_files = 1;
    o.levels.l0_slow_files = 2;
    o.levels.l0_stop_files = 3;
    o.compaction_enabled = false; // 不让 compaction 把 L0 清掉
                                  // 值必须**内联**且足够大：vLog 分离后 memtable 里只存 16B ref，
                                  // 小值写很久也填不满 64KB 写缓冲，根本产不出 L0 文件。
    o.inline_max_bytes = 1024; // ≤ block_bytes/4（Options 校验规则）
    let db = DB::open(o).unwrap();

    // 一直写到被水位拒绝为止。DD-058：compaction 关掉后引擎**无法泄压**，
    // 到 Stop 水位必须显式拒绝写（单线程里"停顿"不能靠阻塞实现，那等于死锁），
    // 而不是静默把 L0 堆过水位。
    let mut refused = false;
    'outer: for _round in 0..20u32 {
        for i in 0..30u32 {
            if db
                .put(format!("k{i:03}").as_bytes(), &vec![9u8; 1024])
                .is_err()
            {
                refused = true;
                break 'outer;
            }
        }
    }
    assert!(refused, "L0 到达停止水位后必须拒绝写");
    let m = db.metrics();
    assert!(
        m.stall_stop > 0,
        "stop 水位必须被记账（slow={}, stop={}）",
        m.stall_slow,
        m.stall_stop
    );
    assert!(
        m.l0_files <= 3,
        "L0 文件数 {} 不得越过 stop 水位 3",
        m.l0_files
    );
}

#[test]
fn get_levels_probed_is_recorded() {
    // 07 篇 §9/§11：点查探测层数的中位数 ≤ 2，是 bloom 与层剪枝有效性的定量证据。
    let d = TempDir::new("levels");
    let db = DB::open(opts(d.dir())).unwrap();

    // memtable 命中：0 层
    db.put(b"k", b"v").unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"v".as_slice()));
    assert_eq!(
        db.metrics().get_levels_probed_median,
        0,
        "memtable 命中不应探测任何层"
    );

    // flush 到 L0 后：至少探测 1 层
    // 注意：中位数是**下中位数**，样本 {0,1} 的中位数仍是 0，所以多读几次让分布站住。
    db.flush().unwrap();
    for _ in 0..3 {
        assert!(db.get(b"k").unwrap().is_some());
    }
    assert!(
        db.metrics().get_levels_probed_median >= 1,
        "落盘后至少探测 L0：{}",
        db.metrics().get_levels_probed_median
    );

    // 不存在的 key 会走完全部有文件的层，但中位数仍应很小
    assert_eq!(db.get(b"nope").unwrap(), None);
    assert!(
        db.metrics().get_levels_probed_median <= 2,
        "中位数应 ≤ 2（层剪枝生效）：{}",
        db.metrics().get_levels_probed_median
    );
}
