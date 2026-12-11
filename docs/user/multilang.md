# 多语言接入指南（C ABI + Go）

> 状态：M0（核心改造）、M1（C ABI）、M2（Go 绑定）已完成；Java / Python 尚未落地，
> 但它们需要的底层接口已经就绪，按本文档的"新增语言"一节接即可。

## 1. 总体架构

```
┌──────────────────────────────────────────────────────────┐
│  宿主语言                                                 │
│  Go(cgo) / Java(Panama) / Python(ctypes) / C#(P/Invoke)  │
└───────────────────────┬──────────────────────────────────┘
                        │  C ABI（capi/ebony.h）
┌───────────────────────▼──────────────────────────────────┐
│  src/capi/  —— 唯一允许 unsafe 的边界层                    │
│  · 每个入口 catch_unwind（panic 绝不跨边界）                │
│  · 不透明句柄 + repr(C) 结构                               │
│  · 内存一律 Rust 分配、Rust 释放                           │
└───────────────────────┬──────────────────────────────────┘
                        │
┌───────────────────────▼──────────────────────────────────┐
│  DB { core: RwLock<Core> }  —— 读并发 + 单写者             │
└──────────────────────────────────────────────────────────┘
```

**为什么是 C ABI**：Go、Java、Python、C#、Ruby 都能消费 C ABI。一层 C ABI +
各语言薄封装，比给每种语言写一套原生绑定省一个数量级的工作量。

**为什么不学 RocksDB**：`rocksdb/c.h` 是手工维护的，长期不完整、绑定滞后。
我们照 **SQLite** 的做法：**一份 C ABI + 一套跨语言一致性测试**
（`capi/conformance/scenarios.json`），每个绑定跑同一份场景、同一组断言。

## 2. 三条铁律

### 2.1 内存所有权

**跨边界的内存一律由 Rust 分配、由对应的 `ebony_*_free` 释放。**
绝不能用宿主语言的分配器去 free 本库返回的指针（分配器不同 = 未定义行为）。

| 拿到的东西 | 归还方式 |
|---|---|
| `ebony_get` / `ebony_multi_get` 返回的 value | `ebony_bytes_free` |
| `ebony_cursor_next_n` 返回的数组 | `ebony_kv_array_free` |
| `ebony_error_t.message` | `ebony_error_free` |
| `ebony_version()` 的返回值 | **不要释放**（静态字符串） |

Go 绑定已经把这些封装掉了：返回值都是 Go 自己持有的副本，调用方不需要手动 free。

### 2.2 panic 不跨边界

所有入口都 `catch_unwind`。出错时返回错误码 `11`（`EBONY_ERR_INTERNAL_PANIC`），
宿主进程不会崩。看到这个码请**记录日志并上报**，不要重试 —— 它表示引擎有 bug。

### 2.3 线程安全

- `ebony_db_t` **可跨线程使用**：内部 `RwLock`，多读并发、单写者串行。
- `ebony_cursor_t` **不是线程安全的**：一个游标只能串行使用。
- **`ebony_cursor_free` 必须先于 `ebony_db_free`**：游标只保存字节串，不持有
  数据库的生命周期。
- `ebony_db_free` 必须在该句柄的所有其他调用都返回之后再调。

## 3. 快速开始

### 3.1 C

```c
#include "ebony.h"

ebony_error_t err = {0, NULL};
const char *dir = "/tmp/mydb";

ebony_db_t *db = ebony_db_open((const uint8_t*)dir, strlen(dir),
                               /*sync_writes=*/0, /*write_buffer=*/0, &err);
if (!db) { fprintf(stderr, "%s\n", err.message); ebony_error_free(&err); return 1; }

/* 批量写（推荐） */
ebony_op_t ops[2] = {
  { .key=(const uint8_t*)"k1", .key_len=2, .value=(const uint8_t*)"v1", .value_len=2, .is_delete=0 },
  { .key=(const uint8_t*)"k2", .key_len=2, .value=(const uint8_t*)"v2", .value_len=2, .is_delete=0 },
};
ebony_write_batch(db, ops, 2, &err);

/* 批量读 */
ebony_slice_t ks[1] = { { .ptr=(const uint8_t*)"k1", .len=2 } };
ebony_kv_t out[1];
ebony_multi_get(db, ks, 1, out, &err);
if (out[0].value) {
    fwrite(out[0].value, 1, out[0].value_len, stdout);
    ebony_bytes_free(out[0].value, out[0].value_len);
}

/* 流式扫描 */
ebony_cursor_t *cur = ebony_cursor_new(db, NULL, 0, NULL, 0, &err);
for (;;) {
    ebony_kv_t *kvs; size_t n;
    ebony_cursor_next_n(cur, 256, &kvs, &n, &err);
    if (n == 0) break;
    /* ... 处理 kvs ... */
    ebony_kv_array_free(kvs, n);
}
ebony_cursor_free(cur);

ebony_db_free(db, &err);
```

编译：
```bash
./scripts/build-capi.sh
cc -I capi your.c -L target/release -lebony -o your
export DYLD_LIBRARY_PATH=$PWD/target/release   # macOS
export LD_LIBRARY_PATH=$PWD/target/release     # Linux
```

### 3.2 Go

```go
import "github.com/ebony/ebony/bindings/go"

db, err := ebony.Open("/tmp/mydb", ebony.Options{})
if err != nil { log.Fatal(err) }
defer db.Close()

// 批量写（推荐）
err = db.WriteBatch([]ebony.Op{
    {Key: []byte("k1"), Value: []byte("v1")},
    {Key: []byte("k2"), Value: []byte("v2")},
})

// 批量读
vals, err := db.MultiGet([][]byte{[]byte("k1"), []byte("k2")})

// 流式扫描（峰值内存与批大小成正比）
cur, err := db.NewCursor(nil, nil)
defer cur.Close()
for {
    kvs, err := cur.NextBatch(256)
    if err != nil { break }
    if len(kvs) == 0 { break }
    for _, kv := range kvs { /* ... */ }
}
```

### 3.3 Python（ctypes）

```python
import ebony

with ebony.DB.open("/tmp/mydb") as db:
    db.write_batch([
        ebony.Op(b"k1", b"v1"),
        ebony.Op(b"k2", b"v2"),
        ebony.Op(b"k3", delete=True),
    ])
    vals = db.multi_get([b"k1", b"k2", b"nope"])   # [b"v1", b"v2", None]
    with db.cursor(b"a", b"z") as cur:
        while (part := cur.next_batch(256)):
            for kv in part:
                ...
```

`ctypes.CDLL` 在**调用期间默认释放 GIL**，阻塞的 `get`/扫描不会卡住其他线程。
零构建步骤，任意 Python 3 可用。

### 3.4 Java（Panama FFM）

```java
try (Ebony eb = Ebony.load();
     Ebony.DB db = eb.open("/tmp/mydb")) {
    db.writeBatch(List.of(
        new Ebony.Op("k1".getBytes(), "v1".getBytes()),
        Ebony.Op.delete("k2".getBytes())));
    List<byte[]> vals = db.multiGet(List.of("k1".getBytes(), "nope".getBytes()));
    try (Ebony.Cursor c = db.cursor(null, null)) {
        List<Ebony.KV> part;
        while (!(part = c.nextBatch(256)).isEmpty()) { ... }
    }
}
```

**版本要求**：Panama 在 **Java 22 正式**；**Java 21 是预览特性**，编译与运行都要
`--release 21 --enable-preview`。Java 8 及更早不支持（需要 JNI 路径）。

```bash
javac --release 21 --enable-preview -d /tmp/jb $(find bindings/java/src -name '*.java')
java --enable-preview -cp /tmp/jb io.ebony.ConformanceTest
```

**Java 侧必须自己管 `Arena`**：本绑定每次调用用 `Arena.ofConfined()` 即用即关，
结果全部拷贝成 Java 数组，因此调用方不需要（也不能）手动释放 native 内存。

## 4. 性能边界（必须如实理解）

> 数据来自独立 Linux 机器（60 核，绑核，`go test -run TestOverheadReport`，
> 3 次取中位数）。**旧版本这里的 macOS 数字是在有缺陷的绑定下测的，已作废**——
> 当时 `WriteBatch` 的 `is_delete` 未初始化，批量写实际只落了一半键（DD-089）。

实测（Go cgo，4KB 值，20000 条）：

| 场景 | 逐条接口 | 批量接口 | 逐条/批量差距 |
|---|---|---|---|
| 写入 | 16.92 µs/条 | **12.26 µs/条** | 27.5% |
| 读取（4KB 命中） | 3.567 µs/条 | 3.587 µs/条 | −0.6%（拷贝主导） |
| 读取（**未命中**） | 1.578 µs/条 | **0.974 µs/条** | 38.3% |

**怎么读这三行**：

- **未命中那行最接近"封装层开销"**：引擎只做 bloom 拒绝、几乎不做事，逐条与批量
  的唯一差别就是"每条一次调用 + 一次出参分配"。这里差 **0.6 µs/条**，就是单条接口
  的固定成本（cgo 调用 + arena 取用 + 结果分配）。
- **写入那 27.5% 绝大部分不是 FFI**，而是**引擎侧的批量摊薄**：一批 256 条只做
  1 次 WAL 追加、1 次加锁，而不是 256 次。
- **4KB 命中读批量无收益（−0.6%）**：值拷贝成本主导，批量省下的那点调用开销
  被淹没在 4KB memcpy 里。

**结论**：

1. **写入必须批量**。逐条写比批量慢 27.5%，且批越大差距越明显（因为 fsync 和
   WAL 追加都被摊薄）。
2. **未命中查询密集的负载也应该批量**（`multi_get`），能省 38%。
3. **4KB 大 value 的命中读，批量不是重点**——真正的瓶颈是引擎的 4KB 访存，
   见 [`performance.md`](performance.md) §4.2。

> 这也是 C ABI **刻意不提供"逐条循环"便利函数**的原因——避免调用方顺手写
> `for k in keys { db.Get(k) }`，把批量优势吃掉。

## 5. 错误码（只增不改、永不复用）

| 码 | 含义 | 可重试 |
|---|---|---|
| 0 | 成功 | — |
| 1 | IO 失败（ENOSPC / EIO / 权限） | 否 |
| 2 | manifest 失败 | 否 |
| 3 | WAL 失败 | 否 |
| 4 | SST 失败 | 否 |
| 5 | vLog 失败 | 否 |
| 6 | compaction 失败 | 否 |
| 7 | 结构性不一致（数据损坏） | 否 |
| 8 | 参数非法 | 否 |
| 9 | 库已转只读（读仍可用） | 否 |
| 10 | 写入被水位拒绝 | **是** |
| 11 | 内部 panic（引擎 bug） | 否，请上报 |

绑定侧请按整数做 `switch`，**不要解析错误字符串**。
`ebony/tests/api_contract.rs::error_codes_are_stable_and_never_reused` 钉死了这张表。

## 6. 一致性测试（新增语言必做）

`capi/conformance/scenarios.json` 是**唯一事实源**，Rust 与 Go 各有一个执行器跑它：

| 语言 | 执行器 |
|---|---|
| Rust（参考实现） | `ebony/tests/capi_conformance.rs` |
| C | `capi/capi_smoke.c` |
| Go | `bindings/go/conformance_test.go` |
| Python | `bindings/python/tests/test_conformance.py` |
| Java | `bindings/java/src/test/java/io/ebony/ConformanceTest.java` |

一条命令跑全部：`./scripts/test-bindings.sh`（缺工具链的语言自动跳过）。

新增语言时，照这些执行器实现一遍"读同一份 JSON → 逐步骤执行 → 断言"，
跑通即认为该绑定行为与 Rust 一致。

另有 C 侧的冒烟程序（验证内存所有权），建议在 valgrind 或 ASAN 下跑：

```bash
# Linux（valgrind）
gcc -g -O1 -I capi capi/capi_smoke.c -L target/release -lebony -o /tmp/capi_smoke
LD_LIBRARY_PATH=$PWD/target/release valgrind --leak-check=full \
    --error-exitcode=1 /tmp/capi_smoke /tmp/ebony-smoke

# macOS（ASAN/LSAN）
clang -fsanitize=address -g -I capi capi/capi_smoke.c \
      -L target/release -lebony -o /tmp/capi_smoke
DYLD_LIBRARY_PATH=$PWD/target/release /tmp/capi_smoke /tmp/ebony-smoke
# 期望：C ABI 冒烟测试通过（无失败、无泄漏）
```

实测（Linux + valgrind 3.16.1）：`982 allocs, 982 frees`、退出时 0 字节在途、
`no leaks are possible`、`0 errors`。

## 7. 已知限制

- **不支持跨进程共享**：本库是进程内嵌入式的。需要多进程请自行加 sidecar。
- **游标不提供快照隔离**：与 Rust 侧 `scan_range` 相同口径（文件集合是每批时点的，
  memtable 是活的）。
- **`ebony_db_open` 参数是标量**：`Options` 有 24 个字段，做成 `repr(C)` 结构体是
  ABI 陷阱。需要更多参数时新增 `ebony_db_open_v2` 这类新符号，而不是改老符号。
- **cgo 在 `CGO_ENABLED=0` 环境不可用**：这是 cgo 的固有限制，不是本库的。

## 8. 与"同语言原生引擎"的对比（摘要）

完整数据与测量口径见 [`performance.md`](performance.md) §3.2 与
[`../bench/2026-12-09-remote-linux-vs-rocksdb.md`](../bench/2026-12-09-remote-linux-vs-rocksdb.md)。
基准代码：`bench/go-native-vs-cgo/`。

**先明确一件事**：Java / Python 的同类引擎（RocksDB-JNI、py-lmdb、python-rocksdb）
**本身也是 FFI**，那边是"FFI vs FFI"，比的是引擎。只有 Go 有真正的纯 Go 引擎，
所以下面用 Go 做对照。

同机实测（独立 Linux，5 万键、批 256、`sync=off`、单线程、重复 2 次取中位数）：

### 100 B value

> 下表为 **2026-12-09 读路径优化（DD-091/092）落地后**重测的数据。
> 优化前未命中读为 84.2 万（100B）/ 84.9 万（4KB），优化后提升 **+50%**。

| 引擎 | 写 ops/s | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| **Ebony（cgo）** | 628,554 | 678,806 | **1,265,485** | 6.9 MB |
| Pebble（纯 Go LSM） | 1,308,468 | 716,110 | 601,952 | 5.5 MB |
| bbolt（纯 Go B+tree） | 492,567 | 1,190,414 | 2,190,694 | 16.0 MB |

相对 ebony：Pebble 写 2.08×（ebony 慢）、命中读 1.05×（**持平**）、
**未命中读 0.48×（ebony 快 2.1×）**。

### 4 KB value（内联，默认）

| 引擎 | 写 ops/s | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| **Ebony（cgo）** | 79,255 | 292,697 | **1,266,527** | 260.8 MB |
| Pebble（纯 Go LSM） | 84,936 | 629,583 | 369,301 | 196.2 MB |
| bbolt（纯 Go B+tree） | 41,839 | 863,898 | 2,007,951 | 297.9 MB |

相对 ebony：Pebble 写 1.07×（**接近持平**）、命中读 2.15×（ebony 落后）、
**未命中读 0.29×（ebony 快 3.4×）**。

### 4 KB value（vLog 开启）

| 引擎 | 写 ops/s | 命中读 | 未命中读 | 磁盘 |
|---|---|---|---|---|
| **Ebony（cgo）** | 90,796 | 256,209 | **1,240,252** | 197.8 MB |
| Pebble（纯 Go LSM） | 95,052 | 628,928 | 313,094 | 196.2 MB |

相对 ebony：Pebble 写 1.05×（**接近持平**）、命中读 2.45×（ebony 落后）、
**未命中读 0.25×（ebony 快 4.0×）**、磁盘追平（0.99×）。

**如实结论**：

- **未命中读全面反超 Pebble（2.1~4.0×）**，优化后差距进一步拉大——这条路径
  只有 bloom 拒绝、cgo 开销占比最高，是"跨语言接入不吃亏"的最强证据。
- **4 KB 写与 Pebble 持平**（0.93~1.05×）；100B 写落后 Pebble 2×
  （Pebble 小 value 批量写极快，RocksDB 同场景也落后 Pebble，属 LSM 通用格局）。
- **命中读 100B 持平（0.95×）**；4 KB 落后 2.15~2.45×——根因是 4KB value 的
  访存（[`performance.md`](performance.md) §4.2），**不是 cgo 的锅**：Rust 直接调用
  同场景对 RocksDB 也落后，且该基准不 flush、值在 memtable，Pebble 返回指向
  memtable 的切片而 ebony 返回副本（语义差异）。
- **对 bbolt：写大胜（1.9~2.3×），读大败**——bbolt 是 mmap 零拷贝语义
  （返回内存映射指针 vs 我们返回副本），属语义差异不属实现优劣。

> **历史更正**：本文早期版本写过"写路径领先 Pebble 2.7×（100B）/ 7.3×（4KB）"和
> "零拷贝读接口已排期"。前者是**没对齐 memtable 造成的假象**（Pebble 默认 4 MB
> vs ebony 256 MB），对齐后是持平；后者已用数据**否决**——`to_vec` 只值 42 ns，
> 而 pread 值 959 ns 且已被 mmap 解决（DD-087）。两处都已更正。

## 9. 相关文档

- 计划：`docs/plans/2026-12-09-multilang-bindings-plan.md`
- 头文件：`capi/ebony.h`（含完整签名与内存规则）
- 锁序：`docs/ops/lock-order.md`
- 性能基线：`docs/bench/2026-12-09-rocksdb-comparison.md`
- 与纯 Go 引擎对比：`docs/bench/2026-12-09-go-native-vs-cgo.md`
- WAL 上限缺陷与零拷贝排期：`docs/plans/2026-12-09-wal-limit-and-zerocopy-plan.md`
