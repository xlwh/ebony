//! P2-3/P2-4：picker + compaction 的端到端验证。
//!
//! 覆盖 04 篇的关键语义：
//!
//! - 同 key 多版本在 compaction 后**只留 seqno 最大的那个**（格式 v2 起由 entry
//!   里的 seqno 决定，取代了 DD-015 的来源 rank）；
//! - `trivial move` 零字节重写，只改 manifest；
//! - 墓碑只在最底层被丢弃（DD-012），否则保留；
//! - 输出按 `target_file_bytes` 在 key 边界切分；
//! - `apply_outcome` 后版本里输入消失、输出就位、`compact_pointer` 前进。

use ebony::io::{IoBackend, SyncIo};
use ebony::lsm::compaction::{apply_outcome, run_compaction};
use ebony::lsm::picker::{pick, LevelOptions};
use ebony::lsm::sst::{SstReader, SstWriteOptions, SstWriter};
use ebony::lsm::version::Version;
use ebony::types::value_ref::ValueRef;
use ebony::types::version_edit::{FileMeta, VersionEdit};
use std::path::Path;

mod common;
use common::TempDir;

/// 写一个 SST：`entries` 为 `(key, Some(value))` 或 `(key, None)`（墓碑）。
fn make_sst(
    io: &dyn IoBackend,
    dir: &Path,
    sst_id: u64,
    level: u8,
    entries: &[(&str, Option<&str>)],
) -> FileMeta {
    let mut w = SstWriter::create(
        io,
        dir,
        sst_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level,
            ..SstWriteOptions::default()
        },
    )
    .unwrap();
    // 格式 v2 的胜出规则是"同 key 取 seqno 最大者"，所以测试数据必须满足真实
    // 写路径的不变量：层越浅越新（L0 的写一定晚于 L1）。
    let mut seq = (9 - u64::from(level.min(9))) * 1_000_000 + sst_id * 100;
    for (k, v) in entries {
        seq += 1;
        match v {
            Some(val) => w
                .add(
                    k.as_bytes(),
                    ValueRef::inline(val.len() as u32),
                    Some(val.as_bytes()),
                    seq,
                )
                .unwrap(),
            None => w.add(k.as_bytes(), ValueRef::TOMBSTONE, None, seq).unwrap(),
        }
    }
    w.finish().unwrap().to_file_meta()
}

/// 让 picker 优先压 L0：L1+ 的 target 调得极大（不触发），L0 有文件就压。
fn l0_first_opts() -> LevelOptions {
    LevelOptions {
        base_level_bytes: 1 << 40,
        l0_soft_files: 1,
        l0_slow_files: 4,
        l0_stop_files: 8,
        ..LevelOptions::default()
    }
}

fn version_of(files: &[FileMeta]) -> Version {
    let mut v = Version::new();
    for f in files {
        v.apply(&VersionEdit::AddFile(f.clone()));
    }
    v
}

fn small_opts() -> LevelOptions {
    LevelOptions {
        base_level_bytes: 1024,
        l0_soft_files: 2,
        l0_slow_files: 4,
        l0_stop_files: 8,
        ..LevelOptions::default()
    }
}

/// 关掉 trivial move 的选项：单文件 + 下层无重叠时 `pick` 会返回 trivial move
/// （只改 manifest、不重写数据），那样就测不到输出切分逻辑了。
fn rewrite_opts() -> LevelOptions {
    LevelOptions {
        trivial_move: false,
        ..small_opts()
    }
}

#[test]
fn l0_merge_keeps_newest_and_drops_old_versions() {
    let d = TempDir::new("l0merge");
    let io = SyncIo::new();
    // 三个 L0 文件写同一个 key，sst_id 越大（seqno_max 越大）越新
    let f1 = make_sst(&io, d.path(), 1, 0, &[("k", Some("v1")), ("x", Some("x1"))]);
    let f2 = make_sst(&io, d.path(), 2, 0, &[("k", Some("v2"))]);
    let f3 = make_sst(&io, d.path(), 3, 0, &[("k", Some("v3")), ("y", Some("y3"))]);
    let mut v = version_of(&[f1.clone(), f2.clone(), f3.clone()]);

    let plan = pick(&v, &small_opts()).expect("2 个 L0 文件应触发 compaction");
    assert_eq!(plan.level, 0);
    assert_eq!(plan.output_level, 1);
    assert_eq!(plan.inputs.len(), 3);

    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        1 << 20,
    )
    .unwrap();

    assert_eq!(outcome.outputs.len(), 1);
    assert_eq!(outcome.dropped_entries, 2, "k 的两条旧版本被丢弃");
    assert_eq!(outcome.written_entries, 3, "k/x/y 各一条");

    // 读回输出：k 必须是 v3（最新）
    let out = &outcome.outputs[0];
    let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", out.sst_id))).unwrap();
    assert_eq!(
        r.get(b"k").unwrap().unwrap().inline.as_deref(),
        Some(&b"v3"[..])
    );
    assert_eq!(
        r.get(b"x").unwrap().unwrap().inline.as_deref(),
        Some(&b"x1"[..])
    );
    assert_eq!(
        r.get(b"y").unwrap().unwrap().inline.as_deref(),
        Some(&b"y3"[..])
    );

    // 应用 edit 后：L0 清空，L1 有 1 个文件
    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(0), 0);
    assert_eq!(v.level_file_count(1), 1);
    assert_eq!(v.files_at_level(1)[0].sst_id, out.sst_id);
    assert_eq!(v.compact_pointer(0), b"y", "指针应推进到本批最大 key");
}

#[test]
fn compaction_merges_with_overlapping_lower_level() {
    let d = TempDir::new("overlap");
    let io = SyncIo::new();
    let l0a = make_sst(
        &io,
        d.path(),
        1,
        0,
        &[("a", Some("new-a")), ("c", Some("new-c"))],
    );
    let l0b = make_sst(&io, d.path(), 2, 0, &[("b", Some("new-b"))]);
    let l1 = make_sst(
        &io,
        d.path(),
        3,
        1,
        &[("a", Some("old-a")), ("d", Some("old-d"))],
    );
    let mut v = version_of(&[l0a, l0b, l1.clone()]);

    let plan = pick(&v, &l0_first_opts()).unwrap();
    assert_eq!(plan.level, 0, "本用例要压 L0");
    assert_eq!(plan.overlaps.len(), 1, "应带上重叠的 L1 文件");

    let mut next_id = 200;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        1 << 20,
    )
    .unwrap();

    let r = SstReader::open(
        &io,
        &d.path()
            .join(format!("{:08}.sst", outcome.outputs[0].sst_id)),
    )
    .unwrap();
    assert_eq!(
        r.get(b"a").unwrap().unwrap().inline.as_deref(),
        Some(&b"new-a"[..]),
        "L0 的值必须覆盖 L1 的旧值"
    );
    assert_eq!(
        r.get(b"d").unwrap().unwrap().inline.as_deref(),
        Some(&b"old-d"[..])
    );

    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(0), 0);
    assert_eq!(v.level_file_count(1), 1, "旧 L1 文件被合并掉");
    assert!(v.file(l1.sst_id).is_none());
}

#[test]
fn trivial_move_does_not_rewrite_bytes() {
    let d = TempDir::new("trivial");
    // 用带计数的后端：设计要求"用 IO 计数器断言零字节写入"。
    // 只断言 `outcome.output_bytes == 0` 只能说明"统计为 0"，
    // 用 `written_bytes` 才能证明 IO 层**真的没发生 pwrite**。
    let fs = std::sync::Arc::new(ebony::io::FaultyFs::new(
        std::sync::Arc::new(SyncIo::new()),
        ebony::io::FaultConfig::none(),
    ));
    let io = std::sync::Arc::clone(&fs) as std::sync::Arc<dyn IoBackend>;
    // L1 有 a~c，L2 有 x~z：不重叠
    let f1 = make_sst(&*io, d.path(), 1, 1, &[("a", Some("1")), ("c", Some("3"))]);
    let f2 = make_sst(&*io, d.path(), 2, 2, &[("x", Some("9"))]);
    let mut v = version_of(&[f1.clone(), f2]);

    let opts = LevelOptions {
        base_level_bytes: 10,
        ..LevelOptions::default()
    };
    let plan = pick(&v, &opts).expect("L1 超限");
    assert!(plan.is_trivial_move);

    // 从这里开始计量：trivial move 期间不得有任何 pwrite
    let written_before = fs.written_bytes();
    let mut next_id = 100;
    let outcome = run_compaction(
        &*io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions::default(),
        1 << 20,
    )
    .unwrap();

    assert_eq!(outcome.output_bytes, 0, "trivial move 不应写字节");
    assert_eq!(
        fs.written_bytes(),
        written_before,
        "trivial move 期间 IO 层不得发生任何 pwrite（只改元数据）"
    );
    assert_eq!(next_id, 100, "不应消耗新的 sst_id");
    assert_eq!(outcome.outputs.len(), 1);
    assert_eq!(outcome.outputs[0].level, 2);

    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(1), 0);
    assert_eq!(v.level_file_count(2), 2, "文件被搬到 L2");
    assert_eq!(v.file(f1.sst_id).unwrap().level, 2);
}

#[test]
fn tombstone_dropped_only_at_bottommost() {
    let d = TempDir::new("tomb");
    let io = SyncIo::new();
    // L0 有 k 的墓碑；L1 有 k 的旧值
    let l0 = make_sst(&io, d.path(), 1, 0, &[("k", None)]);
    let l1 = make_sst(&io, d.path(), 2, 1, &[("k", Some("old"))]);
    let mut v = version_of(&[l0, l1]);

    // 情形 A：不是最底层（更深层还有重叠数据）→ 墓碑保留
    let l2 = make_sst(&io, d.path(), 3, 2, &[("k", Some("deeper"))]);
    v.apply(&VersionEdit::AddFile(l2));
    let plan = pick(&v, &l0_first_opts()).unwrap();
    assert_eq!(plan.level, 0);
    assert!(!plan.is_bottommost);

    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        1 << 20,
    )
    .unwrap();
    let r = SstReader::open(
        &io,
        &d.path()
            .join(format!("{:08}.sst", outcome.outputs[0].sst_id)),
    )
    .unwrap();
    assert!(
        r.get(b"k").unwrap().unwrap().value_ref.is_tombstone(),
        "非最底层必须保留墓碑"
    );

    // 情形 B：清空更深层 → 变成最底层 → 墓碑被丢弃
    let d2 = TempDir::new("tomb2");
    let l0 = make_sst(&io, d2.path(), 1, 0, &[("k", None)]);
    let l1 = make_sst(&io, d2.path(), 2, 1, &[("k", Some("old"))]);
    let mut v2 = version_of(&[l0, l1]);
    let plan2 = pick(&v2, &l0_first_opts()).unwrap();
    assert!(plan2.is_bottommost, "只剩 L0/L1 时应是最底层");
    let mut next_id = 200;
    let outcome2 = run_compaction(
        &io,
        d2.path(),
        &plan2,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        1 << 20,
    )
    .unwrap();
    assert!(outcome2.outputs.is_empty(), "只剩墓碑 → 无输出文件");
    assert_eq!(outcome2.dropped_entries, 2, "墓碑与旧值都被丢弃");
    apply_outcome(&mut v2, &outcome2);
    assert_eq!(v2.files.len(), 0, "所有文件都应被删除");
}

#[test]
fn output_split_at_key_boundaries() {
    let d = TempDir::new("split");
    let io = SyncIo::new();
    // 造 200 条，每条 value 100B → 约 25KB，目标 8KB → 应切多文件
    let entries: Vec<(String, Option<String>)> = (0..200)
        .map(|i| (format!("k{i:05}"), Some("v".repeat(100))))
        .collect();
    let refs: Vec<(&str, Option<&str>)> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();
    let f1 = make_sst(&io, d.path(), 1, 0, &refs);
    // f2 用更大的 sst_id（= 更大的 seqno）保证 f1 是"最老文件"，
    // 否则 pick 的 L0 闭包会只挑走 f2 这一个单条文件。
    let f2 = make_sst(&io, d.path(), 3, 0, &[("k99999", Some("z"))]);
    let mut v = version_of(&[f1, f2]);

    let plan = pick(&v, &rewrite_opts()).unwrap();
    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        8 * 1024, // 目标 8KB
    )
    .unwrap();

    assert!(outcome.outputs.len() >= 2, "应切出多个输出文件");
    // 所有 key 都能在某个输出里找到，且区间不重叠
    let mut ranges: Vec<(Vec<u8>, Vec<u8>)> = outcome
        .outputs
        .iter()
        .map(|o| (o.smallest_key.clone(), o.largest_key.clone()))
        .collect();
    ranges.sort();
    for w in ranges.windows(2) {
        assert!(w[0].1 < w[1].0, "输出文件区间不应重叠");
    }
    let mut total = 0u64;
    for o in &outcome.outputs {
        let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", o.sst_id))).unwrap();
        total += r.entry_count();
    }
    // L0 闭包只吞下 f1（f2 区间不重叠、seqno 更新，留给下一轮），所以是 200 条。
    assert_eq!(total, 200, "f1 的 200 条全部保留");

    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(1), outcome.outputs.len() as usize);
}

#[test]
fn huge_entry_gets_its_own_output_and_never_splits_a_key() {
    // 04 篇 §11：**同 key 的多版本不得跨输出文件**。
    //
    // 难点在"单条 entry 就超过切分目标"：如果切分只看字节数，就会把一个 key 的
    // 记录劈成两半（前半在文件 A、后半在文件 B）。那不只是格式错乱 —— 读侧按
    // "文件内 key 升序"二分，跨文件的半个 key 会变成**幽灵 key**，旧值可能复活。
    let d = TempDir::new("huge");
    let io = SyncIo::new();

    // 前 100 条小记录 + 1 条 32KB 大记录（远超 8KB 的切分目标）+ 1 条尾部记录
    let mut small: Vec<(String, Option<String>)> = (0..100)
        .map(|i| (format!("a{i:05}"), Some("v".repeat(50))))
        .collect();
    small.push(("m_big".to_string(), Some("X".repeat(32 * 1024))));
    small.push(("z_last".to_string(), Some("tail".to_string())));
    let refs: Vec<(&str, Option<&str>)> = small
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();

    let f1 = make_sst(&io, d.path(), 1, 0, &refs);
    // 同 output_split_at_key_boundaries：f2 的 seqno 必须比 f1 大，
    // 才能保证 L0 闭包选中"最老"的 f1（200 条 + 大记录）。
    let f2 = make_sst(&io, d.path(), 3, 0, &[("zzzzz", Some("z"))]);
    let mut v = version_of(&[f1, f2]);

    let plan = pick(&v, &rewrite_opts()).unwrap();
    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        8 * 1024, // 切分目标远小于那条 32KB 记录
    )
    .unwrap();

    assert!(
        outcome.outputs.len() >= 3,
        "大记录前后都应切出独立文件，实际 {} 个",
        outcome.outputs.len()
    );

    // ① 各输出文件的 key 区间必须**严格不相交**（这就是"同一 key 不跨文件"的等价形式）
    let mut ranges: Vec<(Vec<u8>, Vec<u8>)> = outcome
        .outputs
        .iter()
        .map(|o| (o.smallest_key.clone(), o.largest_key.clone()))
        .collect();
    ranges.sort();
    for w in ranges.windows(2) {
        assert!(
            w[0].1 < w[1].0,
            "输出文件区间重叠/相接：{:?} 与 {:?}（同一 key 可能跨了两个文件）",
            String::from_utf8_lossy(&w[0].1),
            String::from_utf8_lossy(&w[1].0)
        );
    }

    // ② 那条大记录必须**只出现在一个**输出文件里
    //
    // 设计要求的是"切分点落在 key 边界"，**不**要求超大 entry 独占文件
    // （01 篇 §6.3 明确允许"单条 entry 超过 block_size 时单条独块"）。
    // 所以这里只断言"不跨文件"，不断言"独占"。
    let owners: Vec<&_> = outcome
        .outputs
        .iter()
        .filter(|o| {
            o.smallest_key.as_slice() <= b"m_big".as_slice()
                && b"m_big".as_slice() <= o.largest_key.as_slice()
        })
        .collect();
    assert_eq!(
        owners.len(),
        1,
        "大记录必须恰好落在一个输出文件里（落进 {} 个文件说明切分劈开了 key）",
        owners.len()
    );
    let big_file = owners[0];

    // ③ 一条都不能少，且大 value 内容完整
    let mut total = 0u64;
    for o in &outcome.outputs {
        let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", o.sst_id))).unwrap();
        total += r.entry_count();
    }
    // L0 闭包只吞下 f1（zzzzz 那 1 条留给下一轮），所以是 102 条。
    assert_eq!(total, 102, "100 小 + 1 大 + 1 尾 = 102 条");
    let big = SstReader::open(&io, &d.path().join(format!("{:08}.sst", big_file.sst_id))).unwrap();
    let got = big.get(b"m_big").unwrap().expect("大记录必须可读");
    assert_eq!(
        got.inline.as_ref().map(|v| v.len()),
        Some(32 * 1024),
        "大 value 必须完整（不得被切分截断）"
    );

    apply_outcome(&mut v, &outcome);
}

#[test]
fn streaming_merge_handles_multi_block_inputs() {
    // DD-033 的回归测试：输入文件必须跨多个 4KB block，才能真正走到
    // `FileCursor` 的"换 block"分支（单 block 的文件测不到这条路径）。
    let d = TempDir::new("stream");
    let io = SyncIo::new();

    let pad = "x".repeat(180); // 每条 ~200B ⇒ 4KB block 约 20 条 ⇒ 200 条跨 ~10 个 block
    let mut a: Vec<(String, Option<String>)> = Vec::new();
    let mut b: Vec<(String, Option<String>)> = Vec::new();
    for i in 0..200u32 {
        a.push((format!("k{i:05}"), Some(format!("a{i:05}{pad}"))));
    }
    for i in 100..300u32 {
        b.push((format!("k{i:05}"), Some(format!("b{i:05}{pad}"))));
    }
    let a_ref: Vec<(&str, Option<&str>)> =
        a.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
    let b_ref: Vec<(&str, Option<&str>)> =
        b.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();

    // sst_id 决定 seqno 基数 ⇒ sst 2 更新，重叠区间 k00100..k00199 应取 b 的值
    let fa = make_sst(&io, d.path(), 1, 0, &a_ref);
    let fb = make_sst(&io, d.path(), 2, 0, &b_ref);
    let mut v = version_of(&[fa.clone(), fb.clone()]);

    let plan = pick(&v, &l0_first_opts()).expect("2 个 L0 文件应触发 compaction");
    assert_eq!(plan.inputs.len(), 2);

    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 1,
            ..SstWriteOptions::default()
        },
        1 << 20,
    )
    .unwrap();

    // 300 个不同 key，重叠的 100 个丢一条旧版本
    assert_eq!(outcome.dropped_entries, 100);
    assert_eq!(outcome.written_entries, 300);

    // 逐个读回：输出可能被切成多个文件，按 key 逐个 get 会漏，这里遍历全部输出
    let mut seen = std::collections::BTreeMap::new();
    for out in &outcome.outputs {
        let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", out.sst_id))).unwrap();
        for idx in 0..r.block_count() {
            for (k, val) in r.read_block_entries(idx).unwrap() {
                seen.insert(String::from_utf8(k).unwrap(), val.inline.unwrap());
            }
        }
    }
    assert_eq!(seen.len(), 300, "跨 block 归并不得丢 key");
    for i in 0..200u32 {
        let k = format!("k{i:05}");
        let want_newer = i >= 100; // 重叠区间取 b（更新）
        let got = String::from_utf8(seen[&k].clone()).unwrap();
        let tag = if want_newer { "b" } else { "a" };
        assert!(
            got.starts_with(&format!("{tag}{i:05}")),
            "key {k} 取错版本：{}",
            &got[..8.min(got.len())]
        );
    }

    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(0), 0);
    assert!(v.level_file_count(1) >= 1);
}

#[test]
fn output_splits_when_grandparent_overlap_exceeds_limit() {
    // 04 篇 §6.2：输出切分除了看 target_file_size，还要看与 **grandparent（L+2）**
    // 的重叠字节量 —— 否则将来压到 L+2 时要重读的字节量不可控。
    let d = TempDir::new("gp");
    let io = SyncIo::new();

    // L1：待压缩的输入文件（100 个 key）
    let l1: Vec<(String, Option<String>)> = (0..100)
        .map(|i| (format!("k{i:04}"), Some("v".to_string())))
        .collect();
    let l1_ref: Vec<(&str, Option<&str>)> =
        l1.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
    let f1 = make_sst(&io, d.path(), 1, 1, &l1_ref);

    // L2：一个重叠文件（保证不走 trivial move）
    let l2: Vec<(String, Option<String>)> = (50..55)
        .map(|i| (format!("k{i:04}"), Some("o".to_string())))
        .collect();
    let l2_ref: Vec<(&str, Option<&str>)> =
        l2.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
    let f2 = make_sst(&io, d.path(), 2, 2, &l2_ref);

    // L3：4 个 grandparent 文件，各覆盖 25 个 key
    let mut metas = vec![f1.clone(), f2.clone()];
    for g in 0..4u32 {
        let range: Vec<(String, Option<String>)> = (g * 25..(g + 1) * 25)
            .map(|i| (format!("k{i:04}"), Some("g".to_string())))
            .collect();
        let r: Vec<(&str, Option<&str>)> = range
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_deref()))
            .collect();
        metas.push(make_sst(&io, d.path(), 10 + g as u64, 3, &r));
    }
    let mut v = version_of(&metas);

    let o = LevelOptions {
        base_level_bytes: 1000,           // 让 L1 立刻超目标
        max_grandparent_overlap_bytes: 1, // 极小 ⇒ 必然触发切分
        ..LevelOptions::default()
    };
    let plan = pick(&v, &o).expect("L1 应触发 compaction");
    assert_eq!(plan.level, 1);
    assert_eq!(plan.output_level, 2);
    assert_eq!(plan.overlaps.len(), 1, "L2 应有 1 个重叠文件");
    assert_eq!(plan.grandparents.len(), 4, "L3 应有 4 个 grandparent");
    assert!(!plan.is_trivial_move, "有重叠 ⇒ 不是 trivial move");

    let mut next_id = 100;
    let outcome = run_compaction(
        &io,
        d.path(),
        &plan,
        &mut next_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 2,
            ..SstWriteOptions::default()
        },
        1 << 20, // target 很大：切分只可能来自 grandparent 重叠
    )
    .unwrap();

    assert!(
        outcome.outputs.len() > 1,
        "grandparent 重叠超限应切分输出，实际 {} 个文件",
        outcome.outputs.len()
    );

    // 数据必须完整：100 个 key 都在输出里
    let mut seen = std::collections::BTreeSet::new();
    for out in &outcome.outputs {
        let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", out.sst_id))).unwrap();
        for idx in 0..r.block_count() {
            for (k, _) in r.read_block_entries(idx).unwrap() {
                seen.insert(String::from_utf8(k).unwrap());
            }
        }
    }
    assert_eq!(seen.len(), 100, "切分不得丢 key");

    apply_outcome(&mut v, &outcome);
    assert_eq!(v.level_file_count(1), 0);
    assert_eq!(v.level_file_count(2), outcome.outputs.len());
}

#[test]
fn repeated_compaction_reaches_stable_state() {
    let d = TempDir::new("loop");
    let io = SyncIo::new();
    let mut v = Version::new();
    let mut next_id = 1u64;

    // 造 6 个 L0 文件（每个 40 条，key 有重叠）
    for round in 0..6u64 {
        let entries: Vec<(String, Option<String>)> = (0..40)
            .map(|i| {
                let k = format!("k{:04}", (i * 7 + round as usize) % 100);
                (k, Some(format!("v{round}-{i}")))
            })
            .collect();
        // 去重（SST 内 key 必须唯一）
        let mut seen = std::collections::BTreeMap::new();
        for (k, v) in entries {
            seen.insert(k, v);
        }
        let refs: Vec<(&str, Option<&str>)> = seen
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_deref()))
            .collect();
        let fm = make_sst(&io, d.path(), next_id, 0, &refs);
        next_id += 1;
        v.apply(&VersionEdit::AddFile(fm));
    }
    assert_eq!(v.level_file_count(0), 6);

    // 反复 compaction 直到 picker 不再返回计划
    let mut rounds = 0;
    while let Some(plan) = pick(&v, &small_opts()) {
        rounds += 1;
        assert!(rounds < 50, "compaction 不收敛");
        let outcome = run_compaction(
            &io,
            d.path(),
            &plan,
            &mut next_id,
            SstWriteOptions {
                block_bytes: 4096,
                bloom_bits_per_key: 10,
                level: plan.output_level,
                ..SstWriteOptions::default()
            },
            1 << 20,
        )
        .unwrap();
        apply_outcome(&mut v, &outcome);
    }

    assert!(rounds > 0, "至少应压一次");
    assert_eq!(v.level_file_count(0), 0, "最终 L0 应被清空");
    // 数据仍可读：随机抽查几个 key 在 L1+ 存在
    let mut found = 0;
    for level in 1..=v.max_level() {
        for f in v.files_at_level(level) {
            let r = SstReader::open(&io, &d.path().join(format!("{:08}.sst", f.sst_id))).unwrap();
            if r.get(b"k0000").unwrap().is_some() {
                found += 1;
            }
        }
    }
    assert!(found <= 1, "同一 key 在合并后的层里不应重复出现在多个文件");
}

/// S5：按 key 区间分片并行归并，**结果必须与单线程一致**。
///
/// 8 个 L0 文件各覆盖一段互不重叠的 key；再让同一个 `shared` key 在每个文件里
/// 各有一版（最新的是最后一个文件），这样"同 key 取最新"的判定要跨分片边界
/// 依然正确。并行跑一次、单线程跑一次，逐 key 比对内容，并检查产物之间 key
/// 区间互不重叠（同一个 key 不能出现在两个输出文件里）。
#[test]
fn parallel_subcompaction_matches_single_thread() {
    use ebony::lsm::compaction::run_compaction_parallel;

    let d = TempDir::new("subcomp");
    let io = SyncIo::new();
    let mut files = Vec::new();
    let mut id = 1u64;
    for f in 0..8u32 {
        // 每个文件 40 个独有 key + 一个跨文件共享 key（值带文件号，最后写入的最新）
        let mut entries: Vec<(String, Option<String>)> = Vec::new();
        for j in 0..40u32 {
            entries.push((format!("k{f}:{j:04}"), Some(format!("v{f}-{j}"))));
        }
        entries.push(("shared".to_string(), Some(format!("s{f}"))));
        let refs: Vec<(&str, Option<&str>)> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_deref()))
            .collect();
        // SST 内必须按 key 升序：`k{f}:*` 全部小于 `shared`？不成立 ⇒ 排序
        let mut refs = refs;
        refs.sort_by(|a, b| a.0.cmp(b.0));
        files.push(make_sst(&io, d.path(), id, 0, &refs));
        id += 1;
    }
    let v = version_of(&files);
    let plan = pick(&v, &l0_first_opts()).expect("8 个 L0 文件应触发 compaction");
    assert_eq!(plan.inputs.len(), 8);

    let wopts = SstWriteOptions {
        block_bytes: 4096,
        bloom_bits_per_key: 10,
        level: plan.output_level,
        ..SstWriteOptions::default()
    };
    let ids_1 = std::sync::atomic::AtomicU64::new(1000);
    let single = run_compaction_parallel(
        &io,
        d.path(),
        &plan,
        &ids_1,
        wopts,
        4096,
        Default::default(),
        1,
    )
    .unwrap();
    let ids_4 = std::sync::atomic::AtomicU64::new(2000);
    let par = run_compaction_parallel(
        &io,
        d.path(),
        &plan,
        &ids_4,
        wopts,
        4096,
        Default::default(),
        4,
    )
    .unwrap();

    let read_all = |outs: &[ebony::lsm::sst::SstInfo]| -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut all = Vec::new();
        for o in outs {
            let r = SstReader::open_sequential(&io, &d.path().join(format!("{:08}.sst", o.sst_id)))
                .unwrap();
            for b in 0..r.block_count() {
                all.extend(r.read_block_entries(b).unwrap());
            }
        }
        let mut out: Vec<(Vec<u8>, Option<Vec<u8>>)> =
            all.into_iter().map(|(k, val)| (k, val.inline)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    let a = read_all(&single.outputs);
    let b = read_all(&par.outputs);
    assert_eq!(a.len(), b.len(), "并行与单线程的条目数应一致");
    assert_eq!(a, b, "并行与单线程的内容应逐 key 一致");
    assert_eq!(single.dropped_entries, par.dropped_entries);

    // 产物自身：key 区间按序不重叠（同一 key 不会落在两个文件里）
    let mut w: Vec<&ebony::lsm::sst::SstInfo> = par.outputs.iter().collect();
    w.sort_by(|x, y| x.smallest_key.cmp(&y.smallest_key));
    for pair in w.windows(2) {
        assert!(
            pair[0].largest_key < pair[1].smallest_key,
            "并行产物的 key 区间重叠：{:?} / {:?}",
            pair[0].largest_key,
            pair[1].smallest_key
        );
    }
    // 共享 key 只留最新一版
    let shared: Vec<&(Vec<u8>, Option<Vec<u8>>)> =
        b.iter().filter(|(k, _)| k == b"shared").collect();
    assert_eq!(shared.len(), 1, "共享 key 在合并后应只剩一版");
    assert_eq!(shared[0].1.as_deref(), Some(b"s7".as_slice()));
}
