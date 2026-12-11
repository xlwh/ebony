#!/usr/bin/env bash
# 跑所有语言绑定的一致性测试（同一份 capi/conformance/scenarios.json）。
#
# 用法：./scripts/test-bindings.sh
# 前置：./scripts/build-capi.sh 已产出 target/release/libebony.*
#
# 每个语言跑的是**同一组断言**，任何一边行为漂移都会失败。
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FAILED=0
step() { printf '\n=== %s ===\n' "$1"; }
fail() { echo "  [失败] $1"; FAILED=1; }

if [[ ! -f target/release/libebony.dylib && ! -f target/release/libebony.so ]]; then
  echo "先构建动态库：./scripts/build-capi.sh" >&2
  exit 2
fi

step "Rust（参考实现）"
cargo test -p ebony --test capi_conformance --features fault-inject --quiet 2>&1 | tail -3 \
  || fail "Rust 一致性测试"

step "C（ASAN/LSAN）"
if command -v clang >/dev/null 2>&1; then
  CC=clang
else
  CC=cc
fi
if $CC -fsanitize=address -g -I capi capi/capi_smoke.c -L target/release -lebony -o /tmp/ebony_capi_smoke 2>/dev/null; then
  D=$(mktemp -d)
  if [[ "$(uname -s)" == "Darwin" ]]; then
    DYLD_LIBRARY_PATH="$ROOT/target/release" /tmp/ebony_capi_smoke "$D" 2>&1 | tail -2
  else
    LD_LIBRARY_PATH="$ROOT/target/release" /tmp/ebony_capi_smoke "$D" 2>&1 | tail -2
  fi
  rc=${PIPESTATUS[0]}
  rm -rf "$D"
  [[ $rc -eq 0 ]] || fail "C 冒烟测试"
else
  fail "C 冒烟测试编译"
fi

step "Python"
if command -v python3 >/dev/null 2>&1; then
  python3 bindings/python/tests/test_conformance.py 2>&1 | tail -3 || fail "Python 一致性测试"
else
  echo "  跳过（无 python3）"
fi

step "Go"
if command -v go >/dev/null 2>&1; then
  ( cd bindings/go && go test -count=1 ./... 2>&1 | tail -3 ) || fail "Go 一致性测试"
else
  echo "  跳过（无 go）"
fi

step "Java（Panama；Java 21 需 --enable-preview）"
if command -v javac >/dev/null 2>&1; then
  JB=$(mktemp -d)
  JV=$(javac -version 2>&1 | sed 's/javac //')
  MAJOR=${JV%%.*}
  PREVIEW=""
  RELEASE=""
  # Panama 在 22 正式；21 及以下是预览特性，编译与运行都要开关。
  # 注意：javac 的 --enable-preview 必须配 --release（否则报
  # "--enable-preview 必须与 -source 或 --release 一起使用"）。
  if [[ "$MAJOR" -le 21 ]]; then
    PREVIEW="--enable-preview"
    RELEASE="--release $MAJOR"
  fi
  if javac $RELEASE $PREVIEW -nowarn -d "$JB" $(find bindings/java/src -name '*.java') 2>/dev/null; then
    java $PREVIEW --enable-native-access=ALL-UNNAMED -cp "$JB" io.ebony.ConformanceTest 2>&1 \
      | grep -vE '^WARNING' | tail -4 || fail "Java 一致性测试"
  else
    fail "Java 编译（需要 JDK 21+ 且支持 java.lang.foreign）"
  fi
  rm -rf "$JB"
else
  echo "  跳过（无 javac）"
fi

printf '\n'
if [[ $FAILED -ne 0 ]]; then
  echo "有语言绑定测试失败" >&2
  exit 1
fi
echo "全部语言绑定测试通过"
