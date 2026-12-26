//! vLog 读取器（05 篇 §4、01 篇 §5.1）。
//!
//! # 读一次 value 的三步
//!
//! 1. 读 11B entry 头，拿到 `klen` / `vlen`；
//! 2. 按 `klen + vlen + pad` 读完整 entry；
//! 3. [`parse_entry`] 校验 CRC 与 4B 对齐，再比对 `vlen` 与 `ValueRef.len`。
//!
//! 第 3 步的 CRC **每次读都验**（01 篇 §5.1：防御位翻转）。校验失败返回
//! [`VlogError::Corrupt`]，只影响这一个 key，不传染全库（§9.4）。
//!
//! # 为什么用 pread 而不是 mmap
//!
//! 08 篇的热窗口 mmap 是**性能优化**（省掉一次内核拷贝），不是语义要求。
//! P3 先用 pread 把语义做对；窗口管理（≤64 个 × 64MB + SIGBUS 规避）在 P4
//! 与限速一起接入（DD-035）。
//!
//! # 文件句柄缓存
//!
//! 段文件打开后缓存在 `Mutex<HashMap>` 里（段数远小于 SST 文件数，且都在
//! `vlog_segment_bytes` 上限内），避免每读一次就 open 一次。

use crate::core_lock::CoreLock;
use crate::io::{IoBackend, IoErrorKind, MappedBytes, OpenOpts, UnifiedFile};
use crate::types::vlog_entry::{
    decode_value_into, padding_for, parse_entry, parse_entry_verified, ParsedVlogEntry,
    VLOG_HEADER_SIZE,
};
use crate::vlog::segment::{segment_file_name, SegmentPolicy};
use crate::vlog::verified::{VerifiedSet, SKIP_CRC_MIN_LEN};
use crate::vlog::{RawEntry, VlogError};
use crate::types::fast_hash::FastHashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 读计数分片数（每片独占一条缓存行，避免多线程读同一原子）。
const READ_STAT_SHARDS: usize = 64;

#[repr(align(64))]
struct PaddedU64(AtomicU64);

thread_local! {
    /// 当前线程的读计数槽位（按线程固定，只碰自己那条缓存行）。
    static READ_STAT_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    /// 读路径采样状态：`(reader_id, 采样计数, 是否走单线程 pread 快路径)`。
    static READ_MODE_SAMPLE: std::cell::Cell<(u64, u32, bool)> =
        const { std::cell::Cell::new((u64::MAX, 0, false)) };
    /// pread 单条 entry 的线程局部缓冲（避免每读一次分配 + 清零 4KB）。
    static PREAD_BUF: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// 每个 `VlogReader` 的唯一 id（避免线程局部采样状态跨实例复用）。
static NEXT_VLOG_READER_ID: AtomicU64 = AtomicU64::new(0);

fn read_stat_slot() -> usize {
    READ_STAT_SLOT.with(|c| {
        let v = c.get();
        if v != usize::MAX {
            return v;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = (NEXT.fetch_add(1, Ordering::Relaxed) as usize) % READ_STAT_SHARDS;
        c.set(id);
        id
    })
}

fn sharded_counters() -> Box<[PaddedU64]> {
    (0..READ_STAT_SHARDS)
        .map(|_| PaddedU64(AtomicU64::new(0)))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// 已验证 entry 集合的默认条目上限（约 1MB 内存）。
///
/// 见 `vlog::verified` 与 DD-088：只记"验过了"这个事实，不缓存 value 副本。
pub const VERIFIED_CAPACITY: usize = 65_536;

/// 默认缓存的段句柄/mmap 上限（fd 与虚拟映射都有界）。
///
/// 段数超过上限时按近似 LRU 淘汰最久未打开的段：释放 fd 与 mmap，
/// 之后读该段会自动重新打开/映射（只影响性能，不影响正确性）。
pub const OPEN_SEGMENTS_MAX: usize = 256;

/// 段文件句柄缓存条目：句柄 + 最近使用序号（LRU 淘汰用）。
struct FileSlot {
    file: Arc<dyn UnifiedFile>,
    tick: AtomicU64,
}

/// 段内存映射缓存条目：映射 + 最近使用序号（LRU 淘汰用）。
struct MapSlot {
    map: Arc<dyn MappedBytes>,
    tick: AtomicU64,
}

/// vLog 读取器。
pub struct VlogReader {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    /// seg_id → 已打开的文件（句柄缓存，受 [`Self::open_segments_max`] 限制）。
    cache: Mutex<FastHashMap<u32, FileSlot>>,
    /// 读取次数与字节数（指标用）。
    ///
    /// 分片计数（每线程固定一个对齐槽位）：点查每读一次都要记，单原子在
    /// 多线程下会变成热点缓存行。
    reads: Box<[PaddedU64]>,
    read_bytes: Box<[PaddedU64]>,
    /// seg_id → 只读内存映射（N1，见 DD-087）。
    ///
    /// 只缓存 `Some`：后端不支持 mmap（`FaultyFs`/`io_uring`）或文件为空时
    /// 不缓存，下次读再试 —— 这样活跃段刚创建时不会把"空文件"永久钉在缓存里。
    ///
    /// 用 `CoreLock`（每线程读计数槽位）代替 `RwLock`：点查快路径持读守卫
    /// 直接借用映射字节，既不抢共享读计数缓存行，也不再每次 `Arc::clone`。
    maps: CoreLock<FastHashMap<u32, MapSlot>>,
    /// 段句柄 / mmap 各自的条目上限；`0` = 不限（旧行为）。
    open_segments_max: usize,
    /// LRU 时钟（单调递增；只在打开/建映射等慢路径上推进）。
    lru_clock: AtomicU64,
    /// 建映射时施加的预读建议（S3）。
    map_advice: crate::io::MapAdvice,
    /// **已验证 entry 集合**（方案 1 的正确形态，见 DD-088）。
    verified: VerifiedSet,
    /// 解压失败次数（`vlog_decompress_errors` 指标）。
    decompress_errors: AtomicU64,
    /// 单读线程判定用：最近活跃的读线程槽位位图（每线程每 256 次读采样登记一次）。
    reader_slots: AtomicU64,
    /// 本 reader 实例的唯一 id。
    reader_id: u64,
}

impl std::fmt::Debug for VlogReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VlogReader")
            .field("dir", &self.dir)
            .field(
                "cached_segments",
                // LOCK-ORDER: L6 vlog-read
                &self.cache.lock().map(|c| c.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl VlogReader {
    pub fn new(io: Arc<dyn IoBackend>, dir: impl Into<PathBuf>) -> Self {
        VlogReader {
            io,
            dir: dir.into(),
            cache: Mutex::new(FastHashMap::default()),
            reads: sharded_counters(),
            read_bytes: sharded_counters(),
            maps: CoreLock::new(FastHashMap::default()),
            open_segments_max: OPEN_SEGMENTS_MAX,
            lru_clock: AtomicU64::new(0),
            map_advice: crate::io::MapAdvice::WillNeed,
            verified: VerifiedSet::new(VERIFIED_CAPACITY),
            decompress_errors: AtomicU64::new(0),
            reader_slots: AtomicU64::new(0),
            reader_id: NEXT_VLOG_READER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 读取 `(seg_id, offset, len)` 处的 value。
    pub fn get(&self, seg_id: u32, offset: u64, len: u32) -> Result<Vec<u8>, VlogError> {
        let mut out = Vec::new();
        self.get_into(seg_id, offset, len, &mut out)?;
        Ok(out)
    }

    /// 把 `(seg_id, offset, len)` 处的 value **追加**进调用方缓冲。
    ///
    /// 扫描热路径用它省掉每行一次 `Vec` 分配：值直接拷进跨行复用的输出缓冲。
    pub fn get_into(
        &self,
        seg_id: u32,
        offset: u64,
        len: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), VlogError> {
        // **单读线程优先 pread 快路径**：整文件随机读时，每条读几乎都落在尚未进入
        // 本进程页表的新页上，mmap 要付一次 minor fault（~1µs，冷 T1 采样里内核
        // 页错误占 ~30%）。read/pread 直接从页缓存拷到线程局部缓冲，不装 PTE，
        // 单线程 T1 实测快约 1.5×。多个读线程共享页表后 fault 成本被摊薄，此时
        // mmap 的零 syscall 更优 ⇒ 检测到多个活跃读线程就自动切回下面的 mmap 快路径。
        if self.prefer_pread_single() {
            return self.get_pread_fast(seg_id, offset, len, out);
        }
        // **快路径：直接从内存映射读**（N1，见 DD-087）。
        //
        // 为什么这是最大的一笔：实测随机位 pread(4KB) ≈ 959ns，而 mmap 之后
        // 同一次读只是内存访问 ≈ 100ns。零拷贝（省掉那次 `to_vec`）只值 42ns，
        // 所以真正该做的是 mmap，而不是零拷贝。
        // 快路径：映射命中且是普通单条时在 maps 读守卫内直接借用完成，
        // 零 `Arc::clone`、零共享读计数 RMW。引用/增量/分块走下面通用路径。
        {
            // LOCK-ORDER: L6 vlog-read
            let maps = self.maps.read();
            if let Some(slot) = maps.get(&seg_id) {
                if let Some(()) =
                    self.read_mapped_plain(slot.map.as_ref(), seg_id, offset, len, out)?
                {
                    return Ok(());
                }
            }
        }
        if let Some(map) = self.map_of(seg_id) {
            if self.read_mapped_into(map.as_ref(), seg_id, offset, len, out)? {
                return Ok(());
            }
            // 映射没覆盖到（活跃段刚追加）⇒ 落到 pread 路径，保证正确性。
        }
        let file = self.open_segment(seg_id)?;

        // **一次 pread 读完整条 entry**（N0 优化，见 DD-087）。
        //
        // 旧实现读两次：先读 11 字节头拿到 klen，再读整条。那是**两次 syscall
        // 加两次分配**，而 `vlen` 本来就从 `ValueRef` 已知，只有 `klen` 未知。
        //
        // 做法：多读 `KEY_PREFIX` 字节的 key 前缀。只要 klen ≤ KEY_PREFIX，
        // 第一次就把整条读全了（我们的基准键是 13 字节，远小于 64）。
        // key 更长时退回补读一次 —— 正确性不受影响，只是那条路径仍是 2 次读。
        const KEY_PREFIX: usize = 64;
        // 4 字节对齐 ⇒ padding 最多 3 字节（`padding_for`）。
        const PAD_MAX: usize = 3;
        let want = VLOG_HEADER_SIZE + KEY_PREFIX + len as usize + PAD_MAX;
        let buf = file.pread(offset, want)?;
        if buf.len() < VLOG_HEADER_SIZE {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: entry 头不足（{} 字节）",
                buf.len()
            )));
        }
        let klen = u16::from_le_bytes([buf[5], buf[6]]) as usize;
        let vlen = u32::from_le_bytes([buf[7], buf[8], buf[9], buf[10]]) as usize;
        if vlen as u32 != len {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: ValueRef.len={len} 与 entry vlen={vlen} 不一致"
            )));
        }
        let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);

        // 快路径：第一次已经读全；慢路径：key 比前缀长，补读剩余部分。
        let tail;
        let entry: &[u8] = if total <= buf.len() {
            &buf[..total]
        } else {
            tail = file.pread_all(offset, total)?;
            &tail[..]
        };
        // CRC + 对齐 + 长度校验
        let (parsed, already) = self.parse_entry_cached(entry, seg_id, offset, len)?;
        if parsed.key.len() != klen || parsed.value.len() != vlen {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 解析出的 klen/vlen 与头部不符"
            )));
        }
        self.note_read(total);
        // 压缩条目在这里解压回逻辑值；引用条目在这里跟随段内引用（DD-101）。
        self.materialize_into(None, seg_id, offset, &parsed, out)?;
        if !already {
            self.verified.insert(seg_id, offset);
        }
        Ok(())
    }

    /// 当前是否只有一个活跃读线程（决定走 pread 还是 mmap 快路径）。
    ///
    /// 每线程每 256 次读采样一次：把自己的槽位登记进位图，若位图只有自己这一位
    /// 就判定单线程。单线程全程命中判定（每读仅一次 thread_local Cell 读写）；
    /// 多线程时各线程在最初 ≤256 次读内陆续登记，随后都切回 mmap。
    #[inline]
    fn prefer_pread_single(&self) -> bool {
        READ_MODE_SAMPLE.with(|c| {
            let (id, n, mode) = c.get();
            if id == self.reader_id && (n & 0xFF) != 0 {
                c.set((id, n + 1, mode));
                return mode;
            }
            let slot = read_stat_slot();
            let bit = 1u64 << slot;
            self.reader_slots.fetch_or(bit, Ordering::Relaxed);
            let pread = self.reader_slots.load(Ordering::Relaxed) == bit;
            c.set((self.reader_id, 1, pread));
            pread
        })
    }

    /// 单线程 pread 快路径：线程局部缓冲 + 一次 `pread_into`，不分配不清零。
    ///
    /// 语义与下方通用 pread 路径完全一致（同一个 `parse_entry_cached` +
    /// `materialize_into`）；差别只在缓冲复用与跳过 mmap。
    fn get_pread_fast(
        &self,
        seg_id: u32,
        offset: u64,
        len: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), VlogError> {
        let file = self.open_segment(seg_id)?;
        const KEY_PREFIX: usize = 64;
        const PAD_MAX: usize = 3;
        let want = VLOG_HEADER_SIZE + KEY_PREFIX + len as usize + PAD_MAX;
        PREAD_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            if buf.len() < want {
                buf.resize(want, 0);
            }
            let got = file.pread_into(offset, &mut buf[..want])?;
            let raw = &buf[..got];
            if raw.len() < VLOG_HEADER_SIZE {
                return Err(VlogError::Corrupt(format!(
                    "seg {seg_id} off {offset}: entry 头不足（{} 字节）",
                    raw.len()
                )));
            }
            let klen = u16::from_le_bytes([raw[5], raw[6]]) as usize;
            let vlen = u32::from_le_bytes([raw[7], raw[8], raw[9], raw[10]]) as usize;
            if vlen as u32 != len {
                return Err(VlogError::Corrupt(format!(
                    "seg {seg_id} off {offset}: ValueRef.len={len} 与 entry vlen={vlen} 不一致"
                )));
            }
            let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);
            let tail;
            let entry: &[u8] = if total <= raw.len() {
                &raw[..total]
            } else {
                tail = file.pread_all(offset, total)?;
                &tail[..]
            };
            let (parsed, already) = self.parse_entry_cached(entry, seg_id, offset, len)?;
            if parsed.key.len() != klen || parsed.value.len() != vlen {
                return Err(VlogError::Corrupt(format!(
                    "seg {seg_id} off {offset}: 解析出的 klen/vlen 与头部不符"
                )));
            }
            self.note_read(total);
            self.materialize_into(None, seg_id, offset, &parsed, out)?;
            if !already {
                self.verified.insert(seg_id, offset);
            }
            Ok(())
        })
    }

    /// 记一次读：分片计数，只碰当前线程自己的缓存行。
    #[inline]
    fn note_read(&self, total: usize) {
        let slot = read_stat_slot();
        self.reads[slot].0.fetch_add(1, Ordering::Relaxed);
        self.read_bytes[slot].0.fetch_add(total as u64, Ordering::Relaxed);
    }

    /// 映射命中的普通单条快路径。
    ///
    /// 返回 `Ok(Some(()))` 表示已完成；`Ok(None)` 表示应交给通用路径
    /// （需要重入 `maps` 的引用/增量/分块，或映射未覆盖到）。
    fn read_mapped_plain(
        &self,
        map: &dyn MappedBytes,
        seg_id: u32,
        offset: u64,
        len: u32,
        out: &mut Vec<u8>,
    ) -> Result<Option<()>, VlogError> {
        let Ok(off) = usize::try_from(offset) else {
            return Ok(None);
        };
        let Some(hdr) = map.slice(off, VLOG_HEADER_SIZE) else {
            return Ok(None);
        };
        if hdr[4] & crate::types::vlog_entry::VLOG_META_READER_MASK != 0 {
            return Ok(None);
        }
        let klen = u16::from_le_bytes([hdr[5], hdr[6]]) as usize;
        let vlen = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]) as usize;
        if vlen as u32 != len {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: ValueRef.len={len} 与 entry vlen={vlen} 不一致"
            )));
        }
        let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);
        let Some(entry) = map.slice(off, total) else {
            return Ok(None);
        };
        let (parsed, already) = self.parse_entry_cached(entry, seg_id, offset, len)?;
        if parsed.key.len() != klen || parsed.value.len() != vlen {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 解析出的 klen/vlen 与头部不符"
            )));
        }
        self.note_read(total);
        self.materialize_value(seg_id, offset, &parsed, out)?;
        if !already {
            self.verified.insert(seg_id, offset);
        }
        Ok(Some(()))
    }

    /// 解出一条 entry 的**逻辑值**：普通条目直接解码，引用/分块条目分别解析。
    ///
    /// 三种"需要 reader"的形态：
    /// - **整值引用**（[`VLOG_META_DEDUP_REF`]）：值区 12 字节
    ///   `[logical_len][seg_id][target_off]`，换成目标条目的真实值（可跨段）；
    /// - **分块表**（[`VLOG_META_DEDUP_CHUNKS`]）：逐块取回再按序拼接；
    /// - **块条目**（[`VLOG_META_DEDUP_BLOCK`]）：不是用户值，读到这里直接报错。
    ///
    /// 三条防线：
    /// - 同段目标必须在本条**前方**（`target_off < offset`）⇒ 排除自指；
    /// - 目标自身不能是引用 ⇒ 不支持引用链，避免任意深度跳转；
    /// - 目标解出的长度必须等于声明的 `logical_len`（分块表还要求每块长度与
    ///   描述一致）⇒ 偏移错位/段被误删立刻报错。
    fn materialize_into(
        &self,
        map: Option<&dyn MappedBytes>,
        seg_id: u32,
        offset: u64,
        parsed: &ParsedVlogEntry<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), VlogError> {
        if parsed.is_block() {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 块条目不是用户值"
            )));
        }
        if parsed.is_delta() {
            return self.materialize_delta(map, seg_id, offset, parsed, out);
        }
        if !parsed.is_dedup_ref() {
            return self.materialize_value(seg_id, offset, parsed, out);
        }
        let (logical_len, target_seg, target_off) = parsed.dedup_ref()?;
        if target_seg == seg_id && target_off as u64 >= offset {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 引用目标 {target_off} 不在前方"
            )));
        }
        let target_map = if target_seg == seg_id {
            None
        } else {
            self.map_of(target_seg)
        };
        // 跨段时必须用**目标段**的映射；目标段没有映射就走 pread，
        // 绝不能拿源段的映射去套目标偏移（会读到错位的字节）。
        let read_map = if target_seg == seg_id {
            map
        } else {
            target_map.as_deref()
        };
        let entry = self.read_entry_at(read_map, target_seg, target_off as u64)?;
        let target = parse_entry(&entry, 0)?;
        if target.is_dedup_ref() {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 引用目标 ({target_seg},{target_off}) 自身也是引用（不支持引用链）"
            )));
        }
        if target.is_block() {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 引用目标 ({target_seg},{target_off}) 是块条目"
            )));
        }
        let start = out.len();
        // 目标允许是 delta（引用 → delta → 普通基值，最多两跳；delta 基值禁止再解引用，无环）。
        let res = if target.is_delta() {
            self.materialize_delta(read_map, target_seg, target_off as u64, &target, out)
        } else {
            self.materialize_value(target_seg, target_off as u64, &target, out)
        };
        if let Err(e) = res {
            out.truncate(start);
            return Err(e);
        }
        let got = (out.len() - start) as u64;
        if got != logical_len {
            out.truncate(start);
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: 引用声明 {logical_len} 字节，目标解出 {got} 字节"
            )));
        }
        Ok(())
    }

    /// 解码 delta（前缀增量）条目（P2-②）。
    ///
    /// 值区 = `[logical_len][base_seg][base_off][prefix_len][suffix]`，逻辑值等于
    /// 基值前 `prefix_len` 字节 + `suffix`。基值必须是**未压缩且非引用/分块/增量**的
    /// 普通条目（不允许链式）；同段时要求 `base_off < offset`。
    fn materialize_delta(
        &self,
        map: Option<&dyn MappedBytes>,
        seg_id: u32,
        offset: u64,
        parsed: &ParsedVlogEntry<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), VlogError> {
        let (logical_len, base_seg, base_off, prefix_len, suffix) = parsed.delta_ref()?;
        if base_seg == seg_id && base_off as u64 >= offset {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: delta 基值 {base_off} 不在前方"
            )));
        }
        let base_map = if base_seg == seg_id {
            None
        } else {
            self.map_of(base_seg)
        };
        let read_map = if base_seg == seg_id {
            map
        } else {
            base_map.as_deref()
        };
        let entry = self.read_entry_at(read_map, base_seg, base_off as u64)?;
        let base = parse_entry(&entry, 0)?;
        if base.meta
            & (crate::types::vlog_entry::VLOG_META_READER_MASK
                | crate::types::vlog_entry::VLOG_META_COMPRESSED)
            != 0
        {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: delta 基值 ({base_seg},{base_off}) 必须是未压缩普通条目"
            )));
        }
        if base.value.len() < prefix_len {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: delta 前缀 {prefix_len} 超出基值长度 {}",
                base.value.len()
            )));
        }
        let start = out.len();
        out.extend_from_slice(&base.value[..prefix_len]);
        out.extend_from_slice(suffix);
        if (out.len() - start) as u64 != logical_len {
            let got = out.len() - start;
            out.truncate(start);
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: delta 声明 {logical_len} 字节，拼出 {got} 字节"
            )));
        }
        Ok(())
    }

    /// 解码"值本体"（未压缩 / 压缩 / 分块表）；**不**处理整值引用。
    fn materialize_value(
        &self,
        seg_id: u32,
        offset: u64,
        parsed: &ParsedVlogEntry<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), VlogError> {
        if parsed.is_chunked() {
            let (logical_len, chunks) = parsed.chunk_table()?;
            let start = out.len();
            for c in &chunks {
                let block = self.read_block(c.seg_id, c.off as u64)?;
                if block.len() != c.len as usize {
                    out.truncate(start);
                    return Err(VlogError::Corrupt(format!(
                        "seg {seg_id} off {offset}: 块 ({},{}) 声明 {} 字节，实际 {} 字节",
                        c.seg_id,
                        c.off,
                        c.len,
                        block.len()
                    )));
                }
                out.extend_from_slice(&block);
            }
            let got = (out.len() - start) as u64;
            if got != logical_len {
                out.truncate(start);
                return Err(VlogError::Corrupt(format!(
                    "seg {seg_id} off {offset}: 分块表声明 {logical_len} 字节，拼出 {got} 字节"
                )));
            }
            return Ok(());
        }
        if let Err(e) = decode_value_into(parsed, out) {
            self.note_decode_err(&e);
            return Err(e.into());
        }
        Ok(())
    }

    /// 读回一个 CDC 块条目的字节（块是原样存的；也接受与整值共享指纹时的普通条目）。
    fn read_block(&self, seg_id: u32, off: u64) -> Result<Vec<u8>, VlogError> {
        let map = self.map_of(seg_id);
        let entry = self.read_entry_at(map.as_deref(), seg_id, off)?;
        let p = parse_entry(&entry, 0)?;
        if p.is_dedup_ref() || p.is_chunked() || p.is_delta() {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {off}: 块条目不能是引用/分块表/增量"
            )));
        }
        if p.is_block() {
            if p.is_compressed() {
                let mut buf = Vec::new();
                if let Err(e) = decode_value_into(&p, &mut buf) {
                    self.note_decode_err(&e);
                    return Err(e.into());
                }
                return Ok(buf);
            }
            return Ok(p.value.to_vec());
        }
        let mut buf = Vec::new();
        if let Err(e) = decode_value_into(&p, &mut buf) {
            self.note_decode_err(&e);
            return Err(e.into());
        }
        Ok(buf)
    }

    /// 读**同段**任意偏移处的一条完整 entry（跟随引用时用）。
    ///
    /// 有映射就从映射拷（引用通常落在同一段的热区，省一次 syscall）；
    /// 否则先读 11 字节头拿 `klen`，再读整条。
    fn read_entry_at(
        &self,
        map: Option<&dyn MappedBytes>,
        seg_id: u32,
        off: u64,
    ) -> Result<Vec<u8>, VlogError> {
        let from_map = map.and_then(|m| {
            let o = usize::try_from(off).ok()?;
            let hdr = m.slice(o, VLOG_HEADER_SIZE)?;
            let klen = u16::from_le_bytes([hdr[5], hdr[6]]) as usize;
            let vlen = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]) as usize;
            let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);
            m.slice(o, total).map(|s| s.to_vec())
        });
        if let Some(buf) = from_map {
            return Ok(buf);
        }
        let file = self.open_segment(seg_id)?;
        let header = file.pread(off, VLOG_HEADER_SIZE)?;
        if header.len() < VLOG_HEADER_SIZE {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {off}: 引用目标头不足"
            )));
        }
        let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
        let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
        let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);
        let buf = file.pread_all(off, total)?;
        if buf.len() != total {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {off}: 引用目标只有 {} 字节，期望 {total}",
                buf.len()
            )));
        }
        Ok(buf)
    }

    /// 解析 entry：值够大且**已经校验过**就跳过 CRC。
    ///
    /// 返回 `(解析结果, 是否本来就已校验)`。
    fn parse_entry_cached<'a>(
        &self,
        entry: &'a [u8],
        seg_id: u32,
        offset: u64,
        len: u32,
    ) -> Result<(ParsedVlogEntry<'a>, bool), VlogError> {
        // 小值不查集合：CRC 本身就只要约 10ns，查集合（锁 + 哈希）反而更亏。
        if len >= SKIP_CRC_MIN_LEN && self.verified.contains(seg_id, offset) {
            return Ok((parse_entry_verified(entry, 0)?, true));
        }
        Ok((parse_entry(entry, 0)?, false))
    }

    /// 解压失败次数（`vlog_decompress_errors`）。
    pub fn decompress_errors(&self) -> u64 {
        self.decompress_errors.load(Ordering::Relaxed)
    }

    /// 记一次"能过 CRC 但解不开"：这不是 CRC 错，而是载荷/构建裁剪问题。
    fn note_decode_err(&self, e: &crate::types::DecodeError) {
        if matches!(
            e,
            crate::types::DecodeError::DecompressFailed { .. }
                | crate::types::DecodeError::CompressionUnavailable { .. }
        ) {
            self.decompress_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 设置已验证集合的容量（0 = 关闭）。必须在开始读之前调用。
    pub fn set_verified_capacity(&mut self, capacity: usize) {
        self.verified = VerifiedSet::new(capacity);
    }

    /// 设置建映射时的预读建议（S3）。必须在开始读之前调用。
    pub fn set_map_advice(&mut self, advice: crate::io::MapAdvice) {
        self.map_advice = advice;
    }

    /// 设置段句柄 / mmap 缓存上限（`0` = 不限）；必须在共享给读线程前调用。
    pub fn set_open_segments_max(&mut self, max: usize) {
        self.open_segments_max = max;
    }

    /// 当前段句柄 / mmap 缓存上限。
    pub fn open_segments_max(&self) -> usize {
        self.open_segments_max
    }

    /// 因已校验而跳过 CRC 的次数。
    pub fn crc_skipped(&self) -> u64 {
        self.verified.skipped()
    }

    /// 已验证集合的条目数。
    pub fn verified_len(&self) -> usize {
        self.verified.len()
    }

    /// 从映射里读一条 entry，映射没覆盖到时返回 `Ok(false)`（应回退 pread），
    /// 其余错误照常上抛。
    fn read_mapped_into(
        &self,
        map: &dyn MappedBytes,
        seg_id: u32,
        offset: u64,
        len: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, VlogError> {
        let Ok(off) = usize::try_from(offset) else {
            return Ok(false);
        };
        let Some(hdr) = map.slice(off, VLOG_HEADER_SIZE) else {
            return Ok(false);
        };
        let klen = u16::from_le_bytes([hdr[5], hdr[6]]) as usize;
        let vlen = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]) as usize;
        if vlen as u32 != len {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: ValueRef.len={len} 与 entry vlen={vlen} 不一致"
            )));
        }
        let total = VLOG_HEADER_SIZE + klen + vlen + padding_for(klen, vlen);
        let Some(entry) = map.slice(off, total) else {
            return Ok(false); // 映射短了，回退 pread
        };
        let (parsed, already) = self.parse_entry_cached(entry, seg_id, offset, len)?;
        self.note_read(total);
        self.materialize_into(Some(map), seg_id, offset, &parsed, out)?;
        if !already {
            self.verified.insert(seg_id, offset);
        }
        Ok(true)
    }

    /// 连 key 一起读（GC 扫描用）。
    pub fn get_entry(&self, seg_id: u32, offset: u64) -> Result<(Vec<u8>, Vec<u8>), VlogError> {
        let file = self.open_segment(seg_id)?;
        let header = file.pread(offset, VLOG_HEADER_SIZE)?;
        if header.len() < VLOG_HEADER_SIZE {
            return Err(VlogError::Corrupt(format!(
                "seg {seg_id} off {offset}: entry 头不足"
            )));
        }
        let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
        let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
        let total = 4 + 7 + klen + vlen + padding_for(klen, vlen);
        let buf = file.pread_all(offset, total)?;
        let parsed = parse_entry(&buf, 0)?;
        let mut value = Vec::new();
        self.materialize_into(None, seg_id, offset, &parsed, &mut value)?;
        Ok((parsed.key.to_vec(), value))
    }

    /// 顺序遍历一个段（GC 的"收集 live offsets"阶段用）。
    ///
    /// 返回 `(offset, key, value)` 列表；遇到无法解析的 entry 就停在最后一个
    /// 完整 entry（与 WAL 的尾部处理一致）。
    pub fn scan_segment(
        &self,
        seg_id: u32,
        committed_len: u64,
    ) -> Result<Vec<RawEntry>, VlogError> {
        let file = self.open_segment(seg_id)?;
        let mut out = Vec::new();
        let mut off = 0u64;
        while off + VLOG_HEADER_SIZE as u64 <= committed_len {
            let header = match file.pread(off, VLOG_HEADER_SIZE) {
                Ok(h) if h.len() == VLOG_HEADER_SIZE => h,
                _ => break,
            };
            let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
            let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
            let total = (4 + 7 + klen + vlen + padding_for(klen, vlen)) as u64;
            if off + total > committed_len {
                break; // 尾部不完整
            }
            let buf = match file.pread(off, total as usize) {
                Ok(b) if b.len() as u64 == total => b,
                _ => break,
            };
            match parse_entry(&buf, 0) {
                Ok(e) => {
                    // 块条目（CDC 去重块）不是用户条目：跳过回调（GC 判活按 key 探测
                    // 会把它当垃圾，整段回收由 in-degree=0 决定，见方案文档）。
                    if e.is_block() {
                        off += e.total_len as u64;
                        continue;
                    }
                    let mut value = Vec::new();
                    if self
                        .materialize_into(None, seg_id, off, &e, &mut value)
                        .is_err()
                    {
                        break; // 解压/引用失败：与 CRC 错同样处理，后续不可信
                    }
                    out.push(RawEntry {
                        offset: off,
                        total_len: e.total_len,
                        vlen: e.value.len() as u32,
                        key: e.key.to_vec(),
                        value,
                    });
                    off += total;
                }
                Err(_) => break, // CRC 错：后续不可信
            }
        }
        Ok(out)
    }

    /// 流式扫描：逐条回调，**不把整段读进内存**。
    ///
    /// `scan_segment` 会把整段所有 key+value 收进 `Vec`；对 512MB 的段就是
    /// 512MB 峰值内存，GC 一跑就顶满 RSS（长稳实测 3MB → 331MB）。GC 只需要
    /// 「逐条判定存活」与「把存活条目搬到新段」，因此改成回调式：峰值内存
    /// = 单条 entry 大小。
    ///
    /// 返回扫描到的条目数。遇到 CRC 错或尾部不完整即停止（与 `scan_segment` 一致）。
    ///
    /// 回调参数：`(段内偏移, 整条物理字节数, 值区物理字节数, key, 逻辑值)`。
    /// GC 判活必须用**物理** `vlen` 构造 `ValueRef`：压缩条目的逻辑值比落盘
    /// 值区更大，拿它算出来的 ref 与 SST 里记的对不上，会把活条目当垃圾删掉。
    pub fn scan_segment_streaming<F>(
        &self,
        seg_id: u32,
        committed_len: u64,
        mut f: F,
    ) -> Result<u64, VlogError>
    where
        F: FnMut(u64, usize, u32, &[u8], &[u8]) -> Result<(), VlogError>,
    {
        let file = self.open_segment(seg_id)?;
        let mut count = 0u64;
        let mut off = 0u64;
        // 跨条目复用：压缩条目解压到临时缓冲，避免每条一次分配。
        let mut value = Vec::new();
        while off + VLOG_HEADER_SIZE as u64 <= committed_len {
            let header = match file.pread(off, VLOG_HEADER_SIZE) {
                Ok(h) if h.len() == VLOG_HEADER_SIZE => h,
                _ => break,
            };
            let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
            let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
            let total = (4 + 7 + klen + vlen + padding_for(klen, vlen)) as u64;
            if off + total > committed_len {
                break; // 尾部不完整
            }
            let buf = match file.pread(off, total as usize) {
                Ok(b) if b.len() as u64 == total => b,
                _ => break,
            };
            match parse_entry(&buf, 0) {
                Ok(e) => {
                    // 块条目（CDC 去重块）：跳过回调，理由见 `scan_segment_streaming`。
                    if e.is_block() {
                        off += e.total_len as u64;
                        continue;
                    }
                    value.clear();
                    if self
                        .materialize_into(None, seg_id, off, &e, &mut value)
                        .is_err()
                    {
                        break; // 解压/引用失败：与 CRC 错同样处理，后续不可信
                    }
                    f(off, e.total_len, e.value.len() as u32, e.key, &value)?;
                    count += 1;
                    off += e.total_len as u64;
                }
                Err(_) => break, // CRC 错：后续不可信
            }
        }
        Ok(count)
    }

    /// 重启后重建去重索引用：扫描段内所有可独立索引的条目（P1-③）。
    ///
    /// 回调参数：`(段内偏移, meta, key, 用于指纹的逻辑值)`。
    /// 覆盖普通值、压缩值（解压为逻辑值）与 CDC 块（原样值）；
    /// 跳过引用条目、分块表与 delta 条目（它们本身不承载独立值指纹，
    /// 跳过只影响命中率不影响正确性）。返回扫描到的条目数。
    pub fn scan_segment_for_index<F>(
        &self,
        seg_id: u32,
        committed_len: u64,
        mut f: F,
    ) -> Result<u64, VlogError>
    where
        F: FnMut(u64, u8, &[u8], &[u8]) -> Result<(), VlogError>,
    {
        let file = self.open_segment(seg_id)?;
        let mut count = 0u64;
        let mut off = 0u64;
        let mut value = Vec::new();
        while off + VLOG_HEADER_SIZE as u64 <= committed_len {
            let header = match file.pread(off, VLOG_HEADER_SIZE) {
                Ok(h) if h.len() == VLOG_HEADER_SIZE => h,
                _ => break,
            };
            let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
            let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
            let total = (4 + 7 + klen + vlen + padding_for(klen, vlen)) as u64;
            if off + total > committed_len {
                break;
            }
            let buf = match file.pread(off, total as usize) {
                Ok(b) if b.len() as u64 == total => b,
                _ => break,
            };
            match parse_entry(&buf, 0) {
                Ok(e) => {
                    let meta = e.meta;
                    if meta & crate::types::vlog_entry::VLOG_META_READER_MASK != 0 {
                        off += e.total_len as u64;
                        continue;
                    }
                    let logical: &[u8] = if e.is_compressed() {
                        value.clear();
                        if crate::types::vlog_entry::decode_value_into(&e, &mut value).is_err() {
                            break;
                        }
                        &value
                    } else {
                        e.value
                    };
                    f(off, meta, e.key, logical)?;
                    count += 1;
                    off += e.total_len as u64;
                }
                Err(_) => break,
            }
        }
        Ok(count)
    }

    /// 顺序扫段的**原始条目**（不解压、不拼接引用、只验 CRC），供 GC 的
    /// pin 精化与 CDC 陈旧块回收统计使用（P1-①）。
    ///
    /// 与 [`Self::scan_segment_streaming`] 的差别：**包含**块条目
    /// （`VLOG_META_DEDUP_BLOCK`），也不需要物化成功。回调参数：
    /// `(段内偏移, 整条物理字节数, meta, key, 原始值区字节)`。
    pub fn scan_segment_raw<F>(
        &self,
        seg_id: u32,
        committed_len: u64,
        mut f: F,
    ) -> Result<u64, VlogError>
    where
        F: FnMut(u64, usize, u8, &[u8], &[u8]) -> Result<(), VlogError>,
    {
        let file = self.open_segment(seg_id)?;
        let mut count = 0u64;
        let mut off = 0u64;
        while off + VLOG_HEADER_SIZE as u64 <= committed_len {
            let header = match file.pread(off, VLOG_HEADER_SIZE) {
                Ok(h) if h.len() == VLOG_HEADER_SIZE => h,
                _ => break,
            };
            let klen = u16::from_le_bytes([header[5], header[6]]) as usize;
            let vlen = u32::from_le_bytes([header[7], header[8], header[9], header[10]]) as usize;
            let total = (4 + 7 + klen + vlen + padding_for(klen, vlen)) as u64;
            if off + total > committed_len {
                break;
            }
            let buf = match file.pread(off, total as usize) {
                Ok(b) if b.len() as u64 == total => b,
                _ => break,
            };
            match parse_entry(&buf, 0) {
                Ok(e) => {
                    f(off, e.total_len, e.meta, e.key, e.value)?;
                    count += 1;
                    off += e.total_len as u64;
                }
                Err(_) => break,
            }
        }
        Ok(count)
    }

    /// 按已知长度读回单条 entry，返回 `(key, value)`。
    ///
    /// GC 分批拷贝用：第一遍流式扫描只留下 `(off, total)` 这类**元数据**，
    /// 第二遍再按需把存活条目的 value 读进来，峰值内存 = 一批的大小。
    pub fn read_entry_raw(
        &self,
        seg_id: u32,
        off: u64,
        total: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), VlogError> {
        let file = self.open_segment(seg_id)?;
        let buf = file.pread(off, total).map_err(VlogError::Io)?;
        if buf.len() != total {
            return Err(VlogError::Corrupt(format!(
                "段 {seg_id} 偏移 {off} 读回 {} 字节，期望 {total}",
                buf.len()
            )));
        }
        let e = parse_entry(&buf, 0)?;
        let mut value = Vec::new();
        self.materialize_into(None, seg_id, off, &e, &mut value)?;
        Ok((e.key.to_vec(), value))
    }

    /// 按已知长度读回单条 entry 的**原始字节**（含 11B 头与压缩载荷，不解压）。
    ///
    /// GC 原样搬运用（P3）：只校验 CRC 与长度，把字节直接交给
    /// `VlogWriter::append_raw`，省掉「解压 → 重新压缩」这一来一回。
    pub fn read_entry_bytes(
        &self,
        seg_id: u32,
        off: u64,
        total: usize,
    ) -> Result<Vec<u8>, VlogError> {
        let file = self.open_segment(seg_id)?;
        let buf = file.pread(off, total).map_err(VlogError::Io)?;
        if buf.len() != total {
            return Err(VlogError::Corrupt(format!(
                "段 {seg_id} 偏移 {off} 读回 {} 字节，期望 {total}",
                buf.len()
            )));
        }
        // 只为校验：解析会验 CRC、长度、vlen 边界。损坏的条目宁可留在原地
        // 报错，也不能原样搬进新段把损坏扩散开。
        parse_entry(&buf, 0)?;
        Ok(buf)
    }

    /// 丢掉某个段的缓存句柄（段被删除后调用）。
    pub fn drop_segment(&self, seg_id: u32) {
        self.cache
            // LOCK-ORDER: L6 vlog-read
            .lock()
            .expect("vlog cache 锁中毒")
            .remove(&seg_id);
        // **映射必须一起清**：段 id 会被 GC 归还并复用（`release_seg_id`），
        // 若留着旧段的映射，下一个同 id 的新段会读到**旧文件的内容** ——
        // 实测表现为 `ValueRef.len 与 entry vlen 不一致`（读到垃圾 vlen）。
        // LOCK-ORDER: L6 vlog-read
        {
            let mut maps = self.maps.write();
            maps.remove(&seg_id);
        }
        // 段 id 会被复用 ⇒ 已验证记录也必须清，否则新段的内容会被误认为已校验。
        self.verified.drop_segment(seg_id);
    }

    /// 已缓存的段数（诊断用）。
    pub fn cached_segments(&self) -> usize {
        // LOCK-ORDER: L6 vlog-read
        self.cache.lock().map(|c| c.len()).unwrap_or(0)
    }

    /// 已缓存的段映射数（诊断/测试用）。
    pub fn mapped_segments(&self) -> usize {
        // LOCK-ORDER: L6 vlog-read
        self.maps.read().len()
    }

    /// 推进 LRU 时钟并返回当前序号。
    fn next_tick(&self) -> u64 {
        self.lru_clock.fetch_add(1, Ordering::Relaxed)
    }

    /// `(读取次数, 读取字节数)`。
    pub fn stats(&self) -> (u64, u64) {
        let reads = self
            .reads
            .iter()
            .map(|c| c.0.load(Ordering::Relaxed))
            .sum();
        let bytes = self
            .read_bytes
            .iter()
            .map(|c| c.0.load(Ordering::Relaxed))
            .sum();
        (reads, bytes)
    }

    /// 取（必要时建立）该段的只读映射；后端不支持时返回 `None`。
    ///
    /// 映射数受 [`Self::open_segments_max`] 限制：满时淘汰最久未使用的段
    /// （Arc 释放即 unmap），下次读该段自动重建，不影响正确性。
    fn map_of(&self, seg_id: u32) -> Option<Arc<dyn MappedBytes>> {
        let now = self.next_tick();
        {
            // LOCK-ORDER: L6 vlog-read
            let maps = self.maps.read();
            if let Some(slot) = maps.get(&seg_id) {
                slot.tick.store(now, Ordering::Relaxed);
                return Some(Arc::clone(&slot.map));
            }
        }
        let file = self.open_segment(seg_id).ok()?;
        let m = file.map_readonly_advised(self.map_advice).ok().flatten()?;
        // LOCK-ORDER: L6 vlog-read
        let mut maps = self.maps.write();
        // 并发下可能已被别人插入，复用先到的那个。
        if let Some(slot) = maps.get(&seg_id) {
            slot.tick.store(now, Ordering::Relaxed);
            return Some(Arc::clone(&slot.map));
        }
        if self.open_segments_max > 0 && maps.len() >= self.open_segments_max {
            if let Some((&vid, _)) = maps
                .iter()
                .min_by_key(|(id, s)| (s.tick.load(Ordering::Relaxed), **id))
            {
                maps.remove(&vid);
            }
        }
        maps.insert(
            seg_id,
            MapSlot {
                map: Arc::clone(&m),
                tick: AtomicU64::new(now),
            },
        );
        Some(m)
    }

    fn open_segment(&self, seg_id: u32) -> Result<Arc<dyn UnifiedFile>, VlogError> {
        let now = self.next_tick();
        {
            // LOCK-ORDER: L6 vlog-read
            let cache = self.cache.lock().expect("vlog cache 锁中毒");
            if let Some(slot) = cache.get(&seg_id) {
                slot.tick.store(now, Ordering::Relaxed);
                return Ok(Arc::clone(&slot.file));
            }
        }
        let path = self.dir.join(segment_file_name(seg_id));
        let file = match self.io.open(&path, OpenOpts::read_only()) {
            Ok(f) => f,
            Err(e) if e.kind == IoErrorKind::NotFound => {
                return Err(VlogError::SegmentMissing(seg_id))
            }
            Err(e) => return Err(VlogError::Io(e)),
        };
        let arc: Arc<dyn UnifiedFile> = Arc::from(file);
        let mut evicted: Option<u32> = None;
        {
            // LOCK-ORDER: L6 vlog-read
            let mut cache = self.cache.lock().expect("vlog cache 锁中毒");
            if let Some(slot) = cache.get(&seg_id) {
                slot.tick.store(now, Ordering::Relaxed);
                return Ok(Arc::clone(&slot.file));
            }
            if self.open_segments_max > 0 && cache.len() >= self.open_segments_max {
                if let Some((&vid, _)) = cache
                    .iter()
                    .min_by_key(|(id, s)| (s.tick.load(Ordering::Relaxed), **id))
                {
                    cache.remove(&vid);
                    evicted = Some(vid);
                }
            }
            cache.insert(
                seg_id,
                FileSlot {
                    file: Arc::clone(&arc),
                    tick: AtomicU64::new(now),
                },
            );
        }
        if let Some(vid) = evicted {
            // 级联淘汰对应映射，避免 fd 有上限而 mmap 无上限；失效的映射下次
            // 读会自动重建。放在 cache 锁外，避免与热路径的锁顺序交叉。
            let mut maps = self.maps.write();
            maps.remove(&vid);
        }
        Ok(arc)
    }
}

/// 判断一个段文件是否存在（GC 与恢复期校验用）。
pub fn segment_exists(io: &dyn IoBackend, dir: &Path, seg_id: u32) -> bool {
    io.exists(&dir.join(segment_file_name(seg_id)))
}

/// 列出目录下所有段文件（恢复期对账用）。
pub fn list_segments(io: &dyn IoBackend, dir: &Path) -> Result<Vec<u32>, VlogError> {
    let mut ids: Vec<u32> = io
        .list_dir(dir)?
        .iter()
        .filter_map(|n| super::segment::parse_segment_file_name(n))
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

/// 段状态是否允许读（供上层在打开前快速判断）。
pub fn is_readable_state(state: crate::types::version_edit::SegmentState) -> bool {
    SegmentPolicy::is_readable(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::types::vlog_entry::{append_entry, VLOG_META_COMPRESSED, VLOG_VALUE_LEN_PREFIX};
    use crate::vlog::segment::segment_file_name;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ebony-vlogr-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 压缩 entry 的 value 区：`[logical_len][zstd payload]`。
    fn zstd_zone(value: &[u8]) -> Vec<u8> {
        let payload = zstd::bulk::compress(value, 1).unwrap();
        let mut zone = Vec::with_capacity(VLOG_VALUE_LEN_PREFIX + payload.len());
        zone.extend_from_slice(&(value.len() as u32).to_le_bytes());
        zone.extend_from_slice(&payload);
        zone
    }

    #[test]
    fn mixed_raw_and_compressed_entries_in_one_segment() {
        let d = TempDir::new("mixed");
        let value = vec![0x5Au8; 4096];

        let mut buf = Vec::new();
        append_entry(&mut buf, b"raw", b"value-raw", 0);
        let raw_len = b"value-raw".len() as u32;
        let z_off = buf.len() as u64;
        let zone = zstd_zone(&value);
        append_entry(&mut buf, b"zc", &zone, VLOG_META_COMPRESSED);
        let z_len = zone.len() as u32;
        assert!(z_len < value.len() as u32);
        let total = buf.len() as u64;
        std::fs::write(d.path.join(segment_file_name(7)), &buf).unwrap();

        let r = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        // 点查：同一段里新旧两种条目都能读
        assert_eq!(r.get(7, 0, raw_len).unwrap(), b"value-raw");
        assert_eq!(r.get(7, z_off, z_len).unwrap(), value);
        // GC 路径：拿到的是逻辑 key/value，不是压缩载荷
        let (k, v) = r.get_entry(7, z_off).unwrap();
        assert_eq!(k, b"zc");
        assert_eq!(v, value);
        let (k, v) = r.get_entry(7, 0).unwrap();
        assert_eq!(k, b"raw");
        assert_eq!(v, b"value-raw");
        // 顺序扫描
        let all = r.scan_segment(7, total).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].value, value);
        // 流式扫描
        let mut seen = Vec::new();
        let total_snapshot = total;
        let n = r
            .scan_segment_streaming(7, total_snapshot, |_off, _total, _vlen, _k, v| {
                seen.push(v.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(seen[0], b"value-raw");
        assert_eq!(seen[1], value);
    }

    /// P1-⑥：段句柄与 mmap 缓存都受上限约束，淘汰后仍能正确重开/重映射。
    #[test]
    fn segment_handles_and_maps_are_lru_bounded() {
        let d = TempDir::new("lru");
        let value = b"value";
        for seg in 1..=6u32 {
            let mut buf = Vec::new();
            append_entry(&mut buf, format!("k{seg}").as_bytes(), value, 0);
            std::fs::write(d.path.join(segment_file_name(seg)), &buf).unwrap();
        }
        let mut r = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        r.set_open_segments_max(2);
        // 先刷新 seg1 的使用时间，再读 seg2，再读 seg3 → 应淘汰 seg2。
        for seg in [1u32, 2, 1, 3] {
            assert_eq!(r.get(seg, 0, value.len() as u32).unwrap(), value);
            assert!(
                r.cached_segments() <= 2,
                "句柄缓存不得超过上限，实际 {}",
                r.cached_segments()
            );
        }
        // 被淘汰的段重新读仍正确（重开文件 + 重新校验）。
        assert_eq!(r.get(2, 0, value.len() as u32).unwrap(), value);
        assert!(r.cached_segments() <= 2);

        // mmap 缓存同样有上限（直接走 map_of 路径，避免单线程 pread 优先）。
        for seg in 1..=6u32 {
            assert!(r.map_of(seg).is_some());
            assert!(
                r.mapped_segments() <= 2,
                "mmap 缓存不得超过上限，实际 {}",
                r.mapped_segments()
            );
        }
        assert!(r.map_of(1).is_some(), "淘汰后的段应能重新映射");
    }

    #[test]
    fn truncated_compressed_entry_is_corrupt_not_panic() {
        let d = TempDir::new("trunc");
        let value = vec![0x5Au8; 4096];
        let zone = zstd_zone(&value);
        let mut buf = Vec::new();
        append_entry(&mut buf, b"zc", &zone, VLOG_META_COMPRESSED);
        // 只落一半载荷
        let cut = buf.len() / 2;
        buf.truncate(cut);
        std::fs::write(d.path.join(segment_file_name(3)), &buf).unwrap();

        let r = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        // 头里写的 vlen 超过文件长度 ⇒ 读不到完整 entry
        assert!(r.get(3, 0, zone.len() as u32).is_err());
        // 扫描到这里停住，不会把半条当成功
        let all = r.scan_segment(3, cut as u64).unwrap();
        assert!(all.is_empty());
    }
}
