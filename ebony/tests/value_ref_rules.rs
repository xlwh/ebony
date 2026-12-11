//! 01 篇 §3 的 **`ValueRef` 解码校验规则（6 条）**：每条非法组合都必须被明确拒绝。
//!
//! 规则的动机（01 篇 §3）：**同一逻辑状态只能有一种编码**。若"无实体种类却带地址"
//! 或"VLog 却 len=0"能被接受，就会出现等价但不相同的字节序列 —— 既让编码唯一性
//! 失效，也会把写入路径的 bug 藏起来（读侧看起来"能用"）。
//!
//! 实际 kind 映射（以 `RefKind::as_u8` 为准，**不是** 01 篇旧表写的
//! "0=Inline/1=VLog/2=Tombstone"，见 **DD-054**）：
//! `Value=0`（vLog 引用）、`Delete=1`（墓碑）、`Inline=2`、`VLog=3`（GC 搬迁过）。
//!
//! | # | 非法组合 |
//! |---|---|
//! | 1 | `kind > 3`（保留值） |
//! | 2 | `Inline` + `seg_id != 0` |
//! | 3 | `Inline` + `offset != 0` |
//! | 4 | `Delete` + `seg_id/offset/len` 任一非 0（3 条断言） |
//! | 5 | vLog 引用（`Value`/`VLog`）+ `len == 0` |
//! | 6 | `pad != 0` |
//!
//! 另外还校验"合法编码必须能被接受"，避免把校验写成了"一律拒绝"。

use ebony::types::coding::put_u48;
use ebony::types::value_ref::{RefKind, ValueRef};

/// 手工拼一个 16B 的 ValueRef（绕开构造函数，模拟损坏/伪造的字节）。
fn raw(kind: u8, seg_id: u32, offset: u64, len: u32, pad: u8) -> Vec<u8> {
    let mut b = vec![0u8; 16];
    b[0] = kind;
    b[1..5].copy_from_slice(&seg_id.to_le_bytes());
    put_u48(&mut b, 5, offset);
    b[11..15].copy_from_slice(&len.to_le_bytes());
    b[15] = pad;
    b
}

fn decode(b: &[u8]) -> Result<ValueRef, ebony::types::coding::DecodeError> {
    ValueRef::decode(b)
}

// ---------------------------------------------------------------------------
// 规则 1：kind > 2
// ---------------------------------------------------------------------------

#[test]
fn rule1_reserved_kind_is_rejected() {
    for kind in [4u8, 5, 127, 255] {
        let e = decode(&raw(kind, 0, 0, 1, 0)).expect_err("保留 kind 必须被拒绝");
        assert!(
            format!("{e}").to_lowercase().contains("tag")
                || format!("{e}").to_lowercase().contains("kind"),
            "kind={kind} 的错误应指明 tag/kind：{e}"
        );
    }
}

// ---------------------------------------------------------------------------
// 规则 2/3：Inline 不得带地址
// ---------------------------------------------------------------------------

#[test]
fn rule2_inline_with_seg_id_is_rejected() {
    let inline = RefKind::Inline.as_u8();
    let e = decode(&raw(inline, 7, 0, 10, 0)).expect_err("Inline 带 seg_id 必须被拒绝");
    assert!(format!("{e}").to_lowercase().contains("tag"), "{e}");
}

#[test]
fn rule3_inline_with_offset_is_rejected() {
    let inline = RefKind::Inline.as_u8();
    let e = decode(&raw(inline, 0, 4096, 10, 0)).expect_err("Inline 带 offset 必须被拒绝");
    assert!(format!("{e}").to_lowercase().contains("tag"), "{e}");
}

// ---------------------------------------------------------------------------
// 规则 4：Tombstone 的三个字段必须全 0
// ---------------------------------------------------------------------------

#[test]
fn rule4_tombstone_with_any_field_set_is_rejected() {
    let del = RefKind::Delete.as_u8();
    // seg_id 非 0
    assert!(
        decode(&raw(del, 1, 0, 0, 0)).is_err(),
        "Tombstone 带 seg_id"
    );
    // offset 非 0
    assert!(
        decode(&raw(del, 0, 1, 0, 0)).is_err(),
        "Tombstone 带 offset"
    );
    // len 非 0
    assert!(decode(&raw(del, 0, 0, 1, 0)).is_err(), "Tombstone 带 len");
}

// ---------------------------------------------------------------------------
// 规则 5：VLog 必须指向非空实体
// ---------------------------------------------------------------------------

#[test]
fn rule5_vlog_with_zero_len_is_rejected() {
    // 两种 vLog 引用（普通 / GC 搬迁过）都必须指向非空实体
    for kind in [RefKind::Value.as_u8(), RefKind::VLog.as_u8()] {
        let e = decode(&raw(kind, 3, 4096, 0, 0)).expect_err("vLog 引用且 len=0 必须被拒绝");
        assert!(format!("{e}").to_lowercase().contains("tag"), "{e}");
    }
}

// ---------------------------------------------------------------------------
// 规则 6：pad 必须为 0
// ---------------------------------------------------------------------------

#[test]
fn rule6_nonzero_pad_is_rejected() {
    let inline = RefKind::Inline.as_u8();
    let e = decode(&raw(inline, 0, 0, 4, 0xAB)).expect_err("pad != 0 必须被拒绝");
    let msg = format!("{e}");
    assert!(
        msg.to_lowercase().contains("pad") || msg.contains("保留位"),
        "错误应指明 pad/保留位：{msg}"
    );
}

// ---------------------------------------------------------------------------
// 反向：合法编码必须被接受（防止"一律拒绝"式的假通过）
// ---------------------------------------------------------------------------

#[test]
fn all_legal_encodings_are_accepted() {
    // Inline：len 可以为 0（空值内联）
    let inline = ValueRef::inline(0);
    assert_eq!(decode(&inline.encode()).unwrap(), inline);
    let inline = ValueRef::inline(1234);
    assert_eq!(decode(&inline.encode()).unwrap(), inline);

    // VLog：len 必须 > 0
    let vlog = ValueRef::vlog(9, 1 << 40, 77);
    assert_eq!(decode(&vlog.encode()).unwrap(), vlog);

    // VLog（GC 搬迁标记）
    let migrated = ValueRef::vlog_migrated(9, 1 << 40, 77);
    assert_eq!(decode(&migrated.encode()).unwrap(), migrated);

    // Tombstone
    assert_eq!(
        decode(&ValueRef::TOMBSTONE.encode()).unwrap(),
        ValueRef::TOMBSTONE
    );
}

#[test]
fn offset_is_limited_to_48_bits() {
    // 48 位是结构上限：`get_u48` 只能读到 6 字节，所以任何合法编码都不会越界；
    // 越界的构造在 `ValueRef::vlog` 里就 panic（内部不变式）。
    let max = (1u64 << 48) - 1;
    let r = ValueRef::vlog(1, max, 1);
    assert_eq!(decode(&r.encode()).unwrap().offset(), max);

    let panicked = std::panic::catch_unwind(|| ValueRef::vlog(1, 1u64 << 48, 1));
    assert!(panicked.is_err(), "offset 超过 48 位应 panic（内部不变式）");
}
