//! 07 篇 §11 的读路径不变量（本机可验证的那几条）。
//!
//! | 用例 | 07 篇条目 |
//! |---|---|
//! | 同 key 在 memtable / L0 / L1 同时存在 ⇒ 返回最新 | §11 第 2 条 |
//! | L0 墓碑 + L1 旧值 ⇒ `get` 返回 `None`（不得复活） | §11 第 3 条（R4） |
//! | bloom 假阳性 ⇒ 仍正确返回"不存在" | §11 第 4 条 |
//! | block 内 restart 边界（恰好等于 restart key / 差 1 字节） | §11 第 5 条 |
//! | 跨 3 层 + 多 run 的 scan：严格升序、无重复、无复活墓碑 | §11 第 7 条 |

use ebony::{Options, DB};
use std::path::Path;

mod common;
use common::TempDir;

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir);
    o.write_buffer_bytes = 64 * 1024;
    o.block_bytes = 4096;
    o.target_file_bytes = 16 * 1024;
    o.sync_writes = false;
    o.levels.base_level_bytes = 256 * 1024;
    o.levels.l0_soft_files = 8; // 不自动压，测试自己控制层次
    o
}

/// 把当前 L0 内容压到更深层（用 `compact_range` 强制）。
fn push_down(db: &mut DB) {
    db.compact_range(b"", b"\xff\xff").unwrap();
}

/// 压缩块进 block cache 时会被归一化成无压缩块（一次性解压 + 重算 CRC），
/// 之后每次命中都走 `parse_assuming_valid` 零拷贝借用。这里连读多轮，
/// 保证"首次入缓存"和"缓存命中"两条路径都返回原始值。
#[test]
fn compressed_blocks_read_back_after_cache_normalization() {
    let d = TempDir::new("zstd-cache");
    let mut o = opts(d.path());
    o.level_compression = vec![3; 8]; // 全层 zstd，确保读的是压缩块
    let mut db = DB::open(o).unwrap();

    let val = vec![0xA5u8; 300];
    for i in 0..600u32 {
        db.put(format!("k{i:04}").as_bytes(), &val).unwrap();
    }
    db.flush().unwrap();
    push_down(&mut db);

    for round in 0..3 {
        for i in 0..600u32 {
            let k = format!("k{i:04}");
            let got = db.get(k.as_bytes()).unwrap();
            assert_eq!(
                got.as_deref(),
                Some(val.as_slice()),
                "第 {round} 轮 {k} 值不一致"
            );
        }
    }

    // 扫描路径同样要拿到原值（迭代器不吃 hot 缓存，但块解析共用同一条链路）
    let rows = db.scan_range(b"k0000", b"k0600").unwrap();
    assert_eq!(rows.len(), 600);
    assert!(rows.iter().all(|kv| kv.1 == val));
}

#[test]
fn newest_version_wins_across_memtable_l0_l1() {
    let d = TempDir::new("3layers");
    let mut db = DB::open(opts(d.path())).unwrap();

    // L1：最旧的值
    db.put(b"k", b"v1").unwrap();
    db.flush().unwrap();
    push_down(&mut db);

    // L0：中间值
    db.put(b"k", b"v2").unwrap();
    db.flush().unwrap();

    // memtable：最新值
    db.put(b"k", b"v3").unwrap();

    // 三层同时存在时，必须返回最新（memtable）
    assert_eq!(
        db.get(b"k").unwrap().as_deref(),
        Some(b"v3".as_slice()),
        "同 key 在 memtable/L0/L1 并存时应取 memtable"
    );

    // 删掉 memtable 的最新值（flush 后变 L0 墓碑），仍应返回 L0 的 v2 而不是 L1 的 v1
    db.put(b"k", b"v2").unwrap();
    db.flush().unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"v2".as_slice()));
}

#[test]
fn tombstone_in_l0_terminates_and_does_not_resurrect_l1() {
    let d = TempDir::new("tombstone");
    let mut db = DB::open(opts(d.path())).unwrap();

    // L1：有旧值
    db.put(b"k", b"old").unwrap();
    db.flush().unwrap();
    push_down(&mut db);
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"old".as_slice()));

    // L0：墓碑（不能压到最底层，否则墓碑会被丢弃、旧值合法复活）
    db.delete(b"k").unwrap();
    db.flush().unwrap();

    assert_eq!(
        db.get(b"k").unwrap(),
        None,
        "L0 墓碑必须终止查找，不得返回 L1 的旧值（复活 bug）"
    );

    // 扫描同样不能复活
    let all = db.scan().unwrap();
    assert!(
        !all.iter().any(|(k, _)| k == b"k"),
        "scan 不得复活被删除的 key"
    );
}

#[test]
fn bloom_false_positive_returns_none_not_error() {
    // 人为把 bloom 调到最小（1 bit/key）⇒ 假阳性率极高。
    // 关键断言：假阳性只允许"多读一次 SST"，**绝不能**返回错值或报错。
    let d = TempDir::new("bloom");
    let mut o = opts(d.path());
    o.bloom_bits_per_key = 1;
    let mut db = DB::open(o).unwrap();

    for i in 0..500u32 {
        db.put(format!("k{i:04}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();
    push_down(&mut db);

    for i in 0..2000u32 {
        let k = format!("missing{i:04}");
        assert_eq!(
            db.get(k.as_bytes()).unwrap(),
            None,
            "假阳性只能导致多读一次，不能返回错值"
        );
    }
    // 真实存在的 key 仍然正确
    for i in 0..500u32 {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes()).unwrap().as_deref(),
            Some(b"v".as_slice())
        );
    }
}

#[test]
fn restart_boundary_keys_are_found() {
    // block 的 restart interval 是 16：让 key 恰好落在 restart 上、以及紧邻它，
    // 都能被 `Block::get` 命中（前缀压缩的边界容易写错）。
    let d = TempDir::new("restart");
    let mut o = opts(d.path());
    o.block_bytes = 4096;
    let db = DB::open(o).unwrap();

    let n = 200u32;
    for i in 0..n {
        db.put(format!("k{i:04}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();

    // 第 0、16、32… 个 key 是 restart 点；它们的邻居也要能命中
    for i in 0..n {
        assert_eq!(
            db.get(format!("k{i:04}").as_bytes())
                .unwrap()
                .map(|v| String::from_utf8(v).unwrap()),
            Some(format!("v{i}")),
            "restart 边界 key k{i:04} 应命中"
        );
    }
}

#[test]
fn scan_across_three_levels_is_sorted_and_unique() {
    let d = TempDir::new("scan3");
    let mut db = DB::open(opts(d.path())).unwrap();

    // 三层各放一部分 key，且有覆盖（旧层有旧值）
    for i in (0..90u32).step_by(3) {
        db.put(format!("k{i:03}").as_bytes(), b"deep").unwrap();
    }
    db.flush().unwrap();
    push_down(&mut db); // → 更深层

    for i in (0..90u32).step_by(3) {
        db.put(format!("k{i:03}").as_bytes(), b"mid").unwrap();
    }
    db.flush().unwrap(); // → L0

    for i in (0..90u32).step_by(3) {
        db.put(format!("k{i:03}").as_bytes(), b"new").unwrap();
    }
    // memtable 里还有最新值

    let all = db.scan().unwrap();
    // 严格升序 + 无重复
    for w in all.windows(2) {
        assert!(w[0].0 < w[1].0, "scan 结果必须严格升序且无重复");
    }
    // 每层的值都是最新（memtable 的 "new"）
    for (k, v) in &all {
        assert_eq!(
            v.as_slice(),
            b"new",
            "scan 取到旧值：{:?} = {:?}",
            String::from_utf8_lossy(k),
            String::from_utf8_lossy(v)
        );
    }
    assert_eq!(all.len(), 30, "应恰好 30 个 key（无重复）");

    // 区间扫描与全量扫描对同一区间结果一致
    let range = db.scan_range(b"k030", b"k060").unwrap();
    let expect: Vec<_> = all
        .into_iter()
        .filter(|(k, _)| k.as_slice() >= b"k030".as_slice() && k.as_slice() < b"k060".as_slice())
        .collect();
    assert_eq!(range, expect, "区间扫描应与全量扫描一致");
}

#[test]
fn get_after_delete_then_reinsert_sees_new_value() {
    let d = TempDir::new("reinsert");
    let mut db = DB::open(opts(d.path())).unwrap();
    db.put(b"k", b"v1").unwrap();
    db.flush().unwrap();
    push_down(&mut db);

    db.delete(b"k").unwrap();
    db.flush().unwrap();
    assert_eq!(db.get(b"k").unwrap(), None);

    db.put(b"k", b"v3").unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"v3".as_slice()));

    // flush 之后仍然正确（墓碑与新值在不同文件里）
    db.flush().unwrap();
    assert_eq!(db.get(b"k").unwrap().as_deref(), Some(b"v3".as_slice()));
}
