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
//! 这些用例的价值在于它们会**真的失败**：把 `DB::r()` 换成 `w()`（读写都取写锁），
//! 第 4 个用例就会超时；把 `lookup` 的 memtable 读取改成"先看版本号再读"，第 2 个
//! 用例会抓到撕裂值。

use ebony::{Options, DB};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-conc-{}-{}-{}", std::process::id(), tag, n));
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
    let db = Arc::new(DB::open(opts(tmp.dir())).unwrap());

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
    let db = Arc::new(DB::open(opts(tmp.dir())).unwrap());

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
    let db = Arc::new(DB::open(opts(tmp.dir())).unwrap());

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

/// 架构性证据：**长扫描不阻塞点查**。
///
/// 若 `DB` 用全局 `Mutex`（读也取写锁），`get` 必须等扫描跑完才返回 —— 本用例会
/// 直接超时失败。用 `RwLock` 时读读并发，`get` 不受影响。
#[test]
fn long_scan_does_not_block_point_reads() {
    let tmp = TempDir::new("nonblock");
    // 本用例只关心"读读并发"，不关心 flush 频率 ⇒ 用大 write buffer，
    // 避免小 buffer 反复 flush 把测试拖到分钟级。
    let mut o = opts(tmp.dir());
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
