//! **db_bench 兼容**的对比 harness（用于 Ebony ↔ RocksDB+BlobDB 的 KPI 对比）。
//!
//! 为什么单独写一个而不是复用 `main.rs` 的 W1~W5：KPI 是**比值**，两边必须跑
//! **语义相同**的负载。db_bench 的 workload 定义（fillseq / readrandom /
//! readmissing / seekrandom）是既有事实标准，所以这里逐条照抄它的语义：
//!
//! | benchmark | 语义 |
//! |---|---|
//! | `fillseq` | key 从 0 递增顺序写入 `--num` 条 |
//! | `fillrandom` | key 在 `[0, num)` 里随机写入 `--num` 条（W1 的 write_rand） |
//! | `readrandom` | 从已存在的 `[0, num)` 里随机取 `--reads` 次（命中） |
//! | `readmissing` | 从 `[num, 2*num)` 里随机取（**必不命中**，用于 W2 的 get_miss P99） |
//! | `seekrandom` | 随机 seek 到 `[0, num)` 的某个 key，再顺序读 `--seek_nexts` 条（用于 W3 范围扫描） |
//!
//! key 格式与 db_bench 一致：`%016d`（16 字节 ASCII 数字）。
//!
//! 输出为单行 TSV，便于脚本直接算比值：
//! `BENCH\t<name>\tops\t<n>\tsecs\t<f>\tops_per_s\t<f>\tp50_us\t<f>\tp99_us\t<f>\tread_bytes\t<n>\twrite_bytes\t<n>`
//! 其中 read_bytes/write_bytes 取自 `/proc/self/io`（仅 Linux；其他平台记 0）。

use ebony::{Options, WriteBatch, DB};
use std::path::PathBuf;
use std::time::Instant;

/// 值内容生成口径（见 docs/plans/2026-12-19-vlog-compression-plan.md §0）。
///
/// 压缩类 KPI（空间放大、压缩比）只有在**两侧数据可压缩性一致**时才可比：
/// 历史上 `dbcmp` 用全 `0x5A`（≈300× 可压），而 db_bench 用内置伪随机（≈2.1×），
/// 于是「压缩口径空间放大 1.85×」里混进了数据差异。故新增本选项：
///
/// - `z`：全 `0x5A`，仅为与历史数据对齐，**不可用于压缩比结论**；
/// - `random`：单条不可压（64 块轮转，避免整库重复带来的跨条收益）；
/// - `mixed`（默认）：逐字节复刻 db_bench 的 `RandomGenerator`，可压缩性与 db_bench 一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ValuePattern {
    Z,
    Random,
    Mixed,
    /// CDC 口径：每条值 = 各不相同的随机开头 + 固定主体（局部相同）。
    Shared,
    /// delta 口径（P2-②）：每条值仅末尾 8 B 为自增版本号，其余字节跨版本固定，
    /// 模拟"记录主体不变、只重写尾部版本号/时间戳"的版本化值负载。
    Versioned,
}

impl ValuePattern {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "z" => Some(Self::Z),
            "random" => Some(Self::Random),
            "mixed" => Some(Self::Mixed),
            "shared" => Some(Self::Shared),
            "versioned" => Some(Self::Versioned),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Z => "z",
            Self::Random => "random",
            Self::Mixed => "mixed",
            Self::Shared => "shared",
            Self::Versioned => "versioned",
        }
    }
}

struct Args {
    db: PathBuf,
    benchmarks: String,
    num: u64,
    reads: u64,
    value_size: usize,
    /// 值内容口径。默认 `mixed`：与 db_bench 同可压缩性。
    value_pattern: ValuePattern,
    seek_nexts: u64,
    use_existing_db: bool,
    // 与 RocksDB 侧配平的引擎参数
    inline_max: usize,
    block_size: usize,
    target_file_size: u64,
    write_buffer: usize,
    bloom_bits: u8,
    vlog_segment: u64,
    gc_threshold: f64,
    compression: i32,
    /// vLog 逐条压缩（P2）：0 = 关，1 = zstd。与 `--compression`（SST 块压缩）独立。
    vlog_compression: u8,
    /// vLog 压缩级别（负数 = zstd fast 档）。
    vlog_compression_level: i32,
    /// 小于该长度的值不压缩。
    vlog_compression_min_len: u32,
    /// vLog 整值去重（内容感知编码，可跨段）：0 = 关，1 = 开。与压缩互不影响。
    vlog_dedup: u8,
    /// 小于该长度的值不参与去重。
    vlog_dedup_min_len: u32,
    /// vLog CDC 分块去重：0 = 关，1 = 开。
    vlog_cdc: u8,
    /// 小于该长度的值不做 CDC 切块。
    vlog_cdc_min_len: u32,
    /// CDC 目标平均块长。
    vlog_cdc_chunk: u32,
    vlog_cold_compression: u8,
    vlog_cdc_cold_only: u8,
    vlog_cdc_compress: u8,
    /// vLog delta 前缀增量编码（P2-②）：0 = 关，1 = 开。
    vlog_delta: u8,
    /// 小于该长度的值不做 delta 编码。
    vlog_delta_min_len: u32,
    sync: bool,
    /// `Options::flush_sync`：flush 是否同步落盘（默认 1，与历史行为一致）。
    flush_sync: bool,
    /// `Options::compaction_sync`：compaction 输出 SST 是否 fsync（默认 1）。
    compaction_sync: bool,
    /// 后台压缩（DD-127）开关：用于量化「同步压缩 vs 后台压缩」的写吞吐差异。
    bg_compaction: bool,
    /// 后台 flush（S5）开关：用于量化「写线程落 SST vs 后台 worker 落 SST」的
    /// 写延迟（P99 停顿）差异。默认 0（历史语义）。
    bg_flush: bool,
    /// 自动 vLog GC（S5）开关：空闲窗口里后台回收垃圾段。默认 0。
    gc_auto: bool,
    /// compaction 归并并行度（S5）。1 = 单线程（默认）。
    compaction_threads: usize,
    /// `Options::io_rate_limit_bytes_per_sec`：0 = 不限速（默认）。
    /// 用于验证「后台 compaction 只调 try_acquire」时的补桶行为（B1）。
    io_rate_limit: u64,
    /// 已验证集合容量（DD-088）：>0 时跳过已校验 entry 的 CRC。默认 0=关闭。
    vlog_verify: usize,
    /// mmap 预读建议（S3）：willneed（默认）/ random / none。
    mmap_advice: ebony::options::MapAdvice,
    /// 组提交（DD-132）开关。默认与 `Options` 一致（开启）。
    group_commit: bool,
    /// `fillasync` 的提交组大小 K：每 K 条 `write_async` 后只 `wait` 最后一次
    /// fsync。K=1 等价于逐条同步写。
    async_group: u64,
    /// 并发线程数（与 db_bench `--threads` 同语义：每线程执行 `num`/`reads`
    /// 次，总操作数 = threads×）。默认 1，历史单线程口径不变。
    threads: usize,
    /// `Options::write_memtables`（P2）：并发写分片数，2 的幂且 ≤16，默认 1；
    /// `0` = 自动（按可用核数取 ≤8 的最大 2 的幂）。
    write_memtables: usize,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            db: PathBuf::from("/tmp/dbcmp"),
            benchmarks: "fillseq".into(),
            num: 1_000_000,
            reads: 100_000,
            value_size: 4096,
            value_pattern: ValuePattern::Mixed,
            seek_nexts: 256,
            use_existing_db: false,
            inline_max: 512,
            block_size: 16 * 1024,
            target_file_size: 16 * 1024 * 1024,
            write_buffer: 64 * 1024 * 1024,
            bloom_bits: 10,
            vlog_segment: 256 * 1024 * 1024,
            gc_threshold: 0.20,
            compression: 0,
            vlog_compression: 0,
            vlog_compression_level: 1,
            vlog_compression_min_len: 1024,
            vlog_dedup: 0,
            vlog_dedup_min_len: 1024,
            vlog_cdc: 0,
            vlog_cdc_min_len: 1024,
            vlog_cdc_chunk: 2048,
            vlog_cold_compression: 0,
            vlog_cdc_cold_only: 0,
            vlog_cdc_compress: 0,
            vlog_delta: 0,
            vlog_delta_min_len: 256,
            vlog_verify: 0,
            mmap_advice: ebony::options::MapAdvice::WillNeed,
            group_commit: true,
            async_group: 32,
            threads: 1,
            write_memtables: 1,
            sync: false,
            flush_sync: true,
            compaction_sync: true,
            bg_compaction: true,
            bg_flush: false,
            gc_auto: false,
            compaction_threads: 1,
            io_rate_limit: 0,
        }
    }
}

fn parse_args() -> Args {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().unwrap_or_default();
        match k.as_str() {
            "--db" => a.db = PathBuf::from(v()),
            "--benchmarks" => a.benchmarks = v(),
            "--num" => a.num = v().parse().unwrap_or(a.num),
            "--reads" => a.reads = v().parse().unwrap_or(a.reads),
            "--value_size" => a.value_size = v().parse().unwrap_or(a.value_size),
            "--value_pattern" => {
                let raw = v();
                match ValuePattern::parse(&raw) {
                    Some(p) => a.value_pattern = p,
                    None => {
                        eprintln!("--value_pattern 只接受 z|random|mixed|shared|versioned，得到 {raw}");
                        std::process::exit(2);
                    }
                }
            }
            "--seek_nexts" => a.seek_nexts = v().parse().unwrap_or(a.seek_nexts),
            "--use_existing_db" => a.use_existing_db = v().parse::<u8>().unwrap_or(1) != 0,
            "--inline_max" => a.inline_max = v().parse().unwrap_or(a.inline_max),
            "--block_size" => a.block_size = v().parse().unwrap_or(a.block_size),
            "--target_file_size" => a.target_file_size = v().parse().unwrap_or(a.target_file_size),
            "--write_buffer" => a.write_buffer = v().parse().unwrap_or(a.write_buffer),
            "--bloom_bits" => a.bloom_bits = v().parse().unwrap_or(a.bloom_bits),
            "--vlog_segment" => a.vlog_segment = v().parse().unwrap_or(a.vlog_segment),
            "--gc_threshold" => a.gc_threshold = v().parse().unwrap_or(a.gc_threshold),
            "--compression" => a.compression = v().parse().unwrap_or(a.compression),
            "--vlog_compression" => a.vlog_compression = v().parse().unwrap_or(a.vlog_compression),
            "--vlog_compression_level" => {
                a.vlog_compression_level = v().parse().unwrap_or(a.vlog_compression_level)
            }
            "--vlog_compression_min_len" => {
                a.vlog_compression_min_len = v().parse().unwrap_or(a.vlog_compression_min_len)
            }
            "--vlog_dedup" => a.vlog_dedup = v().parse().unwrap_or(a.vlog_dedup),
            "--vlog_dedup_min_len" => {
                a.vlog_dedup_min_len = v().parse().unwrap_or(a.vlog_dedup_min_len)
            }
            "--vlog_cdc" => a.vlog_cdc = v().parse().unwrap_or(a.vlog_cdc),
            "--vlog_cdc_min_len" => {
                a.vlog_cdc_min_len = v().parse().unwrap_or(a.vlog_cdc_min_len)
            }
            "--vlog_cdc_chunk" => a.vlog_cdc_chunk = v().parse().unwrap_or(a.vlog_cdc_chunk),
            "--vlog_cold_compression" => {
                a.vlog_cold_compression = v().parse().unwrap_or(a.vlog_cold_compression)
            }
            "--vlog_cdc_cold_only" => {
                a.vlog_cdc_cold_only = v().parse().unwrap_or(a.vlog_cdc_cold_only)
            }
            "--vlog_cdc_compress" => {
                a.vlog_cdc_compress = v().parse().unwrap_or(a.vlog_cdc_compress)
            }
            "--vlog_delta" => a.vlog_delta = v().parse().unwrap_or(a.vlog_delta),
            "--vlog_delta_min_len" => {
                a.vlog_delta_min_len = v().parse().unwrap_or(a.vlog_delta_min_len)
            }
            "--sync" => a.sync = v().parse::<u8>().unwrap_or(1) != 0,
            "--flush_sync" => a.flush_sync = v().parse::<u8>().unwrap_or(1) != 0,
            "--compaction_sync" => a.compaction_sync = v().parse::<u8>().unwrap_or(1) != 0,
            "--io_rate_limit" => a.io_rate_limit = v().parse().unwrap_or(0),
            "--vlog_verify" => a.vlog_verify = v().parse().unwrap_or(a.vlog_verify),
            "--mmap_advice" => {
                let raw = v();
                match ebony::options::MapAdvice::parse(&raw) {
                    Some(m) => a.mmap_advice = m,
                    None => {
                        eprintln!("--mmap_advice 只接受 willneed|random|none，得到 {raw}");
                        std::process::exit(2);
                    }
                }
            }
            "--group_commit" => a.group_commit = v().parse::<u8>().unwrap_or(1) != 0,
            "--async_group" => a.async_group = v().parse().unwrap_or(a.async_group).max(1),
            "--bg_compaction" => a.bg_compaction = v().parse::<u8>().unwrap_or(1) != 0,
            "--bg_flush" => a.bg_flush = v().parse::<u8>().unwrap_or(1) != 0,
            "--gc_auto" => a.gc_auto = v().parse::<u8>().unwrap_or(1) != 0,
            "--compaction_threads" => a.compaction_threads = v().parse().unwrap_or(1),
            "--threads" => a.threads = v().parse().unwrap_or(1).max(1),
            "--write_memtables" => a.write_memtables = v().parse().unwrap_or(1),
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    a
}

/// 与 db_bench 相同的 16 字节 key（`%016d`）。
fn key_of(i: u64) -> Vec<u8> {
    format!("{i:016}").into_bytes()
}

/// 把与 [`key_of`] 逐字节相同的 key 写入复用缓冲，避免每 op 分配。
fn key_into(i: u64, buf: &mut Vec<u8>) {
    buf.clear();
    let mut tmp = [b'0'; 20];
    let mut n = i;
    let mut pos = 20;
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let digits = 20 - pos;
    if digits < 16 {
        buf.resize(16 - digits, b'0');
    }
    buf.extend_from_slice(&tmp[pos..]);
}

/// 复刻 RocksDB `Random`（`util/random.h`，MINSTD：M = 2^31-1、A = 16807）。
/// `mixed` 口径要与 db_bench 逐字节一致，所以随机数必须同源。
struct RocksRandom(u32);

impl RocksRandom {
    fn new(seed: u32) -> Self {
        let s = seed & 0x7FFF_FFFF;
        Self(if s != 0 { s } else { 1 })
    }
    fn next(&mut self) -> u32 {
        const M: u64 = 2_147_483_647;
        let product = self.0 as u64 * 16807;
        let mut s = ((product >> 31) + (product & M)) as u32;
        if s as u64 > M {
            s -= M as u32;
        }
        self.0 = s;
        s
    }
    fn uniform(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

/// 按口径产出值字节；`next_value` 与 db_bench `RandomGenerator::Generate()` 同语义：
/// 顺序取值，装不下一条时回到缓冲起点。
struct ValueGen {
    buf: Vec<u8>,
    vsize: usize,
    pos: usize,
    /// `shared` 口径：每调用一次把前 8 字节改写成自增序号，保证每条值互不相同。
    shared: bool,
    /// `versioned` 口径：每调用一次把**末尾** 8 字节改写成自增版本号。
    versioned: bool,
    seq: u64,
}

impl ValueGen {
    fn new(pattern: ValuePattern, vsize: usize) -> Self {
        let vsize = vsize.max(1);
        let mut shared = false;
        let mut versioned = false;
        let buf = match pattern {
            ValuePattern::Z => vec![0x5Au8; vsize],
            // 64 块轮转：单条完全随机（压缩比 = 1.0）；跨条重复只为省内存，
            // **不得**据此推断段级压缩收益。
            ValuePattern::Random => {
                let mut r = RocksRandom::new(0x1234_5678);
                let mut b = vec![0u8; vsize * 64];
                for x in b.iter_mut() {
                    *x = r.uniform(256) as u8;
                }
                b
            }
            // 逐字节复刻 db_bench：`Random rnd(301)`，每段 100 B =
            // `CompressibleString(rnd, 0.5, 100)` = 50 B 随机重复两遍；
            // 池子按 db_bench 的 `max(1048576, value_size)` 补齐。
            // CDC 口径：每条值 = 64B 互不相同的随机前缀 + 固定主体，模拟
            // "文档只改开头一小段"的局部重复负载；整值指纹全都不同。
            ValuePattern::Shared => {
                shared = true;
                let mut r = RocksRandom::new(0x2468_ACE0);
                let mut b = vec![0u8; vsize];
                for x in b.iter_mut() {
                    *x = r.uniform(256) as u8;
                }
                // 前 8 字节在 `next_value` 里改写成自增序号，其余字节跨值固定。
                b
            }
            ValuePattern::Mixed => {
                let mut r = RocksRandom::new(301);
                let mut buf = Vec::with_capacity(1_048_576 + 100);
                while buf.len() < 1_048_576usize.max(vsize) {
                    let mut raw = [0u8; 50];
                    for x in raw.iter_mut() {
                        *x = r.uniform(127) as u8;
                    }
                    buf.extend_from_slice(&raw);
                    buf.extend_from_slice(&raw);
                }
                buf
            }
            ValuePattern::Versioned => {
                versioned = true;
                let mut r = RocksRandom::new(0x1357_9BDF);
                let mut b = vec![0u8; vsize];
                for x in b.iter_mut() {
                    *x = r.uniform(256) as u8;
                }
                // 末尾 8 字节在 `next_value` 里改写成自增版本号，前缀跨版本固定。
                b
            }
        };
        Self { buf, vsize, pos: 0, shared, versioned, seq: 0 }
    }

    fn next_value(&mut self) -> &[u8] {
        if self.shared {
            let bytes = self.seq.to_le_bytes();
            let n = self.buf.len().min(8);
            self.buf[..n].copy_from_slice(&bytes[..n]);
            self.seq = self.seq.wrapping_add(1);
            return &self.buf[..self.vsize];
        }
        if self.versioned {
            let bytes = self.seq.to_le_bytes();
            let n = self.buf.len().min(8);
            let start = self.buf.len() - n;
            self.buf[start..].copy_from_slice(&bytes[..n]);
            self.seq = self.seq.wrapping_add(1);
            return &self.buf[..self.vsize];
        }
        if self.pos + self.vsize > self.buf.len() {
            self.pos = 0;
        }
        self.pos += self.vsize;
        &self.buf[self.pos - self.vsize..self.pos]
    }
}

/// 实测该口径下值的 zstd -1 压缩比（采样 8 条取均值），写进结果行自证口径。
fn value_zstd_ratio(pattern: ValuePattern, vsize: usize) -> f64 {
    let mut g = ValueGen::new(pattern, vsize);
    let mut sum = 0.0;
    for _ in 0..8 {
        let v = g.next_value();
        match zstd::bulk::compress(v, 1) {
            Ok(c) => sum += v.len() as f64 / c.len().max(1) as f64,
            Err(_) => return 0.0,
        }
    }
    sum / 8.0
}

/// 确定性伪随机（xorshift64*），保证可复现。
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

/// 每个线程独立种子：t=0 保持历史单线程种子不变。
fn thread_seed(base: u64, t: usize) -> u64 {
    base ^ (t as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// 多线程执行器：每个线程返回 `(ops, 延迟样本, 附加计数)`，主线程合并。
/// 用 `Barrier` 对齐起跑，避免首线程提前计入时间。
fn parallel_run<F>(threads: usize, f: F) -> (u64, Vec<u64>, u64)
where
    F: Fn(usize, std::sync::Arc<std::sync::Barrier>) -> (u64, Vec<u64>, u64) + Sync,
{
    if threads <= 1 {
        let b = std::sync::Arc::new(std::sync::Barrier::new(1));
        return f(0, b);
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
    let results: Vec<(u64, Vec<u64>, u64)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let b = barrier.clone();
                let fr = &f;
                s.spawn(move || fr(t, b))
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("工作线程异常")).collect()
    });
    let (mut ops, mut extra) = (0u64, 0u64);
    let mut lat = Vec::new();
    for (o, l, e) in results {
        ops += o;
        extra += e;
        lat.extend(l);
    }
    (ops, lat, extra)
}

/// 读 `/proc/self/io` 的某个计数（Linux；其他平台返回 0）。
fn proc_io(field: &str) -> u64 {
    let Ok(s) = std::fs::read_to_string("/proc/self/io") else {
        return 0;
    };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            return rest.trim_start_matches(':').trim().parse().unwrap_or(0);
        }
    }
    0
}

fn percentile(mut xs: Vec<u64>, p: f64) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_unstable();
    let i = (((xs.len() - 1) as f64) * p).round() as usize;
    xs[i] as f64
}

/// 打印 vLog 逐条压缩的实测指标（P2）。
///
/// 只有在实测到压缩条目时才打，未开压缩的轮次输出与历史一致。
fn report_vlog_stats(db: &DB) {
    let st = db.stats();
    // 去重口径单独打：即使没开压缩、或压缩没命中，也要能看出引用落了多少。
    if st.vlog_dedup_refs > 0 {
        eprintln!(
            "# vlog_dedup refs {} saved_bytes {}",
            st.vlog_dedup_refs, st.vlog_dedup_saved_bytes
        );
    }
    if st.vlog_cdc_values > 0 {
        eprintln!(
            "# vlog_cdc values {} chunks {} chunk_refs {} saved_bytes {}",
            st.vlog_cdc_values,
            st.vlog_cdc_chunks,
            st.vlog_cdc_chunk_refs,
            st.vlog_cdc_saved_bytes
        );
    }
    if st.vlog_delta_values > 0 {
        eprintln!(
            "# vlog_delta values {} saved_bytes {}",
            st.vlog_delta_values, st.vlog_delta_saved_bytes
        );
    }
    if st.vlog_compressed_bytes == 0 {
        return;
    }
    eprintln!(
        "# vlog_compression ratio {:.3} compressed {} uncompressed {} decompress_errors {}",
        st.vlog_compression_ratio,
        st.vlog_compressed_bytes,
        st.vlog_uncompressed_bytes,
        st.vlog_decompress_errors
    );
}

fn opts(a: &Args) -> Options {
    let mut o = Options::new(&a.db);
    o.write_buffer_bytes = a.write_buffer;
    o.block_bytes = a.block_size;
    o.bloom_bits_per_key = a.bloom_bits.max(1);
    o.inline_max_bytes = a.inline_max;
    o.vlog_enabled = a.inline_max < a.value_size; // value 超过阈值才需要 vLog
    o.sync_writes = a.sync;
    o.group_commit = a.group_commit;
    o.flush_sync = a.flush_sync;
    o.compaction_sync = a.compaction_sync;
    o.target_file_bytes = a.target_file_size;
    o.vlog_segment_bytes = a.vlog_segment;
    o.vlog_gc_threshold = a.gc_threshold;
    o.vlog_gc_min_bytes = 8 * 1024 * 1024;
    o.io_rate_limit_bytes_per_sec = a.io_rate_limit;
    // 与 RocksDB 的 `--compression_type=none` 配平
    o.level_compression = vec![a.compression; 8];
    // vLog 逐条压缩（P2）：与 SST 块压缩分开，便于四口径里单独开/关。
    o.vlog_compression = a.vlog_compression;
    o.vlog_compression_level = a.vlog_compression_level;
    o.vlog_compression_min_len = a.vlog_compression_min_len;
    // vLog 整值去重（内容感知编码，可跨段）：独立开关，可与压缩叠加。
    o.vlog_dedup = a.vlog_dedup;
    o.vlog_dedup_min_len = a.vlog_dedup_min_len;
    // vLog CDC 分块去重：独立开关，可与整值去重/压缩叠加。
    o.vlog_cdc = a.vlog_cdc;
    o.vlog_cdc_min_len = a.vlog_cdc_min_len;
    o.vlog_cdc_chunk = a.vlog_cdc_chunk;
    o.vlog_cold_compression = a.vlog_cold_compression;
    o.vlog_cdc_cold_only = a.vlog_cdc_cold_only;
    o.vlog_cdc_compress = a.vlog_cdc_compress;
    o.vlog_delta = a.vlog_delta;
    o.vlog_delta_min_len = a.vlog_delta_min_len;
    o.vlog_verify_entries = a.vlog_verify;
    o.mmap_advice = a.mmap_advice;
    o.background_compaction = a.bg_compaction;
    o.background_flush = a.bg_flush;
    o.vlog_gc_auto = a.gc_auto;
    o.compaction_threads = a.compaction_threads.max(1);
    o.write_memtables = a.write_memtables;
    o.vlog_gc_idle_ms = 200;
    o
}

fn main() {
    let a = parse_args();
    let mut vgen = ValueGen::new(a.value_pattern, a.value_size);
    eprintln!(
        "# value_pattern {} value_size {} value_zstd_ratio {:.2} (zstd -1, n=8) threads {}",
        a.value_pattern.name(),
        a.value_size,
        value_zstd_ratio(a.value_pattern, a.value_size),
        a.threads
    );

    let w0 = proc_io("write_bytes");
    let r0 = proc_io("read_bytes");
    let t0 = Instant::now();

    let (ops, lat) = match a.benchmarks.as_str() {
        "fillseq" => {
            // 与 db_bench 的 --use_existing_db=true 对齐：覆写实验（P0，见
            // docs/plans/2026-12-09-extreme-perf-plan.md M0）第 2、3 遍要复用
            // 已有库，只有第 1 遍才删库重建。
            if !a.use_existing_db {
                let _ = std::fs::remove_dir_all(&a.db);
            }
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let (pat, vsize, n) = (a.value_pattern, a.value_size, a.num);
            let (ops, lat, _) = parallel_run(a.threads, |_t, barrier| {
                let mut vgen = ValueGen::new(pat, vsize);
                let mut lat = Vec::with_capacity(n as usize);
                barrier.wait();
                for i in 0..n {
                    let k = key_of(i);
                    let s = Instant::now();
                    let v = vgen.next_value();
                    db.put(&k, v).expect("put 失败");
                    lat.push(s.elapsed().as_nanos() as u64);
                }
                (n, lat, 0)
            });
            let t = Instant::now();
            db.flush().expect("flush 失败");
            let flush_secs = t.elapsed().as_secs_f64();
            report_vlog_stats(&db);
            // close() 会再 flush + fsync（DD-064）：让 /proc/self/io 的 write_bytes
            // 包含真正落盘的量，才能和 db_bench（退出时关库）的 WA 口径对齐。
            let t = Instant::now();
            db.close().expect("close 失败");
            eprintln!(
                "# flush_secs {flush_secs:.3} close_secs {:.3}",
                t.elapsed().as_secs_f64()
            );
            (ops, lat)
        }
        "fillrandom" => {
            if !a.use_existing_db {
                let _ = std::fs::remove_dir_all(&a.db);
            }
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let (pat, vsize, n) = (a.value_pattern, a.value_size, a.num);
            let (ops, lat, _) = parallel_run(a.threads, |t, barrier| {
                let mut vgen = ValueGen::new(pat, vsize);
                let mut rng = Rng(thread_seed(0xA5A5_5A5A_C3C3_3C3C, t));
                let mut lat = Vec::with_capacity(n as usize);
                barrier.wait();
                for _ in 0..n {
                    let k = key_of(rng.below(n));
                    let s = Instant::now();
                    let v = vgen.next_value();
                    db.put(&k, v).expect("put 失败");
                    lat.push(s.elapsed().as_nanos() as u64);
                }
                (n, lat, 0)
            });
            let t = Instant::now();
            db.flush().expect("flush 失败");
            let flush_secs = t.elapsed().as_secs_f64();
            report_vlog_stats(&db);
            // close() 会再 flush + fsync（DD-064）：让 /proc/self/io 的 write_bytes
            // 包含真正落盘的量，才能和 db_bench（退出时关库）的 WA 口径对齐。
            let t = Instant::now();
            db.close().expect("close 失败");
            eprintln!(
                "# flush_secs {flush_secs:.3} close_secs {:.3}",
                t.elapsed().as_secs_f64()
            );
            (ops, lat)
        }
        "fillasync" => {
            assert_eq!(a.threads, 1, "fillasync 暂只支持 --threads 1");
            // F3 组提交专项：每 K 条 `write_async` 只等最后一次 fsync。
            // K=1 退化为"逐条同步写"，可与 `--sync 1 fillseq` 对齐比较。
            if !a.use_existing_db {
                let _ = std::fs::remove_dir_all(&a.db);
            }
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let g = a.async_group.max(1);
            let mut lat = Vec::with_capacity(a.num as usize);
            let mut pending = Vec::with_capacity(g as usize);
            let mut groups = 0u64;
            let mut wait_ns = 0u64;
            for i in 0..a.num {
                let k = key_of(i);
                let mut b = WriteBatch::new();
                b.put(&k, vgen.next_value());
                let s = Instant::now();
                let h = db.write_async(&b).expect("write_async 失败");
                lat.push(s.elapsed().as_nanos() as u64);
                pending.push(h);
                if pending.len() as u64 == g {
                    let last = pending.pop().expect("组非空");
                    let ws = Instant::now();
                    last.wait().expect("wait 失败");
                    wait_ns += ws.elapsed().as_nanos() as u64;
                    groups += 1;
                    pending.clear();
                }
            }
            if let Some(last) = pending.pop() {
                let ws = Instant::now();
                last.wait().expect("wait 失败");
                wait_ns += ws.elapsed().as_nanos() as u64;
                groups += 1;
                pending.clear();
            }
            let t = Instant::now();
            db.flush().expect("flush 失败");
            let flush_secs = t.elapsed().as_secs_f64();
            let durable = db.durable_seqno();
            let t = Instant::now();
            db.close().expect("close 失败");
            eprintln!(
                "# async_group {g} groups {groups} wait_ms {:.1} flush_secs {flush_secs:.3} close_secs {:.3} durable_seqno {durable}",
                wait_ns as f64 / 1e6,
                t.elapsed().as_secs_f64()
            );
            (a.num, lat)
        }
        "readrandom" | "readmissing" => {
            assert!(a.use_existing_db, "读测试需要 --use_existing_db 1");
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let missing = a.benchmarks == "readmissing";
            let (num, reads) = (a.num, a.reads);
            let (ops, lat, hits) = parallel_run(a.threads, |t, barrier| {
                let mut rng = Rng(thread_seed(0xDEAD_BEEF_1234_5678, t));
                let mut lat = Vec::with_capacity(reads as usize);
                let mut hit = 0u64;
                // 观测开销与 db_bench 对齐：key/value 复用缓冲，每 op 只采一次时钟。
                let mut k = Vec::with_capacity(16);
                let mut v = Vec::new();
                barrier.wait();
                let mut last = Instant::now();
                for _ in 0..reads {
                    // readmissing：从 [num, 2*num) 取，必不命中
                    let idx = if missing { num + rng.below(num) } else { rng.below(num) };
                    key_into(idx, &mut k);
                    v.clear();
                    let got = db.get_into(&k, &mut v).expect("get 失败");
                    let now = Instant::now();
                    lat.push((now - last).as_nanos() as u64);
                    last = now;
                    if got {
                        hit += 1;
                    }
                }
                (reads, lat, hit)
            });
            eprintln!("# 命中 {hits}/{ops}");
            (ops, lat)
        }
        "seekrandom" => {
            assert!(a.use_existing_db, "读测试需要 --use_existing_db 1");
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let (num, reads, nexts) = (a.num, a.reads, a.seek_nexts);
            let (ops, lat, got) = parallel_run(a.threads, |t, barrier| {
                let mut rng = Rng(thread_seed(0x1234_5678_9ABC_DEF0, t));
                let mut lat = Vec::with_capacity(reads as usize);
                let mut got = 0u64;
                barrier.wait();
                for _ in 0..reads {
                    let start = rng.below(num);
                    let s = Instant::now();
                    // 顺序读 seek_nexts 条：用 scan_range 表达"从某 key 起的一段"
                    let lo = key_of(start);
                    let hi = key_of((start + nexts).min(num));
                    let rows = db.scan_range(&lo, &hi).expect("scan_range 失败");
                    got += rows.len() as u64;
                    lat.push(s.elapsed().as_nanos() as u64);
                }
                (reads, lat, got)
            });
            eprintln!("# 扫描到 {got} 条（目标 {}）", ops * nexts);
            (ops, lat)
        }
        "gc" => {
            assert_eq!(a.threads, 1, "gc 暂只支持 --threads 1");
            // S5：GC 单轮耗时。需要已有库（`--use_existing_db 1`），用来对比
            // "逐条探测两遍" 与 "一遍判活 + 位图" 的差距。
            assert!(a.use_existing_db, "gc 测试需要 --use_existing_db 1");
            let db = DB::open(opts(&a)).expect("打开 DB 失败");
            let t = Instant::now();
            let out = db.gc_once().expect("gc_once 失败");
            let gc_secs = t.elapsed().as_secs_f64();
            let (scanned, moved, moved_bytes, freed) = match out {
                Some(o) => (
                    o.scanned_entries,
                    o.moved_entries,
                    o.moved_bytes,
                    o.freed_bytes,
                ),
                None => (0, 0, 0, 0),
            };
            eprintln!(
                "# gc_secs {gc_secs:.3} scanned {scanned} moved {moved} moved_bytes {moved_bytes} freed {freed}"
            );
            let t = Instant::now();
            db.close().expect("close 失败");
            eprintln!("# close_secs {:.3}", t.elapsed().as_secs_f64());
            (1, vec![(gc_secs * 1e9) as u64])
        }
        other => {
            eprintln!("不支持的 benchmark: {other}");
            std::process::exit(2);
        }
    };

    let secs = t0.elapsed().as_secs_f64().max(1e-9);
    let w1 = proc_io("write_bytes");
    let r1 = proc_io("read_bytes");
    println!(
        "BENCH\t{}\tops\t{}\tsecs\t{:.3}\tops_per_s\t{:.0}\tp50_us\t{:.1}\tp99_us\t{:.1}\tp999_us\t{:.1}\tmax_us\t{:.1}\tread_bytes\t{}\twrite_bytes\t{}",
        a.benchmarks,
        ops,
        secs,
        ops as f64 / secs,
        percentile(lat.clone(), 0.50) / 1000.0,
        percentile(lat.clone(), 0.99) / 1000.0,
        percentile(lat.clone(), 0.999) / 1000.0,
        percentile(lat, 1.0) / 1000.0,
        r1.saturating_sub(r0),
        w1.saturating_sub(w0),
    );
}
