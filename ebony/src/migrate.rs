//! 格式迁移（DD-128）：把 v1 目录**原地**升到格式 v2。
//!
//! 从 `ebony-migrate` 抽出来作为库函数，让迁移逻辑可以被集成测试直接驱动
//! （CLI 只负责参数解析与排版）。
//!
//! # 迁移做了什么
//!
//! v1 的 SST entry 没有逐条 seqno（DD-015），v2 有。迁移不需要重算数据，只需
//! 把每个 v1 文件按"该文件所有 entry 共享 `meta.seqno_range.max`"重写成 v2
//! —— 这正是读侧给 v1 文件赋的**文件级虚拟 seqno**（DD-128），因此迁移前后
//! 可见结果完全一致。
//!
//! 步骤（每个文件独立、可重入）：
//!
//! 1. `SstReader` 顺序读旧文件；
//! 2. `SstWriter` 写到 `<id>.sst.tmp`（`finish` 内部 `fsync → rename → fsync(dir)`）；
//! 3. 校验新旧文件的 key 区间与条目数一致（不一致就整体失败，绝不留半套）；
//! 4. 全部文件完成后，用 manifest 自身的 `roll` 重写一代快照（顺带把
//!    manifest 版本升到 3），`CURRENT` 原子切换。
//!
//! 崩溃语义：任何时刻崩溃，目录要么是"部分文件已 v2、部分仍 v1"（引擎默认
//! `allow_v1_files_in_v2_dir=true`，混合目录可读且同构），要么是旧 manifest，
//! 重跑迁移即可收敛。**不存在**"manifest 指向半写文件"的状态。

use crate::io::IoBackend;
use crate::lsm::manifest::{self, Manifest};
use crate::lsm::sst::{SstInfo, SstReader, SstWriteOptions, SstWriter};
use crate::types::version_edit::FileMeta;
use crate::Options;
use std::path::Path;
use std::sync::Arc;

/// 迁移结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrateReport {
    /// 本次重写为 v2 的文件数。
    pub migrated: usize,
    /// 本来就是 v2、被跳过的文件数。
    pub already_v2: usize,
}

/// 把 `dir` 里的 v1 SST 文件原地重写为 v2，并滚动一代 manifest。
///
/// 调用方必须持有目录独占锁（`ebony-migrate` 会抢），否则可能与引擎并发写。
pub fn to_v2(io: &Arc<dyn IoBackend>, dir: &Path) -> Result<MigrateReport, crate::Error> {
    let rec = manifest::recover(io.as_ref(), dir)?.ok_or_else(|| {
        crate::Error::InvalidOptions(format!("{} 里没有 manifest（不是库目录）", dir.display()))
    })?;
    let mut version = rec.version;
    let opts = Options::new(dir);

    let mut migrated = 0usize;
    let mut already_v2 = 0usize;
    for i in 0..version.files.len() {
        let f = version.files[i].clone();
        let path = dir.join(format!("{:08}.sst", f.sst_id));
        let (fv, _) = SstReader::read_format_version(io.as_ref(), &path)?;
        if fv >= crate::FORMAT_VERSION {
            already_v2 += 1;
            continue;
        }
        let info = rewrite_one(io.as_ref(), dir, &f, &opts)?;
        // 交叉校验：迁移只应改变编码，不应改变任何可观察内容。
        if info.smallest_key != f.smallest_key
            || info.largest_key != f.largest_key
            || info.entry_count != f.entry_count
        {
            return Err(crate::Error::Corrupt(format!(
                "SST {} 迁移后内容不一致：keys {}/{} vs {}/{}，entries {} vs {}",
                f.sst_id,
                String::from_utf8_lossy(&info.smallest_key),
                String::from_utf8_lossy(&info.largest_key),
                String::from_utf8_lossy(&f.smallest_key),
                String::from_utf8_lossy(&f.largest_key),
                info.entry_count,
                f.entry_count
            )));
        }
        version.files[i].file_size = info.file_size;
        version.files[i].seqno_min = info.seqno_min;
        version.files[i].seqno_max = info.seqno_max;
        migrated += 1;
    }

    if migrated > 0 {
        // 用 manifest 自己的滚动路径重写快照：顺带把 manifest 版本升到 3
        // （entry seqno 能力位），旧世代在 `CURRENT` 切换后删除。
        let mut m = Manifest::open_existing(Arc::clone(io), dir, rec.number)?;
        m.upgrade_format_version()?;
        m.roll(&version)?;
    }

    Ok(MigrateReport {
        migrated,
        already_v2,
    })
}

/// 把一个 v1 文件重写成 v2，返回新文件的信息（`finish` 已保证 `tmp → rename`）。
fn rewrite_one(
    io: &dyn IoBackend,
    dir: &Path,
    f: &FileMeta,
    opts: &Options,
) -> Result<SstInfo, crate::Error> {
    let path = dir.join(format!("{:08}.sst", f.sst_id));
    let reader = SstReader::open_sequential(io, &path)?;
    // 压缩方式沿用源文件（迁移不该顺手改压缩策略）；压缩级别取引擎对该层的配置。
    let level = reader.meta().level_hint.unwrap_or(f.level);
    let (default_comp, default_level) = opts.compression_for(level);
    let src_comp = if reader.block_count() == 0 {
        default_comp
    } else {
        reader.block_compression(0)?
    };
    let wopts = SstWriteOptions {
        block_bytes: opts.block_bytes,
        bloom_bits_per_key: opts.bloom_bits_for(level),
        level,
        compression: src_comp,
        compression_level: default_level,
        sync: true,
    };
    let mut writer = SstWriter::create(io, dir, f.sst_id, wopts)?;
    for idx in 0..reader.block_count() {
        let entries = reader.read_block_entries(idx)?;
        for (key, v) in entries {
            writer.add(&key, v.value_ref, v.inline.as_deref(), v.seqno)?;
        }
    }
    writer.finish().map_err(crate::Error::from)
}
