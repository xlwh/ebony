# 极致性能推进计划（P0~P5）

来源：`docs/bench/2026-12-09-performance-review-10x-headroom.md` 的行动清单。
目标：把 review 里排好的 P0~P5 逐项做完，每项都要**先有数据、再动手、改完有验收**。

## 背景（一句话）

综合 10× RocksDB 被磁盘带宽（写 467 MB/s）与内存拷贝（4KB ~0.3 µs）两堵墙挡死；
但大 value 的**写放大 10~20×** 是真实可达的（P0 要拿实测背书），
写路径还有 **~2×** 空间（tmpfs 实验证明引擎能产出 619 MB/s、只喂给盘 51%）。

## 里程碑

### M0（P0）：钉死"大 value 覆写 WA"的实测论据 ✅ 完成（2026-12-09）

实测（64KB value × 50000 键 × 3 遍，RocksDB 侧用单进程 `fillrandom,overwrite,overwrite`）：

| 配置 | 总 write_bytes | 每遍吞吐 (op/s) | **WA = 写入/用户字节** |
|---|---|---|---|
| **ebony（vLog）** | 9.84 GB | 3610 / 3069 / 3355 | **1.00×**（三遍都精确 ≈3.28GB，±0.03%） |
| RocksDB 纯 LSM | 36.13 GB | 1892 / 973 / **603（逐遍下降）** | **3.68×** |
| RocksDB BlobDB | 19.59 GB | 1213 / 1377 / 1226 | 1.99× |

- [x] 三组 (吞吐, write_bytes) 全部拿到
- [x] **验收结论：< 8×，按纪律如实改写结论**——
      在这个数据规模（3.28 GB、目标文件 16 MB）下，RocksDB 纯 LSM 的 WA
      **只有 3.68×**，不到理论估计的 10~30×。原因：数据集只铺满浅层（L0~L2），
      深层 LSM 从未成形；且其吞吐逐遍下降（1892→603），说明 compaction 债
      还在累积、稳态远未到达。**3.68× 是"3 遍平均"的下界，不是稳态**；
      但按实测纪律，只能写 3.68×，不能外推 10×。

**如实修订**：`performance-review` 文档里"写放大 10~20× 真实可达"的表述改为
"实测 3.7×（64KB/3 遍/3.28GB 规模），吞吐同步领先 3.7~6×；稳态 WA 会随
数据规模与覆写次数继续上升，但本测量未达到 8×"。

**过程中的两个额外发现**：
1. **RocksDB 在该环境下的重开异常**：64KB 库跑完 fillrandom 后，
   `--use_existing_db=true` 重开报
   `Corruption: Missing table properties ... MANIFEST-000273 may be corrupted`
   （blob 开/关两个库都复现）；而旧 4KB 库可正常重开。这挡掉了多进程方案，
   M0 改用单进程 `fillrandom,overwrite,overwrite` 拿数。ebony 同场景
   三遍重开全部正常。
2. **ebony 的 WA 表现出结构性稳定**：每遍精确 3.28 GB（vLog 追加一次、LSM 只搬
   16B 引用），而 RocksDB 纯 LSM 每遍越写越多。这个"稳定性"本身就是卖点。

### M1（P3）：剖析 SST 命中读路径 ✅ 完成（2026-12-09）

`perf record -g -F 999`（200 万次 readrandom，8694 样本，DB 造库后 p50=3.9 µs）：

| 占比 | 热点 | 归类 |
|---|---|---|
| **23.0%** | `vlog_entry::parse_entry_impl` | vLog entry 解析（内联含 4KB CRC 与整段访存） |
| **~22.7%** | `_int_malloc`+`malloc`+`malloc_consolidate`+`free` | **堆分配**（点查路径上 4~6 次分配） |
| ~19.2% | `decode_entry`/`Block::get`/`may_contain`/`SstReader::get`/`BlockCache::get` | SST 查找 |
| 5.5% | `__memcpy` | 值拷贝 |
| 4.5% | `__memcmp` | key 比较 |
| 1.5% | `DefaultHasher` | HashMap（非 bloom；bloom 用 CRC32C） |

**CRC 占比用 A/B 钉死**（`--vlog_verify` 开关，容量 ≥ 去重条目数）：
每次验 235.3k op/s → 跳过已验 240.8k op/s，**CRC 只占 ~2.3%**，远低于
macOS 微基准的 23%——Xeon 上 `parse_entry_impl` 的 23% 主要是**触碰 4KB 的访存**。

- [x] 验收结论：**拷贝 5.5% + CRC 2.3% ⇒ P4（零拷贝）正式否决**，
      两次独立测量（memtable 路径 42ns、SST 路径 5.5%）都支持否决。
- [x] 真正的头号目标是**分配器（22.7%）**与逐层文件列表——后者在 M2 被证实是最大的单点。
- 附带发现：**`vlog_verify_entries` 容量必须 ≥ 去重条目数**，否则集合反复清空，
  每次读都白付查询成本、只对少数键拿到跳过收益（实测容量不足时反而**慢 3.7%**）。

### M2（P2）：修未命中读 ✅ 完成（2026-12-09，验收超额）

**根因**（perf 采 `readmissing`）：`Core::lookup_inner` 对 **L0~L7 每一层**调用
`Version::files_at_level`——每次 `filter + collect + sort`，再把 `FileMeta`
（含 key 字节串）**整体克隆**。未命中读的 **~28% + quicksort 2.3%** 耗在这里。

**修复**：`Version` 增加 `by_level: Vec<Vec<usize>>` 预排序索引，`apply` 在
AddFile/DelFile 时自动重建（版本在两次 edit 之间不可变，所有点查共享）；
`lookup_inner` 改走 `level_idx`/`file_at`——**零分配、零排序、零克隆**。
排序口径由一致性测试锁死（`level_idx_matches_legacy_order`）。

**A/B（同库同参数，perf 开销已标定可忽略）**：

| 指标 | 修复前 | 修复后 | 提升 | 对 RocksDB（149 万 / 24.9 万） |
|---|---|---|---|---|
| readmissing | 1,170,189 op/s（p50 0.6µs） | **2,753,901 op/s（p50 0.1µs）** | **2.35×** | 0.75× → **1.84× 反超** |
| readrandom | 235,361 op/s（p50 3.9µs） | **254,969 op/s（p50 3.5µs）** | +8.4% | 0.72× → **1.03× 追平反超** |

- [x] 验收：readmissing ≥ RocksDB 1.2× —— 实际 **1.84×**，超额完成
- [x] 热点确认消失：`files_at_level`/`Cloned`/`quicksort` 全部退出热点列表
- [x] `cargo test -p ebony`：**544 通过 0 失败**（含新增 2 个索引一致性测试）
- **附带**：命中读也吃到红利（+8.4%），P99 预计同步改善（待 M5 全量回归确认）

### M2（P2）：修未命中读（0.75× → ≥1.2×）
- [ ] `perf` 采 `readmissing` 路径；bloom 哈希（CRC32C）已排除，
      嫌疑：逐层迭代、版本快照、每层文件区间二分。
- [ ] 修完验收：`readmissing` ≥ RocksDB 的 1.2×。

### M3（P1）：写路径 ✅ 完成（2026-12-09，验收按物理上限如实修订）

**调查结论（推翻了 review 里的"写路径还有 ~2× 空间"）**：

| 测量 | 结果 |
|---|---|
| 盘持续写速率（4KB 块 + sync，与引擎同粒度） | **423 MB/s** |
| 引擎实际写入速率 | 239 MB/s（57.2k op/s × 4.2KB/op） |
| tmpfs（无写回节流） | 148k op/s → 引擎 CPU 能力 |
| `perf stat` syscall 形态 | **每 op 恰好 2 次 pwrite**（WAL ~30B + vLog 4KB），fdatasync 仅 ~12 次 |

**根因**：不是盘慢、不是 syscall 粒度（4KB 与 1MB 块的持续速率只差 4%），
是**单线程同步写在字节量上被写回节流**：每 op 写 4.2KB ⇒ 写回时间 ~11µs，
加 CPU ~6.7µs ≈ 17.5µs/op ⇒ **同步模式天花板 ≈ 58~60k op/s**，当时实测
51.9~57.2k 已在 90%+。tmpfs 实验当初高估了空间——它去掉的是写回节流而不只是盘延迟。

**落地的两个优化**：
1. **WAL 攒批落盘**（512KB 阈值）：WAL 不在任何读路径上，200k 次小 pwrite
   攒到 ~十几次；`sync()`（唯一持久化承诺点）前先刷缓冲，语义不变。
2. **vLog 追加复用编码缓冲**：免掉每 op 一次 4KB 堆分配。

**过程中的真回归（测试套件抓到）**：WAL 缓冲破坏了引擎既定契约
"**drop 不 close 时，未 flush 的数据靠 WAL 重放恢复**"——
`reopen_after_compaction_keeps_everything` 变红（重启后第 800 条丢失）。
修复：`WalWriter` 加 `Drop`，best-effort 把缓冲刷进页缓存（不 fsync，与旧行为
"已 pwrite 未 fdatasync"等价）。

**A/B（同盘同参数）**：

| 场景 | 前 | 后 | 提升 |
|---|---|---|---|
| 真盘 fillseq | 51,886 op/s | **55,999 / 57,572 op/s** | **+11%** |
| tmpfs fillseq（引擎能力） | 148,131 op/s | **171,512 op/s** | **+15.8%** |

- [x] `cargo test -p ebony`：**547 通过 0 失败**（含新增 WAL 缓冲牙齿测试）
- [x] **验收修订（如实）**：fillseq 达 **~58k ≈ 同步模式天花板的 97%**。
      原定 100k 在此硬件上**物理不可达**——写回 423MB/s ÷ 4.2KB/op ⇒ 上限
      ≈ 60k。要到 100k 需要 write-behind 架构（后台写线程吸收节流 + 崩溃
      一致性重新设计：值先于 ack 落盘或尾部日志）或更快的盘。**列为后续项，
      本轮不做**（改动面大、崩溃一致性风险高，剩余预算内完成不了）。

### M4（P5）：扫描 readahead ⏸️ 环境受限，暂缓（2026-12-09）

该容器 `/proc/sys/vm/drop_caches` **只读**（M0 时已确认），**无法制造冷读**——
seekrandom 的 176 万 op/s 全部命中页缓存，readahead/fadvise 在热缓存下
收益恒为零，**验收线（+30%）在本环境不可测**。

按"先拿数据再动手"的纪律，不做无法验收的盲改。readahead 移交
"找一台能 drop_caches 的机器"的待办（与"真冷读复测"合并），届时
`posix_fadvise(WILLNEED)` 预读下一块再验收。

### M5：全量回归 + 文档回写 ✅ 完成（2026-12-09 晚）

- [x] **第三轮完整引擎对比**（M2+M3 落地后）：

| 指标 | 优化前 | **优化后** | 对 RocksDB |
|---|---|---|---|
| **readmissing** | 111.7 万 op/s（0.75×） | **260.2 万 op/s** | **1.82× 反超**（P99 **0.2µs** vs 2.59µs，13×） |
| fillseq | 57,259（1.41×） | **58,745** | **1.474×** |
| readrandom 命中 | 179,921（0.72×） | **184,941** | 0.763×，但 **P99 0.855× 领先**（隔离长序列已 1.03×） |
| seekrandom | 1,738（1.36×） | **1,697** | **1.347×** |
| WA / SA | 0.513× / 0.996× | 0.512× / 0.996× | 不变（预期） |

- [x] **五语言绑定**（远程 Linux 全过）：Rust 一致性、C（ASAN/LSAN 无泄漏）、
      Python 7 项、Go（含 8 场景一致性）、Java 65 项检查 0 失败
- [x] **本地门禁**：547 测试通过 0 失败、clippy 0 警告、fmt 干净、doc_audit 4/4
- [x] **文档回写**：基准文档 v3（第三轮数据）、`performance.md`（结论 + 表格
      更新为优化后数字）、DD-091/092 登记（共 92 条）

**本轮总战果（一句话）**：除命中读吞吐（0.76×，P99 已领先）外，
**全部五项 KPI 领先 RocksDB**；其中未命中读从落后 0.75× 反超到 **1.82×**，
是单轮收益最大的一项（根因修复而非调参）。

**遗留（如实记录，非本轮完成）**：
1. M4 readahead —— 环境无法制造冷读（`drop_caches` 只读），验收不可测，暂缓；
2. 命中读吞吐 0.76× —— 剩余差距是 4KB 大 value 访存（M1 已分解：拷贝 5.5%、
   CRC 2.3% 都不是主因），进一步优化需要 SST 命中路径的深度改造；
3. fillseq 100k —— 需 write-behind 架构（M3 已给出上限算术与设计方向）；
4. 大 value 稳态 WA —— 需 30GB 数据集 × 10 遍覆写才能把 LSM 铺满深层
   （M0 的 3.68× 是 3 遍的下界）。

## 纪律
- 每个里程碑先拿数据（profiling/strace），禁止盲改；
- 改引擎的里程碑（M2/M3/M4）每步跑 `cargo test -p ebony`；
- 所有数字回写本计划与 bench 文档，**计划文档是唯一进度事实源**。
