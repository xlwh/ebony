fn main() {
    let data = vec![0x5Au8; 16 * 1024];
    let n = 20_000;
    let t = std::time::Instant::now();
    let mut acc = 0u32;
    for _ in 0..n {
        acc ^= ebony::types::coding::crc32c(&data);
    }
    let el = t.elapsed();
    println!(
        "16KB CRC × {n}: {:?}  → 每块 {:.2} µs  (acc={acc})",
        el,
        el.as_secs_f64() * 1e6 / n as f64
    );
}
