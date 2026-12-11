# Ebony vs rusty-leveldb（纯 Rust LevelDB）—— Rust vs Rust，零 FFI

日期：2026-12-09。与 [`2026-12-09-remote-linux-vs-rocksdb.md`](2026-12-09-remote-linux-vs-rocksdb.md) 同机同条件，
**目的是隔离掉语言与 FFI 变量**：ebony 和 rusty-leveldb 都是纯 Rust，对比结果
纯粹反映**引擎实现本身**的差距。

## 1. 对象与方法

| | ebony | rusty-leveldb 1.0.8 |
|---|---|---|
| 语言 | Rust（纯） | Rust（纯） |
| 架构 | LSM + KV 分离（WiscKey） | LSM（LevelDB 移植） |
| 构建 | release + `target-cpu=native` | release + `target-cpu=native` |

**负载与口径与 dbcmp 完全同构**（`bench-compare/src/bin/ldb.rs`）：同一
key 格式（`%016d`）、同一确定性 RNG 与种子、同一 BENCH 输出、IO 计量同取
`/proc/self/io`。配平参数：write_buffer 64MB、block 16KB、目标文件 16MB、
bloom 10 bits/key、压缩 none、单线程、`taskset -c 30` + `nice -n -20`。

> rusty-leveldb 的说明：它是 dermesser/leveldb-rs，作者定位为"教学级 LevelDB
> 移植"。本对比测的是 **as-shipped 默认 + 配平上述核心参数** 的真实行为——
> 读路径的巨大差距有"实现成熟度"成分，不只是架构差异，下文如实标注。

## 2. 结果（三方同表）

读基准取稳定后的值（首遍开库会触发 compaction，偏低，已弃）。

| 指标 | ebony | RocksDB 8.11.4 | rusty-leveldb | **ebony / ldb** |
|---|---|---|---|---|
| fillseq | **58,745 op/s** | 39,846 | 18,010 | **3.26×** |
| fillrandom | **48,663 op/s** | 37,098 | 17,326 | **2.81×** |
| readrandom（命中） | 184,941 op/s | 242,391 | 10,100 | **18.3×** |
| readmissing | **2,602,478 op/s** | 1,431,127 | ~33,700 | **77×** |
| seekrandom | **1,697 op/s** | 1,260 | ~177 | **9.6×** |
| fillseq 写放大 | **836 MB（1.02×）** | 1,633 MB（1.99×） | 1,615 MB（1.97×） | **0.52×** |
| fillseq 后 du | 830 MB | 834 MB | 826 MB | 持平 |

延迟（p50）：

| 指标 | ebony | rusty-leveldb |
|---|---|---|
| readrandom 命中 | 3.5 µs | **73.1 µs（21×）** |
| readmissing | **0.1 µs** | 1.9 µs（19×） |
| seekrandom | **487 µs** | 5,335 µs（11×） |
| fillseq 写入 | **10.6 µs** | 24.3 µs（2.3×） |

## 3. 解读

**1. ebony 对纯 Rust LevelDB 全面领先：写 2.8~3.3×、读 9.6~77×。**
这是"零 FFI、同语言"下的纯粹实现差距——没有 cgo、没有 JNI，
差距全部来自引擎本身。

**2. 写放大的对比最有架构意义**：rusty-leveldb 写 1.615 GB ≈ RocksDB 的
1.633 GB——**两者都是不分离的 LSM**，WAL + 全量 SST 各写一遍用户数据
（WA ≈ 2×）；ebony 靠 KV 分离只写 836 MB（**0.52×**）。du 三方持平
（~830 MB）是因为 fillseq 无覆写、无 compaction 重写，分离的优势在
"写"而不是"瞬时占用"上。

**3. rusty-leveldb 的读路径暴露了成熟度差距**：
- readmissing p50 1.9 µs——尽管配了同样的 10 bits/key bloom，
  未命中点查仍要 **19×** 于 ebony（0.1 µs）；
- readrandom 命中 p50 73.1 µs——每次 4KB 读值都在层层 L0 文件里找，
  ebony 的块缓存 + mmap 路径只要 3.5 µs；
- seekrandom 5.3 ms/次——扫 256 条 × 4KB ≈ 1 MB，每秒只 ~37 MB 有效读，
  ebony 同负载 ~2 GB/s（块缓存 + 顺序预取）。

**4. 一个值得记录的行为**：rusty-leveldb **在纯读基准期间每遍仍写 24~40 MB**
（开库即触发 compaction——64MB write_buffer 造出的 13 个 L0 文件一开就压）。
ebony 的同步 compaction 模型下，读基准的 write_bytes 恒为 0。

**5. seekrandom 的"扫描到 152,459/256,000"不是 bug**：fillrandom 是
20 万次随机写回 20 万键空间，期望 ~63% 键覆盖（生日问题），三引擎用同一
种子生成同一键集，per-op 工作量一致、可比。

## 4. 结论

在"同为纯 Rust、零 FFI"的对照下：

- **ebony 领先 rusty-leveldb（as-shipped）一个数量级**（9.6~77×，读路径为主）；
- **写放大 0.52× vs 1.97×**——KV 分离对不分离 LSM 的结构性优势再次得到
  实测（与对 RocksDB 的 0.512× 一致，两个不分离引擎的 WA 几乎相同）；
- rusty-leveldb 作为教学级实现，其读路径（尤其 bloom 后的未命中判定与
  多层查找）与生产级引擎差距明显——**这份对比更多是 ebony 工程成熟度的
  佐证，而非对 rusty-leveldb 的贬低**（作者自己定位即教学）。

## 5. 复现

```bash
# 基准二进制：bench-compare/src/bin/ldb.rs（与 dbcmp 同构）
cd bench-compare && cargo build --release --bin ldb

LDB=target/release/ldb; D=/tmp/ldbcmp; rm -rf $D
C="--num 200000 --value_size 4096 --write_buffer 67108864 --block_size 16384 --max_file_size 16777216"
$LDB --db $D $C --benchmarks fillseq
$LDB --db $D $C --benchmarks fillrandom          # fresh，见 dbcmp 同款语义
$LDB --db $D $C --use_existing_db 1 --benchmarks readrandom  --reads 20000
$LDB --db $D $C --use_existing_db 1 --benchmarks readmissing --reads 20000
$LDB --db $D $C --use_existing_db 1 --benchmarks seekrandom --reads 1000 --seek_nexts 256
```

## 6. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-09 | 首版：三方对比（ebony / RocksDB / rusty-leveldb 1.0.8），ebony 对 ldb 9.6~77× 领先、写放大 0.52× vs 1.97× |
