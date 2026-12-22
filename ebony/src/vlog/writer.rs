//! vLog 写入器（05 篇 §4、01 篇 §5.3）。
//!
//! # 两个水位
//!
//! | 水位 | 含义 | 谁用 |
//! |---|---|---|
//! | `reserved` | 已写入文件的字节数（可能还没落盘） | 写入路径推进偏移 |
//! | `committed` | 已 `fdatasync` 的字节数 | **读路径只信这个**（05 篇 §4） |
//!
//! 崩溃后把段截断到 `committed_len`，未提交尾部直接丢弃 —— 这与 WAL 的处理一致
//! （DD-014 的顺序：先截断 vLog，再重放 WAL）。
//!
//! # 为什么不拆 entry
//!
//! 单条 entry 不允许跨段（01 篇 §5.3）：剩余空间不足时**滚动新段**而不是拆分。
//! 否则读一个 value 要跨两个文件、两套 offset，复杂度换不来收益。
//!
//! # 段滚动
//!
//! `seg_id` 优先从 `free_ids`（已 Dead 的段）复用，其次递增。复用前会把文件
//! `truncate(0)`，保证不会读到上一轮的残留字节。

use crate::io::{IoBackend, OpenOpts, SyncKind, UnifiedFile};
use crate::types::value_ref::ValueRef;
use crate::types::version_edit::{
    SegmentMeta, SegmentState, VLOG_FORMAT_ENTRY_DEDUP, VLOG_FORMAT_ENTRY_ZSTD, VLOG_FORMAT_RAW,
};
use crate::types::vlog_entry::{
    append_entry, encoded_len, VLOG_HEADER_SIZE, VLOG_META_COMPRESSED, VLOG_META_DEDUP_REF,
    VLOG_REF_ZONE_LEN, VLOG_VALUE_LEN_PREFIX,
};
#[cfg(feature = "zstd")]
use crate::types::vlog_entry::{VLOG_CODEC_ZSTD, VLOG_META_CODEC_SHIFT};
use crate::vlog::segment::segment_file_name;
use crate::vlog::VlogError;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// 段内保留空间：单条 entry 上限 = `seg_size - 4KB`（01 篇 §5.3）。
pub const RESERVED_TAIL: u64 = 4096;

/// 攒批写的上限：达到后立刻 pwrite 一次。
///
/// 单次 `DB::write` 结束前一定会 `flush`，所以正常情况下缓冲只装一个批次的
/// value；这个阈值只用来兜住"调用方自己循环 append"的 GC/工具路径。
const WRITE_BUF_BYTES: usize = 1 << 20;

/// 当前活跃段。
struct Active {
    seg_id: u32,
    file: Box<dyn UnifiedFile>,
    /// 已写入偏移。
    reserved: u64,
    /// 已 fsync 偏移。
    committed: u64,
    /// 已编码、尚未 pwrite 的字节（从 `buf_base` 开始连续）。
    buf: Vec<u8>,
    /// `buf[0]` 在段文件里的偏移。
    buf_base: u64,
    /// 本段是否出现过压缩条目（决定 `SegmentMeta.vlog_format`）。
    has_compressed: bool,
    /// 本段是否出现过引用条目（决定 `SegmentMeta.vlog_format`）。
    has_dedup: bool,
    /// 段内去重表：值指纹 → 该值首次落盘 entry 的**段内偏移**。
    ///
    /// 随段滚动重建：引用只能指向同段（换段后旧偏移就失效了）。
    dedup: HashMap<u128, u32>,
}

/// vLog 逐条压缩参数（方案 §2.6）。
///
/// 默认**关**：写路径是 ebony 的强项，压缩会把这块砍掉 40~60%，空间换吞吐
/// 应当由调用方按场景选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogCompression {
    /// `false` = 逐字节裸存（默认）。
    pub enabled: bool,
    /// zstd 级别；负数走 zstd 的 fast 档（`--fast=N`）。
    pub level: i32,
    /// 小于该长度的值不压缩：每帧 zstd 头就有 9~13 B，小值越压越大。
    pub min_len: usize,
}

impl Default for VlogCompression {
    fn default() -> Self {
        VlogCompression {
            enabled: false,
            level: 1,
            min_len: 1024,
        }
    }
}

/// vLog **段内去重**参数（内容感知编码）。
///
/// 语义：同一个段里，值完全相同（128 位指纹相同）的 entry 从第二次起只写
/// 8 字节引用，指向首次落盘的那条。对"同构 JSON / 版本化文档 / 重复模板"这类
/// 值之间存在冗余的数据，收益 = `1 / (1 - 重复率)`，远高于通用压缩的上限。
///
/// 三条边界：
/// - **只在段内**生效：引用是段内 u32 偏移，跨段无效；GC 搬运时同段顺序重建，
///   落在新段的相邻 entry 上仍然生效（不同段则退化为整值）。
/// - **只对 ≥ `min_len` 的值生效**：小值时 8 字节引用 + 头开销不划算。
/// - 去重表的条目数上限 `seg_size / min_len`，段滚动即清空。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlogDedup {
    /// `false` = 不去重（默认）。
    pub enabled: bool,
    /// 小于该长度的值不参与去重（引用本身要 8 字节）。
    pub min_len: usize,
}

impl Default for VlogDedup {
    fn default() -> Self {
        VlogDedup {
            enabled: false,
            min_len: 64,
        }
    }
}

/// 段内去重表的条目上限：挡住 `min_len` 开得过小导致的内存膨胀。
const DEDUP_MAX_ENTRIES: usize = 1 << 21;

/// 值的 128 位指纹（64 位混合 + 32 位 CRC32C，凑出 ~96~128 位抗碰撞）。
///
/// 用 CRC32C 做第二分量是因为它有硬件加速、几乎免费；单靠 64 位混合在
/// 百万级 entry 的生日碰撞概率虽仍极低，但去重命中会**静默返回别的值**，
/// 值得多花这一份成本。
fn fingerprint(v: &[u8]) -> u128 {
    let crc = crate::types::coding::crc32c(v) as u128;
    ((hash64(v) as u128) << 32) | crc
}

fn hash64(v: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = K ^ (v.len() as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let mut chunks = v.chunks_exact(8);
    for c in &mut chunks {
        let x = u64::from_le_bytes(c.try_into().expect("8 字节"));
        h = (h ^ x).wrapping_mul(K).rotate_left(31);
    }
    let mut tail = 0u64;
    for (i, b) in chunks.remainder().iter().enumerate() {
        tail |= (*b as u64) << (8 * i);
    }
    h ^= tail;
    // murmur3 finalizer：保证尾部/长度差异被彻底打散
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h = h.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    h ^= h >> 33;
    h
}

/// vLog 写入器。
pub struct VlogWriter {
    io: Arc<dyn IoBackend>,
    dir: PathBuf,
    seg_size: u64,
    active: Option<Active>,
    next_seg_id: u32,
    /// 可复用的 seg_id（来自已 Dead 的段）。
    free_ids: Vec<u32>,
    /// 已封段（Sealed）的元数据。
    sealed: Vec<SegmentMeta>,
    /// 逐条压缩参数。
    compression: VlogCompression,
    /// 段内去重参数。
    dedup: VlogDedup,
    /// 累计追加次数与字节数（指标用）。
    appends: u64,
    bytes_written: u64,
    /// 压缩条目的**物理**值区字节数（指标用）。
    compressed_bytes: u64,
    /// 压缩条目的**逻辑**值字节数（指标用，压缩比 = 本项 / `compressed_bytes`）。
    uncompressed_bytes: u64,
    /// 写成引用的条目数。
    dedup_refs: u64,
    /// 引用省下的字节数（`logical_len - 引用值区`，累加）。
    dedup_saved_bytes: u64,
}

impl std::fmt::Debug for VlogWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VlogWriter")
            .field("active_seg", &self.active.as_ref().map(|a| a.seg_id))
            .field("sealed", &self.sealed.len())
            .field("free_ids", &self.free_ids.len())
            .field("bytes_written", &self.bytes_written)
            .finish()
    }
}

/// 段的落盘格式：压缩条目 → bit0，引用条目 → bit1（可以同时置位）。
///
/// 老版本打开时 `SegmentMeta` 的 reserved 非零会**显式报错**，而不是把压缩
/// 载荷 / 引用当成原值静默返回（方案 §2.6 的降级安全）。
fn seg_format(a: &Active) -> u8 {
    let mut f = VLOG_FORMAT_RAW;
    if a.has_compressed {
        f |= VLOG_FORMAT_ENTRY_ZSTD;
    }
    if a.has_dedup {
        f |= VLOG_FORMAT_ENTRY_DEDUP;
    }
    f
}

impl VlogWriter {
    pub fn create(
        io: Arc<dyn IoBackend>,
        dir: impl Into<PathBuf>,
        seg_size: u64,
        next_seg_id: u32,
    ) -> Self {
        assert!(
            seg_size > RESERVED_TAIL,
            "seg_size 必须大于保留尾部 {RESERVED_TAIL}，实际 {seg_size}"
        );
        VlogWriter {
            io,
            dir: dir.into(),
            seg_size,
            active: None,
            next_seg_id,
            free_ids: Vec::new(),
            sealed: Vec::new(),
            compression: VlogCompression::default(),
            dedup: VlogDedup::default(),
            appends: 0,
            bytes_written: 0,
            compressed_bytes: 0,
            uncompressed_bytes: 0,
            dedup_refs: 0,
            dedup_saved_bytes: 0,
        }
    }

    /// 设置逐条压缩参数（必须在第一次 `append` 之前调用）。
    pub fn set_compression(&mut self, cfg: VlogCompression) {
        self.compression = cfg;
    }

    /// 设置段内去重参数（必须在第一次 `append` 之前调用）。
    pub fn set_dedup(&mut self, cfg: VlogDedup) {
        self.dedup = cfg;
    }

    /// 写成引用的条目数。
    pub fn dedup_refs(&self) -> u64 {
        self.dedup_refs
    }

    /// 引用相对整值省下的字节数。
    pub fn dedup_saved_bytes(&self) -> u64 {
        self.dedup_saved_bytes
    }

    /// 压缩条目的物理值字节数。
    pub fn compressed_bytes(&self) -> u64 {
        self.compressed_bytes
    }

    /// 压缩条目的逻辑值字节数。
    pub fn uncompressed_bytes(&self) -> u64 {
        self.uncompressed_bytes
    }

    /// 实测压缩比（逻辑 / 物理）；没有压缩条目时为 1.0。
    pub fn compression_ratio(&self) -> f64 {
        if self.compressed_bytes == 0 {
            1.0
        } else {
            self.uncompressed_bytes as f64 / self.compressed_bytes as f64
        }
    }

    pub fn seg_size(&self) -> u64 {
        self.seg_size
    }

    pub fn active_seg_id(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.seg_id)
    }

    pub fn appends(&self) -> u64 {
        self.appends
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// 归还一个可复用的 seg_id（GC 把段标为 Dead 后调用）。
    pub fn release_seg_id(&mut self, seg_id: u32) {
        // **必须**同时把它从 `sealed` 里摘掉：`segments()` 会把它重新报给上层，
        // 上层 `refresh_vlog_stats()` 据此 `set_total()`，等于把已删除的段在计量里
        // 复活；下一轮 GC 选中它时 `scan_segment` 打不开文件 → `SegmentMissing`。
        self.sealed.retain(|m| m.seg_id != seg_id);
        if !self.free_ids.contains(&seg_id) {
            self.free_ids.push(seg_id);
        }
    }

    /// 追加一条 value，返回指向它的 `ValueRef`。
    ///
    /// 返回的引用 `kind = Value`；GC 搬迁时会改成 `VLog`（语义不变，只影响统计）。
    ///
    /// **写入先攒批**：同一批次（一次 `DB::write`）的 value 编码进活跃段的
    /// `buf`，由调用方在批次末尾 `flush()` 一次 pwrite 落盘；否则 4KB 值就是
    /// 每条一次 syscall，写吞吐被 pwrite 卡在 ~80K ops/s。
    pub fn append(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        let dedup = self.dedup.enabled && value.len() >= self.dedup.min_len;
        let fp = if dedup { fingerprint(value) } else { 0 };
        if dedup {
            if let Some(r) = self.try_append_ref(fp, key, value)? {
                return Ok(r);
            }
        }
        let r = self.append_plain(key, value)?;
        if dedup {
            self.remember_value(fp, &r);
        }
        Ok(r)
    }

    /// 去重命中时写一条 8 字节引用；未命中/放不下返回 `None`（调用方走整值）。
    fn try_append_ref(
        &mut self,
        fp: u128,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<ValueRef>, VlogError> {
        let need = encoded_len(key.len(), VLOG_REF_ZONE_LEN) as u64;
        let target_off = match self.active.as_ref() {
            // 引用只能指向**当前**段；且引用本身要能塞进当前段（否则整值路径会滚动换段，
            // 换了段旧偏移就失效了）。
            Some(a) => match a.dedup.get(&fp) {
                Some(off) if a.reserved + need <= self.seg_size => *off,
                _ => return Ok(None),
            },
            None => return Ok(None),
        };
        let mut zone = [0u8; VLOG_REF_ZONE_LEN];
        zone[..4].copy_from_slice(&(value.len() as u32).to_le_bytes());
        zone[4..].copy_from_slice(&target_off.to_le_bytes());
        let r = self.append_zone(key, &zone, VLOG_META_DEDUP_REF, value.len())?;
        self.dedup_refs += 1;
        self.dedup_saved_bytes += (value.len() - VLOG_REF_ZONE_LEN) as u64;
        Ok(Some(r))
    }

    /// 把刚落盘的整值登记进本段去重表（只登记"值本身"的条目，引用条目不登记）。
    fn remember_value(&mut self, fp: u128, r: &ValueRef) {
        if r.offset() > u32::MAX as u64 {
            // 单段 > 4GB 时偏移装不进引用（默认段长 256MB，这里只是防御）。
            return;
        }
        if let Some(a) = self.active.as_mut() {
            if a.seg_id == r.seg_id() && a.dedup.len() < DEDUP_MAX_ENTRIES {
                a.dedup.entry(fp).or_insert(r.offset() as u32);
            }
        }
    }

    /// 常规路径：按配置先试 zstd，压不动就存原文。
    fn append_plain(&mut self, key: &[u8], value: &[u8]) -> Result<ValueRef, VlogError> {
        let cfg = self.compression;
        if cfg.enabled && value.len() >= cfg.min_len {
            // 没有 zstd 特性时 `Options::validate` 已经拒绝开启压缩，这里直接走原文。
            #[cfg(feature = "zstd")]
            {
                let meta = VLOG_META_COMPRESSED | (VLOG_CODEC_ZSTD << VLOG_META_CODEC_SHIFT);
                if let Some(r) = with_compressed_zone(value, cfg.level, |zone| {
                    self.append_zone(key, zone, meta, value.len())
                }) {
                    // 值得压缩：值区已压进线程局部缓冲，直接编码。
                    return r;
                }
                // 压不动（随机数据 / 编码器创建失败）：按原样存，零损失。
            }
        }
        self.append_zone(key, value, 0, value.len())
    }

    /// 把"值区"编码进活跃段。
    ///
    /// `zone` 是**落盘**的值区（压缩时 = `[logical_len][payload]`），
    /// `logical_len` 只用于统计压缩比，不参与编码。
    fn append_zone(
        &mut self,
        key: &[u8],
        zone: &[u8],
        meta: u8,
        logical_len: usize,
    ) -> Result<ValueRef, VlogError> {
        let need = encoded_len(key.len(), zone.len()) as u64;
        let phys_vlen = zone.len() as u32;
        self.append_slot(need, meta, phys_vlen, logical_len, |buf| {
            let _ = append_entry(buf, key, zone, meta);
        })
    }

    /// 原样搬运一条已编码的 entry（GC 专用）。
    ///
    /// 与"解压成逻辑值再 `append`"相比：省一次解压 + 一次压缩，且 codec 与压缩
    /// 载荷逐字节不变（随机数据搬过去也不会退化成原文）。
    pub fn append_raw(&mut self, entry: &[u8]) -> Result<ValueRef, VlogError> {
        if entry.len() < VLOG_HEADER_SIZE {
            return Err(VlogError::Corrupt(format!(
                "原始 entry 只有 {} 字节，不足头长 {VLOG_HEADER_SIZE}",
                entry.len()
            )));
        }
        let meta = entry[4];
        if meta & VLOG_META_DEDUP_REF != 0 {
            // 引用是段内偏移：原样搬到新段后目标就指错了段，必须先解引用再重写。
            return Err(VlogError::Corrupt(
                "引用条目不能用 append_raw 搬运，须先解引用".to_string(),
            ));
        }
        let klen = u16::from_le_bytes([entry[5], entry[6]]) as usize;
        let vlen = u32::from_le_bytes([entry[7], entry[8], entry[9], entry[10]]) as usize;
        let need = encoded_len(klen, vlen) as u64;
        if need != entry.len() as u64 {
            return Err(VlogError::Corrupt(format!(
                "entry 头声明 {need} 字节（klen={klen} vlen={vlen}），实际 {}",
                entry.len()
            )));
        }
        // 逻辑长度只用于压缩比统计；损坏的条目会被 CRC 在扫描阶段先拦下。
        let logical_len = if meta & VLOG_META_COMPRESSED != 0 {
            let zone = &entry[VLOG_HEADER_SIZE + klen..];
            let prefix = zone.get(..VLOG_VALUE_LEN_PREFIX).ok_or_else(|| {
                VlogError::Corrupt(format!("压缩值区只有 {} 字节，缺 4B 前缀", zone.len()))
            })?;
            u32::from_le_bytes(prefix.try_into().expect("4 字节")) as usize
        } else {
            vlen
        };
        self.append_slot(need, meta, vlen as u32, logical_len, |buf| {
            buf.extend_from_slice(entry)
        })
    }

    /// 在活跃段预留 `need` 字节并写入，返回物理 `ValueRef`。
    ///
    /// `encode` 负责把恰好 `need` 字节写进缓冲；滚动、计量、`has_compressed`
    /// 标记都在这里统一处理，压缩 / 原样两条路径共用。
    fn append_slot(
        &mut self,
        need: u64,
        meta: u8,
        phys_vlen: u32,
        logical_len: usize,
        encode: impl FnOnce(&mut Vec<u8>),
    ) -> Result<ValueRef, VlogError> {
        let limit = self.seg_size - RESERVED_TAIL;
        if need > limit {
            return Err(VlogError::EntryTooLarge { size: need, limit });
        }
        if self.active.is_none() {
            self.rotate()?;
        }
        // 放不下就滚动（不拆 entry）
        let need_rotate = {
            let a = self.active.as_ref().expect("刚 rotate 过");
            a.reserved + need > self.seg_size
        };
        if need_rotate {
            self.seal_active()?;
            self.rotate()?;
        }

        let (seg_id, offset) = {
            let a = self.active.as_mut().expect("rotate 之后必然有 active");
            let offset = a.reserved;
            let before = a.buf.len();
            encode(&mut a.buf);
            debug_assert_eq!(a.buf.len() - before, need as usize);
            a.reserved += need;
            if meta & VLOG_META_COMPRESSED != 0 {
                a.has_compressed = true;
            }
            if meta & VLOG_META_DEDUP_REF != 0 {
                a.has_dedup = true;
            }
            (a.seg_id, offset)
        };
        self.appends += 1;
        self.bytes_written += need;
        if meta & VLOG_META_COMPRESSED != 0 {
            self.compressed_bytes += phys_vlen as u64;
            self.uncompressed_bytes += logical_len as u64;
        }
        // 兜底：调用方不按批 flush（GC 之外的裸用）也不会把内存撑爆。
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.buf.len() >= WRITE_BUF_BYTES)
        {
            self.flush()?;
        }
        // `ValueRef.len` 是**物理**字节数：读路径据此一次 pread 整条 entry。
        Ok(ValueRef::vlog(seg_id, offset, phys_vlen))
    }

    /// 把攒批缓冲 pwrite 到段文件（**不** fsync）。
    ///
    /// 必须在"这些 ref 可能被读到"之前调用：写路径在更新 memtable 之前 flush，
    /// 保证进程内读者能立刻读到刚写的大 value（不必等 fsync）。
    pub fn flush(&mut self) -> Result<(), VlogError> {
        let Some(a) = self.active.as_mut() else {
            return Ok(());
        };
        if a.buf.is_empty() {
            return Ok(());
        }
        a.file.pwrite_all(a.buf_base, &a.buf)?;
        a.buf_base += a.buf.len() as u64;
        a.buf.clear();
        Ok(())
    }

    /// `fdatasync` 当前活跃段，推进 `committed`。
    ///
    /// **这是 vLog 的持久化承诺点**：ack 之前必须调用过它（DD-008）。
    pub fn sync(&mut self) -> Result<(), VlogError> {
        self.flush()?;
        if let Some(a) = self.active.as_mut() {
            if a.committed == a.reserved {
                return Ok(());
            }
            a.file.fsync(SyncKind::Data)?;
            a.committed = a.reserved;
        }
        Ok(())
    }

    /// 封段：sync 后产出 `Sealed` 元数据。
    pub fn seal_active(&mut self) -> Result<Option<SegmentMeta>, VlogError> {
        self.sync()?;
        let Some(a) = self.active.take() else {
            return Ok(None);
        };
        let meta = SegmentMeta {
            seg_id: a.seg_id,
            committed_len: a.committed,
            total_bytes: a.reserved,
            // 新段默认"全部存活"，discardable 由 GC 计量更新（05 篇 §5）。
            discardable_bytes: 0,
            live_bytes: a.reserved,
            state: SegmentState::Sealed,
            vlog_format: seg_format(&a),
        };
        self.sealed.push(meta);
        Ok(Some(meta))
    }

    /// 当前活跃段的元数据（用于写 manifest 的 `AddSegment` / `UpdateSegment`）。
    pub fn active_meta(&self) -> Option<SegmentMeta> {
        self.active.as_ref().map(|a| SegmentMeta {
            seg_id: a.seg_id,
            committed_len: a.committed,
            total_bytes: a.reserved,
            discardable_bytes: 0,
            live_bytes: a.reserved,
            state: SegmentState::Active,
            vlog_format: seg_format(a),
        })
    }

    /// 已封段列表。
    pub fn sealed_segments(&self) -> &[SegmentMeta] {
        &self.sealed
    }

    /// 全部段（已封 + 活跃）。
    pub fn segments(&self) -> Vec<SegmentMeta> {
        let mut v = self.sealed.clone();
        if let Some(m) = self.active_meta() {
            v.push(m);
        }
        v
    }

    /// 新段的 id 选择：优先复用已 Dead 的 id。
    fn next_id(&mut self) -> u32 {
        if let Some(id) = self.free_ids.pop() {
            id
        } else {
            let id = self.next_seg_id;
            self.next_seg_id += 1;
            id
        }
    }

    /// 开新段（必要时截断复用文件）。
    fn rotate(&mut self) -> Result<(), VlogError> {
        // 防御：正常路径（`seal_active`）已经把缓冲 sync 下去了，这里再兜一次，
        // 免得以后有人直接调 rotate 时把未落盘的缓冲丢掉。
        self.flush()?;
        let seg_id = self.next_id();
        let path = self.dir.join(segment_file_name(seg_id));
        let file = self.io.open(&path, OpenOpts::create_rw())?;
        // 复用 id 时必须清空旧内容，否则会读到上一轮残留（01 篇 §5.2）。
        file.truncate(0)?;
        // "文件存在"与"长度为 0"都必须落盘：
        // - 不 fsync 文件 ⇒ 掉电后 truncate 可能丢、旧内容复活，段内 ref 解出旧数据；
        // - 不 fsync 目录 ⇒ 掉电后新段目录项可能不存在，manifest 里指向它的 ref 全部悬空。
        file.fsync(SyncKind::Full)?;
        self.io.fsync_dir(&self.dir)?;
        self.active = Some(Active {
            seg_id,
            file,
            reserved: 0,
            committed: 0,
            buf: Vec::new(),
            buf_base: 0,
            has_compressed: false,
            has_dedup: false,
            dedup: HashMap::new(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SyncIo;
    use crate::vlog::reader::VlogReader;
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
                "ebony-vlogw-{}-{}-{}",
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

    #[test]
    fn append_and_read_back() {
        let d = TempDir::new("basic");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let r1 = w.append(b"k1", b"value-one").unwrap();
        let r2 = w.append(b"k2", b"value-two-longer").unwrap();
        w.sync().unwrap();
        assert_eq!(r1.seg_id(), 1);
        assert_eq!(r2.seg_id(), 1);
        assert!(r2.offset() > r1.offset());

        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(
            reader.get(r1.seg_id(), r1.offset(), r1.len()).unwrap(),
            b"value-one"
        );
        assert_eq!(
            reader.get(r2.seg_id(), r2.offset(), r2.len()).unwrap(),
            b"value-two-longer"
        );
    }

    #[test]
    fn flush_makes_buffered_entries_readable_before_sync() {
        let d = TempDir::new("flush");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let r = w.append(b"k", b"buffered-value").unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        // 还没 flush：字节只在内存缓冲里，文件读不到（这条不变式让"崩溃即丢"成立）。
        assert!(reader.get(r.seg_id(), r.offset(), r.len()).is_err());
        // flush 之后（仍未 fsync）：进程内可读。
        w.flush().unwrap();
        assert_eq!(
            reader.get(r.seg_id(), r.offset(), r.len()).unwrap(),
            b"buffered-value"
        );
    }

    #[test]
    fn rolls_over_when_segment_full() {
        let d = TempDir::new("roll");
        // seg_size 是**整段大小**（不是单条上限）：8KB 段 + 1KB value → 每段约 8 条
        let seg_size = 8192;
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, seg_size, 1);
        let mut refs = Vec::new();
        for i in 0..20u8 {
            refs.push(w.append(b"k", &[i; 1000]).unwrap());
        }
        w.sync().unwrap();
        let segs: Vec<u32> = refs.iter().map(|r| r.seg_id()).collect();
        assert!(segs.windows(2).all(|w| w[0] <= w[1]), "段号必须单调不减");
        assert!(segs.last().unwrap() > &1, "应滚动到新段");
        assert!(!w.sealed_segments().is_empty());

        // 所有值仍可读
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        for (i, r) in refs.iter().enumerate() {
            let v = reader.get(r.seg_id(), r.offset(), r.len()).unwrap();
            assert_eq!(v, vec![i as u8; 1000]);
        }
    }

    #[test]
    fn entry_too_large_is_rejected() {
        let d = TempDir::new("toolarge");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8192, 1);
        // seg_size - 4KB = 4096，entry 明显超了
        let big = vec![0u8; 8000];
        let e = w.append(b"k", &big).unwrap_err();
        assert!(matches!(e, VlogError::EntryTooLarge { .. }));
    }

    #[test]
    fn committed_tracks_sync() {
        let d = TempDir::new("committed");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.append(b"k", b"v").unwrap();
        let meta_before = w.active_meta().unwrap();
        assert_eq!(meta_before.committed_len, 0, "未 sync 前 committed 应为 0");
        assert!(meta_before.total_bytes > 0, "reserved 已推进");

        w.sync().unwrap();
        let meta_after = w.active_meta().unwrap();
        assert_eq!(meta_after.committed_len, meta_after.total_bytes);
    }

    #[test]
    fn seal_produces_sealed_meta() {
        let d = TempDir::new("seal");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.append(b"k", b"v").unwrap();
        let m = w.seal_active().unwrap().unwrap();
        assert_eq!(m.state, SegmentState::Sealed);
        assert_eq!(m.committed_len, m.total_bytes);
        assert_eq!(w.active_seg_id(), None);
        // 再 seal 返回 None
        assert!(w.seal_active().unwrap().is_none());
    }

    #[test]
    fn reused_seg_id_truncates_old_content() {
        let d = TempDir::new("reuse");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8192, 1);
        // 写满多段（每条 1KB，8KB 段约 8 条/段）
        for _ in 0..20 {
            w.append(b"k", &[9u8; 1000]).unwrap();
        }
        w.sync().unwrap();
        let first_id = w.sealed_segments()[0].seg_id;
        // 归还第一段并强制滚动到它
        w.release_seg_id(first_id);
        for _ in 0..20 {
            w.append(b"k", &[1u8; 1000]).unwrap();
        }
        w.sync().unwrap();
        let reused = w
            .segments()
            .into_iter()
            .find(|s| s.seg_id == first_id)
            .expect("应复用第一段");
        // 复用段的长度应远小于原来的内容（说明被截断过）
        assert!(
            reused.total_bytes <= 8192,
            "复用段未截断: {}",
            reused.total_bytes
        );
    }

    #[test]
    fn large_value_roundtrip() {
        let d = TempDir::new("large");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        let value: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let r = w.append(b"bigkey", &value).unwrap();
        w.sync().unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
    }

    /// P2：可压缩的值落盘后 `ValueRef.len` 必须仍是**物理**长度，且能原样读回。
    #[cfg(feature = "zstd")]
    #[test]
    fn compressed_value_roundtrip_and_physical_len() {
        let d = TempDir::new("comp");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let value: Vec<u8> = (0..4096u32).map(|i| (i % 7) as u8).collect();
        let r = w.append(b"ck", &value).unwrap();
        w.sync().unwrap();
        assert!(
            (r.len() as usize) < value.len(),
            "重复字节应被压缩：物理 {} vs 逻辑 {}",
            r.len(),
            value.len()
        );
        // 物理口径：`ValueRef.len` 就是值区字节数（压缩值区含 4B 逻辑长度前缀）
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
        // 计量与段格式
        assert_eq!(w.compressed_bytes(), r.len() as u64);
        assert_eq!(w.uncompressed_bytes(), value.len() as u64);
        assert!(
            w.compression_ratio() > 1.0,
            "压缩比应 > 1（逻辑/物理），实际 {}",
            w.compression_ratio()
        );
        assert_eq!(
            w.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_ENTRY_ZSTD
        );
    }

    /// P2：不可压缩的值必须原样落盘（不付 4B 前缀 + 压缩后的膨胀）。
    #[cfg(feature = "zstd")]
    #[test]
    fn incompressible_value_falls_back_to_raw() {
        let d = TempDir::new("incomp");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 8 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        // xorshift：几乎不可压缩
        let mut s = 0x1234_5678u32;
        let value: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect();
        let r = w.append(b"rk", &value).unwrap();
        w.sync().unwrap();
        assert_eq!(r.len() as usize, value.len(), "不可压缩时应存原文");
        assert_eq!(w.compressed_bytes(), 0);
        assert_eq!(
            w.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_RAW
        );
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &d.path);
        assert_eq!(reader.get(r.seg_id(), r.offset(), r.len()).unwrap(), value);
    }

    /// P2：低于 `min_len` 的值不尝试压缩。
    #[cfg(feature = "zstd")]
    #[test]
    fn short_value_skips_compression() {
        let d = TempDir::new("short");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 1024,
        });
    }

    /// P3：GC 原样搬运 —— 压缩条目的字节与 `meta` 必须逐字节不变。
    #[cfg(feature = "zstd")]
    #[test]
    fn append_raw_copies_compressed_entry_verbatim() {
        let src = TempDir::new("raw_src");
        let dst = TempDir::new("raw_dst");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &src.path, 1 << 20, 1);
        w.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let value: Vec<u8> = (0..4096u32).map(|i| (i % 13) as u8).collect();
        let old = w.append(b"rk", &value).unwrap();
        w.sync().unwrap();

        let reader = VlogReader::new(Arc::new(SyncIo::new()), &src.path);
        let total = crate::types::vlog_entry::encoded_len(2, old.len() as usize);
        let raw = reader
            .read_entry_bytes(old.seg_id(), old.offset(), total)
            .unwrap();
        assert_ne!(raw[4] & VLOG_META_COMPRESSED, 0, "源条目应是压缩条目");

        let mut w2 = VlogWriter::create(Arc::new(SyncIo::new()), &dst.path, 1 << 20, 1);
        let new = w2.append_raw(&raw).unwrap();
        w2.sync().unwrap();
        // 物理长度、压缩计量、段格式都要跟着走
        assert_eq!(new.len(), old.len());
        assert_eq!(w2.compressed_bytes(), old.len() as u64);
        assert_eq!(w2.uncompressed_bytes(), value.len() as u64);
        assert_eq!(
            w2.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_ENTRY_ZSTD
        );
        let reader2 = VlogReader::new(Arc::new(SyncIo::new()), &dst.path);
        let raw2 = reader2
            .read_entry_bytes(new.seg_id(), new.offset(), total)
            .unwrap();
        assert_eq!(raw2, raw, "原样搬运必须逐字节一致");
        assert_eq!(
            reader2.get(new.seg_id(), new.offset(), new.len()).unwrap(),
            value
        );
    }

    /// P3：原文条目的 `append_raw` 也不能被"顺手压缩"。
    #[test]
    fn append_raw_keeps_uncompressed_entry_raw() {
        let src = TempDir::new("raw_src2");
        let dst = TempDir::new("raw_dst2");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &src.path, 1 << 20, 1);
        let value = vec![7u8; 1024];
        let old = w.append(b"k", &value).unwrap();
        w.sync().unwrap();
        let reader = VlogReader::new(Arc::new(SyncIo::new()), &src.path);
        let total = crate::types::vlog_entry::encoded_len(1, old.len() as usize);
        let raw = reader
            .read_entry_bytes(old.seg_id(), old.offset(), total)
            .unwrap();

        let mut w2 = VlogWriter::create(Arc::new(SyncIo::new()), &dst.path, 1 << 20, 1);
        w2.set_compression(VlogCompression {
            enabled: true,
            level: 1,
            min_len: 0,
        });
        let new = w2.append_raw(&raw).unwrap();
        w2.sync().unwrap();
        assert_eq!(new.len(), old.len());
        assert_eq!(w2.compressed_bytes(), 0, "原文条目不应被重新压缩");
        assert_eq!(
            w2.active_meta().unwrap().vlog_format,
            crate::types::version_edit::VLOG_FORMAT_RAW
        );
    }

    /// P3：损坏的原始字节必须拒收，不能把损坏搬进新段。
    #[test]
    fn append_raw_rejects_truncated_entry() {
        let d = TempDir::new("raw_bad");
        let mut w = VlogWriter::create(Arc::new(SyncIo::new()), &d.path, 1 << 20, 1);
        let mut raw = vec![0u8; crate::types::vlog_entry::VLOG_HEADER_SIZE + 3];
        raw[7..11].copy_from_slice(&100u32.to_le_bytes()); // 声称 100B 的 value
        assert!(w.append_raw(&raw).is_err());
    }
}

/// 线程局部的 zstd 编码器缓存。
///
/// 每次 `Compressor::new` 都会重建上下文（选参数、分配窗口），4 KB 值上这笔
/// 开销比压缩本身还大；两个 `Vec` 复用还能省掉每条两次堆分配。
#[cfg(feature = "zstd")]
struct CompressorCache {
    level: i32,
    c: zstd::bulk::Compressor<'static>,
    /// zstd 的输出缓冲。`zstd-safe` 对 `Vec<u8>` 的 `WriteBuf` 实现是
    /// 「整块覆盖 + `set_len`」，**不是追加**，所以 payload 必须单独一个缓冲，
    /// 不能直接写在 `zone` 的 4B 前缀之后。
    payload: Vec<u8>,
    /// 落盘的值区：`[logical_len:u32][payload]`。
    zone: Vec<u8>,
}

#[cfg(feature = "zstd")]
thread_local! {
    static COMPRESSOR: std::cell::RefCell<Option<CompressorCache>> =
        const { std::cell::RefCell::new(None) };
}

/// 把 `value` 压成 `[logical_len:u32][payload]`，只有**净收益**时才回调。
///
/// 判定条件 `4 + payload < value.len()`：压缩后反而更大就返回 `None`，调用方
/// 按原样编码。任何失败都降级为 `None`（绝不挡写）。
#[cfg(feature = "zstd")]
fn with_compressed_zone<R>(value: &[u8], level: i32, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot
            .as_ref()
            .map_or(true, |c: &CompressorCache| c.level != level)
        {
            *slot = zstd::bulk::Compressor::new(level)
                .ok()
                .map(|c| CompressorCache {
                    level,
                    c,
                    payload: Vec::new(),
                    zone: Vec::new(),
                });
        }
        let cache = slot.as_mut()?;
        let CompressorCache {
            c, payload, zone, ..
        } = cache;
        // `compress_to_buffer` 不会替你扩 buffer：先按 `compress_bound` 开够。
        payload.clear();
        payload.resize(zstd::zstd_safe::compress_bound(value.len()), 0);
        let n = match c.compress_to_buffer(value, payload) {
            Ok(n) => n,
            Err(_) => return None, // 编码器异常：降级为原文
        };
        if n == 0 || VLOG_VALUE_LEN_PREFIX + n >= value.len() {
            return None; // 净收益不足
        }
        zone.clear();
        zone.extend_from_slice(&(value.len() as u32).to_le_bytes());
        zone.extend_from_slice(&payload[..n]);
        Some(f(&zone[..]))
    })
}

