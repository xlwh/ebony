/*
 * Ebony C ABI —— 多语言接入的唯一底层接口。
 *
 * 支持：Go（cgo）、Java（Panama / JNI）、Python（ctypes / cffi）、C#（P/Invoke）、
 *      Ruby（FFI）、C/C++ 直接调用。
 *
 * ============================ 三条铁律 ============================
 *
 * 1. 内存所有权：**跨边界的内存一律由 Rust 分配、由对应的 ebony_*_free 释放**。
 *    绝不能用宿主语言的分配器去 free 本库返回的指针（分配器不同 = 未定义行为）。
 *    具体对应关系：
 *      - ebony_get / ebony_multi_get 返回的 value  -> ebony_bytes_free
 *      - ebony_stats / ebony_verify / ebony_vlog_gc 的 JSON -> ebony_bytes_free
 *      - ebony_compact_range / ebony_recount_vlog 的 JSON、
 *        ebony_metrics_prometheus 的文本          -> ebony_bytes_free
 *      - ebony_cursor_next_n 返回的数组            -> ebony_kv_array_free
 *      - ebony_error_t.message                     -> ebony_error_free
 *      - ebony_options_t / ebony_snapshot_t        -> ebony_options_free /
 *                                                     ebony_snapshot_free
 *
 * 2. panic 不跨边界：所有函数都捕获了 Rust panic，出错时返回错误码
 *    EBONY_ERR_INTERNAL_PANIC，宿主进程不会崩溃。
 *
 * 3. 线程安全：ebony_db_t 可跨线程使用（内部读并发 + 单写者串行）。
 *    但 ebony_db_free 必须在该句柄的所有其他调用都返回之后再调用。
 *    ebony_cursor_t 不是线程安全的（单个游标只能串行使用），且必须
 *    先于 ebony_db_free 释放。
 *
 * ============================ 为什么是 batch-first ============================
 *
 * FFI 调用开销典型 50–200ns/次。点查命中 9.7µs 时占比 1–2% 无所谓，但负查询
 * 只有 0.7µs，逐条调用会占 15–30%。所以批量接口（ebony_write_batch /
 * ebony_multi_get / ebony_cursor_next_n）是**主路径**，单条接口只是便利。
 * 绑定层请勿把批量接口实现成循环。
 */

#ifndef EBONY_H
#define EBONY_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ------------------------------------------------------------------ */
/* 版本                                                                */
/* ------------------------------------------------------------------ */

/* ABI 版本。绑定层应在启动时校验，不匹配直接拒绝加载。 */
uint32_t ebony_abi_version(void);

/* 引擎语义版本（静态字符串，**不要释放**）。 */
const char *ebony_version(void);

/* ------------------------------------------------------------------ */
/* 错误                                                                */
/* ------------------------------------------------------------------ */

/* 错误码。**只增不改、永不复用**（绑定侧按整数做 switch）。 */
enum {
    EBONY_OK = 0,
    EBONY_ERR_IO = 1,
    EBONY_ERR_MANIFEST = 2,
    EBONY_ERR_WAL = 3,
    EBONY_ERR_SST = 4,
    EBONY_ERR_VLOG = 5,
    EBONY_ERR_COMPACTION = 6,
    EBONY_ERR_CORRUPT = 7,
    EBONY_ERR_INVALID_OPTIONS = 8,
    EBONY_ERR_READ_ONLY = 9,
    EBONY_ERR_STALLED = 10,          /* 可重试 */
    EBONY_ERR_INTERNAL_PANIC = 11,   /* 引擎内部 bug，请上报，不要重试 */
    EBONY_ERR_LOCKED = 12,           /* 目录被占用，可重试（等对方关闭后重开） */
    EBONY_ERR_FORMAT_UNSUPPORTED = 13, /* 磁盘格式版本高于本引擎，需升级引擎，不可重试 */
    EBONY_ERR_SNAPSHOT_TOO_OLD = 14,   /* 快照的 seqno 已被回收，**不要改写老值**，重开快照 */
    EBONY_ERR_CLOSED = 15,             /* 库已关闭；未完成的 ebony_wait_durable 会拿到它 */
    EBONY_ERR_SEQNO_TOO_OLD = 16,      /* ebony_watch_new 的 since_seqno 已被回收，从更近处重来 */
};

typedef struct {
    int32_t code;      /* 0 = 成功 */
    char *message;     /* NUL 结尾；失败时非空。用 ebony_error_free 归还。 */
} ebony_error_t;

/* 归还 error.message（可对全零结构体调用，幂等）。 */
void ebony_error_free(ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 基础类型                                                            */
/* ------------------------------------------------------------------ */

/* 一段字节（入参）。不拥有内存。 */
typedef struct {
    const uint8_t *ptr;
    size_t len;
} ebony_slice_t;

/* 一个键值对（出参）。内存由 Rust 分配。 */
typedef struct {
    uint8_t *key;
    size_t key_len;
    uint8_t *value;
    size_t value_len;
} ebony_kv_t;

/* 一次写操作。is_delete != 0 时忽略 value。 */
typedef struct {
    const uint8_t *key;
    size_t key_len;
    const uint8_t *value;
    size_t value_len;
    uint8_t is_delete;
} ebony_op_t;

/* 归还 ebony_get / ebony_multi_get 返回的 value。 */
void ebony_bytes_free(uint8_t *p, size_t len);

/* 归还 ebony_cursor_next_n 返回的数组（连同其中每个 key/value）。 */
void ebony_kv_array_free(ebony_kv_t *kvs, size_t n);

/* ------------------------------------------------------------------ */
/* 打开 / 关闭                                                          */
/* ------------------------------------------------------------------ */

typedef struct ebony_db ebony_db_t;
typedef struct ebony_cursor ebony_cursor_t;

/*
 * 打开数据库。
 *
 * 参数用标量而不是结构体：Options 有 24 个字段，做成 struct 后每加一个字段
 * 都要破一次 ABI。标量参数可以只增不改（新增参数走 ebony_db_open_v2）。
 *
 *   dir                 UTF-8 路径（不需要 NUL 结尾，长度由 dir_len 给出）
 *   sync_writes != 0    每次写都 fsync（掉电不丢已 ack 数据，但慢得多）
 *   write_buffer_bytes  memtable 大小；传 0 用默认值
 *
 * 失败返回 NULL，并把详情写进 err（可为 NULL）。
 */
ebony_db_t *ebony_db_open(const uint8_t *dir, size_t dir_len, int32_t sync_writes,
                          size_t write_buffer_bytes, ebony_error_t *err);

/*
 * 打开数据库（v2：多了 vLog 参数）。
 *
 * 为什么新增符号而不是改 ebony_db_open：改老符号会破坏已发布的 ABI。
 * 加参数一律走 _v2，老符号保留。
 *
 *   vlog_enabled != 0    启用 KV 分离（大 value 进 vLog 段）。**默认关闭**，
 *                        打开后大 value 的读走 mmap，点查明显更快。
 *   inline_max_bytes     内联阈值（超过则走 vLog）；传 0 用库默认值（512）。
 */
ebony_db_t *ebony_db_open_v2(const uint8_t *dir, size_t dir_len, int32_t sync_writes,
                             size_t write_buffer_bytes, int32_t vlog_enabled,
                             size_t inline_max_bytes, ebony_error_t *err);

/* 关闭并释放句柄。失败时仍会释放句柄，错误写进 err（可为 NULL）。 */
void ebony_db_free(ebony_db_t *db, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 打开参数（Options 句柄）                                             */
/* ------------------------------------------------------------------ */

/*
 * 为什么不把 Options 做成 repr(C) 结构体：它有 30 个字段，结构体布局会随
 * 字段增减而变化，等于每加一个参数就破一次 ABI。这里用**不透明句柄 + 数值
 * 字段枚举 + setter**：新增字段只追加枚举值，老绑定不受影响。
 *
 * 约定：
 *   - 未知字段、类型不匹配（例如对整数用 set_f64）都返回
 *     EBONY_ERR_INVALID_OPTIONS，而不是静默忽略。
 *   - 字符串参数（目录）**不进 setter**，只走 open_with_options_at。
 *   - 未设置的字段一律取库默认值。
 */
typedef struct ebony_options ebony_options_t;

/* set_u64 可设置的字段（值均为无符号整数；不在表里的字段请用 set_i32）。 */
enum {
    EBONY_OPT_SYNC_WRITES = 1,               /* 0/1，默认 1 */
    EBONY_OPT_WRITE_BUFFER_BYTES = 2,
    EBONY_OPT_BLOCK_BYTES = 3,
    EBONY_OPT_BLOOM_BITS_PER_KEY = 4,        /* 0~255 */
    EBONY_OPT_INLINE_MAX_BYTES = 5,
    EBONY_OPT_VLOG_ENABLED = 6,              /* 0/1，默认 0 */
    EBONY_OPT_VLOG_SEGMENT_BYTES = 7,
    EBONY_OPT_TARGET_FILE_BYTES = 8,
    EBONY_OPT_BASE_LEVEL_BYTES = 9,
    EBONY_OPT_LEVEL_MULTIPLIER = 10,
    EBONY_OPT_MAX_LEVEL = 11,
    EBONY_OPT_L0_SOFT_FILES = 12,
    EBONY_OPT_L0_SLOW_FILES = 13,
    EBONY_OPT_L0_STOP_FILES = 14,
    EBONY_OPT_TABLE_CACHE_OPEN_FILES = 15,
    EBONY_OPT_IO_RATE_LIMIT_BYTES_PER_SEC = 16, /* 0 = 不限速 */
    EBONY_OPT_BLOCK_CACHE_BYTES = 17,           /* 0 = 关闭块缓存 */
    EBONY_OPT_VLOG_VERIFY_ENTRIES = 18,         /* 0 = 每次读都验 CRC（默认） */
    EBONY_OPT_RESIDENT_MAX_LEVEL = 19,
    EBONY_OPT_VLOG_GC_MIN_BYTES = 20,
    EBONY_OPT_WAL_FILE_BYTES = 21,              /* 0 = 按 write_buffer 自动推导 */
    EBONY_OPT_MAX_BATCH_BYTES = 22,
    EBONY_OPT_CREATE_IF_MISSING = 23,           /* 0/1，默认 1 */
    EBONY_OPT_ERROR_IF_EXISTS = 24,             /* 0/1，默认 0 */
    EBONY_OPT_COMPACTION_ENABLED = 25,          /* 0/1，默认 1 */
    EBONY_OPT_READ_ONLY = 26,                   /* 0/1，默认 0；只读持共享锁 */
    EBONY_OPT_LOCK_TIMEOUT_MS = 27,             /* 抢 LOCK 的等待毫秒数 */
    EBONY_OPT_ARENA_LIMIT_BYTES = 28,           /* 0 = 不限制（故障演练用） */
    EBONY_OPT_DROP_RANGE_MAX_BYTES = 29,        /* drop_range 单次重写上限，默认 8GB；0 = 不限 */
    EBONY_OPT_IN_MEMORY = 30,                   /* 0/1，默认 0；纯内存，不落盘、不抢 LOCK */
    EBONY_OPT_VLOG_COMPRESSION = 31,            /* 0 = 不压（默认），1 = zstd 逐条压缩 */
    EBONY_OPT_VLOG_COMPRESSION_LEVEL = 32,      /* zstd 级别 -7~19，默认 1；负数走 fast 档 */
    EBONY_OPT_VLOG_COMPRESSION_MIN_LEN = 33,    /* 小于该字节数的值不压，默认 1024；上限 64KB */
    EBONY_OPT_VLOG_DEDUP = 34,                  /* 0 = 不去重（默认），1 = 整值去重（内容感知编码，可跨段） */
    EBONY_OPT_VLOG_DEDUP_MIN_LEN = 35,          /* 小于该字节数的值不参与去重，默认 1024；范围 [64, 64KB] */
    EBONY_OPT_VLOG_CDC = 36,                    /* 0 = 不切块（默认），1 = CDC 分块去重 */
    EBONY_OPT_VLOG_CDC_MIN_LEN = 37,            /* 小于该字节数的值不做 CDC 切块，默认 1024；范围 [64, 1MB] */
    EBONY_OPT_VLOG_CDC_CHUNK = 38,              /* CDC 目标平均块长，默认 2048；范围 [256, 64KB] */
    EBONY_OPT_VLOG_COLD_COMPRESSION = 39,       /* 0 = 关（默认），1 = GC 搬迁冷段时 zstd（热写不压） */
    EBONY_OPT_VLOG_CDC_COLD_ONLY = 40,          /* 0 = 关（默认），1 = 仅 GC 搬迁冷段做 CDC（热写不切块） */
    EBONY_OPT_VLOG_CDC_COMPRESS = 41,           /* 0 = 关（默认），1 = CDC 块同时 zstd 压缩 */
    EBONY_OPT_VLOG_DELTA = 42,                  /* 0 = 关（默认），1 = 同 key 前缀增量编码（delta） */
    EBONY_OPT_VLOG_DELTA_MIN_LEN = 43,          /* 小于该字节数的值不做 delta，默认 256；范围 [64, 64KB] */
    EBONY_OPT_WRITE_MEMTABLES = 44              /* 并发写分片数（P2）：2 的幂且 ≤16，默认 1（关闭快路径） */
};

/* 浮点字段（只接受 set_f64）。 */
enum {
    EBONY_OPT_VLOG_GC_THRESHOLD = 100 /* 单段垃圾率阈值，默认 0.20 */
};

/*
 * 建一个 Options 句柄（默认值）。失败返回 NULL。
 * 用完必须 ebony_options_free；句柄在 open 时被**拷贝**，open 之后仍可复用。
 */
ebony_options_t *ebony_options_new(void);

/* 归还 Options 句柄。 */
void ebony_options_free(ebony_options_t *o);

/* 设置 u64 字段。成功返回 EBONY_OK。 */
int32_t ebony_options_set_u64(ebony_options_t *o, int32_t field, uint64_t v,
                              ebony_error_t *err);

/* 设置 i32 字段（禁止负数；唯一例外是 EBONY_OPT_VLOG_COMPRESSION_LEVEL）。 */
int32_t ebony_options_set_i32(ebony_options_t *o, int32_t field, int32_t v,
                              ebony_error_t *err);

/* 设置 f64 字段（目前只有 EBONY_OPT_VLOG_GC_THRESHOLD）。 */
int32_t ebony_options_set_f64(ebony_options_t *o, int32_t field, double v,
                              ebony_error_t *err);

/* 设置第 level 层的 zstd 级别（0 = 不压缩，1~22 = zstd）。 */
int32_t ebony_options_set_level_compression(ebony_options_t *o, size_t level,
                                            int32_t zstd_level,
                                            ebony_error_t *err);

/*
 * 用 Options 打开库。目录必须通过 _at 变体传入（本符号里 dir 为空，
 * 保留它是为了 ABI 清单一致）。
 */
ebony_db_t *ebony_db_open_with_options(const ebony_options_t *o,
                                       ebony_error_t *err);

/*
 * **推荐的打开入口**：Options + 显式目录。
 *
 * 只读打开（EBONY_OPT_READ_ONLY=1）的语义：
 *   - 持 LOCK 共享锁，可与其它读者共存，与写者互斥；
 *   - 会**在内存里重放 WAL**，因此能读到"已 ack 但尚未 flush"的数据；
 *   - 绝不写盘、绝不截断、绝不回收 ⇒ 目录字节不变；
 *   - 写与维护操作（put/delete/flush/compact/gc/recount）一律返回
 *     EBONY_ERR_READ_ONLY。
 *
 * 抢锁失败返回 NULL 且 err->code = EBONY_ERR_LOCKED（可重试）。
 * 注意 EBONY_OPT_LOCK_TIMEOUT_MS 默认 **0 = 立即失败**（与 bbolt 的
 * Timeout=0 表示永久等待相反）；要等待请显式设置，或传 UINT64_MAX 表示永久。
 *
 * 纯内存打开（EBONY_OPT_IN_MEMORY=1）的语义：
 *   - 所有文件都在进程内存里：**不创建目录、不写盘、不抢 LOCK**；
 *   - dir 只当作内部文件名前缀，不会被创建、也不会被读取；
 *   - 进程退出即消失，**没有任何持久化承诺**；要留档请用 ebony_backup_to_dir；
 *   - 同一进程内重复打开同一 dir 得到的是**两个独立空库**（后端不共享）。
 */
ebony_db_t *ebony_db_open_with_options_at(const ebony_options_t *o,
                                          const uint8_t *dir, size_t dir_len,
                                          ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 写                                                                  */
/* ------------------------------------------------------------------ */

int32_t ebony_put(ebony_db_t *db, const uint8_t *key, size_t key_len,
                  const uint8_t *value, size_t value_len, ebony_error_t *err);

int32_t ebony_delete(ebony_db_t *db, const uint8_t *key, size_t key_len,
                     ebony_error_t *err);

/* **批量写入（推荐）**：一次 FFI 调用完成 n 条写。 */
int32_t ebony_write_batch(ebony_db_t *db, const ebony_op_t *ops, size_t n,
                          ebony_error_t *err);

/*
 * 逐条 TTL（DD-095）。`now >= 写入时刻 + ttl_ms` 之后，该键在 get / multi_get /
 * scan / 游标上一律视为不存在；过期项会在 compaction 中被物理回收。
 *
 * ttl_ms = 0 表示"立刻过期"（写入成功但立刻不可见），**不是**"永不过期"；
 * 永不过期请用 ebony_put。
 *
 * 写新库时 manifest version = 2（DD-102）；老引擎打开会得到
 * EBONY_ERR_FORMAT_UNSUPPORTED，而不是伪装成数据损坏。
 */
int32_t ebony_put_ttl(ebony_db_t *db, const uint8_t *key, size_t key_len,
                      const uint8_t *value, size_t value_len, uint64_t ttl_ms,
                      ebony_error_t *err);

/* **批量写入 + 整批同一个 TTL**（毫秒）。delete 操作不受 TTL 影响。 */
int32_t ebony_write_batch_ttl(ebony_db_t *db, const ebony_op_t *ops, size_t n,
                              uint64_t ttl_ms, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 组提交（DD-132）                                                    */
/* ------------------------------------------------------------------ */

/*
 * **异步批量写**：返回 0 表示本批已可见、已写入 OS 页缓存，但**尚未 fsync**。
 *
 * *out_seqno 拿到本批的提交序号（可为 NULL）。之后用 ebony_wait_durable 等它
 * 真正落盘 —— 或者等任意一次同步写 / ebony_flush / 关闭把同组的批次一起刷掉
 * （组提交：一个 fsync 覆盖多个写者）。
 *
 * 崩溃语义：可能丢失"尚未被任何一次 WAL fsync 覆盖"的批次，但不会出现
 * 半批可见（WAL 记录是原子的）。需要落盘保证时用 ebony_write_batch。
 */
int32_t ebony_write_async(ebony_db_t *db, const ebony_op_t *ops, size_t n,
                          uint64_t *out_seqno, ebony_error_t *err);

/*
 * 等到 seqno 持久化。返回 0 时看 *out_done：
 *   *out_done == 1 -> 已落盘（durable_seqno >= seqno）
 *   *out_done == 0 -> 超时，数据可能仍在页缓存里（不是错误，可下次再等）
 *
 * timeout_ms < 0 表示一直等。seqno 超过已分配范围返回 EBONY_ERR_INVALID_OPTIONS；
 * 库已关闭返回 EBONY_ERR_CLOSED(15)。
 */
int32_t ebony_wait_durable(ebony_db_t *db, uint64_t seqno, int64_t timeout_ms,
                           uint8_t *out_done, ebony_error_t *err);

/* 当前已持久化的最大 seqno（seqno <= 它 的写掉电后可恢复）。 */
uint64_t ebony_durable_seqno(const ebony_db_t *db);

/* ------------------------------------------------------------------ */
/* 读                                                                  */
/* ------------------------------------------------------------------ */

/*
 * 单条读取。成功时返回 EBONY_OK：
 *   *out_found == 0  -> *out_val 为 NULL、*out_len 为 0
 *   *out_found == 1  -> *out_val 由 Rust 分配，用 ebony_bytes_free 归还
 */
int32_t ebony_get(ebony_db_t *db, const uint8_t *key, size_t key_len,
                  uint8_t **out_val, size_t *out_len, int32_t *out_found,
                  ebony_error_t *err);

/*
 * 单条读取 + 过期时刻。契约同 ebony_get，另外：
 *
 *   *out_expires_at  绝对 unix 毫秒（写入侧 ebony_put_ttl 的 ttl_ms 是相对时长，
 *                    这里是换算后的绝对时刻）；0 表示该 key **没有 TTL**（永不过期）。
 *
 * 未命中（*out_found == 0）或已过期（引擎判定为不存在）时，*out_expires_at
 * 恒为 0，*out_val 为 NULL。
 *
 * 为什么新增符号：ebony_get 的签名不能改（ABI 只增不改）。
 */
int32_t ebony_get_with_expiry(ebony_db_t *db, const uint8_t *key, size_t key_len,
                              uint8_t **out_val, size_t *out_len,
                              int32_t *out_found, uint64_t *out_expires_at,
                              ebony_error_t *err);

/*
 * **批量读取（推荐）**：out 由调用方分配 n 个 ebony_kv_t，本函数只填 value
 * 与 value_len（未命中时 value 为 NULL）。key 字段留空（调用方本来就知道键）。
 * 每个非空 value 都要用 ebony_bytes_free 归还。
 */
int32_t ebony_multi_get(ebony_db_t *db, const ebony_slice_t *keys, size_t n,
                        ebony_kv_t *out, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 游标（流式扫描）                                                     */
/* ------------------------------------------------------------------ */

/*
 * 创建游标。区间是半开的 [lo, hi)；lo/hi 传 NULL 或长度 0 表示该端不设界。
 *
 * 游标**不持有数据库的生命周期**，所以必须保证 ebony_cursor_free 先于
 * ebony_db_free。游标只保存三个字节串，每批重新定位，因此**不占大内存**：
 * 峰值内存与批大小成正比，与区间大小无关。
 */
ebony_cursor_t *ebony_cursor_new(const ebony_db_t *db, const uint8_t *lo,
                                 size_t lo_len, const uint8_t *hi, size_t hi_len,
                                 ebony_error_t *err);

/*
 * 取下一批（最多 n 条）。*out_n == 0 表示已扫完。
 * *out_kvs 由 Rust 分配，用 ebony_kv_array_free 归还。
 *
 * 反向游标（ebony_cursor_new_v2 的 reverse != 0）返回的批次按键**降序**；
 * 每批内部仍是升序排列不变，调用方按批消费即可。
 */
int32_t ebony_cursor_next_n(ebony_cursor_t *cur, size_t n, ebony_kv_t **out_kvs,
                            size_t *out_n, ebony_error_t *err);

/*
 * 取下一批（最多 n 条），把整批**序列化成一段连续字节**返回。
 *
 * 这是扫描/遍历的推荐接口：每批只做一次跨语言拷贝（ebony_cursor_next_n 是
 * 每行两次）。*out_len == 0 表示已扫完。
 *
 * *out_buf 指向**游标内部**的复用缓冲：归游标所有，调用方不要 free，且只在下
 * 一次对本游标调用 ebony_cursor_next_buf / ebony_cursor_seek 之前有效
 * （需要长期持有请自行拷贝）。
 *
 * 布局（全部小端）：
 *     [u32 n_rows][u32 klen][u32 vlen][key…][value…] × n_rows
 */
int32_t ebony_cursor_next_buf(ebony_cursor_t *cur, size_t n, uint8_t **out_buf,
                              size_t *out_len, size_t *out_n,
                              ebony_error_t *err);

/*
 * 取下一批（最多 n 条），v2 帧格式（**带过期时刻**）。缓冲所有权与生命周期
 * 同 ebony_cursor_next_buf（借用游标内部缓冲，不要 free）。
 *
 * 布局（全部小端）：
 *     [u32 n_rows]
 *     ([u32 klen][u32 vlen][u64 expires_at][key…][value…]) × n_rows
 *
 *   expires_at  绝对 unix 毫秒；0 表示该行没有 TTL。
 *   key-only 游标（ebony_cursor_new_v3 / ebony_snapshot_cursor_new_v2 传
 *   key_only != 0）约定 vlen = 0、无 value 字节，此时 expires_at 仍然有效
 *   （内联 TTL 行直接解出，vLog TTL 行只多读一次 8 字节前缀）。
 *
 * 为什么新增符号：帧格式不兼容（v1 没有 expires_at 字段），而帧是
 * ebony_cursor_next_buf 的输出契约，不能原地改。
 */
int32_t ebony_cursor_next_buf_v2(ebony_cursor_t *cur, size_t n, uint8_t **out_buf,
                                 size_t *out_len, size_t *out_n,
                                 ebony_error_t *err);

/*
 * 创建游标（v2：支持反向）。语义同 ebony_cursor_new，另外：
 *
 *   reverse == 0  正向：结果键升序，区间 [lo, hi)，ebony_cursor_seek 定位到
 *                 第一个 >= key 的位置；
 *   reverse != 0  反向：结果键降序，区间 [lo, hi)，ebony_cursor_seek 定位到
 *                 最后一个 < key 的位置。
 *
 * 为什么新增符号：老符号 ebony_cursor_new 的签名不能改（ABI 只增不改）。
 */
ebony_cursor_t *ebony_cursor_new_v2(const ebony_db_t *db, const uint8_t *lo,
                                    size_t lo_len, const uint8_t *hi,
                                    size_t hi_len, int32_t reverse,
                                    ebony_error_t *err);

/*
 * 创建游标（v3：支持反向 + key-only）。语义同 ebony_cursor_new_v2，另外：
 *
 *   key_only != 0  **不读 value 体**，只产出键（值列长度恒为 0）。用于
 *                  "只扫键"的热路径（索引遍历、计数、取上下界），可省掉
 *                  vLog 读与值拷贝。TTL 行的过期判定仍然生效：内联 TTL 直接
 *                  解出过期时刻，vLog TTL 只多读 8 字节前缀。
 *
 * key-only 游标**必须**用 ebony_cursor_next_buf_v2 取数据（v2 帧带
 * expires_at）；调用 ebony_cursor_next_buf 会返回 EBONY_ERR_INVALID_OPTIONS。
 * ebony_cursor_next_n 对 key-only 游标返回空 value。
 *
 * 为什么新增符号：ebony_cursor_new_v2 的参数表不能改（ABI 只增不改）。
 */
ebony_cursor_t *ebony_cursor_new_v3(const ebony_db_t *db, const uint8_t *lo,
                                    size_t lo_len, const uint8_t *hi,
                                    size_t hi_len, int32_t reverse,
                                    int32_t key_only, ebony_error_t *err);

/*
 * 重新定位游标（M3）。key_len == 0 表示回到起点（清空续扫位置）。
 * 正向：下一次 ebony_cursor_next_n 从第一个 >= key 且仍在 [lo, hi) 内的键开始；
 * 反向：从最后一个 < key 且仍在 [lo, hi) 内的键开始。
 * 位置不会逃出创建游标时的区间：key < lo 会被 lo 夹住，key >= hi 会让游标立即扫完。
 */
int32_t ebony_cursor_seek(ebony_cursor_t *cur, const uint8_t *key, size_t key_len,
                          ebony_error_t *err);

/* 游标是否已扫完（不消耗数据）。 */
int32_t ebony_cursor_is_done(const ebony_cursor_t *cur);

void ebony_cursor_free(ebony_cursor_t *cur);

/* ------------------------------------------------------------------ */
/* 维护                                                                */
/* ------------------------------------------------------------------ */

/* flush 当前 memtable 到 L0。只读库返回 EBONY_ERR_READ_ONLY。 */
int32_t ebony_flush(ebony_db_t *db, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 统计 / 校验 / vLog GC（JSON 输出）                                   */
/* ------------------------------------------------------------------ */

/*
 * 下面三个函数都把结果写成 **JSON**（字段只增不改，顶层含 "schema": 1），
 * 由 Rust 分配、调用方用 ebony_bytes_free(*out_json, *out_len) 归还。
 *
 * ebony_stats：库级状态快照（每层文件/字节、SST/内存、vLog、缓存命中率、
 *              以及 Prometheus 口径的全部计数器）。
 * ebony_verify：只读一致性校验；顶层 "ok" 为 true 表示全部通过。
 * ebony_vlog_gc：手动跑一次 vLog GC，返回本轮搬移/释放的字节数。
 */
int32_t ebony_stats(ebony_db_t *db, uint8_t **out_json, size_t *out_len,
                    ebony_error_t *err);

int32_t ebony_verify(ebony_db_t *db, uint8_t **out_json, size_t *out_len,
                     ebony_error_t *err);

int32_t ebony_vlog_gc(ebony_db_t *db, uint8_t **out_json, size_t *out_len,
                      ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 范围删除（DD-096：真的删数据，不是墓碑）                              */
/* ------------------------------------------------------------------ */

/*
 * ebony_drop_range：物理删除 [lo, hi) 区间内**所有键的全部版本**（连同墓碑）。
 * ebony_drop_prefix：删除某前缀下的所有键（空前缀 = 清空整库）。
 *
 * 两者都返回统计 JSON：
 *   {"schema":1,"files_removed":N,"files_rewritten":N,
 *    "bytes_rewritten":N,"memtable_entries_dropped":N}
 * 由 Rust 分配，用 ebony_bytes_free 归还。
 *
 * 代价：单次调用会重写整个相交 SST（不是只删区间内的字节）。涉及字节数超过
 * EBONY_OPT_DROP_RANGE_MAX_BYTES 时返回 EBONY_ERR_STALLED（可重试 / 分批）。
 * 只读库返回 EBONY_ERR_READ_ONLY；崩溃语义是"部分层已删"，重跑即可收敛。
 *
 * 区间写反（lo >= hi）返回成功且四项全 0。
 */
int32_t ebony_drop_range(ebony_db_t *db, const uint8_t *lo, size_t lo_len,
                         const uint8_t *hi, size_t hi_len, uint8_t **out_json,
                         size_t *out_len, ebony_error_t *err);

int32_t ebony_drop_prefix(ebony_db_t *db, const uint8_t *prefix, size_t prefix_len,
                          uint8_t **out_json, size_t *out_len, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 手动压缩 / vLog 计量重算 / Prometheus 文本（S4 补齐）                 */
/* ------------------------------------------------------------------ */

/*
 * ebony_compact_range：强制压缩 [lo, hi) 区间涉及的文件，逐层下压一级。
 *   **只搬数据不删数据**（要真删用 ebony_drop_range）；不改变可见性，
 *   不受 stall 水位影响但仍受限速。返回 JSON：
 *     {"schema":1,"input_files":N}
 *   N = 参与压缩的输入文件数；区间写反（lo >= hi）返回成功且 N = 0。
 *   只读库返回 EBONY_ERR_READ_ONLY。输出用 ebony_bytes_free 归还。
 *
 * ebony_recount_vlog：逐段扫描 vLog，用当前 SST 里的引用判定存活字节，
 *   与增量计量比对。崩溃恢复后计量被标记不可信时会以权威值修正。返回 JSON：
 *     {"schema":1,"deviation_bytes":N,
 *      "segments":[{"seg_id":1,"recorded_live":N,"exact_live":N}, ...]}
 *   健康库的 deviation_bytes 应长期为 0（非 0 会累加到
 *   ebony_vlog_live_error_bytes 指标上）。活跃段不在结果里（GC 候选口径）。
 *
 * ebony_metrics_prometheus：返回全部计数器的 Prometheus 文本曝光格式
 *   （**不是 JSON**，content-type 相当于 text/plain; version=0.0.4）。
 *   与 Rust 侧 db.metrics().render_prometheus() 逐字相同；ebony_stats 里的
 *   "metrics" 段就是解析这份输出生成的，两处不会漂移。
 *   输出同样由 Rust 分配，用 ebony_bytes_free 归还。
 */
int32_t ebony_compact_range(ebony_db_t *db, const uint8_t *lo, size_t lo_len,
                            const uint8_t *hi, size_t hi_len, uint8_t **out_json,
                            size_t *out_len, ebony_error_t *err);

int32_t ebony_recount_vlog(ebony_db_t *db, uint8_t **out_json, size_t *out_len,
                           ebony_error_t *err);

int32_t ebony_metrics_prometheus(ebony_db_t *db, uint8_t **out_text,
                                 size_t *out_len, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 自增序列（M4，DD-109）                                              */
/* ------------------------------------------------------------------ */

/*
 * 序列 = 保留前缀 \x00ebony/seq/<name> 下的普通 key（值 8 字节大端 u64），
 * 因此 WAL / flush / compaction / 备份 / 恢复全部自动覆盖，不需要第五种文件
 * 格式。首次使用从 1 开始（不存在 ⇒ 0，加 step）。
 *
 * 单写者下 read-modify-write 在写锁内完成，不会丢号；sync_writes = 0 时崩溃
 * 可能回退到最后一次已 fsync 的批之前（与普通写同语义）。
 *
 * 空名字返回 EBONY_ERR_INVALID_OPTIONS；step = 0 只读不写。
 * 用户 key 不能以 0x00/0x01 开头：写入时返回 EBONY_ERR_INVALID_OPTIONS
 * （读不受影响，老库里的存量 key 仍可读）。
 */
int32_t ebony_sequence_next(ebony_db_t *db, const uint8_t *name, size_t name_len,
                            uint64_t step, uint64_t *out_value,
                            ebony_error_t *err);

int32_t ebony_sequence_set(ebony_db_t *db, const uint8_t *name, size_t name_len,
                           uint64_t value, ebony_error_t *err);

int32_t ebony_sequence_get(ebony_db_t *db, const uint8_t *name, size_t name_len,
                           uint64_t *out_value, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 命名空间（M4，DD-109）                                              */
/* ------------------------------------------------------------------ */

/*
 * 命名空间 = 一层 key 前缀，没有独立 manifest/WAL，也没有跨命名空间事务。
 * 布局（绑定侧可以依赖，但**不要自己写**）：
 *
 *   数据 key：  [0x01][name_len][name][user_key]
 *   元数据 key：\x00ebony/ns/<name>        （存在 = 命名空间已创建）
 *
 * 首字节 0x00/0x01 是保留字节，公开写接口（ebony_put 等）会拒绝 ⇒ 写入必须
 * 走 ebony_namespace_put / ebony_namespace_delete。**读不校验**，所以点查与
 * 游标可以直接用 ebony_namespace_open 返回的前缀拼 key。
 *
 * 名字为空或超过 255 字节返回 EBONY_ERR_INVALID_OPTIONS。
 */

/*
 * 打开（不存在则创建）命名空间；out_prefix 返回数据前缀
 * `[0x01][name_len][name]`（用 ebony_bytes_free 归还）。
 *
 * 扫描时 hi 取"前缀末字节 +1"（末字节为 0xFF 时向前借位截断）——名字是
 * UTF-8 时末字节不会是 0xFF，按 +1 处理即可。
 */
int32_t ebony_namespace_open(ebony_db_t *db, const uint8_t *name, size_t name_len,
                             uint8_t **out_prefix, size_t *out_len,
                             ebony_error_t *err);

int32_t ebony_namespace_put(ebony_db_t *db, const uint8_t *name, size_t name_len,
                            const uint8_t *key, size_t key_len,
                            const uint8_t *value, size_t value_len,
                            ebony_error_t *err);

int32_t ebony_namespace_delete(ebony_db_t *db, const uint8_t *name, size_t name_len,
                               const uint8_t *key, size_t key_len,
                               ebony_error_t *err);

/* 物理删除整个命名空间（数据 + 元数据）；返回统计 JSON，字段同 ebony_drop_prefix。 */
int32_t ebony_namespace_drop(ebony_db_t *db, const uint8_t *name, size_t name_len,
                             uint8_t **out_json, size_t *out_len,
                             ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 变更订阅（M5，DD-110）                                              */
/* ------------------------------------------------------------------ */

typedef struct ebony_subscription ebony_subscription_t;

/*
 * 变更回调。运行在**引擎的投递线程**上（每个订阅一条），因此：
 *   - ops 只在回调期间有效（返回即失效），想留请自己拷贝；
 *   - 回调里调用写接口（ebony_put / ebony_delete / ebony_write_batch /
 *     ebony_put_ttl / ebony_write_batch_ttl）返回 EBONY_ERR_STALLED；
 *   - 回调慢只会让队列堆积（满了丢最旧），不会拖慢写。
 *
 * seqno 的含义随来源而定：ebony_subscribe 系列是本进程内的投递批次号（从 1
 * 开始，重启归零）；ebony_watch_poll 是**落盘 seqno**（可用来续传/重启后从该点
 * 继续 watch）。
 */
typedef void (*ebony_change_cb)(void *ctx, const ebony_op_t *ops, size_t n,
                                uint64_t seqno);

/*
 * 订阅变更：**只收订阅之后**发生的写（不追溯历史）。
 *
 *   include_values != 0  回调里的 value 非空（delete 恒为空）
 *   buffer               队列容量（批次数），0 按 1 处理；满了丢最旧
 *
 * 覆盖范围：put / delete / write_batch / put_ttl（以及序列自增、命名空间写入）。
 * **不覆盖** drop_range / drop_prefix / compaction / TTL 过期 —— 这些没有
 * "一条写对应一条变更"的语义。
 *
 * 失败返回 NULL，详情写进 err。
 */
ebony_subscription_t *ebony_subscribe(ebony_db_t *db, int32_t include_values, size_t buffer,
                                      ebony_change_cb cb, void *ctx, ebony_error_t *err);

/*
 * 订阅变更（v2：多一个键前缀过滤）。语义同 ebony_subscribe，另外：
 *
 *   prefix / prefix_len  只投递以 prefix 开头的键；prefix_len == 0（或
 *                        prefix == NULL 且 len == 0）= 不过滤（等同 v1）。
 *                        prefix == NULL 且 prefix_len > 0 返回
 *                        EBONY_ERR_INVALID_OPTIONS。
 *
 * 为什么过滤必须下沉到引擎：dropped 是"因队列满被丢弃的批次数"。若在绑定层
 * 过滤，未命中的条目已经占过队列槽位，dropped 会把不相干的写也算进去，语义
 * 与 v1 不再可比。引擎内过滤时未命中的批**根本不入队**，dropped 仍是
 * "与你相关的写丢了".
 */
ebony_subscription_t *ebony_subscribe_v2(ebony_db_t *db, const uint8_t *prefix,
                                         size_t prefix_len, int32_t include_values,
                                         size_t buffer, ebony_change_cb cb, void *ctx,
                                         ebony_error_t *err);

/* 因队列满被丢弃的批次数（不是条目数）。 */
uint64_t ebony_subscription_dropped(ebony_subscription_t *sub);

/*
 * 归还订阅：停止投递线程并注销，**返回后不会再有任何回调**。
 * 可以在回调内部调用（此时不 join 自己）。
 */
void ebony_subscription_free(ebony_subscription_t *sub);

/* ------------------------------------------------------------------ */
/* 备份 / 恢复（M2，DD-106）                                           */
/* ------------------------------------------------------------------ */

/*
 * 备份 = "先 flush，再把 manifest 当前引用的全部文件打包"。备份点之后没有
 * 只存在于 WAL 的数据；恢复出来的库是干净状态，**不重放 WAL**。
 *
 * 目录式（ebony_backup）：产物 dst/ebony-<seqno>/，可直接 ebony_db_open。
 * 流式（ebony_backup_stream）：EBONY-BACKUP v1 自描述容器，适合跨机传输；
 *   容器里的每个文件都带 crc32c，恢复侧全部校验通过才落盘。
 *
 * 只读库返回 EBONY_ERR_READ_ONLY。备份全程持写锁（写者被阻塞的时长见
 * Rust 侧 BackupReport::blocked_writes_us）。
 */

/* 备份输出回调：把 len 字节全部写出。返回 0 = 成功；非 0 = 失败（中止备份）。 */
typedef int32_t (*ebony_write_cb)(void *ctx, const uint8_t *buf, size_t len);

/* 恢复输入回调：读至多 len 字节到 buf。返回 >0 = 字节数；0 = EOF；<0 = 出错。 */
typedef int64_t (*ebony_read_cb)(void *ctx, uint8_t *buf, size_t len);

/* 目录式备份到 dst。 */
int32_t ebony_backup(ebony_db_t *db, const uint8_t *dst, size_t dst_len,
                     ebony_error_t *err);

/* 流式备份：容器通过 cb 写出。 */
int32_t ebony_backup_stream(ebony_db_t *db, ebony_write_cb cb, void *ctx,
                            ebony_error_t *err);

/* 从目录式备份 src 恢复到 dst（dst 必须不存在或为空目录）。 */
int32_t ebony_restore(const uint8_t *src, size_t src_len, const uint8_t *dst,
                      size_t dst_len, ebony_error_t *err);

/* 从流式备份恢复到 dst（容器由 cb 逐段提供）。 */
int32_t ebony_restore_stream(ebony_read_cb cb, void *ctx, const uint8_t *dst,
                             size_t dst_len, ebony_error_t *err);

/* ------------------------------------------------------------------ */
/* 快照（当前视图 + 时间点读，DD-130）                                   */
/* ------------------------------------------------------------------ */

/*
 * 快照冻结创建时刻的读视图：已存在的 Version、memtable 身份，以及 seqno 上界。
 *
 *   - `ebony_snapshot_new`：当前视图（`read_seq` = 创建时的最新 seqno）；
 *   - `ebony_snapshot_new_at`：时间点读（读 `seqno` 当时的值，含之后被覆盖的旧版本）。
 *     早于回收下界（compaction / vLog GC 已把那段历史丢掉）返回
 *     `EBONY_ERR_SNAPSHOT_TOO_OLD`(14)；**宁可报错，也不返回更新的值**。
 *
 * 存活期间快照会钉住读水位，compaction 不会回收它需要的版本（未归还的快照越多，
 * 磁盘上同时存在的历史版本越多，见 stats JSON 的 snapshot_count / retained_versions）。
 *
 * 生命周期：快照与快照游标**各自独立持有引擎内部状态，可以晚于 ebony_db_free 归还**；
 * 只是晚归还期间水位一直钉着。与 watch 游标（Cursor）一样，**各自 free 即可**，
 * 没有先后顺序要求。
 */
typedef struct ebony_snapshot ebony_snapshot_t;

ebony_snapshot_t *ebony_snapshot_new(const ebony_db_t *db, ebony_error_t *err);

/*
 * 在指定 seqno 上创建时间点快照。
 *   - seqno >= 当前最新：等价于 ebony_snapshot_new（取当前视图）；
 *   - 早于回收下界：返回 NULL 且 err->code = EBONY_ERR_SNAPSHOT_TOO_OLD(14)。
 * 用 ebony_snapshot_seqno 取回实际的 read_seq。
 */
ebony_snapshot_t *ebony_snapshot_new_at(const ebony_db_t *db, uint64_t seqno,
                                        ebony_error_t *err);

/* 快照的可见性上界（创建时的 read_seq）。0 表示句柄为 NULL。 */
uint64_t ebony_snapshot_seqno(const ebony_snapshot_t *snap);

/* 快照点查：命中时 *out_value 非空（用 ebony_bytes_free 归还），否则为 NULL。 */
int32_t ebony_snapshot_get(const ebony_snapshot_t *snap, const uint8_t *key,
                           size_t key_len, uint8_t **out_value, size_t *out_len,
                           ebony_error_t *err);

/* 快照批量点查（契约同 ebony_multi_get；每个非空 value 都要 ebony_bytes_free）。 */
int32_t ebony_snapshot_multi_get(const ebony_snapshot_t *snap,
                                 const ebony_slice_t *keys, size_t n,
                                 ebony_kv_t *out, ebony_error_t *err);

/* 在快照上建游标（区间 [lo, hi)；销毁用 ebony_cursor_free）。 */
ebony_cursor_t *ebony_snapshot_cursor_new(const ebony_snapshot_t *snap,
                                          const uint8_t *lo, size_t lo_len,
                                          const uint8_t *hi, size_t hi_len,
                                          ebony_error_t *err);

/*
 * 在快照上建游标（v2：支持反向 + key-only）。语义同 ebony_cursor_new_v3，
 * 只是数据源换成快照冻结的版本（销毁同样用 ebony_cursor_free）。
 *
 *   snapshot 游标此前只有正向，与 Snapshot.PrefixScan 支持 Reverse 的契约
 *   不一致（DD 记录见 docs/design）。这里补齐反向，key_only 与反向可组合。
 */
ebony_cursor_t *ebony_snapshot_cursor_new_v2(const ebony_snapshot_t *snap,
                                             const uint8_t *lo, size_t lo_len,
                                             const uint8_t *hi, size_t hi_len,
                                             int32_t reverse, int32_t key_only,
                                             ebony_error_t *err);

/* 归还快照句柄（可晚于 ebony_db_free；见上文生命周期）。 */
void ebony_snapshot_free(ebony_snapshot_t *snap);

/* ------------------------------------------------------------------ */
/* 变更游标 watch（带历史补齐，DD-131）                                  */
/* ------------------------------------------------------------------ */

/*
 * 与 ebony_subscribe 的区别：**能补齐订阅之前的历史**。
 *
 *   since_seqno = u64::MAX：只看新写（等价订阅，不钉历史水位）；
 *   其它值：先一次性补齐 (since_seqno, 当前] 的净变更，再切到实时流。
 *
 * 补齐批次的每个 op 只给 key + 增删（value 恒为 NULL）——历史 value 可能已被
 * 覆盖或回收，语义上只承诺"这个 key 在窗口内变过"。实时批次的 value 按
 * include_values 提供（ebony_watch_new 固定 include_values = 1）。
 *
 * 补齐窗口早于回收下界时返回 NULL 且 err->code = EBONY_ERR_SEQNO_TOO_OLD(16)：
 * 调用方应从更近的 seqno 重来（比如重新记录 ebony_snapshot_seqno）。
 *
 * 生命周期：watch 句柄独立持引擎状态，**可以晚于 ebony_db_free 归还**；
 * 存活期间钉住 since_seqno 的水位（见 stats JSON 的 watcher_count / min_retained_seqno）。
 */
typedef struct ebony_watch ebony_watch_t;

ebony_watch_t *ebony_watch_new(const ebony_db_t *db, uint64_t since_seqno,
                               ebony_error_t *err);

/*
 * 轮询一批变更。
 *
 *   返回值  1  = 回调了一批（此时 cb 的 seqno 参数 = 该批最后一笔的落盘 seqno）
 *           0  = 超时（没有变更）
 *           <0 = 错误码（负的 EBONY_ERR_*）
 *
 * timeout_ms = 0 表示只做一次非阻塞检查。ops 只在回调期间有效，要留存请自行拷贝。
 *
 * 回调里禁止调用写接口（同 ebony_subscribe，返回 EBONY_ERR_STALLED），
 * 也不要在回调里再调用 ebony_watch_poll（同一句柄不可重入）。
 */
int32_t ebony_watch_poll(ebony_watch_t *w, uint64_t timeout_ms, ebony_change_cb cb,
                         void *ctx, ebony_error_t *err);

/* 归还 watch 句柄（可晚于 ebony_db_free）。 */
void ebony_watch_free(ebony_watch_t *w);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* EBONY_H */