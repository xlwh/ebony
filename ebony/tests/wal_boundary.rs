//! 02 篇 §11 的 WAL 边界用例。
//!
//! | 用例 | 02 篇条目 |
//! |---|---|
//! | 100KB 逻辑记录 ⇒ `First` / `Middle`… / `Last`，重放结果与原始一致 | §11 第 2 条 |
//! | block 只剩 8B ⇒ 出现 1 字节的 `First` 分片，解析器正确跳过填充 | §11 第 3 条 |
//!
//! 这两条是 32KB block 分段的核心边界：写侧"切得对"与读侧"拼得回"必须双向验证。

use ebony::types::wal_record::{
    append_phys_record, parse_phys_record, plan_fragments, LogicalAssembler, PlanPiece, RecordType,
    WAL_BLOCK_SIZE, WAL_MAX_PAYLOAD, WAL_PHYS_HEADER_SIZE,
};

/// 把一条逻辑记录按 `plan_fragments` 写成物理字节流，并记录每条物理记录的起点。
fn write_logical(payload: &[u8], block_off: usize) -> (Vec<u8>, Vec<usize>, Vec<RecordType>) {
    let plan = plan_fragments(payload.len(), block_off);
    let mut buf = vec![0u8; block_off]; // 模拟"block 已经用掉了 block_off 字节"
    let mut starts = Vec::new();
    let mut types = Vec::new();
    let mut off = 0usize;
    for piece in &plan {
        match piece {
            PlanPiece::ZeroPad(n) => {
                buf.extend(std::iter::repeat(0u8).take(*n));
            }
            PlanPiece::Record {
                rec_type,
                payload_len,
            } => {
                starts.push(buf.len());
                types.push(*rec_type);
                append_phys_record(&mut buf, *rec_type, &payload[off..off + payload_len]);
                off += payload_len;
            }
        }
    }
    assert_eq!(off, payload.len(), "分片必须覆盖全部 payload");
    (buf, starts, types)
}

fn reassemble(buf: &[u8], starts: &[usize]) -> Option<Vec<u8>> {
    let mut asm = LogicalAssembler::new();
    let mut done = None;
    for at in starts {
        let rec = parse_phys_record(buf, *at)
            .expect("解析不应出错")
            .expect("应有记录");
        if let Some(p) = asm.push(rec).expect("拼装不应出错") {
            done = Some(p);
        }
    }
    done
}

#[test]
fn one_hundred_kb_record_fragments_as_first_middle_last() {
    // 100KB > WAL_MAX_PAYLOAD(≈32KB) ⇒ 必须切成 4 片
    let payload: Vec<u8> = (0..100 * 1024).map(|i| (i % 251) as u8).collect();
    let (buf, starts, types) = write_logical(&payload, 0);

    assert!(
        types.len() >= 3,
        "100KB 至少要切成 First/Middle/Last 三片，实际 {} 片",
        types.len()
    );
    assert_eq!(types[0], RecordType::First, "首片必须是 First");
    assert_eq!(*types.last().unwrap(), RecordType::Last, "末片必须是 Last");
    for (i, t) in types.iter().enumerate().take(types.len() - 1).skip(1) {
        assert_eq!(*t, RecordType::Middle, "第 {i} 片应为 Middle");
    }

    // 每片都不得超过一个 block 的容量
    for w in starts.windows(2) {
        assert!(w[1] - w[0] <= WAL_BLOCK_SIZE);
    }

    // 重放结果与原始逐字节一致
    let got = reassemble(&buf, &starts).expect("应拼装出完整记录");
    assert_eq!(got, payload, "重放结果必须与原始 batch 完全一致");
}

#[test]
fn block_with_eight_bytes_left_pads_and_continues() {
    // block 只剩 8B：7B 头 + 1B payload 正好塞下 ⇒ 首片只带 1 字节
    let block_off = WAL_BLOCK_SIZE - 8;
    let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let (buf, starts, types) = write_logical(&payload, block_off);

    assert_eq!(types[0], RecordType::First, "首片应为 First");
    let first = parse_phys_record(&buf, starts[0])
        .expect("解析不应出错")
        .expect("应有记录");
    assert_eq!(
        first.payload.len(),
        1,
        "只剩 8B 时首片只能带 1 字节 payload（8 - 7 头）"
    );
    assert_eq!(first.payload, &payload[..1]);

    // 后续分片从新的 block 开始，且整体能拼回来
    let got = reassemble(&buf, &starts).expect("应拼装出完整记录");
    assert_eq!(got, payload);
}

#[test]
fn block_with_seven_bytes_left_is_zero_padded() {
    // 只剩 7B：连头都放不下 ⇒ 必须先 ZeroPad 换 block（不拆记录头）
    let block_off = WAL_BLOCK_SIZE - WAL_PHYS_HEADER_SIZE;
    let plan = plan_fragments(100, block_off);
    assert!(
        matches!(plan.first(), Some(PlanPiece::ZeroPad(7))),
        "只剩 7B 时应先补 7 字节零：{:?}",
        plan.first()
    );

    let payload: Vec<u8> = (0..100u8).collect();
    let (buf, starts, types) = write_logical(&payload, block_off);
    assert_eq!(types[0], RecordType::Full, "整条能塞进新 block ⇒ Full");
    let got = reassemble(&buf, &starts).expect("应拼装出完整记录");
    assert_eq!(got, payload);
}

#[test]
fn payload_exactly_max_fits_one_full_record() {
    // 恰好等于上限：必须用 Full（而不是 First+Last）
    let payload = vec![7u8; WAL_MAX_PAYLOAD];
    let (buf, starts, types) = write_logical(&payload, 0);
    assert_eq!(types, vec![RecordType::Full], "恰好装满应为单条 Full");
    assert_eq!(buf.len(), WAL_BLOCK_SIZE, "恰好占满一个 block");
    let got = reassemble(&buf, &starts).expect("应拼装出完整记录");
    assert_eq!(got, payload);
}
