#!/usr/bin/env bash
# 12 篇 §11 第 7 项：M0~M5 每个里程碑都有**可执行**验收（不是人工目测）。
#
# 用法：
#   ./scripts/verify-milestones.sh          # 跑全部（约 6~10 分钟）
#   ./scripts/verify-milestones.sh E2       # 只跑某个里程碑
#
# 退出码：0 = 全过；非 0 = 有里程碑失败。
#
# 注意：**显式带 `--features fault-inject`**。合并成单 crate 后，含 `FaultyFs` 的
# 集成测试通过 `required-features` 声明依赖该 feature。实测：不带它时
# `cargo test -p ebony` 只有 37 个测试二进制（带是 50 个），少的 13 个**零提示**消失。
# （`cargo test --all` 碰巧不丢，靠 bench-compare 的 feature 统一——偶然耦合，不能依赖。）
# `tests/api_contract.rs` 会断言本脚本确实带了这个 feature。
set -uo pipefail

cd "$(dirname "$0")/.."

FEAT=(--features fault-inject)
FAILED=0

run() {
  local name="$1"; shift
  printf '\n=== %s ===\n' "$name"
  if "$@"; then
    printf '[PASS] %s\n' "$name"
  else
    printf '[FAIL] %s\n' "$name"
    FAILED=1
  fi
}

# E0 = M0(编码) + M1(WAL)：格式与 IO 层（types + io）
e0() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test properties --test format_spec --test value_ref_rules --test wal_boundary \
    --test io_contract --test io_sync
}

# E1 = M0(memtable) + M1：读写闭环（memtable + SST + flush + LSM 主体）
e1() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test db_basic --test compaction --test crash_manifest --test crash_wal \
    --test manifest_recovery --test memtable_invariants --test sst_coverage \
    --test version_invariants --test bloom_scale
}

# E2 = M1(manifest) + M3：分层与恢复（差分模型 + 崩溃/故障矩阵 + verify 零误报）
e2() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test recovery --test crash_matrix --test fault_matrix --test l1_invariant \
    --test manifest_recovery --test crash_prefix --test cli --test verify_matrix
}

# E3 = M2：KV 分离与 GC
e3() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test invariants --test kv_separation --test vlog_accounting \
    --test vlog_invariants --test gc_crash_points
}

# E4 = M4：性能与调优（按层策略、tiered/fifo、缓存、限速、指标）
e4() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test per_level_policy --test level_kinds --test block_cache --test io_throttle \
    --test metrics_test --test metrics_audit --test cost_model --test options_cost
}

# E5 = M5：打磨与收口（工程契约 + 选项默认值 + 用户文档示例可跑 + 文档一致性）
e5() {
  cargo test -p ebony "${FEAT[@]}" --quiet \
    --test api_contract --test options_defaults --test api_surface \
    --test stall_observability --test doc_audit \
    && cargo clippy --all-targets --all-features --quiet -- -D warnings \
    && cargo fmt --all -- --check
}

TARGET="${1:-ALL}"
case "$TARGET" in
  E0) run "E0/M0-M1 格式与 IO" e0 ;;
  E1) run "E1/M0-M1 读写闭环" e1 ;;
  E2) run "E2/M1-M3 分层与恢复" e2 ;;
  E3) run "E3/M2 KV 分离与 GC" e3 ;;
  E4) run "E4/M4 性能与调优" e4 ;;
  E5) run "E5/M5 打磨与收口" e5 ;;
  ALL)
    run "E0/M0-M1 格式与 IO" e0
    run "E1/M0-M1 读写闭环" e1
    run "E2/M1-M3 分层与恢复" e2
    run "E3/M2 KV 分离与 GC" e3
    run "E4/M4 性能与调优" e4
    run "E5/M5 打磨与收口" e5
    ;;
  *)
    printf '未知里程碑：%s（可选 E0..E5 / ALL）\n' "$TARGET" >&2
    exit 2
    ;;
esac

if [ "$FAILED" -ne 0 ]; then
  printf '\n有里程碑验收未通过。\n' >&2
  exit 1
fi
printf '\n全部里程碑验收通过。\n'
