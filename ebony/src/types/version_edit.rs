//! manifest edit 与 snapshot 编解码（01 篇 §7、DD-007/DD-013/DD-027）。
//!
//! # edit record
//!
//! ```text
//! [0..1]   type: u8
//! [1..5]   len: u32       payload 长度
//! [5..]    payload
//! [..]     crc32c: u32    覆盖 [0, 5+len)
//! ```
//!
//! | type | 名称 | payload |
//! |---|---|---|
//! | 1 | `SetSeqno` | `seq u64` |
//! | 2 | `AddFile` | `level u8` + `FileMeta` |
//! | 3 | `DelFile` | `level u8` + `sst_id u64` |
//! | 4 | `AddSegment` | `SegmentMeta` |
//! | 5 | `UpdateSegment` | `seg_id u32` + `committed_len u64` + `discardable_bytes u64` |
//! | 6 | `DropSegment` | `seg_id u32` |
//! | 7 | `SetLogNumber` | `log_number u64` |
//! | 8 | `CompactionProgress` | `level u8` + `start_key` + `end_key` + `done_bytes u64` |
//! | 9 | `SnapshotMarker` | `1` 字节：0=begin 1=end（DD-027） |
//! | 10 | `SegmentRefs` | `seg_id u32` + `count u32` + `ref u32 × count`（跨段去重的 pin 依据） |
//!
//! **DD-027**：01 篇 §7.1 的 type 9 只写"Snapshot 起止标记，见 7.2"，而 §7.2 描述的是
//! snapshot **文件**，没有定义 edit 内的标记编码。落地为 1 字节 `0=begin / 1=end`：
//! 追加日志里用它圈出"一次全量快照覆盖的 edit 区间"，便于诊断与增量校验；回放时忽略
//! 语义（不影响状态），只在 `ebony-inspect` 里展示。
//!
//! 未知 `type` **直接报错**而不是跳过：manifest 是元数据唯一权威，静默跳过未知 edit
//! 会导致"文件集合与真实磁盘不一致"，比启动失败危险得多（01 篇 §10 的兼容规则）。
//!
//! # FileMeta（§7.3，磁盘形态）
//!
//! ```text
//! [sst_id u64][file_size u64][level u8][flags u8]
//! [smallest_key: u16 len + bytes][largest_key: u16 len + bytes]
//! [seqno_min u64][seqno_max u64][entry_count u64][deleted_count u64]
//! [vlog_live_bytes u64][reserved u8×8]
//! ```
//!
//! # SegmentMeta（§7.4）
//!
//! ```text
//! [seg_id u32][committed_len u64][total_bytes u64][discardable_bytes u64]
//! [live_bytes u64][state u8][reserved u8×7]
//! ```
//!
//! # snapshot 文件（§7.2）
//!
//! ```text
//! header: magic u32 | version u16 | flags u16 | seq u64 | file_count u32 | seg_count u32
//! body  : FileMeta × file_count ; SegmentMeta × seg_count
//! tail  : crc32c u32（覆盖 header + body）
//! ```

use crate::types::coding::{crc32c, get_u16, get_u32, get_u64, get_u8, take, DecodeError};

/// snapshot 文件 magic：`"EBMF"`。
pub const MANIFEST_MAGIC: u32 = 0x4542_4D46;

/// snapshot 文件格式版本。
pub const MANIFEST_FORMAT_VERSION: u16 = 1;

/// snapshot header 长度。
pub const MANIFEST_HEADER_SIZE: usize = 24;

/// edit type 码。
pub mod edit_type {
    pub const SET_SEQNO: u8 = 1;
    pub const ADD_FILE: u8 = 2;
    pub const DEL_FILE: u8 = 3;
    pub const ADD_SEGMENT: u8 = 4;
    pub const UPDATE_SEGMENT: u8 = 5;
    pub const DROP_SEGMENT: u8 = 6;
    pub const SET_LOG_NUMBER: u8 = 7;
    pub const COMPACTION_PROGRESS: u8 = 8;
    pub const SNAPSHOT_MARKER: u8 = 9;
    pub const SEGMENT_REFS: u8 = 10;
}

/// vLog 段状态（命名与 05 篇 §3 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum SegmentState {
    Active = 0,
    Sealed = 1,
    GcSource = 2,
    PendingDrop = 3,
    Dead = 4,
}

impl SegmentState {
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(SegmentState::Active),
            1 => Ok(SegmentState::Sealed),
            2 => Ok(SegmentState::GcSource),
            3 => Ok(SegmentState::PendingDrop),
            4 => Ok(SegmentState::Dead),
            other => Err(DecodeError::BadTag(other)),
        }
    }

    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 该状态的段是否可能被读路径引用（用于延迟删除判定，05 篇 §3）。
    #[inline]
    pub fn is_readable(self) -> bool {
        matches!(
            self,
            SegmentState::Active
                | SegmentState::Sealed
                | SegmentState::GcSource
                | SegmentState::PendingDrop
        )
    }
}

/// 一个 SST 文件的元数据（manifest 与内存 `Version` 的唯一权威形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub sst_id: u64,
    pub file_size: u64,
    pub level: u8,
    pub flags: u8,
    pub smallest_key: Vec<u8>,
    pub largest_key: Vec<u8>,
    pub seqno_min: u64,
    pub seqno_max: u64,
    pub entry_count: u64,
    pub deleted_count: u64,
    pub vlog_live_bytes: u64,
}

impl FileMeta {
    /// 编码长度（用于 snapshot 预分配）。
    pub fn encoded_len(&self) -> usize {
        8 + 8
            + 1
            + 1
            + 2
            + self.smallest_key.len()
            + 2
            + self.largest_key.len()
            + 8
            + 8
            + 8
            + 8
            + 8
            + 8
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        assert!(
            self.smallest_key.len() <= u16::MAX as usize
                && self.largest_key.len() <= u16::MAX as usize,
            "FileMeta key 超长"
        );
        out.reserve(self.encoded_len());
        out.extend_from_slice(&self.sst_id.to_le_bytes());
        out.extend_from_slice(&self.file_size.to_le_bytes());
        out.push(self.level);
        out.push(self.flags);
        out.extend_from_slice(&(self.smallest_key.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.smallest_key);
        out.extend_from_slice(&(self.largest_key.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.largest_key);
        out.extend_from_slice(&self.seqno_min.to_le_bytes());
        out.extend_from_slice(&self.seqno_max.to_le_bytes());
        out.extend_from_slice(&self.entry_count.to_le_bytes());
        out.extend_from_slice(&self.deleted_count.to_le_bytes());
        out.extend_from_slice(&self.vlog_live_bytes.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]); // reserved
    }

    /// 从 `buf[off..]` 解码，返回 `(meta, 消耗字节数)`。
    pub fn decode_from(buf: &[u8], off: usize) -> Result<(Self, usize), DecodeError> {
        let mut cur = off;
        let sst_id = get_u64(buf, cur)?;
        cur += 8;
        let file_size = get_u64(buf, cur)?;
        cur += 8;
        let level = get_u8(buf, cur)?;
        cur += 1;
        let flags = get_u8(buf, cur)?;
        cur += 1;
        let sk_len = get_u16(buf, cur)? as usize;
        cur += 2;
        let smallest_key = take(buf, cur, sk_len)?.to_vec();
        cur += sk_len;
        let lk_len = get_u16(buf, cur)? as usize;
        cur += 2;
        let largest_key = take(buf, cur, lk_len)?.to_vec();
        cur += lk_len;
        let seqno_min = get_u64(buf, cur)?;
        cur += 8;
        let seqno_max = get_u64(buf, cur)?;
        cur += 8;
        let entry_count = get_u64(buf, cur)?;
        cur += 8;
        let deleted_count = get_u64(buf, cur)?;
        cur += 8;
        let vlog_live_bytes = get_u64(buf, cur)?;
        cur += 8;
        let reserved = take(buf, cur, 8)?;
        if reserved.iter().any(|&x| x != 0) {
            return Err(DecodeError::BadPadding { byte: reserved[0] });
        }
        cur += 8;
        Ok((
            FileMeta {
                sst_id,
                file_size,
                level,
                flags,
                smallest_key,
                largest_key,
                seqno_min,
                seqno_max,
                entry_count,
                deleted_count,
                vlog_live_bytes,
            },
            cur - off,
        ))
    }
}

/// vLog 段内 entry 的存储格式，写在 `SegmentMeta` 的 reserved 首字节。
///
/// 这是**降级门禁**：老二进制要求 reserved 全零，因此"含压缩 entry 的段"会让老版本
/// 在 decode manifest 时显式报错，而不是把压缩载荷当成值静默返回。不含压缩 entry 的段
/// （格式仍是 `RAW`）reserved 保持全零，老版本照旧可读。
pub const VLOG_FORMAT_RAW: u8 = 0;
/// 段内含逐条 zstd 压缩的 entry（见 `types::vlog_entry` 的值区格式）。
pub const VLOG_FORMAT_ENTRY_ZSTD: u8 = 1;
/// 段内含**去重引用** entry（内容感知编码）。
///
/// 引用条目的值区只有 12 字节，指向（可能跨段的）另一条 entry；读路径必须跟随引用。
/// 老版本的 decode 只接受 `0/1`，因此含引用的段会让老版本显式报错，
/// 而不是把 12 字节引用当成值返回。
pub const VLOG_FORMAT_ENTRY_DEDUP: u8 = 2;
/// 段内含 **CDC 分块表** entry。
pub const VLOG_FORMAT_ENTRY_CDC: u8 = 4;
/// 段内含 **CDC 去重块** entry（key 恒为空）。
pub const VLOG_FORMAT_ENTRY_BLOCK: u8 = 8;
/// 段内含 **delta 前缀增量** entry（P2-②）。
pub const VLOG_FORMAT_ENTRY_DELTA: u8 = 16;
/// 同时含压缩 entry 与引用 entry（位掩码取或的结果）。
pub const VLOG_FORMAT_ENTRY_ZSTD_DEDUP: u8 = VLOG_FORMAT_ENTRY_ZSTD | VLOG_FORMAT_ENTRY_DEDUP;
/// 当前二进制认识的格式上限（含）。
pub const VLOG_FORMAT_MAX_KNOWN: u8 = VLOG_FORMAT_ENTRY_ZSTD
    | VLOG_FORMAT_ENTRY_DEDUP
    | VLOG_FORMAT_ENTRY_CDC
    | VLOG_FORMAT_ENTRY_BLOCK
    | VLOG_FORMAT_ENTRY_DELTA;

/// 段内 entry 的存储格式（[`VLOG_FORMAT_RAW`] / [`VLOG_FORMAT_ENTRY_ZSTD`] /
/// [`VLOG_FORMAT_ENTRY_DEDUP`] / [`VLOG_FORMAT_ENTRY_ZSTD_DEDUP`] /
/// [`VLOG_FORMAT_ENTRY_CDC`] / [`VLOG_FORMAT_ENTRY_BLOCK`]）。
/// 一个 vLog 段的元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentMeta {
    pub seg_id: u32,
    pub committed_len: u64,
    pub total_bytes: u64,
    pub discardable_bytes: u64,
    pub live_bytes: u64,
    pub state: SegmentState,
    /// 段内 entry 的存储格式（bit0 = 含压缩 entry，bit1 = 含引用 entry，见 [`VLOG_FORMAT_RAW`]）。
    pub vlog_format: u8,
}

impl SegmentMeta {
    pub const ENCODED_LEN: usize = 4 + 8 + 8 + 8 + 8 + 1 + 7;

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.seg_id.to_le_bytes());
        out.extend_from_slice(&self.committed_len.to_le_bytes());
        out.extend_from_slice(&self.total_bytes.to_le_bytes());
        out.extend_from_slice(&self.discardable_bytes.to_le_bytes());
        out.extend_from_slice(&self.live_bytes.to_le_bytes());
        out.push(self.state.as_u8());
        // reserved: [0] = vlog_format，[1] = codec（当前恒 0 = zstd），[2..7] 必须为 0。
        out.push(self.vlog_format);
        out.extend_from_slice(&[0u8; 6]);
    }

    pub fn decode_from(buf: &[u8], off: usize) -> Result<(Self, usize), DecodeError> {
        let mut cur = off;
        let seg_id = get_u32(buf, cur)?;
        cur += 4;
        let committed_len = get_u64(buf, cur)?;
        cur += 8;
        let total_bytes = get_u64(buf, cur)?;
        cur += 8;
        let discardable_bytes = get_u64(buf, cur)?;
        cur += 8;
        let live_bytes = get_u64(buf, cur)?;
        cur += 8;
        let state = SegmentState::from_u8(get_u8(buf, cur)?)?;
        cur += 1;
        let reserved = take(buf, cur, 7)?;
        let vlog_format = reserved[0];
        if vlog_format > VLOG_FORMAT_MAX_KNOWN {
            return Err(DecodeError::BadPadding { byte: vlog_format });
        }
        if reserved[1..].iter().any(|&x| x != 0) {
            return Err(DecodeError::BadPadding { byte: reserved[1] });
        }
        cur += 7;
        Ok((
            SegmentMeta {
                seg_id,
                committed_len,
                total_bytes,
                discardable_bytes,
                live_bytes,
                state,
                vlog_format,
            },
            cur - off,
        ))
    }
}

/// compaction 进度（04 篇的 `CompactionProgress` 持久化形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionProgress {
    pub level: u8,
    pub start_key: Vec<u8>,
    pub end_key: Vec<u8>,
    pub done_bytes: u64,
}

/// 一条 manifest edit。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionEdit {
    /// 已持久化的最大 seqno。
    SetSeqno(u64),
    AddFile(FileMeta),
    DelFile {
        level: u8,
        sst_id: u64,
    },
    AddSegment(SegmentMeta),
    UpdateSegment {
        seg_id: u32,
        committed_len: u64,
        discardable_bytes: u64,
    },
    DropSegment(u32),
    /// 段 `seg_id` 的 entry 引用到的**其它段号集合**（跨段去重 / CDC 的 pin 依据）。
    ///
    /// 语义是**覆盖**该段的 out-refs 列表（幂等）；写入时机与该段 `committed_len`
    /// 的推进同一次 manifest commit，因此"段内已提交的引用"与"被 pin 的目标段"
    /// 永远一起持久化。GC 选段时 in-degree > 0 的段不可回收（详见方案文档）。
    SegmentRefs {
        seg_id: u32,
        refs: Vec<u32>,
    },
    /// 此后 WAL 重放的起点。
    SetLogNumber(u64),
    CompactionProgress(CompactionProgress),
    /// `true` = 一次快照区间结束（DD-027）。
    SnapshotMarker {
        end: bool,
    },
}

impl VersionEdit {
    /// edit 的 type 码。
    pub fn type_code(&self) -> u8 {
        match self {
            VersionEdit::SetSeqno(_) => edit_type::SET_SEQNO,
            VersionEdit::AddFile(_) => edit_type::ADD_FILE,
            VersionEdit::DelFile { .. } => edit_type::DEL_FILE,
            VersionEdit::AddSegment(_) => edit_type::ADD_SEGMENT,
            VersionEdit::UpdateSegment { .. } => edit_type::UPDATE_SEGMENT,
            VersionEdit::DropSegment(_) => edit_type::DROP_SEGMENT,
            VersionEdit::SegmentRefs { .. } => edit_type::SEGMENT_REFS,
            VersionEdit::SetLogNumber(_) => edit_type::SET_LOG_NUMBER,
            VersionEdit::CompactionProgress(_) => edit_type::COMPACTION_PROGRESS,
            VersionEdit::SnapshotMarker { .. } => edit_type::SNAPSHOT_MARKER,
        }
    }

    /// 只编码 payload（不含 type/len/crc）。
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        match self {
            VersionEdit::SetSeqno(seq) => out.extend_from_slice(&seq.to_le_bytes()),
            VersionEdit::AddFile(m) => {
                out.push(m.level);
                m.encode_into(&mut out);
            }
            VersionEdit::DelFile { level, sst_id } => {
                out.push(*level);
                out.extend_from_slice(&sst_id.to_le_bytes());
            }
            VersionEdit::AddSegment(s) => s.encode_into(&mut out),
            VersionEdit::UpdateSegment {
                seg_id,
                committed_len,
                discardable_bytes,
            } => {
                out.extend_from_slice(&seg_id.to_le_bytes());
                out.extend_from_slice(&committed_len.to_le_bytes());
                out.extend_from_slice(&discardable_bytes.to_le_bytes());
            }
            VersionEdit::DropSegment(seg_id) => out.extend_from_slice(&seg_id.to_le_bytes()),
            VersionEdit::SegmentRefs { seg_id, refs } => {
                out.extend_from_slice(&seg_id.to_le_bytes());
                out.extend_from_slice(&(refs.len() as u32).to_le_bytes());
                for r in refs {
                    out.extend_from_slice(&r.to_le_bytes());
                }
            }
            VersionEdit::SetLogNumber(n) => out.extend_from_slice(&n.to_le_bytes()),
            VersionEdit::CompactionProgress(p) => {
                out.push(p.level);
                assert!(
                    p.start_key.len() <= u16::MAX as usize && p.end_key.len() <= u16::MAX as usize,
                    "compaction 进度 key 超长"
                );
                out.extend_from_slice(&(p.start_key.len() as u16).to_le_bytes());
                out.extend_from_slice(&p.start_key);
                out.extend_from_slice(&(p.end_key.len() as u16).to_le_bytes());
                out.extend_from_slice(&p.end_key);
                out.extend_from_slice(&p.done_bytes.to_le_bytes());
            }
            VersionEdit::SnapshotMarker { end } => out.push(u8::from(*end)),
        }
        out
    }

    /// 编码为完整 record（含 type/len/crc），可直接追加到 `MANIFEST`。
    pub fn encode_record(&self) -> Vec<u8> {
        let payload = self.encode_payload();
        let mut out = Vec::with_capacity(5 + payload.len() + 4);
        out.push(self.type_code());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// 从 `buf[off..]` 解析一条 record，返回 `(edit, 消耗字节数)`。
    ///
    /// 截断、CRC 不符、未知 type、payload 长度不符都返回错误；
    /// 调用方（06 篇恢复流程）据此判断"未提交尾部"还是"真损坏"。
    pub fn decode_record(buf: &[u8], off: usize) -> Result<(Self, usize), DecodeError> {
        let ty = get_u8(buf, off)?;
        let len = get_u32(buf, off + 1)? as usize;
        let payload = take(buf, off + 5, len)?;
        let stored = get_u32(buf, off + 5 + len)?;
        let actual = crc32c(&buf[off..off + 5 + len]);
        if stored != actual {
            return Err(DecodeError::BadCrc {
                expect: stored,
                actual,
            });
        }
        let edit = Self::decode_payload(ty, payload)?;
        Ok((edit, 5 + len + 4))
    }

    fn decode_payload(ty: u8, p: &[u8]) -> Result<Self, DecodeError> {
        match ty {
            edit_type::SET_SEQNO => {
                expect_len(p, 8)?;
                Ok(VersionEdit::SetSeqno(get_u64(p, 0)?))
            }
            edit_type::ADD_FILE => {
                let level = get_u8(p, 0)?;
                let (mut m, _n) = FileMeta::decode_from(p, 1)?;
                m.level = level; // 以 payload 头部的 level 为准（FileMeta 内那份是冗余校验）
                Ok(VersionEdit::AddFile(m))
            }
            edit_type::DEL_FILE => {
                expect_len(p, 9)?;
                Ok(VersionEdit::DelFile {
                    level: get_u8(p, 0)?,
                    sst_id: get_u64(p, 1)?,
                })
            }
            edit_type::ADD_SEGMENT => {
                let (s, _n) = SegmentMeta::decode_from(p, 0)?;
                Ok(VersionEdit::AddSegment(s))
            }
            edit_type::UPDATE_SEGMENT => {
                expect_len(p, 20)?;
                Ok(VersionEdit::UpdateSegment {
                    seg_id: get_u32(p, 0)?,
                    committed_len: get_u64(p, 4)?,
                    discardable_bytes: get_u64(p, 12)?,
                })
            }
            edit_type::DROP_SEGMENT => {
                expect_len(p, 4)?;
                Ok(VersionEdit::DropSegment(get_u32(p, 0)?))
            }
            edit_type::SEGMENT_REFS => {
                if p.len() < 8 {
                    return Err(DecodeError::LengthMismatch {
                        declared: 8,
                        actual: p.len() as u64,
                    });
                }
                let seg_id = get_u32(p, 0)?;
                let count = get_u32(p, 4)? as usize;
                let want = 8 + count * 4;
                if p.len() != want {
                    return Err(DecodeError::LengthMismatch {
                        declared: want as u64,
                        actual: p.len() as u64,
                    });
                }
                let mut refs = Vec::with_capacity(count);
                for i in 0..count {
                    refs.push(get_u32(p, 8 + i * 4)?);
                }
                Ok(VersionEdit::SegmentRefs { seg_id, refs })
            }
            edit_type::SET_LOG_NUMBER => {
                expect_len(p, 8)?;
                Ok(VersionEdit::SetLogNumber(get_u64(p, 0)?))
            }
            edit_type::COMPACTION_PROGRESS => {
                let level = get_u8(p, 0)?;
                let sk_len = get_u16(p, 1)? as usize;
                let start_key = take(p, 3, sk_len)?.to_vec();
                let mut cur = 3 + sk_len;
                let ek_len = get_u16(p, cur)? as usize;
                cur += 2;
                let end_key = take(p, cur, ek_len)?.to_vec();
                cur += ek_len;
                let done_bytes = get_u64(p, cur)?;
                cur += 8;
                if cur != p.len() {
                    return Err(DecodeError::TrailingBytes {
                        extra: p.len() - cur,
                    });
                }
                Ok(VersionEdit::CompactionProgress(CompactionProgress {
                    level,
                    start_key,
                    end_key,
                    done_bytes,
                }))
            }
            edit_type::SNAPSHOT_MARKER => {
                expect_len(p, 1)?;
                Ok(VersionEdit::SnapshotMarker {
                    end: get_u8(p, 0)? != 0,
                })
            }
            other => Err(DecodeError::BadTag(other)),
        }
    }
}

fn expect_len(p: &[u8], want: usize) -> Result<(), DecodeError> {
    if p.len() != want {
        return Err(DecodeError::LengthMismatch {
            declared: want as u64,
            actual: p.len() as u64,
        });
    }
    Ok(())
}

/// manifest 全量快照（`MANIFEST-<n>` 文件内容）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManifestSnapshot {
    pub seq: u64,
    pub files: Vec<FileMeta>,
    pub segments: Vec<SegmentMeta>,
}

impl ManifestSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            MANIFEST_HEADER_SIZE
                + self.files.iter().map(|f| f.encoded_len()).sum::<usize>()
                + self.segments.len() * SegmentMeta::ENCODED_LEN
                + 4,
        );
        out.extend_from_slice(&MANIFEST_MAGIC.to_le_bytes());
        out.extend_from_slice(&MANIFEST_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(self.files.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.segments.len() as u32).to_le_bytes());
        debug_assert_eq!(out.len(), MANIFEST_HEADER_SIZE);
        for f in &self.files {
            f.encode_into(&mut out);
        }
        for s in &self.segments {
            s.encode_into(&mut out);
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, DecodeError> {
        if raw.len() < MANIFEST_HEADER_SIZE + 4 {
            return Err(DecodeError::Truncated {
                need: MANIFEST_HEADER_SIZE + 4,
                have: raw.len(),
            });
        }
        let crc_off = raw.len() - 4;
        let stored = get_u32(raw, crc_off)?;
        let actual = crc32c(&raw[..crc_off]);
        if stored != actual {
            return Err(DecodeError::BadCrc {
                expect: stored,
                actual,
            });
        }
        let magic = get_u32(raw, 0)?;
        if magic != MANIFEST_MAGIC {
            return Err(DecodeError::BadTag((magic & 0xFF) as u8));
        }
        let version = get_u16(raw, 4)?;
        if version > MANIFEST_FORMAT_VERSION {
            return Err(DecodeError::BadTag(version as u8));
        }
        let flags = get_u16(raw, 6)?;
        if flags != 0 {
            return Err(DecodeError::BadPadding {
                byte: (flags & 0xFF) as u8,
            });
        }
        let seq = get_u64(raw, 8)?;
        let file_count = get_u32(raw, 16)? as usize;
        let seg_count = get_u32(raw, 20)? as usize;
        let mut cur = MANIFEST_HEADER_SIZE;
        let mut files = Vec::with_capacity(file_count.min(1024));
        for _ in 0..file_count {
            let (m, n) = FileMeta::decode_from(raw, cur)?;
            cur += n;
            files.push(m);
        }
        let mut segments = Vec::with_capacity(seg_count.min(1024));
        for _ in 0..seg_count {
            let (s, n) = SegmentMeta::decode_from(raw, cur)?;
            cur += n;
            segments.push(s);
        }
        if cur != crc_off {
            return Err(DecodeError::TrailingBytes {
                extra: crc_off - cur,
            });
        }
        Ok(ManifestSnapshot {
            seq,
            files,
            segments,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::coding::{put_u16, put_u32};

    fn file_meta(id: u64) -> FileMeta {
        FileMeta {
            sst_id: id,
            file_size: 32 << 20,
            level: 2,
            flags: 0,
            smallest_key: format!("k{id:08}").into_bytes(),
            largest_key: format!("k{id:08}zz").into_bytes(),
            seqno_min: id * 10,
            seqno_max: id * 10 + 9,
            entry_count: 1000,
            deleted_count: 5,
            vlog_live_bytes: 1 << 20,
        }
    }

    fn segment_meta(id: u32) -> SegmentMeta {
        SegmentMeta {
            seg_id: id,
            committed_len: 1 << 20,
            total_bytes: 512 << 20,
            discardable_bytes: 4096,
            live_bytes: (1 << 20) - 4096,
            state: SegmentState::Sealed,
            vlog_format: VLOG_FORMAT_RAW,
        }
    }

    #[test]
    fn all_edit_types_roundtrip() {
        let edits = vec![
            VersionEdit::SetSeqno(12345),
            VersionEdit::AddFile(file_meta(7)),
            VersionEdit::DelFile {
                level: 3,
                sst_id: 99,
            },
            VersionEdit::AddSegment(segment_meta(5)),
            VersionEdit::UpdateSegment {
                seg_id: 5,
                committed_len: 1 << 30,
                discardable_bytes: 1 << 20,
            },
            VersionEdit::DropSegment(5),
            VersionEdit::SetLogNumber(777),
            VersionEdit::CompactionProgress(CompactionProgress {
                level: 2,
                start_key: b"aaa".to_vec(),
                end_key: b"zzz".to_vec(),
                done_bytes: 42 << 20,
            }),
            VersionEdit::SnapshotMarker { end: true },
            VersionEdit::SnapshotMarker { end: false },
        ];
        for e in edits {
            let rec = e.encode_record();
            let (got, n) = VersionEdit::decode_record(&rec, 0).unwrap();
            assert_eq!(n, rec.len());
            assert_eq!(got, e, "type={}", e.type_code());
        }
    }

    #[test]
    fn record_crc_covers_type_len_payload() {
        let e = VersionEdit::SetLogNumber(0x0102_0304_0506_0708);
        let rec = e.encode_record();
        for idx in [0usize, 1, 2, 5, 6, 12] {
            let mut t = rec.clone();
            t[idx] ^= 0x01;
            assert!(
                VersionEdit::decode_record(&t, 0).is_err(),
                "翻转 offset {idx} 应报错"
            );
        }
    }

    /// 段内去重（内容感知编码）的格式位：新版本必须认识 2/3，且**不认识 4**。
    ///
    /// 老版本的判定是 `vlog_format > 1` 即报错，所以 2/3 天然会被老版本拒绝；
    /// 这里守住另一半：越界值不能被当成合法格式静默接受。
    #[test]
    fn vlog_format_dedup_bits_roundtrip_and_reject_unknown() {
        for f in [
            VLOG_FORMAT_RAW,
            VLOG_FORMAT_ENTRY_ZSTD,
            VLOG_FORMAT_ENTRY_DEDUP,
            VLOG_FORMAT_ENTRY_ZSTD_DEDUP,
            VLOG_FORMAT_ENTRY_CDC,
            VLOG_FORMAT_ENTRY_BLOCK,
            VLOG_FORMAT_ENTRY_DELTA,
            VLOG_FORMAT_MAX_KNOWN,
        ] {
            let mut m = segment_meta(5);
            m.vlog_format = f;
            let rec = VersionEdit::AddSegment(m).encode_record();
            let (got, _) = VersionEdit::decode_record(&rec, 0).unwrap();
            assert_eq!(got, VersionEdit::AddSegment(m), "vlog_format={f}");
        }

        let mut m = segment_meta(5);
        m.vlog_format = VLOG_FORMAT_MAX_KNOWN + 1;
        let rec = VersionEdit::AddSegment(m).encode_record();
        assert!(
            VersionEdit::decode_record(&rec, 0).is_err(),
            "未知 vlog_format 必须显式报错"
        );
    }

    #[test]
    fn segment_refs_roundtrip_and_truncation_rejected() {
        let edit = VersionEdit::SegmentRefs {
            seg_id: 9,
            refs: vec![2, 5, 7],
        };
        let rec = edit.encode_record();
        let (got, used) = VersionEdit::decode_record(&rec, 0).unwrap();
        assert_eq!(got, edit);
        assert_eq!(used, rec.len());

        // 空列表也合法（段里没有跨段引用）
        let edit = VersionEdit::SegmentRefs {
            seg_id: 3,
            refs: vec![],
        };
        let rec = edit.encode_record();
        assert_eq!(VersionEdit::decode_record(&rec, 0).unwrap().0, edit);

        // 声明 3 个元素但只给了 2 个 ⇒ 显式报错
        let mut bad = Vec::new();
        bad.extend_from_slice(&3u32.to_le_bytes());
        bad.extend_from_slice(&3u32.to_le_bytes());
        bad.extend_from_slice(&1u32.to_le_bytes());
        bad.extend_from_slice(&2u32.to_le_bytes());
        assert!(VersionEdit::decode_payload(edit_type::SEGMENT_REFS, &bad).is_err());
    }

    #[test]
    fn unknown_type_rejected() {
        let mut rec = VersionEdit::SetSeqno(1).encode_record();
        rec[0] = 42;
        let crc = crc32c(&rec[..rec.len() - 4]);
        let n = rec.len();
        put_u32(&mut rec, n - 4, crc);
        assert_eq!(
            VersionEdit::decode_record(&rec, 0),
            Err(DecodeError::BadTag(42))
        );
    }

    #[test]
    fn truncated_record_rejected() {
        let rec = VersionEdit::SetSeqno(9).encode_record();
        for n in 0..rec.len() {
            assert!(VersionEdit::decode_record(&rec[..n], 0).is_err(), "n={n}");
        }
    }

    #[test]
    fn sequential_parse_multiple_edits() {
        let edits = vec![
            VersionEdit::SetSeqno(1),
            VersionEdit::SetLogNumber(2),
            VersionEdit::AddFile(file_meta(3)),
            VersionEdit::SnapshotMarker { end: true },
        ];
        let mut buf = Vec::new();
        for e in &edits {
            buf.extend_from_slice(&e.encode_record());
        }
        let mut off = 0;
        let mut got = Vec::new();
        while off < buf.len() {
            let (e, n) = VersionEdit::decode_record(&buf, off).unwrap();
            off += n;
            got.push(e);
        }
        assert_eq!(got, edits);
    }

    #[test]
    fn payload_len_mismatch_rejected() {
        // SetSeqno 的 payload 必须 8 字节；手工造一个 4 字节的。
        let mut out = Vec::new();
        out.push(edit_type::SET_SEQNO);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            VersionEdit::decode_record(&out, 0),
            Err(DecodeError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn file_meta_roundtrip_and_reserved() {
        let m = file_meta(11);
        let mut buf = Vec::new();
        m.encode_into(&mut buf);
        assert_eq!(buf.len(), m.encoded_len());
        let (got, n) = FileMeta::decode_from(&buf, 0).unwrap();
        assert_eq!(n, buf.len());
        assert_eq!(got, m);

        // reserved 非 0 → 拒绝
        let n = buf.len();
        buf[n - 1] = 1;
        assert!(FileMeta::decode_from(&buf, 0).is_err());
    }

    #[test]
    fn segment_meta_roundtrip() {
        for state in [
            SegmentState::Active,
            SegmentState::Sealed,
            SegmentState::GcSource,
            SegmentState::PendingDrop,
            SegmentState::Dead,
        ] {
            let s = SegmentMeta {
                state,
                ..segment_meta(1)
            };
            let mut buf = Vec::new();
            s.encode_into(&mut buf);
            assert_eq!(buf.len(), SegmentMeta::ENCODED_LEN);
            let (got, n) = SegmentMeta::decode_from(&buf, 0).unwrap();
            assert_eq!(n, buf.len());
            assert_eq!(got, s);
        }
    }

    #[test]
    fn segment_vlog_format_roundtrip() {
        let mut s = segment_meta(5);
        s.vlog_format = VLOG_FORMAT_ENTRY_ZSTD;
        let mut buf = Vec::new();
        s.encode_into(&mut buf);
        assert_eq!(buf.len(), SegmentMeta::ENCODED_LEN);
        assert_eq!(&buf[SegmentMeta::ENCODED_LEN - 7..][..2], &[1, 0]);
        let (got, n) = SegmentMeta::decode_from(&buf, 0).unwrap();
        assert_eq!(n, buf.len());
        assert_eq!(got.vlog_format, VLOG_FORMAT_ENTRY_ZSTD);
        assert_eq!(got, s);
    }

    #[test]
    fn segment_unknown_vlog_format_is_rejected() {
        // 老版本靠这条拒绝"含新格式 entry 的库"，避免把未知字节当值读出来。
        // 0x20 超出 `VLOG_FORMAT_MAX_KNOWN`（0x1F，压缩/去重/CDC/块/delta 五位掩码）。
        let mut buf = Vec::new();
        segment_meta(5).encode_into(&mut buf);
        let end = buf.len();
        buf[end - 7] = 32;
        assert!(matches!(
            SegmentMeta::decode_from(&buf, 0),
            Err(DecodeError::BadPadding { byte: 32 })
        ));
    }

    #[test]
    fn segment_nonzero_reserved_tail_is_rejected() {
        let mut buf = Vec::new();
        segment_meta(5).encode_into(&mut buf);
        let end = buf.len();
        buf[end - 1] = 1;
        assert!(SegmentMeta::decode_from(&buf, 0).is_err());
    }

    #[test]
    fn segment_state_readability() {
        assert!(SegmentState::Active.is_readable());
        assert!(SegmentState::Sealed.is_readable());
        assert!(SegmentState::GcSource.is_readable());
        assert!(SegmentState::PendingDrop.is_readable());
        assert!(!SegmentState::Dead.is_readable());
    }

    #[test]
    fn snapshot_roundtrip() {
        let snap = ManifestSnapshot {
            seq: 1_000_000,
            files: (0..5).map(file_meta).collect(),
            segments: (0..3).map(segment_meta).collect(),
        };
        let raw = snap.encode();
        let got = ManifestSnapshot::decode(&raw).unwrap();
        assert_eq!(got, snap);
    }

    #[test]
    fn snapshot_empty_roundtrip() {
        let snap = ManifestSnapshot::default();
        let raw = snap.encode();
        assert_eq!(raw.len(), MANIFEST_HEADER_SIZE + 4);
        assert_eq!(ManifestSnapshot::decode(&raw).unwrap(), snap);
    }

    #[test]
    fn snapshot_crc_and_version_checks() {
        let snap = ManifestSnapshot {
            seq: 7,
            files: vec![file_meta(1)],
            segments: vec![],
        };
        let mut raw = snap.encode();
        let n = raw.len();
        raw[n - 5] ^= 0xFF; // 破坏 body
        assert!(matches!(
            ManifestSnapshot::decode(&raw),
            Err(DecodeError::BadCrc { .. })
        ));

        let mut raw = snap.encode();
        raw[0] ^= 0xFF; // 破坏 magic
        assert!(ManifestSnapshot::decode(&raw).is_err());

        // 版本高于支持版本 → 拒绝（01 篇 §10）
        let mut raw = snap.encode();
        put_u16(&mut raw, 4, MANIFEST_FORMAT_VERSION + 1);
        let crc = crc32c(&raw[..raw.len() - 4]);
        let n = raw.len();
        put_u32(&mut raw, n - 4, crc);
        assert!(ManifestSnapshot::decode(&raw).is_err());
    }

    #[test]
    fn snapshot_truncated_rejected() {
        let snap = ManifestSnapshot {
            seq: 1,
            files: vec![file_meta(1), file_meta(2)],
            segments: vec![segment_meta(1)],
        };
        let raw = snap.encode();
        for cut in [0usize, 1, MANIFEST_HEADER_SIZE, raw.len() - 1] {
            assert!(ManifestSnapshot::decode(&raw[..cut]).is_err(), "cut={cut}");
        }
    }
}
