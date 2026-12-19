//! 01 篇 §11 的格式验收：**规范必须足够精确，能唯一推出字节序列**。
//!
//! 这些用例的共同思路：**手写**期望字节（按文档里的偏移逐字段拼），再与实现的
//! 编码器比对。如果文档漏了 padding 位置、crc 覆盖域或字段宽度，手写版就对不上。
//!
//! | 项 | 断言 |
//! |---|---|
//! | 1 | 一次 `set(k,v)` 的 WAL 与 vLog 字节序列可从本篇唯一推出 |
//! | 3 | WAL 记录不跨 32KB block，写入器与解析器双向一致（32767B 边界） |
//! | 5 | footer 64B 字段总长 = 64，`footer_crc32c` 覆盖 [0,48) |
//! | 6 | index 用 `last_key` + `upper_bound` 唯一定位任一 key 的 block |
//! | 8 | 所有保留位（`reserved`/`flags`/`pad`）非 0 时被拒绝 ⇒ P2 扩展不会污染 v1 |

use ebony::types::coding::crc32c;
use ebony::types::sst_index::{parse_index, upper_bound, IndexBuilder};
use ebony::types::sst_meta::{BlockHandle, Footer, FOOTER_SIZE};
use ebony::types::value_ref::ValueRef;
use ebony::types::vlog_entry::{
    append_entry, encoded_len, padding_for, parse_entry, VLOG_HEADER_SIZE,
};
use ebony::types::wal_record::{
    append_phys_record, parse_phys_record, plan_fragments, PlanPiece, RecordType, WAL_BLOCK_SIZE,
    WAL_MAX_PAYLOAD, WAL_PHYS_HEADER_SIZE,
};

// ---------------------------------------------------------------------------
// 项 1：vLog entry 的字节序列可从 §5.1 唯一推出
// ---------------------------------------------------------------------------

/// 按 §5.1 的布局**手写**一条 vLog entry，与 `append_entry` 的输出逐字节比对。
///
/// §5.1：
/// ```text
/// [0..4]  crc32c  覆盖 [4 .. 4+body_len]（含 pad）
/// [4..5]  meta    bit0 = GC 拷贝产物
/// [5..7]  klen    u16
/// [7..11] vlen    u32
/// [11..]  key
/// [..]    value
/// [..]    pad 0x00 → 补齐到 4B
/// ```
#[test]
fn vlog_entry_bytes_are_derivable_from_spec() {
    let key = b"hello";
    let value = b"world!";

    // ---- 按文档手写 ----
    let body = 1 + 2 + 4 + key.len() + value.len(); // meta + klen + vlen + k + v
    let pad = (4 - body % 4) % 4;
    let mut expect = Vec::new();
    expect.extend_from_slice(&[0u8; 4]); // crc 占位，稍后回填
    expect.push(0u8); // meta = 0（普通写入）
    expect.extend_from_slice(&(key.len() as u16).to_le_bytes());
    expect.extend_from_slice(&(value.len() as u32).to_le_bytes());
    expect.extend_from_slice(key);
    expect.extend_from_slice(value);
    expect.extend_from_slice(&vec![0u8; pad]);
    // crc 覆盖 [4 .. 4+body_len)（含 pad，不含 crc 自身）
    let crc = crc32c(&expect[4..4 + body + pad]);
    expect[0..4].copy_from_slice(&crc.to_le_bytes());

    // ---- 实现 ----
    let mut got = Vec::new();
    let n = append_entry(&mut got, key, value, 0);
    assert_eq!(n, got.len(), "append_entry 返回的写入长度必须等于实际写出");
    assert_eq!(got, expect, "vLog entry 的字节序列必须能从 §5.1 唯一推出");

    // 文档推导的长度也必须与实现一致
    assert_eq!(padding_for(key.len(), value.len()), pad);
    assert_eq!(encoded_len(key.len(), value.len()), expect.len());
    assert_eq!(VLOG_HEADER_SIZE, 11);

    // 反向：解析回来内容一致
    let parsed = parse_entry(&got, 0).expect("应能解析");
    assert_eq!(parsed.key, key);
    assert_eq!(parsed.value, value);
}

// ---------------------------------------------------------------------------
// 项 1（续）：WAL 物理 record 的字节序列可从 §4.2 唯一推出
// ---------------------------------------------------------------------------

/// 按 §4.2 手写一条 WAL 物理 record，与 `append_phys_record` 比对。
///
/// §4.2 + DD-025：`[crc u32][payload_len u16][rec_type u8][payload]`，
/// **crc 覆盖 `[4 .. 7+payload_len)`**（即 payload_len + rec_type + payload）。
#[test]
fn wal_record_bytes_are_derivable_from_spec() {
    let payload = b"abcdef";

    let mut expect = Vec::new();
    expect.extend_from_slice(&[0u8; 4]); // crc 占位
    expect.extend_from_slice(&(payload.len() as u16).to_le_bytes()); // [4..6]
    expect.push(1u8); // [6] rec_type = Full
    expect.extend_from_slice(payload); // [7..]
    let cover_end = 7 + payload.len();
    let crc = crc32c(&expect[4..cover_end]);
    expect[0..4].copy_from_slice(&crc.to_le_bytes());

    let mut got = Vec::new();
    let n = append_phys_record(&mut got, RecordType::Full, payload);
    assert_eq!(n, got.len());
    assert_eq!(got, expect, "WAL record 的字节序列必须能从 §4.2 唯一推出");

    // crc 覆盖域的边界：改 payload 最后一个字节必须被发现；
    // 改 crc 自身不应被 crc 校验捕获（它不在覆盖域内）—— 这里只验前者。
    let mut bad = got.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xFF;
    assert!(
        parse_phys_record(&bad, 0).is_err(),
        "payload 末字节被改必须被 crc 捕获（覆盖域必须含 payload 末尾）"
    );

    let rec = parse_phys_record(&got, 0).unwrap().unwrap();
    assert_eq!(rec.payload, payload);
    assert_eq!(rec.rec_type, RecordType::Full);
}

// ---------------------------------------------------------------------------
// 项 3：WAL 记录不跨 32KB block（双向验证，32767B 边界）
// ---------------------------------------------------------------------------

/// 写入器的切分计划与解析器的拼装必须**双向一致**，且**任何物理 record 都不跨 block**。
///
/// 重点覆盖 32767B 边界：`space = 32768 - 1 = 32767` 时，头部 7B 之后能放
/// 32760B payload，刚好比 `WAL_MAX_PAYLOAD` 少 1 字节 —— 这里最容易写出
/// "差一个字节"的分片。
#[test]
fn wal_fragments_never_cross_block_boundary() {
    // 覆盖多个 block_off：0、1、7、8、32760、32761、32767
    for block_off in [0usize, 1, 7, 8, 32_760, 32_761, 32_767] {
        for logical_len in [
            1usize,
            WAL_PHYS_HEADER_SIZE,
            WAL_MAX_PAYLOAD,
            WAL_MAX_PAYLOAD + 1,
            100 * 1024,
        ] {
            let plan = plan_fragments(logical_len, block_off);

            // ① 每个物理 record 的 payload 都放得进"当前 block 剩余空间"
            let mut cur = block_off;
            let mut payload_total = 0usize;
            for piece in &plan {
                match piece {
                    PlanPiece::ZeroPad(n) => {
                        assert!(
                            cur + n <= WAL_BLOCK_SIZE,
                            "零填充越过 block 末尾（cur={cur}, n={n}）"
                        );
                        cur = 0; // 换到新 block
                    }
                    PlanPiece::Record { payload_len, .. } => {
                        assert!(
                            *payload_len <= WAL_MAX_PAYLOAD,
                            "payload {payload_len} 超过 WAL_MAX_PAYLOAD {WAL_MAX_PAYLOAD}"
                        );
                        assert!(
                            cur + WAL_PHYS_HEADER_SIZE + payload_len <= WAL_BLOCK_SIZE,
                            "物理 record 跨 block（cur={cur}, payload={payload_len}）"
                        );
                        cur += WAL_PHYS_HEADER_SIZE + payload_len;
                        payload_total += payload_len;
                        // 恰好填满一个 block 时，下一条 record 从新 block 的 0 开始
                        // （计划里不会为"剩余 0 字节"发一个 ZeroPad(0)）。
                        if cur == WAL_BLOCK_SIZE {
                            cur = 0;
                        }
                    }
                }
            }
            assert_eq!(
                payload_total, logical_len,
                "各片 payload 之和必须等于逻辑长度（block_off={block_off}, len={logical_len}）"
            );
        }
    }
}

/// 32767B 边界：物理上**真的写出来**，再逐条解析回去，payload 必须原样拼回。
///
/// 这条与上一条互补：上一条验"计划"，这条验"计划 → 字节 → 解析"整条链路。
#[test]
fn wal_32767_boundary_round_trips_through_real_bytes() {
    // 先在一个 block 里占掉 1 字节，使剩余 32767
    let mut buf = vec![0u8; 1];
    let mut cur_off = 1usize;

    // 逻辑记录长度取 "刚好填满剩余空间" 与 "多 1 字节" 两种
    for logical_len in [WAL_BLOCK_SIZE - 1 - WAL_PHYS_HEADER_SIZE, WAL_BLOCK_SIZE] {
        let payload: Vec<u8> = (0..logical_len).map(|i| (i % 251) as u8).collect();
        let plan = plan_fragments(logical_len, cur_off);

        let mut starts: Vec<(usize, RecordType, usize)> = Vec::new();
        let mut written = 0usize;
        for piece in &plan {
            match piece {
                PlanPiece::ZeroPad(n) => {
                    buf.extend(std::iter::repeat_n(0u8, *n));
                    cur_off = 0;
                }
                PlanPiece::Record {
                    rec_type,
                    payload_len,
                } => {
                    let at = buf.len();
                    append_phys_record(
                        &mut buf,
                        *rec_type,
                        &payload[written..written + *payload_len],
                    );
                    starts.push((at, *rec_type, *payload_len));
                    written += *payload_len;
                    cur_off += WAL_PHYS_HEADER_SIZE + payload_len;
                    if cur_off == WAL_BLOCK_SIZE {
                        cur_off = 0; // 恰好填满 ⇒ 下一条从新 block 开始
                    }
                }
            }
        }
        assert_eq!(written, logical_len, "计划必须覆盖全部 payload");

        // 解析回去：逐片取出 payload 拼装
        let mut reassembled = Vec::new();
        for (at, want_type, want_len) in &starts {
            let rec = parse_phys_record(&buf, *at)
                .unwrap_or_else(|e| panic!("解析失败 at {at}: {e}"))
                .unwrap_or_else(|| panic!("at {at} 应能解析出一条 record"));
            assert_eq!(rec.rec_type, *want_type);
            assert_eq!(rec.payload.len(), *want_len);
            reassembled.extend_from_slice(rec.payload);
        }
        assert_eq!(
            reassembled, payload,
            "解析器拼回的 payload 必须与写入完全一致（len={logical_len}）"
        );
    }
}

// ---------------------------------------------------------------------------
// 项 5：footer 64B 字段布局
// ---------------------------------------------------------------------------

/// §6.7 的 footer 表：字段总长必须恰好 64，`footer_crc32c` 覆盖 `[0,48)`，
/// 保留区 `[52,64)` 全 0。
#[test]
fn footer_layout_matches_spec() {
    let footer = Footer {
        format_version: 2,
        flags: ebony::types::sst_meta::FOOTER_FLAG_ENTRIES_HAVE_SEQNO,
        level: 3,
        index: BlockHandle::new(0x1234, 100),
        bloom: BlockHandle::new(0x5678, 200),
        meta: BlockHandle::new(0x9abc, 300),
        entry_count: 4242,
    };
    let bytes = footer.encode();
    assert_eq!(bytes.len(), 64, "footer 必须恰好 64B");
    assert_eq!(FOOTER_SIZE, 64);

    // 逐字段偏移（§6.7 表格）
    assert_eq!(
        u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
        ebony::types::sst_meta::SST_MAGIC,
        "[0..4) magic"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
        2,
        "[4..6) format_version"
    );
    assert_eq!(
        bytes[6],
        ebony::types::sst_meta::FOOTER_FLAG_ENTRIES_HAVE_SEQNO,
        "[6] flags bit0 = entry 携带 seqno（v2）"
    );
    assert_eq!(bytes[7], 3, "[7] level");
    // [8..20) index handle：off u48 + len u32
    let off = |b: &[u8], at: usize| -> u64 {
        let mut t = [0u8; 8];
        t[..6].copy_from_slice(&b[at..at + 6]);
        u64::from_le_bytes(t)
    };
    assert_eq!(off(&bytes, 8), 0x1234, "[8..14) index.offset");
    assert_eq!(
        u32::from_le_bytes(bytes[14..18].try_into().unwrap()),
        100,
        "[14..18) index.len"
    );
    assert_eq!(off(&bytes, 20), 0x5678, "[20..26) bloom.offset");
    assert_eq!(
        u32::from_le_bytes(bytes[26..30].try_into().unwrap()),
        200,
        "[26..30) bloom.len"
    );
    assert_eq!(off(&bytes, 32), 0x9abc, "[32..38) meta.offset");
    assert_eq!(
        u32::from_le_bytes(bytes[38..42].try_into().unwrap()),
        300,
        "[38..42) meta.len"
    );
    assert_eq!(
        u32::from_le_bytes(bytes[44..48].try_into().unwrap()),
        4242,
        "[44..48) entry_count"
    );
    // [48..52) crc 覆盖 [0,48)
    let stored = u32::from_le_bytes(bytes[48..52].try_into().unwrap());
    assert_eq!(stored, crc32c(&bytes[..48]), "[48..52) crc 必须覆盖 [0,48)");
    // [52..64) reserved 全 0
    assert!(
        bytes[52..].iter().all(|b| *b == 0),
        "[52..64) reserved 必须全 0"
    );

    // 反向：解析回来字段一致
    let back = Footer::decode(&bytes).unwrap();
    assert_eq!(back.level, 3);
    assert_eq!(back.entry_count, 4242);
    assert_eq!(back.index.offset, 0x1234);
    assert_eq!(back.meta.len, 300);
}

// ---------------------------------------------------------------------------
// 项 6：index 用 last_key + upper_bound 唯一定位任一 key 的 block
// ---------------------------------------------------------------------------

/// `upper_bound` 的语义：返回**第一个 `last_key >= target` 的 block 下标**。
///
/// 用 restart 间隔（16）的整数倍做 key，覆盖"key 恰好是某块的 last_key"、
/// "key 落在两块之间"、"key 比所有 last_key 都大"三种边界。
#[test]
fn index_upper_bound_locates_every_key_including_restart_boundaries() {
    // 3 个 block，last_key 分别在第 16/32/48 条（restart 间隔的整数倍）
    let last_keys: Vec<Vec<u8>> = vec![
        format!("k{:03}", 15).into_bytes(),
        format!("k{:03}", 31).into_bytes(),
        format!("k{:03}", 47).into_bytes(),
    ];
    let mut b = IndexBuilder::new();
    for (i, k) in last_keys.iter().enumerate() {
        b.add(k, BlockHandle::new(4096 * (i as u64 + 1), 100));
    }
    let raw = b.finish();
    let index = parse_index(&raw).expect("index 必须可解析");
    assert_eq!(index.len(), 3);

    // ① 恰好等于某块的 last_key → 必须定位到该块（不是下一块）
    for (i, k) in last_keys.iter().enumerate() {
        assert_eq!(
            upper_bound(&index, k),
            Some(i),
            "key {} 恰好是第 {i} 块的 last_key，必须定位到该块",
            String::from_utf8_lossy(k)
        );
    }

    // ② 落在块之间 → 定位到下一块
    assert_eq!(upper_bound(&index, b"k016"), Some(1));
    assert_eq!(upper_bound(&index, b"k032"), Some(2));

    // ③ 小于第一块 last_key → 第 0 块
    assert_eq!(upper_bound(&index, b"k000"), Some(0));

    // ④ 大于所有 last_key → None（不在本文件）
    assert_eq!(upper_bound(&index, b"k999"), None);

    // ⑤ 覆盖每一个 key（含 restart 边界 16/32/48 与其邻居）都能定位
    for i in 0..48u32 {
        let key = format!("k{i:03}");
        let idx = upper_bound(&index, key.as_bytes())
            .unwrap_or_else(|| panic!("{key} 必须能定位到某个 block"));
        assert!(idx < 3, "{key} 定位到越界 block {idx}");
    }
}

// ---------------------------------------------------------------------------
// 项 8：保留位（reserved/flags/pad）非 0 必须被拒绝
// ---------------------------------------------------------------------------

/// P2 的扩展**只能**落在 `reserved`/`flags` 上。为此 v1 必须做到：
/// 这些字节非 0 时**显式拒绝**，否则"未来的 P2 写入者"会被 v1 静默误解析。
#[test]
fn reserved_bits_reject_non_zero_values() {
    // ① footer 的 flags[6] 出现未知位 → 拒绝（bit0 是 v2 已启用的 entry-seqno）
    let footer = Footer {
        format_version: 2,
        flags: 0,
        level: 0,
        index: BlockHandle::new(4096, 10),
        bloom: BlockHandle::new(8192, 10),
        meta: BlockHandle::new(12288, 10),
        entry_count: 1,
    };
    let mut bytes = footer.encode();
    bytes[6] = 0b0000_0010;
    assert!(
        Footer::decode(&bytes).is_err(),
        "footer flags 非 0 必须被拒绝（P2 只能用显式版本号启用）"
    );

    // ② footer 的 reserved[52..64) 非 0 → **必须拒绝**（§6.7 表格的校验列写明"全 0"）。
    //
    // 这不是"不兼容 P2"，而是 P2 的正确姿势：**升 format_version**，由版本检查拒绝。
    // 两条路都让 v1 永远不会静默误解析 P2 数据 —— 这才是"P2 不影响 v1 解析"的含义。
    let mut bytes = footer.encode();
    bytes[60] = 0xAB;
    assert!(
        Footer::decode(&bytes).is_err(),
        "reserved 非 0 必须被拒绝（§6.7 要求全 0；P2 应升 format_version）"
    );
    // ②-b 版本门禁：**`Footer::decode` 只负责解析，不做版本判断**，
    // 它把 `format_version` 原样交出来，由打开文件的层（`SstReader::open`）比对
    // `FORMAT_VERSION` 后拒绝。这里断言"解析器如实交出高版本号"，即门禁有据可依。
    //
    // 为什么门禁不放在 `Footer::decode`：解析器要保持"纯解析"（同一份字节在任何
    // 版本下都能被读出字段，便于离线工具诊断）；策略判断属于打开流程。
    let mut bytes = footer.encode();
    bytes[4..6].copy_from_slice(&(u16::MAX).to_le_bytes());
    let crc = crc32c(&bytes[..48]);
    bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    let hi = Footer::decode(&bytes).expect("解析器应能读出高版本 footer（门禁在打开层）");
    assert_eq!(hi.format_version, u16::MAX, "解析器必须如实交出高版本号");
    assert!(
        hi.format_version > ebony::types::FORMAT_VERSION,
        "打开层据此拒绝：{{format_version}} > FORMAT_VERSION"
    );
    assert_eq!(
        ebony::types::FORMAT_VERSION,
        2,
        "格式 v2 的 format_version = 2（DD-128）"
    );

    // ③ ValueRef 的 pad 非 0 → 拒绝（DD-054 规则 6）
    let mut raw = ValueRef::inline(5).encode();
    raw[15] = 1;
    assert!(
        ValueRef::decode(&raw).is_err(),
        "ValueRef 的保留位非 0 必须被拒绝（保留位用于检测错位）"
    );

    // ④ vLog entry 的 meta 只有 bit0 有意义，其余位当前必须为 0 才安全
    //    （v1 忽略未知位，但 CRC 会覆盖 meta，所以"改 meta"必然被 crc 发现）
    let mut entry = Vec::new();
    append_entry(&mut entry, b"k", b"v", 0);
    entry[4] |= 0b1000_0000; // 置一个未定义位
    assert!(
        parse_entry(&entry, 0).is_err(),
        "改 meta 会破坏 CRC ⇒ 未定义位不可能被静默接受"
    );
}
