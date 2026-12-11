//! DD-088：已验证 entry 集合的**行为差异**测试。
//!
//! 默认路径每次读都验 CRC；开启 `vlog_verify_entries` 后一条 entry 只在首次读时
//! 校验。本测试用"首次读之后篡改段文件"把两种行为都钉死：
//!
//! - 容量 0（默认）⇒ 第二次读**必须**报 CRC 错；
//! - 容量 > 0     ⇒ 第二次读**不会**报错（这正是文档声明的完整性折衷）。
//!
//! 第二个断言看起来"在断言错误行为"，但它是**牙齿**：如果哪天跳过 CRC 的逻辑失效，
//! 它会立刻变红，提醒我们文档里的性能数据不再成立。

use ebony::{Options, DB};
use std::path::{Path, PathBuf};

fn find_vlog(dir: &Path) -> Option<PathBuf> {
    fn walk(d: &std::path::Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(d) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("vlog") {
                out.push(p);
            }
        }
    }
    let mut v = Vec::new();
    walk(dir, &mut v);
    v.sort();
    v.first().cloned()
}

/// 跑一遍：写入 → flush → 首读 → 篡改段文件 → 再读。返回再读是否报错。
fn corrupt_after_first_read(verify_entries: usize) -> bool {
    let dir = std::env::temp_dir().join(format!(
        "ebony-vvs-{}-{}",
        std::process::id(),
        verify_entries
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut o = Options::new(&dir);
    o.sync_writes = false;
    o.vlog_enabled = true;
    o.inline_max_bytes = 64; // 4KB 值必须落到 vLog
    o.vlog_verify_entries = verify_entries;
    let db = DB::open(o).expect("open");

    let val = vec![b'v'; 4096];
    db.put(b"big-key", &val).unwrap();
    db.flush().unwrap();

    // 首次读：走完整 CRC 校验，并（容量足够时）记入已验证集合。
    assert_eq!(db.get(b"big-key").unwrap().as_deref(), Some(&val[..]));

    // 篡改段文件里该 entry 的 value 区域。
    let path = find_vlog(&dir).expect("找不到 .vlog 段文件");
    let mut raw = std::fs::read(&path).unwrap();
    let n = raw.len();
    assert!(n > 200, "段文件太小：{n}");
    for b in raw.iter_mut().skip(n - 128) {
        *b ^= 0xFF;
    }
    std::fs::write(&path, &raw).unwrap();

    let second = db.get(b"big-key");
    let errored = second.is_err();
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    errored
}

#[test]
fn default_verifies_every_read() {
    assert!(
        corrupt_after_first_read(0),
        "默认（不跳过 CRC）时，篡改后的第二次读必须报错"
    );
}

#[test]
fn verify_cache_skips_crc_on_second_read() {
    assert!(
        !corrupt_after_first_read(65_536),
        "开启已验证集合后，第二次读应跳过 CRC（这是文档声明的完整性折衷）"
    );
}
