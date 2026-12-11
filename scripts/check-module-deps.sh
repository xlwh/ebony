#!/usr/bin/env bash
# 模块依赖方向检查（12 篇 §1.1）。
#
# 背景：合并成单 crate 后，编译器**不再**替我们拦"反向依赖"——
# `lsm` 里的代码可以随手 `use crate::vlog::...` 而不报错。
# 这个脚本把那条约束补回来：只能引用**同层或更底层**的模块，且 `lsm` 与 `vlog`
# 必须互不依赖（GC 的编排责任在 `db` 层）。
#
# 逻辑实现在 `tests/api_contract.rs::module_dependency_direction_matches_design`，
# 这里只是薄封装 —— 保证 CI / pre-commit 里没有 Python 依赖也能跑。
#
# 退出码：0 = 方向正确；1 = 有反向依赖（会打印 file:line）。
set -uo pipefail
cd "$(dirname "$0")/.."
cargo test -p ebony --features fault-inject --test api_contract \
  module_dependency_direction_matches_design -- --nocapture
