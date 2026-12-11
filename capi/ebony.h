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
 *      - ebony_cursor_next_n 返回的数组            -> ebony_kv_array_free
 *      - ebony_error_t.message                     -> ebony_error_free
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
    EBONY_ERR_INTERNAL_PANIC = 11    /* 引擎内部 bug，请上报，不要重试 */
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
/* 写                                                                  */
/* ------------------------------------------------------------------ */

int32_t ebony_put(ebony_db_t *db, const uint8_t *key, size_t key_len,
                  const uint8_t *value, size_t value_len, ebony_error_t *err);

int32_t ebony_delete(ebony_db_t *db, const uint8_t *key, size_t key_len,
                     ebony_error_t *err);

/* **批量写入（推荐）**：一次 FFI 调用完成 n 条写。 */
int32_t ebony_write_batch(ebony_db_t *db, const ebony_op_t *ops, size_t n,
                          ebony_error_t *err);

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
 */
int32_t ebony_cursor_next_n(ebony_cursor_t *cur, size_t n, ebony_kv_t **out_kvs,
                            size_t *out_n, ebony_error_t *err);

/* 游标是否已扫完（不消耗数据）。 */
int32_t ebony_cursor_is_done(const ebony_cursor_t *cur);

void ebony_cursor_free(ebony_cursor_t *cur);

/* ------------------------------------------------------------------ */
/* 维护                                                                */
/* ------------------------------------------------------------------ */

/* flush 当前 memtable 到 L0。 */
int32_t ebony_flush(ebony_db_t *db, ebony_error_t *err);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* EBONY_H */