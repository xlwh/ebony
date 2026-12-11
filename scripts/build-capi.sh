#!/usr/bin/env bash
# 构建 C ABI 产物（cdylib / staticlib）并打印各语言的接入方式。
#
# 用法：
#   ./scripts/build-capi.sh            # 构建 release
#   ./scripts/build-capi.sh debug      # 构建 debug
#
# 产物：
#   target/<profile>/libebony.so      (Linux)
#   target/<profile>/libebony.dylib   (macOS)
#   target/<profile>/ebony.dll        (Windows)
#   target/<profile>/libebony.a       (静态库，三平台)
#   capi/ebony.h                      (头文件，源文件，不需要生成)
set -euo pipefail

PROFILE="${1:-release}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$PROFILE" == "release" ]]; then
  cargo build --release -p ebony
else
  cargo build -p ebony
fi

OUT="target/$PROFILE"
case "$(uname -s)" in
  Darwin) SHARED="$OUT/libebony.dylib" ;;
  Linux)  SHARED="$OUT/libebony.so" ;;
  MINGW*|MSYS*|CYGWIN*) SHARED="$OUT/ebony.dll" ;;
  *) SHARED="$OUT/libebony.so" ;;
esac
STATIC="$OUT/libebony.a"

echo
echo "=== 产物 ==="
for f in "$SHARED" "$STATIC" "capi/ebony.h"; do
  if [[ -f "$f" ]]; then
    printf '  %-40s %s\n' "$f" "$(du -h "$f" | cut -f1)"
  else
    echo "  [缺失] $f" >&2
  fi
done

echo
echo "=== 导出符号数 ==="
if [[ -f "$SHARED" ]]; then
  case "$(uname -s)" in
    Darwin) nm -gU "$SHARED" 2>/dev/null | grep -c ' _ebony_' || true ;;
    *)      nm -D --defined-only "$SHARED" 2>/dev/null | grep -c ' ebony_' || true ;;
  esac
fi

echo
cat <<'USAGE'
=== 各语言接入 ===

C / C++:
  cc -I capi your.c -L target/release -lebony -o your
  export LD_LIBRARY_PATH=$PWD/target/release   # Linux
  export DYLD_LIBRARY_PATH=$PWD/target/release # macOS

Go（cgo，见 bindings/go）:
  cd bindings/go && go test ./...
  你自己的模块里 import 该包即可（cgo 指令已指向 target/release）

Java（Panama，Java 22+）:
  用 java.lang.foreign.SymbolLookup 直接加载上面的动态库；
  头文件 capi/ebony.h 描述了全部签名与内存所有权规则。

Python（ctypes）:
  lib = ctypes.CDLL("target/release/libebony.dylib")
  结构体定义照抄 capi/ebony.h。

内存规则（**必读**）：
  跨边界内存一律由 Rust 分配、由对应 ebony_*_free 释放。
  详见 capi/ebony.h 顶部注释与 docs/user/multilang.md。
USAGE
