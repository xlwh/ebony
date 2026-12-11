//! 拆分 vLog 取值（`VlogReader::get`）的各段成本（DD-087 / N1 定标）。
use std::os::unix::fs::FileExt;
use std::time::Instant;

const VAL: usize = 4096;
const KEY: usize = 13;
const REPS: usize = 20_000;

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

fn main() {
    // 造一个"像 vLog 段"的文件：足够大，且能随机定位。
    let dir = std::env::temp_dir().join(format!("ebony-vg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("00000001.vlog");

    // entry: [crc4][meta1][klen2][vlen4][key][value][pad]
    let total = 11 + KEY + VAL; // 已 4 对齐
    let n = 20_000usize;
    let mut blob = vec![0u8; total * n];
    for i in 0..n {
        let off = i * total;
        blob[off + 4] = 0;
        blob[off + 5..off + 7].copy_from_slice(&(KEY as u16).to_le_bytes());
        blob[off + 7..off + 11].copy_from_slice(&(VAL as u32).to_le_bytes());
        for j in 0..KEY {
            blob[off + 11 + j] = b'k';
        }
        for j in 0..VAL {
            blob[off + 11 + KEY + j] = b'v';
        }
        // CRC 不填真实值 —— 本程序只测 I/O 与拷贝成本，不测 CRC 校验。
    }
    std::fs::write(&path, &blob).unwrap();
    drop(blob);
    println!(
        "段文件 {:.1} MB，{} 条 entry",
        (total * n) as f64 / 1048576.0,
        n
    );

    let f = std::fs::File::open(&path).unwrap();

    // 1) 单次 pread（一次 syscall + 一次 Vec 分配），读整条 + 64B 前缀余量
    let want = 11 + 64 + VAL + 3;
    let mut t1 = Vec::with_capacity(REPS);
    for i in 0..REPS {
        let off = ((i as u64 * 2654435761) % n as u64) * total as u64;
        let t = Instant::now();
        let mut buf = vec![0u8; want];
        let mut done = 0;
        while done < want {
            match f.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => break,
                Ok(m) => done += m,
                Err(_) => break,
            }
        }
        t1.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(&buf);
    }

    // 2) 仅分配 + 拷贝（无 syscall）：模拟 mmap 后从映射内存拷出
    let mut t2 = Vec::with_capacity(REPS);
    let src = vec![b'v'; VAL];
    for _ in 0..REPS {
        let t = Instant::now();
        let v = src.to_vec();
        t2.push(t.elapsed().as_nanos() as f64);
        std::hint::black_box(v);
    }

    // 3) 仅 CRC（4KB）
    let mut t3 = Vec::with_capacity(REPS);
    let buf = vec![b'v'; VAL];
    for _ in 0..REPS {
        let t = Instant::now();
        std::hint::black_box(ebony::types::coding::crc32c(&buf));
        t3.push(t.elapsed().as_nanos() as f64);
    }

    let p1 = pct(t1, 0.5);
    let p2 = pct(t2, 0.5);
    let p3 = pct(t3, 0.5);
    println!("\n  pread(4174B, 随机位)  {p1:>7.0} ns   ← mmap 能省掉的");
    println!("  to_vec(4KB)           {p2:>7.0} ns   ← 零拷贝能省掉的");
    println!("  CRC32C(4KB)           {p3:>7.0} ns   ← 完整性校验，不能省");
    println!(
        "\n  合计（理论下界，含 lookup 209ns）：{:.0} ns",
        209.0 + p1 + p2 + p3
    );
    let _ = std::fs::remove_dir_all(&dir);
}
