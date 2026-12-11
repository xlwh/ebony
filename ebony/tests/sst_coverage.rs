//! 01 篇 §11：**SST 各 block 的 crc 覆盖域互不重叠、无未覆盖字节**。
//!
//! 这条不是"格式好看"，而是**损坏可定位性**的前提：若两个 block 的 crc 覆盖域
//! 有重叠，一次位翻转会同时报两个块损坏，`ebony-inspect verify` 就无法指出
//! 到底哪个块坏了；若有未覆盖字节，那里的损坏永远不会被发现（静默错值）。
//!
//! 校验内容（对一个真实写出的 SST 文件）：
//! 1. **几何**：header 4KB 起，各 block 4KB 对齐、互不重叠、严格递增；
//! 2. **覆盖**：`header + Σ 对齐后的 block + footer(64B) == 文件长度`；
//! 3. **crc**：每个 block 的 crc 覆盖 `[off, off+len-4)`（不含 crc 自身），
//!    重算必须一致；footer 的 crc 覆盖 `[0,48)`；
//! 4. **填充**：block 尾部到 4KB 边界的对齐填充必须全 0（否则"未覆盖字节"里
//!    藏着脏数据，跨平台复现会不一致）。

use ebony::io::SyncIo;
use ebony::lsm::sst::{SstWriteOptions, SstWriter};
use ebony::types::coding::crc32c;
use ebony::types::sst_block::{
    BLOCK_TRAILER_SIZE, BLOCK_TYPE_BLOOM, BLOCK_TYPE_DATA, BLOCK_TYPE_INDEX, BLOCK_TYPE_META,
};
use ebony::types::sst_index::parse_index;
use ebony::types::sst_meta::{BlockHandle, Footer, FOOTER_SIZE, SST_BLOCK_ALIGN, SST_MAGIC};
use ebony::types::value_ref::ValueRef;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-cov-{}-{}-{}", std::process::id(), tag, n));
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

fn round_up(n: usize, align: usize) -> usize {
    n.div_ceil(align) * align
}

/// 校验一个 block 的 trailer 并返回 `(完整 block 字节, type, crc_ok)`。
///
/// 返回**完整 block**（含 14B trailer），因为 `parse_index` 等上层解析器自己会
/// 再校验一次 crc —— 传剥掉 trailer 的 payload 会被它当成"crc 不匹配"。
fn parse_block(file: &[u8], h: BlockHandle) -> (&[u8], u8, bool) {
    let off = h.offset as usize;
    let len = h.len as usize;
    assert!(off + len <= file.len(), "block 越过文件末尾");
    let block = &file[off..off + len];
    assert!(len >= BLOCK_TRAILER_SIZE, "block 太短，放不下 trailer");

    let crc_off = len - 4;
    let stored = u32::from_le_bytes(block[crc_off..].try_into().unwrap());
    let actual = crc32c(&block[..crc_off]);
    let ty = block[len - BLOCK_TRAILER_SIZE + 4];
    let comp = block[len - BLOCK_TRAILER_SIZE + 5];
    assert_eq!(comp, 0, "本用例只写不压缩的块");
    (block, ty, stored == actual)
}

#[test]
fn sst_blocks_have_disjoint_crc_coverage_and_no_gaps() {
    let d = TempDir::new("layout");
    let io = SyncIo::new();
    let sst_id = 1u64;

    // 写一个足够大的 SST：至少 3 个 data block + index + bloom + meta
    let mut w = SstWriter::create(
        &io,
        d.dir(),
        sst_id,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 2,
            compression: 0, // 不压缩：本用例只校验几何与 crc 覆盖
            compression_level: 0,
        },
    )
    .unwrap();
    let n = 500u32;
    for i in 0..n {
        let k = format!("key{i:05}").into_bytes();
        let v = format!("value-{i:05}-{}", "x".repeat(80)).into_bytes();
        w.add(&k, ValueRef::inline(v.len() as u32), Some(&v), i as u64 + 1)
            .unwrap();
    }
    let info = w.finish().unwrap();

    let path = d.dir().join(format!("{sst_id:08}.sst"));
    let file = std::fs::read(&path).unwrap();
    assert_eq!(file.len() as u64, info.file_size);

    // ---- 1) footer ----
    let footer_bytes = &file[file.len() - FOOTER_SIZE..];
    let footer = Footer::decode(footer_bytes).unwrap();
    // footer crc 覆盖 [0,48)
    let stored = u32::from_le_bytes(footer_bytes[48..52].try_into().unwrap());
    assert_eq!(
        stored,
        crc32c(&footer_bytes[..48]),
        "footer 的 crc 必须覆盖 [0,48)"
    );
    // footer 的保留区必须为 0（不能藏脏数据）
    assert!(
        footer_bytes[52..].iter().all(|b| *b == 0),
        "footer 保留区 [52,64) 必须为 0"
    );

    // ---- 2) header ----
    assert_eq!(
        u32::from_le_bytes(file[0..4].try_into().unwrap()),
        SST_MAGIC,
        "文件头 magic"
    );
    assert!(
        file[8..SST_BLOCK_ALIGN].iter().all(|b| *b == 0),
        "header 的 [8,4KB) 必须为 0 填充"
    );

    // ---- 3) 收集所有 block：data × k + index + bloom + meta ----
    let (index_block, index_ty, index_crc_ok) = parse_block(&file, footer.index);
    assert_eq!(index_ty, BLOCK_TYPE_INDEX);
    assert!(index_crc_ok, "index block crc 必须自洽");
    // `parse_index` 收完整 block（含 trailer），内部会二次校验 crc
    let index = parse_index(index_block).unwrap();
    assert!(index.len() >= 2, "应有多个 data block：{}", index.len());

    let mut blocks: Vec<(BlockHandle, u8)> = Vec::new();
    for (_, h) in &index {
        blocks.push((*h, BLOCK_TYPE_DATA));
    }
    blocks.push((footer.index, BLOCK_TYPE_INDEX));
    blocks.push((footer.bloom, BLOCK_TYPE_BLOOM));
    blocks.push((footer.meta, BLOCK_TYPE_META));
    blocks.sort_by_key(|(h, _)| h.offset);

    // ---- 4) 几何 + crc + 填充 ----
    let mut expected_end = SST_BLOCK_ALIGN; // header 之后
    let mut covered_total = SST_BLOCK_ALIGN;
    for (h, want_ty) in &blocks {
        let off = h.offset as usize;
        let len = h.len as usize;
        assert_eq!(
            off % SST_BLOCK_ALIGN,
            0,
            "block 起点必须 4KB 对齐（off={off}）"
        );
        assert_eq!(off, expected_end, "block 之间不允许有空洞（off={off}）");

        let (_, ty, crc_ok) = parse_block(&file, *h);
        assert_eq!(ty, *want_ty, "block 类型不匹配（off={off}）");
        assert!(crc_ok, "block crc 必须自洽（off={off}）");

        // 对齐填充必须全 0
        let padded = round_up(len, SST_BLOCK_ALIGN);
        let pad = &file[off + len..off + padded];
        assert!(
            pad.iter().all(|b| *b == 0),
            "block 的对齐填充必须为 0（off={off}，len={len}，pad={}B）",
            pad.len()
        );

        covered_total += padded;
        expected_end = off + padded;
    }

    // ---- 5) 总覆盖：header + Σ(对齐 block) + footer == 文件长度 ----
    assert_eq!(
        covered_total + FOOTER_SIZE,
        file.len(),
        "未覆盖字节：header(4KB) + 所有 block + footer(64B) 必须恰好等于文件长度"
    );
    assert_eq!(
        expected_end + FOOTER_SIZE,
        file.len(),
        "footer 必须紧接最后一个 block"
    );

    // ---- 6) crc 覆盖域两两不重叠（按字节区间） ----
    let mut ranges: Vec<(usize, usize)> = blocks
        .iter()
        .map(|(h, _)| (h.offset as usize, h.offset as usize + h.len as usize - 4))
        .collect();
    ranges.sort();
    for w in ranges.windows(2) {
        assert!(w[0].1 <= w[1].0, "crc 覆盖域重叠：{:?} 与 {:?}", w[0], w[1]);
    }
}

#[test]
fn single_block_sst_still_has_full_coverage() {
    // 只有 1 个 data block 的极端情形：几何同样必须成立
    let d = TempDir::new("single");
    let io = SyncIo::new();
    let mut w = SstWriter::create(
        &io,
        d.dir(),
        7,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 0,
            compression: 0,
            compression_level: 0,
        },
    )
    .unwrap();
    w.add(b"only", ValueRef::inline(1), Some(b"v"), 1).unwrap();
    let info = w.finish().unwrap();

    let file = std::fs::read(d.dir().join("00000007.sst")).unwrap();
    assert_eq!(file.len() as u64, info.file_size);

    let footer = Footer::decode(&file[file.len() - FOOTER_SIZE..]).unwrap();
    // 1 个 data block + index + bloom + meta
    let (idx_block, _, ok) = parse_block(&file, footer.index);
    assert!(ok);
    let index = parse_index(idx_block).unwrap();
    assert_eq!(index.len(), 1, "小 SST 应只有 1 个 data block");

    // 每个 block 都是 4KB 对齐且 crc 自洽
    for h in [index[0].1, footer.index, footer.bloom, footer.meta] {
        assert_eq!(h.offset % SST_BLOCK_ALIGN as u64, 0);
        let (_, _, crc_ok) = parse_block(&file, h);
        assert!(crc_ok, "block crc 自洽（off={}）", h.offset);
    }

    // 4 个 block 各占 1 个 4KB 页 + header + footer
    assert_eq!(
        file.len(),
        SST_BLOCK_ALIGN * 5 + FOOTER_SIZE,
        "几何：header + 4 个 block + footer"
    );
}
/// DD-057 的价值证明：**bloom 块被清零后不能产生假阴性**。
///
/// 没有 CRC 时，清零的位图能被正常解析，`may_contain` 会对所有 key 返回 `false`，
/// 于是存在的 key 被直接判"一定不存在"——静默漏数据。加 trailer 后 CRC 失败，
/// 读侧退化为"可能存在"，`get` 仍能返回正确值。
#[test]
fn corrupted_bloom_degrades_instead_of_false_negative() {
    let d = TempDir::new("bloom-corrupt");
    let io = SyncIo::new();
    let path = d.dir().join("00000009.sst");

    let mut w = SstWriter::create(
        &io,
        d.dir(),
        9,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 0,
            compression: 0,
            compression_level: 0,
        },
    )
    .unwrap();
    for i in 0..50u32 {
        let k = format!("bk{i:04}").into_bytes();
        let v = format!("v{i}").into_bytes();
        w.add(&k, ValueRef::inline(v.len() as u32), Some(&v), i as u64 + 1)
            .unwrap();
    }
    w.finish().unwrap();

    // 基线：未损坏时 bloom 判定与 get 都正常
    {
        let r = ebony::lsm::sst::SstReader::open(&io, &path).unwrap();
        assert!(r.may_contain(b"bk0007"), "基线 bloom 应判定可能存在");
        assert!(r.get(b"bk0007").unwrap().is_some());
    }

    // 把 bloom 的 **payload 区** 全部清零（模拟位翻转/坏块）
    let mut file = std::fs::read(&path).unwrap();
    let footer = Footer::decode(&file[file.len() - FOOTER_SIZE..]).unwrap();
    let bloom_off = footer.bloom.offset as usize;
    let bloom_len = footer.bloom.len as usize;
    assert!(bloom_len > BLOCK_TRAILER_SIZE);
    let payload_len = bloom_len - BLOCK_TRAILER_SIZE;
    for b in &mut file[bloom_off..bloom_off + payload_len] {
        *b = 0;
    }
    std::fs::write(&path, &file).unwrap();

    // CRC 必须发现它 → 退化为"可能存在"，且 get 仍给出正确值
    let r = ebony::lsm::sst::SstReader::open(&io, &path).expect("bloom 损坏不应导致打开失败");
    assert!(
        r.may_contain(b"bk0007"),
        "bloom 损坏后必须退化为『可能存在』，绝不能假阴性"
    );
    let got = r.get(b"bk0007").unwrap();
    assert!(got.is_some(), "bloom 损坏不得影响正确性");
}

/// meta 块损坏必须**显式失败**：区间/计数错了会误导 compaction。
#[test]
fn corrupted_meta_block_is_detected() {
    let d = TempDir::new("meta-corrupt");
    let io = SyncIo::new();
    let path = d.dir().join("00000010.sst");

    let mut w = SstWriter::create(
        &io,
        d.dir(),
        10,
        SstWriteOptions {
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            level: 0,
            compression: 0,
            compression_level: 0,
        },
    )
    .unwrap();
    w.add(b"mk", ValueRef::inline(1), Some(b"v"), 1).unwrap();
    w.finish().unwrap();

    let mut file = std::fs::read(&path).unwrap();
    let footer = Footer::decode(&file[file.len() - FOOTER_SIZE..]).unwrap();
    let meta_off = footer.meta.offset as usize;
    // 改 payload 首字节（TLV tag 区）→ CRC 必然不匹配
    file[meta_off] ^= 0xFF;
    std::fs::write(&path, &file).unwrap();

    let err = match ebony::lsm::sst::SstReader::open(&io, &path) {
        Ok(_) => panic!("meta 损坏必须被检出，不能静默继续"),
        Err(e) => e,
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("meta") || msg.contains("损坏") || msg.contains("crc") || msg.contains("Crc"),
        "错误信息应指明 meta 块损坏：{msg}"
    );
}
