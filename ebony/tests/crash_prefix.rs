//! 11 篇 §11 的两项验收：
//!
//! | 项 | 断言 |
//! |---|---|
//! | 6 | 差分模型覆盖「**中途 crash 后子序列一致**」，不是只在正常 shutdown 后对比 |
//! | 8 | 测试里的 value 带「**自校验前缀**」，能检出撕裂读 |
//!
//! ## 为什么「前缀」而不是「相等」
//!
//! WAL 是**顺序追加**的日志：掉电只会丢掉尾部一段记录，绝不会"中间少一条而后面还在"
//! （DD-061 已把"中间有洞"从静默跳过改成显式报错）。因此恢复出来的状态必然等于
//! **某一次已 ack 操作之后**的模型快照 —— 这就是"子序列一致"的精确形式。
//!
//! - `sync_writes=true`：每次 ack 前都 fsync ⇒ 崩溃时所有已 ack 操作都持久
//!   ⇒ 恢复态必须**精确等于**崩溃时刻的快照。
//! - `sync_writes=false`：ack 不等于落盘 ⇒ 恢复态必须等于**某个不晚于**崩溃时刻的快照。
//!
//! ## 自校验 value
//!
//! value 布局：`MAGIC(4) | key_len(2) | key | gen(8) | payload_len(4) | fnv(8) | payload`。
//! 撕裂读（读到半个 value、读到别的 key 的 value、读到旧 gen 拼新 payload）都会让
//! 校验失败 —— 这类错误比"值不相等"更早、更精确地定位问题。

use ebony::io::{FaultConfig, FaultyFs, IoBackend, SyncIo};
use ebony::{Options, DB};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// 基础设施
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-pfx-{}-{}-{}", std::process::id(), tag, n));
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

/// 确定性伪随机（xorshift64*）。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const MAGIC: [u8; 4] = *b"EBV1";

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// 造一个**自校验** value：内部同时编码 key、代数、payload 长度与校验和。
fn make_value(key: &[u8], gen: u64, payload_len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(26 + key.len() + payload_len);
    v.extend_from_slice(&MAGIC);
    v.extend_from_slice(&(key.len() as u16).to_le_bytes());
    v.extend_from_slice(key);
    v.extend_from_slice(&gen.to_le_bytes());
    v.extend_from_slice(&(payload_len as u32).to_le_bytes());
    // payload 内容由 (key, gen) 决定，这样"读到别人的 value"也会被 gen/内容交叉校验抓到
    let mut payload = vec![0u8; payload_len];
    for (i, slot) in payload.iter_mut().enumerate() {
        *slot = ((gen as usize).wrapping_mul(31).wrapping_add(i) % 251) as u8;
    }
    v.extend_from_slice(&payload);
    let crc = fnv1a(&v);
    v.extend_from_slice(&crc.to_le_bytes());
    v
}

/// 校验一个 value 是否**完整、自洽、且确实属于 `key`**。返回其 `gen`。
///
/// 任何撕裂/错位/错 key 都会在这里报出具体原因，而不是笼统的"值不相等"。
fn check_value(key: &[u8], v: &[u8]) -> Result<u64, String> {
    if v.len() < 26 {
        return Err(format!("value 过短（{}B），必然是撕裂读", v.len()));
    }
    if v[0..4] != MAGIC {
        return Err(format!("magic 不符: {:?}", &v[0..4]));
    }
    let klen = u16::from_le_bytes([v[4], v[5]]) as usize;
    if v.len() < 6 + klen + 8 + 4 + 8 {
        return Err(format!("key_len={klen} 超出 value 长度 {}", v.len()));
    }
    let embedded_key = &v[6..6 + klen];
    if embedded_key != key {
        return Err(format!(
            "value 内嵌 key 与被查 key 不符: {:?} vs {:?}",
            String::from_utf8_lossy(embedded_key),
            String::from_utf8_lossy(key)
        ));
    }
    let mut off = 6 + klen;
    let gen = u64::from_le_bytes(v[off..off + 8].try_into().unwrap());
    off += 8;
    let plen = u32::from_le_bytes(v[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    if v.len() != off + plen + 8 {
        return Err(format!(
            "长度自相矛盾：声明 payload {plen}B，总长 {}B，期望 {}B",
            v.len(),
            off + plen + 8
        ));
    }
    // payload 内容必须与 (gen, 下标) 一致 —— 抓"gen 与 payload 来自不同版本"的拼接
    for i in 0..plen {
        let want = ((gen as usize).wrapping_mul(31).wrapping_add(i) % 251) as u8;
        if v[off + i] != want {
            return Err(format!("payload 第 {i} 字节与 gen={gen} 不符（拼接/错位）"));
        }
    }
    let crc_off = off + plen;
    let want_crc = u64::from_le_bytes(v[crc_off..crc_off + 8].try_into().unwrap());
    let got_crc = fnv1a(&v[..crc_off]);
    if want_crc != got_crc {
        return Err(format!(
            "校验和不符: 记录 {want_crc:#x} 实际 {got_crc:#x}（撕裂读）"
        ));
    }
    Ok(gen)
}

fn opts(dir: &Path, sync: bool) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = sync;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 2;
    o.levels.l0_slow_files = 4;
    o.levels.l0_stop_files = 8;
    o.vlog_enabled = true;
    o.inline_max_bytes = 256;
    o.vlog_segment_bytes = 256 * 1024;
    o
}

fn backend() -> Arc<dyn IoBackend> {
    Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()))
}

fn key_of(i: u64) -> Vec<u8> {
    format!("k{i:03}").into_bytes()
}

type Snapshot = Vec<(Vec<u8>, Vec<u8>)>;

/// 跑一段确定性工作负载，在 `crash_after` 步之后模拟掉电，返回：
/// `(崩溃时刻的快照, 每次 ack 后的快照序列)`。
fn run_until_crash(
    dir: &Path,
    sync: bool,
    seed: u64,
    crash_after: usize,
) -> (Snapshot, Vec<Snapshot>) {
    let fs = Arc::new(FaultyFs::new(Arc::new(SyncIo::new()), FaultConfig::none()));
    let mut rng = Rng::new(seed);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut history: Vec<Snapshot> = Vec::new();
    let key_space = 24u64;

    {
        let mut db =
            DB::open_with_io(opts(dir, sync), Arc::clone(&fs) as Arc<dyn IoBackend>).unwrap();
        history.push(model.iter().map(|(k, v)| (k.clone(), v.clone())).collect());

        for _step in 0..crash_after {
            let k = key_of(rng.below(key_space));
            let roll = rng.below(100);
            match roll {
                0..=69 => {
                    let gen = rng.next();
                    // 大小混合：小值内联、中值走 vLog、偶尔跨 block
                    let plen = match rng.below(10) {
                        0..=5 => 1 + rng.below(64) as usize,
                        6..=8 => 300 + rng.below(700) as usize,
                        _ => 3000 + rng.below(4000) as usize,
                    };
                    let v = make_value(&k, gen, plen);
                    db.put(&k, &v).unwrap();
                    model.insert(k, v);
                }
                70..=84 => {
                    db.delete(&k).unwrap();
                    model.remove(&k);
                }
                85..=94 => db.flush().unwrap(),
                _ => {
                    // 正常重开（不丢数据）：等价于一次进程重启
                    drop(db);
                    db = DB::open_with_io(opts(dir, sync), Arc::clone(&fs) as Arc<dyn IoBackend>)
                        .unwrap();
                }
            }
            history.push(model.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
        }

        // 掉电：不 close（close 会 fsync），但**必须先让 db 落地**再截断文件。
        // 顺序反了的话，`WalWriter::drop` 会把内存缓冲按旧偏移 pwrite 回已被
        // 截断到 0 的文件，凭空造出一个"头部全零"的空洞 —— 那是测试自己制造的
        // 假损坏，而不是掉电能产生的形态。
    }
    fs.simulate_crash().unwrap();

    let last = history.last().unwrap().clone();
    (last, history)
}

/// 从磁盘重开，返回全量快照，并逐条做自校验。
fn reopen_and_verify(dir: &Path, sync: bool) -> Snapshot {
    let db = DB::open_with_io(opts(dir, sync), backend()).expect("崩溃后必须能重新打开");
    let rows = db.scan().unwrap();
    for (k, v) in &rows {
        let gen = check_value(k, v).unwrap_or_else(|e| {
            panic!(
                "key={:?} 的 value 自校验失败：{e}",
                String::from_utf8_lossy(k)
            )
        });
        // 再走一次单点读，确保 get 与 scan 给出同一个 value（撕裂读常只出现在一条路径上）
        let got = db.get(k).unwrap().expect("scan 里有的 key，get 必须有");
        assert_eq!(
            &got,
            v,
            "get 与 scan 对 key={:?} 给出不同 value",
            String::from_utf8_lossy(k)
        );
        assert_eq!(
            check_value(k, &got).unwrap(),
            gen,
            "同一 key 两次读到的 gen 不同"
        );
    }
    rows
}

// ---------------------------------------------------------------------------
// 项 6 + 项 8（强断言）：sync_writes=true ⇒ 恢复态精确等于崩溃时刻快照
// ---------------------------------------------------------------------------

/// 每次 ack 都 fsync 时，掉电**不能丢掉任何已 ack 的写**：
/// 恢复态必须与崩溃时刻的模型快照**逐字节相等**。
#[test]
fn sync_crash_recovers_exactly_the_acked_state() {
    for crash_after in [15usize, 40, 70] {
        let d = TempDir::new(&format!("sync{crash_after}"));
        let (expect, _history) = run_until_crash(d.dir(), true, 0xC0FFEE, crash_after);
        let got = reopen_and_verify(d.dir(), true);
        assert_eq!(
            got.len(),
            expect.len(),
            "crash_after={crash_after}: 条目数不一致（已 ack 的写不得丢失）"
        );
        assert_eq!(
            got, expect,
            "crash_after={crash_after}: 恢复态必须精确等于崩溃时刻的已 ack 状态"
        );
    }
}

// ---------------------------------------------------------------------------
// 项 6 + 项 8（弱断言）：sync_writes=false ⇒ 恢复态是**某个前缀**
// ---------------------------------------------------------------------------

/// 不 fsync 时允许丢尾部，但**必须**是某个"已 ack 前缀"的状态：
/// 既不能凭空多出数据，也不能出现"中间丢一条、后面还在"的洞。
#[test]
fn relaxed_crash_recovers_some_acked_prefix() {
    for crash_after in [20usize, 45, 75] {
        let d = TempDir::new(&format!("relaxed{crash_after}"));
        let (last, history) = run_until_crash(d.dir(), false, 0xBADF00D, crash_after);
        let got = reopen_and_verify(d.dir(), false);

        // 恢复态必须命中历史中的某个快照（= 某个已 ack 前缀）
        let matched = history.iter().position(|snap| *snap == got);
        let idx = matched.unwrap_or_else(|| {
            panic!(
                "crash_after={crash_after}: 恢复态不等于任何已 ack 前缀（条目数 {} vs 末态 {}）\
                 —— 出现了\"中间有洞\"或凭空多出的数据",
                got.len(),
                last.len()
            )
        });
        assert!(
            idx < history.len(),
            "crash_after={crash_after}: 命中的前缀下标 {idx} 超出历史长度"
        );
        // 命中下标对应的就是"崩溃前的某个时刻"，不会晚于崩溃时刻
        assert!(
            idx <= crash_after,
            "crash_after={crash_after}: 命中的前缀 {idx} 晚于崩溃时刻"
        );
    }
}

/// 同一份历史里，恢复态不得包含**从未写过的** key/value 组合。
///
/// 这条是"前缀一致"的反向检查：撕裂读或错误重放会造出历史里不存在的组合。
#[test]
fn recovered_state_never_invents_values() {
    let d = TempDir::new("invent");
    let (last, history) = run_until_crash(d.dir(), false, 0x5EED, 60);
    let got = reopen_and_verify(d.dir(), false);

    for (k, v) in &got {
        let seen = history
            .iter()
            .any(|snap| snap.iter().any(|(sk, sv)| sk == k && sv == v));
        assert!(
            seen,
            "恢复出了历史上从未出现过的 (key, value) 组合: key={:?} len={}",
            String::from_utf8_lossy(k),
            v.len()
        );
    }
    // 末态里出现过的 key，若恢复态也有，则值必须是历史里该 key 出现过的某个值
    for (k, _) in &last {
        if let Some((_, rv)) = got.iter().find(|(gk, _)| gk == k) {
            let ok = history
                .iter()
                .any(|snap| snap.iter().any(|(sk, sv)| sk == k && sv == rv));
            assert!(ok, "key={:?} 恢复出了非历史值", String::from_utf8_lossy(k));
        }
    }
}

// ---------------------------------------------------------------------------
// 项 8：自校验 value 必须真的能检出撕裂
// ---------------------------------------------------------------------------

/// 自校验器本身要有"牙齿"：人为构造 5 类撕裂/错位，每一类都必须被抓到。
///
/// 否则上面那些"value 自校验通过"的断言就是空转。
#[test]
fn self_verifying_value_detects_torn_reads() {
    let key = b"k007";
    let v = make_value(key, 42, 100);
    assert_eq!(check_value(key, &v).unwrap(), 42, "正常 value 必须通过");

    // 1) 截断（读到半个 value）
    let torn = &v[..v.len() - 1];
    assert!(check_value(key, torn).is_err(), "截断必须被检出");

    // 2) 头被截掉（长度字段错位）
    assert!(check_value(key, &v[2..]).is_err(), "错位必须被检出");

    // 3) 内容被改（校验和）
    let mut flipped = v.clone();
    let n = flipped.len();
    flipped[n - 20] ^= 0xFF;
    assert!(check_value(key, &flipped).is_err(), "内容翻转必须被检出");

    // 4) 属于别的 key 的 value
    assert!(
        check_value(b"k008", &v).is_err(),
        "拿别的 key 的 value 必须被检出"
    );

    // 5) 旧 gen 头 + 新 gen payload（拼接）
    let other = make_value(key, 43, 100);
    let mut spliced = v.clone();
    let hdr = 4 + 2 + key.len();
    spliced[hdr..hdr + 8].copy_from_slice(&other[hdr..hdr + 8]);
    assert!(
        check_value(key, &spliced).is_err(),
        "gen/payload 拼接必须被检出"
    );
}
