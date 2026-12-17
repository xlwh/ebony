#!/usr/bin/env bash
# 11 篇 §11「L1~L3 在 CI 上 100 次重复零失败（无 flaky）」的执行器。
#
# 用法：scripts/flaky-check.sh [次数] [种子起点]
#
# 判定：任何一次失败立即退出并打印该次的完整日志；全绿则打印每轮耗时。
# 为什么单独一个脚本：flaky 只能靠**重复**发现，单次 `cargo test` 通过不代表无 flaky。
# CI 上跑 100 次；本机可先跑 20 次做快速筛查。
set -uo pipefail

N="${1:-100}"
SEED0="${2:-1}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# L1~L3 相关的不变量套件（层结构 / 版本 / 读路径 / memtable 切换）。
SUITES=(
  "ebony:version_invariants"
  "ebony:l_invariants"
  "ebony:l1_invariant"
  "ebony:read_invariants"
  "ebony:memtable_db"
)

fail=0
start_all=$(date +%s)
for i in $(seq 1 "$N"); do
  for s in "${SUITES[@]}"; do
    pkg="${s%%:*}"
    bin="${s##*:}"
    log="$(mktemp)"
    # EBONY_TEST_SEED 传给用例（若用例支持），保证不同轮次跑不同数据
    # 必须显式带 `--features fault-inject`：多数不变量套件用 required-features 声明
    # 依赖它，不带时 cargo 直接报错退出（不是静默跳过，但同样让门禁首轮即失败）。
    if ! EBONY_TEST_SEED=$((SEED0 + i)) cargo test -q -p "$pkg" --features fault-inject --test "$bin" >"$log" 2>&1; then
      # `${log}` 的花括号不能省：紧跟全角括号时 bash 会把它并进变量名，`set -u` 下直接报 unbound。
      echo "❌ 第 $i 轮 $pkg/$bin 失败（日志 ${log}）"
      tail -40 "$log"
      fail=1
      break 2
    fi
    rm -f "$log"
  done
  if (( i % 10 == 0 )); then
    echo "… 已完成 $i/$N 轮（累计 $(( $(date +%s) - start_all ))s）"
  fi
done

if (( fail == 0 )); then
  echo "✅ $N 轮 × ${#SUITES[@]} 套件全部通过，零 flaky（累计 $(( $(date +%s) - start_all ))s）"
fi
exit "$fail"