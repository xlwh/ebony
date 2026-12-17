//! M0 并发正确性验收：`DB` 由 `&mut self` 改成 `RwLock<Core>`（`&self`）之后，
//! 必须证明三件事：
//!
//! 1. **多写 + 多读混合后，最终状态与模型完全一致**（没有丢写、没有串写）；
//! 2. **读者永远看不到"半截值"或从未写过的值**（没有撕裂读）；
//! 3. **扫描在并发写期间仍然有序且去重**（快照自洽）。
//!
//! 外加一条架构性证据：**长扫描不阻塞点查**（证明用的是 `RwLock` 而不是全局
//! `Mutex`；后者会让 `get` 一直等到扫描结束）。
//!
//! 以及 DD-125 的回归守卫：**慢 flush 不阻塞点查**（证明 flush 的长 IO 在
//! `core` 写锁之外执行；旧实现把整段 flush 抱在写锁里，读者会被拖上整个
//! SST 落盘时长）。
//!
//! 这些用例的价值在于它们会**真的失败**：把 `DB::r()` 换成 `w()`（读写都取写锁），
//! 第 4 个用例就会超时；把 `lookup` 的 memtable 读取改成"先看版本号再读"，第 2 个
//! 用例会抓到撕裂值。

use ebony::io::{IoBackend, IoResult, OpenOpts, SyncIo, UnifiedFile};
use ebony::{Options, DB};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

mod common;
use common::TempDir;

/// 小 write buffer ⇒ 测试期间会真的发生 flush（读与 flush 并发是本用例的重点）。
fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    // 本文件测的是**并发正确性**，不是持久性：`sync_writes=true` 会让每次 put 都
    // fsync（默认值），几万次 put 会把用例拖到分钟级。持久性由 durability.rs 覆盖。
    o.sync_writes = false;
    o.write_buffer_bytes = 16 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 32 * 1024;
    o.levels.l0_soft_files = 1000;
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    o
}

/// 值格式固定：`v|<writer>|<i>|<round>`。任何读者拿到的值都必须能被这个格式
/// 解析并且与请求的 key 自洽 —— 否则就是撕裂读或串写。
fn make_value(writer: u32, i: u32, round: u32) -> Vec<u8> {
    format!("v|{writer}|{i}|{round}").into_bytes()
}

/// 校验 `value` 确实是 `key` 的一个合法历史版本（而不是别人的值/半截值）。
fn value_matches_key(key: &[u8], value: &[u8]) -> bool {
    let k = std::str::from_utf8(key).expect("key 应是 ASCII");
    let v = std::str::from_utf8(value).expect("value 应是 ASCII");
    let mut it = v.split('|');
    if it.next() != Some("v") {
        return false;
    }
    let (Some(w), Some(i), Some(_round), None) = (it.next(), it.next(), it.next(), it.next())
    else {
        return false;
    };
    // key 形如 `w{writer}:{i}`
    let expect = format!("w{w}:{i}");
    k == expect
}

const WRITERS: u32 = 4;
const READERS: u32 = 4;
const KEYS_PER_WRITER: u32 = 300;
const ROUNDS: u32 = 5;

#[test]
fn concurrent_writers_and_readers_match_model() {
    let tmp = TempDir::new("model");
    let db = Arc::new(DB::open(opts(tmp.path())).unwrap());

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new((WRITERS + READERS) as usize));
    let reads_done = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();

    // 写者：每个写者独占自己的 key 空间（避免写写冲突），逐轮覆盖写。
    for w in 0..WRITERS {
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for round in 0..ROUNDS {
                for i in 0..KEYS_PER_WRITER {
                    let key = format!("w{w}:{i}");
                    db.put(key.as_bytes(), &make_value(w, i, round)).unwrap();
                }
            }
        }));
    }

    // 读者：持续点查，校验"拿到的值一定是该 key 的合法版本"。
    for _ in 0..READERS {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        let reads_done = Arc::clone(&reads_done);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut i = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let w = i % WRITERS;
                let k = i % KEYS_PER_WRITER;
                let key = format!("w{w}:{k}");
                if let Some(v) = db.get(key.as_bytes()).unwrap() {
                    assert!(
                        value_matches_key(key.as_bytes(), &v),
                        "串写/撕裂读：key={key} value={:?}",
                        String::from_utf8_lossy(&v)
                    );
                }
                reads_done.fetch_add(1, Ordering::Relaxed);
                i = i.wrapping_add(1);
            }
        }));
    }

    // 等写者结束（前 WRITERS 个 handle），再停读者。
    for h in handles.drain(..WRITERS as usize) {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    db.flush().unwrap();

    // 最终状态必须与模型完全一致。
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for w in 0..WRITERS {
        for i in 0..KEYS_PER_WRITER {
            model.insert(
                format!("w{w}:{i}").into_bytes(),
                make_value(w, i, ROUNDS - 1),
            );
        }
    }
    let got: BTreeMap<Vec<u8>, Vec<u8>> = db.scan().unwrap().into_iter().collect();
    assert_eq!(got.len(), model.len(), "键数量不一致");
    assert_eq!(got, model, "最终状态与模型不一致（丢写或串写）");

    assert!(
        reads_done.load(Ordering::Relaxed) > 0,
        "读者应当真的执行过（否则并发没有被测到）"
    );
}

#[test]
fn readers_never_observe_torn_values() {
    let tmp = TempDir::new("torn");
    let db = Arc::new(DB::open(opts(tmp.path())).unwrap());

    // 先铺满，保证读侧有数据可读（并且已经 flush 到 SST，走完整读路径）。
    for i in 0..2000u32 {
        db.put(format!("k{i:06}").as_bytes(), &[b'A'; 200]).unwrap();
    }
    db.flush().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    // 写者：用等长但内容不同的值反复覆盖 —— 撕裂读会表现为"长度对但内容混合"。
    {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut round = 0u8;
            while !stop.load(Ordering::Relaxed) {
                let byte = b'A' + (round % 26);
                for i in 0..2000u32 {
                    db.put(format!("k{i:06}").as_bytes(), &[byte; 200]).unwrap();
                }
                round = round.wrapping_add(1);
            }
        }));
    }

    // 读者：值必须是"200 个同一字节"，不能出现混合内容。
    let mut readers = Vec::new();
    for _ in 0..4 {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for i in 0..2000u32 {
                    if let Some(v) = db.get(format!("k{i:06}").as_bytes()).unwrap() {
                        assert_eq!(v.len(), 200, "值长度被撕裂");
                        let first = v[0];
                        assert!(
                            v.iter().all(|b| *b == first),
                            "撕裂读：值内容混合（首字节 {}，其余不同）",
                            first as char
                        );
                    }
                }
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    for h in readers {
        h.join().unwrap();
    }
}

#[test]
fn scans_are_sorted_and_deduped_under_concurrent_writes() {
    let tmp = TempDir::new("scan");
    let db = Arc::new(DB::open(opts(tmp.path())).unwrap());

    for i in 0..3000u32 {
        db.put(format!("w0:{i}").as_bytes(), &make_value(0, i, 0))
            .unwrap();
    }
    db.flush().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    // 写者：覆盖写 + 删除交替，制造 memtable/SST 混合状态。
    {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut round = 1u32;
            while !stop.load(Ordering::Relaxed) {
                for i in (0..3000u32).step_by(3) {
                    let key = format!("w0:{i}");
                    if round % 2 == 0 {
                        db.delete(key.as_bytes()).unwrap();
                    } else {
                        db.put(key.as_bytes(), &make_value(0, i, round)).unwrap();
                    }
                }
                round += 1;
            }
        }));
    }

    for _ in 0..3 {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let rows = db.scan().unwrap();
                // 严格升序 ⇒ 既有序又去重。
                for w in rows.windows(2) {
                    assert!(
                        w[0].0 < w[1].0,
                        "扫描结果未严格升序/出现重复：{:?} >= {:?}",
                        String::from_utf8_lossy(&w[0].0),
                        String::from_utf8_lossy(&w[1].0)
                    );
                }
                // 每个值都必须与其 key 自洽。
                for (k, v) in &rows {
                    assert!(
                        value_matches_key(k, v),
                        "扫描返回了不属于该 key 的值：key={:?}",
                        String::from_utf8_lossy(k)
                    );
                }
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
}

/// 只为 DD-125 的用例服务：给"SST 最终落位"的 `rename` 加可控延迟。
///
/// flush / compaction 的耗时大头就是 SST 落盘 + rename + fsync(dir)；在 rename 上
/// 注入确定性的延迟，就能造出"一次 flush 明显长于一次点查"的场景，从而验证
/// 读路径没有被 flush 挡住。
struct SlowSstIo {
    inner: SyncIo,
    /// 每次 SST rename 的延迟（纳秒；0 = 关闭）。
    delay_ns: AtomicU64,
    /// 实际被延迟的 rename 次数（用于断言延迟真的生效过）。
    delayed: AtomicU64,
}

impl SlowSstIo {
    fn new() -> Self {
        SlowSstIo {
            inner: SyncIo::new(),
            delay_ns: AtomicU64::new(0),
            delayed: AtomicU64::new(0),
        }
    }

    fn set_delay(&self, d: Duration) {
        self.delay_ns.store(d.as_nanos() as u64, Ordering::SeqCst);
    }

    fn delayed_count(&self) -> u64 {
        self.delayed.load(Ordering::SeqCst)
    }
}

impl IoBackend for SlowSstIo {
    fn open(&self, path: &Path, opts: OpenOpts) -> IoResult<Box<dyn UnifiedFile>> {
        self.inner.open(path, opts)
    }

    fn rename(&self, from: &Path, to: &Path) -> IoResult<()> {
        let ns = self.delay_ns.load(Ordering::SeqCst);
        if ns > 0 && to.extension().map(|e| e == "sst").unwrap_or(false) {
            self.delayed.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_nanos(ns));
        }
        self.inner.rename(from, to)
    }

    fn remove(&self, path: &Path) -> IoResult<()> {
        self.inner.remove(path)
    }

    fn fsync_dir(&self, path: &Path) -> IoResult<()> {
        self.inner.fsync_dir(path)
    }

    fn list_dir(&self, path: &Path) -> IoResult<Vec<String>> {
        self.inner.list_dir(path)
    }
}

/// DD-125 的回归守卫：**慢 flush 不阻塞点查**。
///
/// 旧实现把"冻结 memtable + 写 SST + rename + fsync(dir)"整段抱在 `core` 写锁里，
/// 读者会被拖上整个落盘时长。现在 flush 的 SST 写在两段短锁之间执行，读只等
/// "冻结 memtable"这一次毫秒级操作。
///
/// 失败方式：把 `DB::write_staged` 里的 `flush_staged` 改成"持 `core` 写锁跑 run"，
/// 本用例的最坏点查延迟会直接跳到延迟量级（≥150ms）而失败。
#[test]
fn slow_flush_does_not_block_reads() {
    let tmp = TempDir::new("dd125-read");
    let io = Arc::new(SlowSstIo::new());

    let mut o = opts(tmp.path());
    // 小 write buffer ⇒ 写入过程中必然触发多次 flush。
    o.write_buffer_bytes = 32 * 1024;
    o.levels.l0_soft_files = 1000;
    o.levels.l0_slow_files = 2000;
    o.levels.l0_stop_files = 3000;
    let db = Arc::new(
        DB::open_with_io(o, Arc::clone(&io) as Arc<dyn IoBackend>).expect("打开应成功"),
    );

    // 先铺一批数据并落盘（此时还没开延迟），让读者有稳定的命中集合。
    const PRELOAD: u32 = 2000;
    for i in 0..PRELOAD {
        db.put(format!("p{i:06}").as_bytes(), &[b'x'; 64]).unwrap();
    }
    db.flush().unwrap();

    // 每次 SST rename 延迟 150ms：一次 flush 必然 ≫ 一次点查。
    io.set_delay(Duration::from_millis(150));

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut round = 0u32;
            while !stop.load(Ordering::Relaxed) {
                for i in 0..200u32 {
                    let k = format!("w{round}:{i:04}");
                    db.put(k.as_bytes(), &[b'y'; 64]).unwrap();
                }
                round += 1;
            }
        })
    };

    // 主线程持续点查（只读已落盘的 key，不受并发写影响）。
    let t_end = Instant::now() + Duration::from_millis(1200);
    let mut worst = Duration::ZERO;
    let mut reads = 0u64;
    while Instant::now() < t_end {
        for i in 0..PRELOAD {
            let t = Instant::now();
            let v = db.get(format!("p{i:06}").as_bytes()).unwrap();
            worst = worst.max(t.elapsed());
            assert!(v.is_some(), "预置 key 应始终可读");
            reads += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();

    assert!(reads > 0, "读者应真的执行过");
    assert!(
        io.delayed_count() >= 1,
        "延迟未生效：窗口内一次 flush 都没发生，用例没有测到目标场景"
    );
    // 若读被 flush 阻塞，最坏延迟会 ≥ 150ms（= 注入的 rename 延迟）。
    assert!(
        worst < Duration::from_millis(50),
        "点查被 flush 阻塞：worst={worst:?}，而单次 flush 的 SST 落盘延迟被注入为 150ms\
         （说明 flush 的长 IO 又回到了 core 写锁里）"
    );
}

/// 架构性证据：**长扫描不阻塞点查**。
///
/// 若 `DB` 用全局 `Mutex`（读也取写锁），`get` 必须等扫描跑完才返回 —— 本用例会
/// 直接超时失败。用 `RwLock` 时读读并发，`get` 不受影响。
#[test]
fn long_scan_does_not_block_point_reads() {
    let tmp = TempDir::new("nonblock");
    // 本用例只关心"读读并发"，不关心 flush 频率 ⇒ 用大 write buffer，
    // 避免小 buffer 反复 flush 把测试拖到分钟级。
    let mut o = opts(tmp.path());
    o.write_buffer_bytes = 4 * 1024 * 1024;
    o.target_file_bytes = 4 * 1024 * 1024;
    let db = Arc::new(DB::open(o).unwrap());

    // 造足够多的键，让一次全量扫描明显长于一次点查（≥100×）。
    const N: u32 = 20_000;
    for i in 0..N {
        db.put(format!("n{i:08}").as_bytes(), &[b'x'; 64]).unwrap();
    }
    db.flush().unwrap();

    // 先量一次基线：单次扫描耗时。
    let t0 = Instant::now();
    let rows = db.scan().unwrap();
    let scan_cost = t0.elapsed();
    assert_eq!(rows.len(), N as usize);
    drop(rows);

    let stop = Arc::new(AtomicBool::new(false));
    let scan_thread = {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let r = db.scan().unwrap();
                assert!(!r.is_empty());
                n += 1;
            }
            n
        })
    };

    // 在扫描持续进行的同时测点查延迟。
    std::thread::sleep(Duration::from_millis(20));
    let mut worst = Duration::ZERO;
    for i in 0..200u32 {
        let key = format!("n{:08}", (i as usize * 97) % N as usize);
        let t = Instant::now();
        let v = db.get(key.as_bytes()).unwrap();
        let d = t.elapsed();
        assert!(v.is_some());
        worst = worst.max(d);
    }
    stop.store(true, Ordering::Relaxed);
    scan_thread.join().unwrap();

    // 阈值取扫描耗时的 1/2：读读并发下点查是微秒级，余量极大；
    // 若退化成全局互斥，最坏延迟会接近一次完整扫描。
    let limit = scan_cost / 2;
    assert!(
        worst < limit,
        "点查被扫描阻塞：worst={worst:?}，扫描耗时={scan_cost:?}，阈值={limit:?}\
         （说明读路径没有并发，可能是 RwLock 退化成了 Mutex）"
    );
}
