# Ebony

嵌入式 KV 引擎：**WiscKey 式 KV 分离**（大 value 进 vLog，LSM 只存 16B 引用）+ 可调分层 LSM。
读写解耦（flush / compaction 的 IO 在 `core` 写锁之外），逐条 TTL、前缀订阅、快照扫描、
在线备份/恢复、只读打开齐备；Rust 内核 + 一份 C ABI 带 Go / Python / Java 绑定。

- 用户文档：[`docs/user/`](docs/user/README.md)（快速开始、默认值、调优、排障、多语言接入）
- 开发文档：[`docs/dev/README.md`](docs/dev/README.md)（模块地图、读写路径、锁模型、测试门禁）
- 推广一页纸：[`docs/marketing/README.md`](docs/marketing/README.md)（定位、差异化、实测数据、适用边界）
- 设计文档：[`docs/design/detailed/`](docs/design/detailed/README.md)（12 篇，每篇带自检清单）
- 实施计划与进度：[`docs/plans/2026-12-08-ebony-implementation-plan.md`](docs/plans/2026-12-08-ebony-implementation-plan.md)
- 决策登记表（DD-001~DD-125）：[`docs/design/detailed/README.md`](docs/design/detailed/README.md)
- 实测报告：[`docs/bench/`](docs/bench/)（最新：[2026-12-18 本机 NVMe vs RocksDB](docs/bench/2026-12-18-local-nvme-vs-rocksdb.md)；另有三引擎与 ECS 轮）

## 快速开始

```bash
cargo build --release
cargo test --all --features fault-inject      # 全量门禁
./scripts/verify-milestones.sh                # 里程碑 E0~E5 验收
./scripts/check-module-deps.sh                # 模块依赖方向检查
```

> **为什么测试要带 `--features fault-inject`**：含 `FaultyFs` 的 13 个集成测试用
> `required-features` 声明依赖它。不带这个 feature 时：
> `cargo test -p ebony --all-targets` 只有 **55** 个集成测试二进制（带 feature 是 **68** 个），
> 少的 13 个**没有任何提示**——不 warn、不报错，门禁直接假绿。
> （`cargo test --all` 目前碰巧不丢，是因为 `bench-compare` 依赖本 crate 时带了该 feature，
> 靠 feature 统一顺带打开；那是偶然耦合，别依赖它。）

## 源码在哪（模块地图）

单个 crate，按**依赖层次**分模块 —— 下层不知道上层存在：

| 层 | 路径 | 职责 | 关键文件 |
|---|---|---|---|
| L0 | `ebony/src/types/` | 纯编解码：格式、`ValueRef`、CRC、bloom、internal key。**无 IO、无线程**，模块级 `#![forbid(unsafe_code)]` | `value_ref.rs`、`sst_meta.rs`、`internal_key.rs`、`bloom.rs` |
| L1 | `ebony/src/io/` | IO 抽象：`IoBackend`/`UnifiedFile`、对齐缓冲池、限速、`FaultyFs` 故障注入、io_uring（仅 Linux） | `traits.rs`、`sync_io.rs`、`faulty.rs`、`rate_limit.rs` |
| L2 | `ebony/src/lsm/` | LSM 主体：memtable(skiplist+arena)、SST 读写、Version/manifest、picker、compaction、WAL | `memtable/`、`sst/`、`manifest.rs`、`compaction.rs`、`picker.rs` |
| L2 | `ebony/src/vlog/` | vLog：段状态机、读取器、GC、统计 | `segment.rs`、`reader.rs`、`gc.rs`、`stats.rs` |
| L2 | `ebony/src/{verify,lock}.rs` | 离线一致性校验、目录锁 | — |
| L3 | `ebony/src/db.rs` | 门面：`DB`、写路径、staged flush/compaction/GC **编排**、崩溃恢复 | `db.rs` |
| L3 | `ebony/src/{options,cost,metrics,loglimit,backup,namespace,watch}.rs` | 选项校验、代价模型、指标、日志限流、备份恢复、命名空间、变更订阅 | — |
| L4 | `ebony/src/capi/` | C ABI：唯一允许 `extern "C"` + `catch_unwind` 的边界层 | `mod.rs` |
| — | `ebony/src/bin/ebony-inspect.rs` | 离线检查工具：`verify` / `stats` / `manifest` / `segments` / `sst` | — |

**依赖方向是硬约束**：L2 只能引用 L0/L1，且 `lsm` 与 `vlog` **互不依赖**（GC 的编排
责任在 `db` 层）。这条由 `tests/api_contract.rs::module_dependency_direction_matches_design`
扫描 `crate::<模块>` 引用强制，违例报 `file:line`。

## 目录

```
ebony/
├── ebony/                  # 引擎本体（库 + capi + inspect bin + 全部测试）
│   ├── src/{types,io,lsm,vlog}/  # 分层模块
│   ├── src/{db,options,cost,metrics,loglimit,backup,namespace,watch}/ 
│   ├── src/capi/           # C ABI（L4 边界层）
│   ├── tests/              # 68 个集成测试文件（按主题命名）
│   └── benches/            # criterion 基准
├── capi/                   # ebony.h + 跨语言一致性场景 + C 冒烟
├── bindings/               # go / python / java
├── bench-compare/          # W1~W5 KPI harness（长稳 / profile / IO 对账）
├── docs/
│   ├── design/detailed/    # 12 篇详细设计 + DD 注册表
│   ├── plans/              # 实施计划（唯一进度事实源）
│   ├── bench/              # KPI 报告与实测数据
│   ├── ops/                # 锁序、依赖审计、监控看板
│   ├── user/               # 用户文档
│   ├── dev/                # 开发文档（模块地图、读写路径、锁模型、门禁）
│   └── marketing/          # 推广一页纸
└── scripts/                # 门禁与检查脚本
```

## 特性开关

| feature | 默认 | 说明 |
|---|---|---|
| `zstd` | 开 | 块压缩（flush 层不压，深层用 zstd） |
| `metrics` | 开 | 指标采集；关闭时为零成本空实现 |
| `fault-inject` | 关 | `FaultyFs` 故障注入，仅测试/CI |
| `io-uring` | 关 | Linux io_uring 后端，其他平台编译即降级 |
