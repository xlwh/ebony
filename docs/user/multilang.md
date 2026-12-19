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
│  DB { core: RwLock<Core>, write_mu }  —— 读并发 + 单写者     │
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

- `ebony_db_t` **可跨线程使用**：内部 `RwLock<Core>` + 独立写锁 `write_mu`，
  多读并发、写者串行；flush 的 SST 落盘与 compaction 重写都在 `core` 写锁**之外**
  执行，读者只等"提交 bookkeeping"的短临界区（DD-125）。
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

### 3.5 打开参数、只读、快照与可观测（M0 新增）

C 侧用**不透明 Options 句柄 + 数值字段枚举**（DD-081），加字段不破 ABI：

```c
ebony_options_t *o = ebony_options_new();
ebony_options_set_u64(o, EBONY_OPT_SYNC_WRITES, 0, &err);
ebony_options_set_u64(o, EBONY_OPT_WRITE_BUFFER_BYTES, 256u<<20, &err);
ebony_options_set_f64(o, EBONY_OPT_VLOG_GC_THRESHOLD, 0.3, &err);

ebony_db_t *db = ebony_db_open_with_options_at(o, (const uint8_t*)dir, strlen(dir), &err);
ebony_options_free(o);          /* open 时已拷贝，之后可立刻释放 */

/* 统计 / 校验 / 手动 GC：JSON，字段只增不改，用 ebony_bytes_free 归还 */
uint8_t *json; size_t n;
ebony_stats(db, &json, &n, &err);   ebony_bytes_free(json, n);
ebony_verify(db, &json, &n, &err);  ebony_bytes_free(json, n);
ebony_vlog_gc(db, &json, &n, &err); ebony_bytes_free(json, n);
```

Go 侧同义：

```go
db, err := ebony.OpenWithOptions("/tmp/mydb", ebony.Options{
    SyncWrites:       false,
    BlockCacheBytes:  ptr(0),           // 关闭块缓存
    OpenTimeout:      2 * time.Second,  // 0（默认）= 抢不到锁立刻报 CodeLocked
})
stats, err := db.Stats()    // map[string]any
ok, err := db.Verify()      // ok["ok"] == true
snap, err := db.NewSnapshot()
v, found, err := snap.Get([]byte("k"))
cur, err := snap.NewCursor(nil, nil)
snap.Close()                // 必须先于 db.Close()
```

**只读打开**（`EBONY_OPT_READ_ONLY=1` / `ebony.Options{ReadOnly: true}`）：

- 持 `LOCK` 共享锁，多个读者可共存，与写者互斥；
- WAL **只在内存里重放** ⇒ 能读到"已 ack 但尚未 flush"的数据，但目录字节不变；
- 写与维护操作（put / delete / write_batch / flush / compact / gc / recount_vlog）
  一律返回 `EBONY_ERR_READ_ONLY`。

**抢锁默认立即失败**：`lock_timeout` 默认 `0`，拿不到锁马上返回 `EBONY_ERR_LOCKED`
（与 bbolt 的 `Timeout=0` 表示永久等待**相反**）。需要等就显式设置超时。

### 3.6 范围删除与逐条 TTL（M1 新增）

**范围删除是物理删除**（DD-096）。它重写所有相交 SST 并一次性提交 manifest，
不是"插一批墓碑"——v1 的 SST entry 没有 seqno，墓碑无法断言"比区间内所有版本都新"：

```c
uint8_t *json; size_t n;
ebony_drop_range(db, (const uint8_t*)"user:1", 6, (const uint8_t*)"user:2", 6, &json, &n, &err);
ebony_bytes_free(json, n);   /* {"schema":1,"files_removed":..,"files_rewritten":..,..} */
ebony_drop_prefix(db, (const uint8_t*)"cache:", 6, &json, &n, &err);
```

- 单次重写字节超过 `EBONY_OPT_DROP_RANGE_MAX_BYTES`（默认 8GB，`0` = 不限）
  返回 `EBONY_ERR_STALLED`，**数据不会被部分删除**，调用方应分批；
- 区间写反（`lo >= hi`）是空操作；空前缀 `drop_prefix("")` = 清空整库；
- 崩溃后最多"部分层已删"，重跑同一调用即收敛（幂等）。

Go 同义：`db.DropRange(lo, hi)` / `db.DropPrefix(prefix)`，返回 `DropReport`。

### 3.7 手动压缩、vLog 计量重算、Prometheus 文本（S4 新增）

三个出口此前只有 Rust API，C/Go 无法调用，现已补齐（纯新增符号，ABI 兼容）：

```c
uint8_t *json; size_t n;

/* 只搬不删：把区间涉及的文件逐层下压一级，返回参与压缩的输入文件数 */
ebony_compact_range(db, (const uint8_t*)"a", 1, (const uint8_t*)"z", 1, &json, &n, &err);
ebony_bytes_free(json, n);   /* {"schema":1,"input_files":7} */

/* 逐段重算 vLog 存活字节：健康库 deviation_bytes 为 0 */
ebony_recount_vlog(db, &json, &n, &err);
ebony_bytes_free(json, n);
/* {"schema":1,"deviation_bytes":0,
     "segments":[{"seg_id":1,"recorded_live":..,"exact_live":..}, ...]} */

/* Prometheus 文本曝光格式（**不是 JSON**），直接写 textfile collector */
ebony_metrics_prometheus(db, &json, &n, &err);
ebony_bytes_free(json, n);
```

- `ebony_compact_range` 与 `ebony_drop_range` 的区别是**不删数据**：前者只为把区间
  压到深层、顺手丢掉过期版本与墓碑；不受 stall 水位影响，但仍受限速；只读库返回
  `EBONY_ERR_READ_ONLY`；区间写反返回成功且 `input_files = 0`。
- `ebony_recount_vlog` 的活跃段不出现在结果里（它不是 GC 候选）；崩溃恢复后计量
  被标记不可信时，本调用会以权威值修正记录值。
- `ebony_metrics_prometheus` 与 Rust 侧 `db.metrics().render_prometheus()` 逐字相同，
  `ebony_stats` 的 `"metrics"` 段就是解析它生成的，两处不会漂移。

Go 同义：

```go
n, err := db.CompactRange([]byte("a"), []byte("z")) // 参与压缩的输入文件数
segs, err := db.VlogRecounts()                      // []VlogRecount{SegID, RecordedLive, ExactLive}
text, err := db.MetricsPrometheus()                 // 指标文本
```

**逐条 TTL**（DD-095）：`now >= 写入时刻 + ttl` 之后，`get` / `multi_get` / `scan` /
游标一律视为不存在，并在 compaction 中物理回收：

```c
/* ttl_ms = 0 表示"立刻过期"，不是"永不过期" */
ebony_put_ttl(db, (const uint8_t*)"sess:1", 6, val, vlen, 30u*60*1000, &err);
/* 整批同一个 TTL；批内 delete 不受影响 */
ebony_write_batch_ttl(db, ops, n, 30u*60*1000, &err);
```

```go
db.PutTTL([]byte("sess:1"), val, 30*time.Minute)
db.WriteBatchTTL(ops, 30*time.Minute)
```

- 过期是**读时判定**（用引擎时钟），重启不清除、也不需要 sleep；
- 写新库时 manifest `version = 2`；老引擎打开会得到
  `EBONY_ERR_FORMAT_UNSUPPORTED`（码 13），而不是伪装成"数据损坏"；
- 老库（version=1）新引擎照读，并在**可写打开时**把版本升到 2（只读打开不改盘）。

### 3.7 备份与恢复（M2 新增）

两种形态，同一份数据两种出口（DD-106）：

| 接口 | 产物 | 用途 |
|---|---|---|
| `ebony_backup` | `dst/ebony-<seqno>/` 目录，可直接 `ebony_db_open` | 同机/同 FS 快照、冷备 |
| `ebony_backup_stream` | 单文件 `EBONY-BACKUP v1` 容器 | 跨机传输、对象存储、管道 |
| `ebony_restore` | 从目录式备份恢复 | 目标目录必须不存在或为空 |
| `ebony_restore_stream` | 从流式容器恢复 | 同上 |

```c
/* 目录式：SST 走硬链接（源库删除不影响备份），vLog 段物理拷贝 */
ebony_backup(db, (const uint8_t*)"/backup", 7, &err);

/* 流式：回调按块被调用，返回非 0 即中止 */
static int32_t write_cb(void *ctx, const uint8_t *buf, size_t len);   /* 见 ebony.h */
ebony_backup_stream(db, write_cb, ctx, &err);

/* 恢复：先全量校验 crc32c，全部通过后才让目标目录出现 */
ebony_restore((const uint8_t*)"/backup/ebony-42", 15,
              (const uint8_t*)"/data/restored", 14, &err);
ebony_restore_stream(read_cb, ctx, (const uint8_t*)"/data/restored", 14, &err);
```

```go
db.Backup("/backup")                       // 产物 /backup/ebony-<seqno>/
db.BackupTo(w)                             // w io.Writer，流式
ebony.Restore("/backup/ebony-42", "/data/restored")
ebony.RestoreFrom(r, "/data/restored")     // r io.Reader，流式
```

语义要点：

- **备份点 = 备份开始那一刻**：内部先 `flush`，因此备份里没有"只存在于 WAL"的数据；
  备份全程持写锁，备份期间的写被阻塞而不是静默丢弃（阻塞时长如实上报在
  `BackupReport.blocked_writes_us`）。
- **备份是自描述的**：目录里有 `BACKUP-MANIFEST`（文件清单 + 每项 `size`/`crc32c`）；
  流式容器头是 `EBAK` + `version=1`，尾部再带一份清单 + crc。恢复侧不依赖引擎状态。
- **恢复是"要么全成、要么不可见"**：边解包边校验 crc，写入 `<parent>/.<dst>.partial`，
  全部通过后才 `rename` 成 `dst`。中途失败/kill -9 只留 `.partial`，`open(dst)` 得到
  "库不存在"（`EBONY_ERR_IO`），不会打开一个半成品库；crc 不匹配返回
  `EBONY_ERR_CORRUPT`。
- **vLog 段永远物理拷贝**：段 id 会被 GC 归还复用并原地改写，硬链接过去的段会在源库
  GC 后变成另一份数据。SST 不可变，可安全硬链接。
- 只读库上备份可用；只读库上**恢复**（写入目标目录）是独立路径，不受只读标记影响。

### 3.8 反向遍历与游标 seek（M3 新增）

正向游标解决"从头往大扫"，业务里常见的另一类是"最新 N 条""从某个键往回翻页"，
逐页调 `get` 会退化成 N 次点查。反向游标直接复用扫描路径，**结果按键降序**。

```c
/* 区间仍是 [lo, hi)，reverse != 0 表示反向（结果降序）。 */
ebony_cursor_t *cur = ebony_cursor_new_v2(db, lo, lo_len, hi, hi_len, 1, &err);

/* seek：正向定位到第一个 >= key 的位置；反向定位到最后一个 < key 的位置。 */
ebony_cursor_seek(cur, (const uint8_t *)"user:2026-12-01", 16, &err);

ebony_kv_t *kvs = NULL;
size_t n = 0;
ebony_cursor_next_n(cur, 100, &kvs, &n, &err);   /* n 条，按 key 降序 */
ebony_kv_array_free(kvs, n);
ebony_cursor_free(cur);
```

```go
cur, err := db.NewCursorRev(lo, hi) // 反向游标；NewCursor 是正向
if err != nil {
    return err
}
defer cur.Close()

if err := cur.Seek([]byte("user:2026-12-01")); err != nil { // 最后一个 < key
    return err
}
for {
    batch, err := cur.NextBatch(100) // 批内也是降序
    if err != nil {
        return err
    }
    if len(batch) == 0 {
        break
    }
    // 消费 batch...
}
```

语义要点：

- **区间语义与正向完全一致**：`lo` 含、`hi` 不含；反向只是"从 `hi` 一侧开始往回"。
- **seek 不会逃出创建时的区间**：`seek(key)` 中 `key < lo` 会被夹到 `lo`，
  `key >= hi` 会让游标立刻扫完；`key_len == 0`（Go 传 `nil`）表示回到起点。
- **批间写入、flush、compaction 都不会让游标漂移**：游标持有创建时的扫描快照，
  compaction 也会推迟删除快照引用的 SST（见 DD-107/DD-108）。
- **代价**：SST 侧不新增 IO（块本来就要整块解压，倒序在内存里做）；memtable 侧
  每退一步都要重新找前驱（跳表没有 back pointer），单步 O(log n)，
  大区间反向扫描约为正向的 0.8~1.2 倍耗时——适合分页，不适合"整库倒着导出"。
- 快照游标（`ebony_snapshot_cursor_new`）目前只有正向；需要反向时用
  `ebony_cursor_new_v2`（它同样冻结快照）。

### 3.9 自增序列与命名空间（M4 新增）

**自增序列**是"读-改-写在写锁内完成"的计数器，落盘形态就是保留前缀下的一个
普通 key（8 字节大端 u64）——因此 WAL、flush、compaction、TTL、备份/恢复
**全部自动覆盖**，不需要新文件格式。

```c
uint64_t v = 0;
ebony_sequence_next(db, (const uint8_t *)"order", 5, 1, &v, &err); /* 首次 = 1 */
ebony_sequence_next(db, (const uint8_t *)"order", 5, 1, &v, &err); /* = 2 */
ebony_sequence_get(db, (const uint8_t *)"order", 5, &v, &err);     /* = 2，不存在返回 0 */
ebony_sequence_set(db, (const uint8_t *)"order", 5, 1000, &err);   /* 迁移/回滚用 */
```

```go
n, err := db.NextSequence("order", 1) // 首次 1，之后 2
cur, err := db.GetSequence("order")   // 不存在 = 0，不是错误
```

语义要点：

- 单写者下不会丢号；`sync_writes = 0` 时崩溃可能回退到最后一次 fsync 之前
  （与普通写同语义），不能当"绝不重复"的严格单调序列用。
- `step = 0` 只读不写；空名字返回 `EBONY_ERR_INVALID_OPTIONS`。
- 序列值可以 `set` 回去，所以它是"计数器"而不是"审计流水"。

**命名空间**是一层 key 前缀，用于"同名 key 不互相踩 + 能整体删掉"。
它**没有**独立 manifest/WAL、跨命名空间事务或配额隔离：

```go
ns, err := db.Namespace("users") // 不存在则创建元数据
err = ns.Put([]byte("k1"), []byte("v1"))
v, found, err := ns.Get([]byte("k1"))
rows, err := ns.ScanAll(100)              // key 已剥掉前缀
id, err := ns.NextSequence("id", 1)       // 等价于 db.NextSequence("users/id", 1)
report, err := ns.Drop()                  // 物理删除数据 + 元数据，不可回滚
```

```c
uint8_t *prefix = NULL; size_t plen = 0;
ebony_namespace_open(db, (const uint8_t *)"users", 5, &prefix, &plen, &err);
ebony_namespace_put(db, name, 5, key, key_len, val, val_len, &err); /* 写必须用这个 */
/* 读可以直接用前缀拼 key（读路径不校验保留字节） */
ebony_namespace_drop(db, name, 5, &json, &jlen, &err);
ebony_bytes_free(prefix, plen);
```

语义要点：

- 布局是 `[0x01][name_len][name][user_key]`，元数据 key 是
  `\x00ebony/ns/<name>`。首字节 `0x00`/`0x01` 是**保留字节**，公开写接口
  （`ebony_put` / `write_batch` / `put_ttl`）遇到它们返回
  `EBONY_ERR_INVALID_OPTIONS`；命名空间写走专门的内部写入口。读不校验，
  所以老库里已有的存量 key 仍可读。
- **只有一层**：`a/b` 是名字里带斜杠，不是嵌套命名空间。
- `drop` 是物理删除（DD-096）：不产生墓碑、不受快照回滚、不可撤销；
  仍然活着的游标可能继续看到已删数据（drop 的既有语义）。
- **诚实声明**：直接用 `ScanAll` / 全库区间扫描会看到内部 key（序列与命名
  空间元数据，首字节 `0x00`/`0x01`）。业务扫描请走命名空间视图或避开这两个
  首字节。

### 3.10 变更订阅（M5 新增）

订阅是**推**模型：引擎在写路径（非阻塞地）把变更投进队列，再由每条订阅自己的
投递线程转成回调。**写永远不会因为某个消费者慢而变慢**。

```c
static void on_change(void *ctx, const ebony_op_t *ops, size_t n, uint64_t seqno) {
    for (size_t i = 0; i < n; i++) {
        /* ops[i].is_delete != 0 表示删除；ops 只在回调期间有效 */
    }
}
/* buffer = 队列容量（批次数）；include_values != 0 时回调带 value */
ebony_subscription_t *s = ebony_subscribe(db, 1, 1024, on_change, my_ctx, &err);
uint64_t lost = ebony_subscription_dropped(s); /* 队列满丢掉的批次数 */
ebony_subscription_free(s);                    /* 返回后不会再有回调 */
```

```go
sub, err := db.Subscribe(1024, true) // buffer, includeValues
defer sub.Close()
for ev := range sub.Events() {       // Close 后 channel 关闭，循环自然结束
	_ = ev.Key                   // Key/Value 是 Go 的副本
	_ = ev.Kind                  // ChangePut / ChangeDelete
	_ = ev.Seqno                 // 同一批相同；本进程内递增，重启归零
}
```

语义要点（**必须如实理解**）：

- **只收订阅之后**的写，不追溯历史。需要历史请自己扫一遍再订阅。
- 覆盖 `put` / `delete` / `write_batch` / `put_ttl` / `write_batch_ttl`。
  **不产生事件**：`drop_range` / `drop_prefix` / compaction / TTL 过期 /
  vLog GC —— 它们没有"一条写对应一条变更"的语义。
- 序列自增与命名空间写入**会**产生事件，因为它们就是写。这类 key 带保留前缀
  （首字节 `0x00`/`0x01`），订阅方自行过滤，见 §3.9。
- 队列满时**丢最旧**并累加 `dropped`（计的是批次数，不是条目数）。丢弃是
  静默的，只体现在这个计数上 —— 用它做健康指标。
- 回调跑在引擎的投递线程上：可以慢，但慢的代价是丢事件，不是丢数据。
- **回调里调用写接口返回 `EBONY_ERR_STALLED`**（10，可重试）：在回调里写会
  让写路径等自己，形成死锁。要写就投回自己的队列，在别的线程写。
- `seqno` 是**本进程内的投递批次号**（从 1 开始、重启归零），不是落盘 seqno：
  不要拿它跨进程比较，也不要用它判断数据新旧。
- Go 绑定：`Close()` 之前必须先停消费者或让 channel 见底；`Close()` 之后再写库
  是安全的（订阅不影响写路径）。

### 3.11 纯内存模式（M6 新增）

打开时置 `EBONY_OPT_IN_MEMORY=1`，引擎把 IO 换成进程内后端：所有数据只存在于
内存，**不创建目录、不写任何文件、不抢 LOCK**。适合测试、缓存层、以及"本来就要
自己落盘到别处"的场景。

```c
ebony_options_t *o = ebony_options_new();
ebony_options_set_u64(o, EBONY_OPT_IN_MEMORY, 1, &err);
/* 内存库没有磁盘写，sync_writes 无意义；其余参数照常生效 */
ebony_options_set_u64(o, EBONY_OPT_SYNC_WRITES, 0, &err);
ebony_db_t *db = ebony_db_open_with_options_at(o, (const uint8_t *)dir, strlen(dir), &err);
ebony_options_free(o); /* 与磁盘库相同：open 时已拷贝 */
/* put / get / cursor / 序列 / 命名空间 / 订阅 用法完全一致 */
ebony_backup(db, (const uint8_t *)bkroot, strlen(bkroot), &err); /* 产物是真实文件 */
```

```go
db, err := ebony.OpenWithOptions(dir, ebony.Options{InMemory: true})
if err != nil {
	return err
}
defer db.Close()
// API 与磁盘库完全一致；要留档就备份，产物普通库能直接打开：
// err = db.Backup(bkRoot)
```

语义要点（**必须如实理解**）：

- `dir` 只是内部文件名前缀，**不会被创建**。同一进程里对同一 `dir` 打开两次，
  得到两个**互相独立的空库**（共享的是内存文件表，不是同一个数据库实例）。
- 进程退出即消失，没有恢复。要留档用 `ebony_backup` / `DB.Backup`：备份会先
  flush，再把内存文件按普通磁盘格式写到目标目录，产物用普通库直接可开。
- 只读 + 内存同时打开返回 `EBONY_ERR_INVALID_OPTIONS`（8）：没有"已存在的内存库"
  可供只读，静默返回空库只会掩盖调用错误。
- 内存后端**目录隐式存在**：引擎不登记目录，`list_dir` 未知目录返回空、
  `fsync_dir` 恒成功。这是刻意与真实文件系统不同的地方，目的是让引擎代码无需
  为内存模式写分支。文件级错误（重复 `create_new`、打开不存在的文件）照常上报。
- 内存库的容量只受进程内存限制：没有 IO 限速、没有后台 compaction 线程差异，
  memtable 阈值仍然生效（flush 只是把数据写进内存 SST）。
- 不支持 `map_readonly`：数据在 `Vec<u8>` 里，读路径走 `pread` 而不是 mmap。

### 3.12 TTL 读、key-only、快照反向与订阅前缀（DD-122~124）

这一组补的是"宿主语言拿不到、只能自己包装"的四个缺口。**新符号只增不改**，
v1 的 `ebony_get` / `ebony_cursor_new` / `ebony_subscribe` / 快照正向游标
（`ebony_snapshot_cursor_new`）全部保留。

**① 点查带过期时刻**（DD-122）：`ebony_get_with_expiry` / `GetWithExpiry`。
过期时刻返回绝对 unix 毫秒，`0` 表示无 TTL；已过期与不存在等价（`found = 0`），
不需要调用方自己比时间。

```c
uint8_t *val = NULL; size_t vlen = 0;
int32_t found = 0; uint64_t expires_at = 0;
ebony_get_with_expiry(db, (const uint8_t *)"sess:1", 6,
                      &val, &vlen, &found, &expires_at, &err);
if (found) {
    /* expires_at == 0 表示永不过期；否则是 unix 毫秒 */
    ebony_bytes_free(val, vlen);
}
```

**② key-only 扫描**（DD-123）：`ebony_cursor_new_v3(..., key_only=1)` /
`NewCursorKeyOnly` / `NewCursorRevKeyOnly`。引擎**不读 value 体**，省掉 vLog
随机读与值拷贝；TTL 判定仍然生效（内联 TTL 行直接解出过期时刻，vLog TTL 行
只多读 8 字节前缀）。

```c
ebony_cursor_t *cur = ebony_cursor_new_v3(
    db, (const uint8_t *)"idx:", 4, (const uint8_t *)"idx;", 4,
    /*reverse=*/0, /*key_only=*/1, &err);

for (;;) {
    uint8_t *buf; size_t len, n;
    /* key-only 游标**必须**用 v2 帧：v1 帧没有 expires_at 字段 */
    ebony_cursor_next_buf_v2(cur, 512, &buf, &len, &n, &err);
    if (n == 0) break;
    /* 解析 [u32 n_rows]([u32 klen][u32 vlen][u64 exp][key][value])×n
       key-only 行 vlen 恒为 0、无 value 字节 */
}
ebony_cursor_free(cur);
```

对 key-only 游标调 `ebony_cursor_next_buf`（v1 帧）会返回
`EBONY_ERR_INVALID_OPTIONS`（8）；调 `ebony_cursor_next_n` 则每行 value 为空。

**③ 快照游标反向 + key-only**（DD-123）：
`ebony_snapshot_cursor_new_v2(snap, ..., reverse, key_only, &err)` /
`Snapshot.NewCursorRev` / `Snapshot.NewCursorRevKeyOnly`。此前快照游标只有正向，
与 `Snapshot.PrefixScan` 支持 Reverse 的契约不一致；现在两个开关可自由组合。
区间仍是半开 `[lo, hi)`，`reverse` 只改遍历方向。

```c
ebony_snapshot_t *snap = ebony_snapshot_new(db, &err);
ebony_cursor_t *rev = ebony_snapshot_cursor_new_v2(
    snap, NULL, 0, NULL, 0, /*reverse=*/1, /*key_only=*/1, &err);
/* 取数同样用 ebony_cursor_next_buf_v2；销毁用 ebony_cursor_free */
```

**④ 订阅前缀下沉**（DD-124）：`ebony_subscribe_v2` / `SubscribePrefix`。
过滤在**引擎内**完成，未命中的批次根本不入队，因此 `dropped` 仍然表示
"与你相关的写丢了"；若在绑定层过滤，不相干的写会占队列槽位，计数就失去意义。

```c
ebony_subscription_t *s = ebony_subscribe_v2(
    db, (const uint8_t *)"order:", 6, /*include_values=*/0, /*buffer=*/1024,
    on_change, my_ctx, &err);
uint64_t lost = ebony_subscription_dropped(s); /* 批次数，不是条目数 */
```

Go 侧四个缺口都已是方法，不必再手工拼帧：

```go
// ① TTL 点查
val, expiresAt, found, err := db.GetWithExpiry([]byte("sess:1"))

// ② key-only 扫描（必须用 NextBatchV2 取数）
cur, err := db.NewCursorKeyOnly([]byte("idx:"), []byte("idx;"))
defer cur.Close()
for {
    rows, err := cur.NextBatchV2(512)
    if err != nil { return err }
    if len(rows) == 0 { break }
    for _, r := range rows {
        _ = r.Key             // key
        _ = r.ExpiresAt       // 绝对 unix 毫秒；0 = 无 TTL
        // r.Value 在 key-only 游标下恒为空
    }
}

// ③ 快照反向 key-only（带 value 的快照反向用 snap.NewCursorRev）
snap, err := db.NewSnapshot()
defer snap.Close()
rcur, err := snap.NewCursorRevKeyOnly(nil, nil)
defer rcur.Close()

// ④ 订阅前缀
sub, err := db.SubscribePrefix([]byte("order:"), 1024, false) // prefix, buffer, includeValues
defer sub.Close()
for ev := range sub.Events() { _ = ev }
lost := sub.Dropped() // 批次数
```

**语义要点**

- `expires_at` 是**绝对** unix 毫秒，与 `PutTTL` 的"相对时长"口径不同：写入用
  相对时长，读出用绝对时刻（`0` = 无 TTL）。
- 过期条目**不会出现在任何读结果里**（`get` / `multi_get` / 游标 / 快照），
  所以 `expires_at` 只对"还活着"的行有意义。
- key-only 省的是 vLog 读与值拷贝，**不省 TTL 判定**：带 TTL 的行仍然会被
  正确过滤，不会因为没读 value 就把过期数据扫出来。
- 快照的 `reverse` / `key_only` 可以一起用；`Snapshot.NewCursorRev` 是带 value
  的反向游标，`NewCursorRevKeyOnly` 才是 key-only。
- 前缀为空（C 侧 `prefix == NULL && prefix_len == 0`，Go 侧 `nil`）等价于不过滤，
  与 v1 行为一致；`prefix == NULL` 但 `prefix_len > 0` 返回
  `EBONY_ERR_INVALID_OPTIONS`。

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
| 12 | 目录被占用（另一个写者/读者持锁） | **是**（等对方关闭后重开） |
| 13 | 磁盘格式版本高于本引擎（需升级引擎） | 否（重试不会变好） |

绑定侧请按整数做 `switch`，**不要解析错误字符串**。
`ebony/tests/api_contract.rs::error_codes_are_stable_and_never_reused` 钉死了这张表。
13~15 已为格式 v2 预留（`FORMAT_UNSUPPORTED` / `SNAPSHOT_TOO_OLD` / `CLOSED`），本版本不会返回。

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

- **不支持跨进程共享**：本库是进程内嵌入式的。需要多进程请自行加 sidecar；
  同一目录**多进程访问会被 `LOCK` 挡住**（写者独占、读者共享，见 §3.5）。
- **`DB.cursor` / `ebony_cursor_new` 不提供快照隔离**：文件集合是每批时点重新取的，
  memtable 是活的。需要扫描期间视图稳定，请用 `DB.NewSnapshot()` +
  `Snapshot.NewCursor`（语义见 §3.4）。
- **快照不是时间点读**：`Snapshot` 只冻结"当前视图"（DD-103），不提供
  `snapshot_at(seqno)`。时间点读需要 SST entry 带逐条 seqno，属格式级能力。
- **`ebony_db_open` 的标量参数是冻结的 ABI**：更多参数请用
  `ebony_options_new` + `ebony_db_open_with_options_at`（DD-081、DD-093），
  不要再新增 `ebony_db_open_vN`。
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
