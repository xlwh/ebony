# 纯 Go 引擎 vs cgo 绑定

回答"封装开销会不会让我们输给同语言原生引擎"。

```bash
# 前置：构建动态库
./scripts/build-capi.sh

# 跑（各自默认配置）
cd bench/go-native-vs-cgo
DYLD_LIBRARY_PATH=$(git rev-parse --show-toplevel 2>/dev/null || echo ../../)/target/release \
  go run . -n 50000 -vsize 4096
```

参数：`-n` 键数、`-vsize` value 字节数、`-reps` 重复次数（取中位数）、
`-only` 只跑某个引擎（`ebony` / `pebble` / `bbolt`）。

**公平性约定**（改动前请先读）：
- 写入全部用各引擎的批量接口、相同批大小 256；
- 读取全部用单点 `Get`（Pebble/bbolt 没有 multi-get）⇒ 我们的数字**含 cgo 开销**；
- 全部 `sync=false`；
- **Pebble 必须关闭 Snappy 压缩**（它默认开，我们不开）—— 否则是"裸存 vs 压过"；
- 磁盘在 `Close()` **之后**测量。

结果与结论见 `docs/bench/2026-12-09-go-native-vs-cgo.md`。
