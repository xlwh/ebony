/*
 * C ABI 冒烟 + 内存泄漏检查。
 *
 * 用法（Linux/macOS 都可以）：
 *
 *   clang -fsanitize=address -g -I capi capi/capi_smoke.c \
 *         -L target/release -lebony -o /tmp/capi_smoke
 *   /tmp/capi_smoke /tmp/ebony-capi-smoke
 *
 * ASAN 的 LeakSanitizer 会在退出时报告泄漏。这比 valgrind 更严格（也更适合
 * 现代工具链），而且顺带检查了越界访问。
 *
 * 这个程序**只通过 C ABI 调用**，所以它验证的是绑定层真实契约：
 * 内存所有权、错误码、空指针、游标分批、以及"归还函数是否真的能回收"。
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <unistd.h>

#include "ebony.h"

static int failures = 0;

#define CHECK(cond, msg)                                                        \
    do {                                                                        \
        if (!(cond)) {                                                          \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, msg);       \
            failures++;                                                         \
        }                                                                       \
    } while (0)

/* 把错误结构体打成一行并释放（每个失败路径都必须调用它，否则就是泄漏）。 */
static void report(const char *what, ebony_error_t *err) {
    if (err->code == 0) {
        return;
    }
    fprintf(stderr, "FAIL %s: code=%d msg=%s\n", what, (int)err->code,
            err->message ? err->message : "<null>");
    failures++;
    ebony_error_free(err);
}

static void test_version(void) {
    CHECK(ebony_abi_version() == 1, "ABI 版本应为 1");
    const char *v = ebony_version();
    CHECK(v != NULL && strlen(v) > 0, "version 不应为空");
    /* 静态字符串：**不要**释放，这里只是确认可读。 */
}

/* JSON 输出的子串检查（输出不带 NUL，按长度判界）。 */
static int json_has(const uint8_t *p, size_t n, const char *needle) {
    if (!p) {
        return 0;
    }
    char *buf = (char *)malloc(n + 1);
    if (!buf) {
        return 0;
    }
    memcpy(buf, p, n);
    buf[n] = '\0';
    int hit = strstr(buf, needle) != NULL;
    free(buf);
    return hit;
}

static void test_options_stats_and_verify(const char *base) {
    ebony_error_t err = {0, NULL};
    char sub[1024];
    snprintf(sub, sizeof(sub), "%s/opts", base);

    ebony_options_t *o = ebony_options_new();
    CHECK(o != NULL, "options_new");
    if (!o) {
        return;
    }
    CHECK(ebony_options_set_u64(o, EBONY_OPT_SYNC_WRITES, 0, &err) == 0, "set sync_writes");
    report("set sync_writes", &err);
    CHECK(ebony_options_set_u64(o, EBONY_OPT_WRITE_BUFFER_BYTES, 64 * 1024, &err) == 0,
          "set write_buffer");
    report("set write_buffer", &err);
    CHECK(ebony_options_set_f64(o, EBONY_OPT_VLOG_GC_THRESHOLD, 0.3, &err) == 0,
          "set gc threshold");
    report("set gc threshold", &err);
    /* 未知字段必须被拒（而不是静默忽略）。 */
    err.code = 0;
    CHECK(ebony_options_set_u64(o, 9999, 1, &err) == EBONY_ERR_INVALID_OPTIONS,
          "未知字段应报 INVALID_OPTIONS");
    ebony_error_free(&err);
    /* 整数 setter 不能设浮点字段。 */
    err.code = 0;
    CHECK(ebony_options_set_u64(o, EBONY_OPT_VLOG_GC_THRESHOLD, 0, &err) ==
              EBONY_ERR_INVALID_OPTIONS,
          "浮点字段不接受 set_u64");
    ebony_error_free(&err);

    ebony_db_t *db = ebony_db_open_with_options_at(o, (const uint8_t *)sub, strlen(sub), &err);
    if (!db) {
        report("open_with_options_at", &err);
        ebony_options_free(o);
        return;
    }
    /* Options 在 open 时被拷贝：这里立刻释放句柄，后续行为不应受影响。 */
    ebony_options_free(o);

    CHECK(ebony_put(db, (const uint8_t *)"ok", 2, (const uint8_t *)"1", 1, &err) == 0,
          "opts put");
    report("opts put", &err);

    uint8_t *json = NULL;
    size_t jlen = 0;
    CHECK(ebony_stats(db, &json, &jlen, &err) == 0, "stats");
    report("stats", &err);
    CHECK(json && jlen > 0 && json_has(json, jlen, "\"level_files\""), "stats JSON 字段");
    CHECK(json_has(json, jlen, "\"metrics\""), "stats 应含 metrics");
    ebony_bytes_free(json, jlen);

    json = NULL;
    jlen = 0;
    CHECK(ebony_verify(db, &json, &jlen, &err) == 0, "verify");
    report("verify", &err);
    CHECK(json && json_has(json, jlen, "\"ok\":true"), "verify 应全部通过");
    ebony_bytes_free(json, jlen);

    json = NULL;
    jlen = 0;
    CHECK(ebony_vlog_gc(db, &json, &jlen, &err) == 0, "vlog_gc");
    report("vlog_gc", &err);
    CHECK(json && json_has(json, jlen, "\"ran\""), "vlog_gc 应返回 ran");
    ebony_bytes_free(json, jlen);

    /* TTL：ttl_ms = 0 表示"立刻过期"，长 TTL 立即可读。 */
    CHECK(ebony_put_ttl(db, (const uint8_t *)"ttl0", 4, (const uint8_t *)"x", 1, 0, &err) ==
              0,
          "put_ttl 0");
    report("put_ttl 0", &err);
    uint8_t *val = NULL;
    size_t vlen = 0;
    int32_t found = -1;
    CHECK(ebony_get(db, (const uint8_t *)"ttl0", 4, &val, &vlen, &found, &err) == 0,
          "get ttl0");
    report("get ttl0", &err);
    CHECK(found == 0 && val == NULL, "ttl_ms=0 必须立刻不可见");
    CHECK(ebony_put_ttl(db, (const uint8_t *)"ttl1h", 5, (const uint8_t *)"x", 1, 3600000,
                        &err) == 0,
          "put_ttl 1h");
    report("put_ttl 1h", &err);
    found = -1;
    CHECK(ebony_get(db, (const uint8_t *)"ttl1h", 5, &val, &vlen, &found, &err) == 0,
          "get ttl1h");
    report("get ttl1h", &err);
    CHECK(found == 1 && vlen == 1, "未到期的 TTL 项必须可读");
    if (val) {
        ebony_bytes_free(val, vlen);
        val = NULL;
    }

    /* 批量 + 整批同一 TTL：delete 不受 TTL 影响，ttl=0 的 put 立刻不可见。 */
    {
        ebony_op_t ops[2];
        memset(ops, 0, sizeof(ops));
        ops[0].key = (const uint8_t *)"bt";
        ops[0].key_len = 2;
        ops[0].value = (const uint8_t *)"v";
        ops[0].value_len = 1;
        ops[1].key = (const uint8_t *)"ok";
        ops[1].key_len = 2;
        ops[1].is_delete = 1;
        CHECK(ebony_write_batch_ttl(db, ops, 2, 0, &err) == 0, "write_batch_ttl");
        report("write_batch_ttl", &err);
        found = -1;
        CHECK(ebony_get(db, (const uint8_t *)"bt", 2, &val, &vlen, &found, &err) == 0,
              "get bt");
        report("get bt", &err);
        CHECK(found == 0, "批量 TTL=0 必须立刻不可见");
    }

    /* 范围删除：区间写反 = 空操作；正常区间返回统计 JSON；null 指针被拒。 */
    json = NULL;
    jlen = 0;
    CHECK(ebony_drop_range(db, (const uint8_t *)"p", 1, (const uint8_t *)"q", 1, &json,
                           &jlen, &err) == 0,
          "drop_range");
    report("drop_range", &err);
    CHECK(json && json_has(json, jlen, "\"files_removed\""), "drop_range JSON 字段");
    ebony_bytes_free(json, jlen);

    json = NULL;
    jlen = 0;
    CHECK(ebony_drop_prefix(db, (const uint8_t *)"ok", 2, &json, &jlen, &err) == 0,
          "drop_prefix");
    report("drop_prefix", &err);
    ebony_bytes_free(json, jlen);

    CHECK(ebony_drop_range(db, NULL, 3, NULL, 0, &json, &jlen, &err) ==
              EBONY_ERR_INVALID_OPTIONS,
          "drop_range 空指针应被拒");
    ebony_error_free(&err);
    err.code = 0;

    /* 手动压缩：只搬不删；区间写反 = 空操作（input_files 0）。 */
    json = NULL;
    jlen = 0;
    CHECK(ebony_compact_range(db, (const uint8_t *)"a", 1, (const uint8_t *)"z", 1,
                              &json, &jlen, &err) == 0,
          "compact_range");
    report("compact_range", &err);
    CHECK(json && json_has(json, jlen, "\"input_files\""), "compact_range JSON 字段");
    ebony_bytes_free(json, jlen);

    json = NULL;
    jlen = 0;
    CHECK(ebony_compact_range(db, (const uint8_t *)"z", 1, (const uint8_t *)"a", 1,
                              &json, &jlen, &err) == 0,
          "compact_range 写反应成功");
    CHECK(json && json_has(json, jlen, "\"input_files\":0"), "写反应返回 0 个文件");
    ebony_bytes_free(json, jlen);

    /* vLog 计量重算：健康库偏差应为 0。 */
    json = NULL;
    jlen = 0;
    CHECK(ebony_recount_vlog(db, &json, &jlen, &err) == 0, "recount_vlog");
    report("recount_vlog", &err);
    CHECK(json && json_has(json, jlen, "\"deviation_bytes\""), "recount_vlog JSON 字段");
    ebony_bytes_free(json, jlen);

    /* Prometheus 文本：不是 JSON，但要含已知指标名。 */
    json = NULL;
    jlen = 0;
    CHECK(ebony_metrics_prometheus(db, &json, &jlen, &err) == 0, "metrics_prometheus");
    report("metrics_prometheus", &err);
    CHECK(json && json_has(json, jlen, "ebony_puts_total"),
          "metrics_prometheus 应含 ebony_puts_total");
    ebony_bytes_free(json, jlen);

    ebony_db_free(db, &err);
    report("opts db_free", &err);
}

static void test_snapshot(const char *base) {
    ebony_error_t err = {0, NULL};
    char sub[1024];
    snprintf(sub, sizeof(sub), "%s/snap", base);

    ebony_db_t *db = ebony_db_open((const uint8_t *)sub, strlen(sub), 0, 0, &err);
    if (!db) {
        report("snapshot open", &err);
        return;
    }
    CHECK(ebony_put(db, (const uint8_t *)"s", 1, (const uint8_t *)"v1", 2, &err) == 0,
          "snapshot put");
    report("snapshot put", &err);

    ebony_snapshot_t *snap = ebony_snapshot_new(db, &err);
    CHECK(snap != NULL, "snapshot_new");
    report("snapshot_new", &err);
    if (!snap) {
        ebony_db_free(db, &err);
        return;
    }
    /* 快照的语义是"当前视图"：先 flush 换掉 memtable，之后的写入才与快照隔离。 */
    CHECK(ebony_flush(db, &err) == 0, "snapshot flush");
    report("snapshot flush", &err);
    CHECK(ebony_put(db, (const uint8_t *)"s", 1, (const uint8_t *)"v2", 2, &err) == 0,
          "snapshot put 2");
    report("snapshot put 2", &err);

    uint8_t *val = NULL;
    size_t len = 0;
    CHECK(ebony_snapshot_get(snap, (const uint8_t *)"s", 1, &val, &len, &err) == 0,
          "snapshot_get");
    report("snapshot_get", &err);
    CHECK(val && len == 2 && memcmp(val, "v1", 2) == 0, "快照应隔离后续写入");
    ebony_bytes_free(val, len);

    /* 快照游标读同一视图。 */
    ebony_cursor_t *cur = ebony_snapshot_cursor_new(snap, NULL, 0, NULL, 0, &err);
    CHECK(cur != NULL, "snapshot_cursor_new");
    report("snapshot_cursor_new", &err);
    if (cur) {
        ebony_kv_t *kvs = NULL;
        size_t n = 0;
        CHECK(ebony_cursor_next_n(cur, 8, &kvs, &n, &err) == 0, "snapshot cursor next");
        report("snapshot cursor next", &err);
        CHECK(n == 1 && kvs && memcmp(kvs[0].value, "v1", 2) == 0, "快照游标应读到 v1");
        ebony_kv_array_free(kvs, n);
        ebony_cursor_free(cur);
    }

    ebony_snapshot_free(snap);
    ebony_db_free(db, &err);
    report("snapshot db_free", &err);
}

static void test_readonly_and_lock(const char *base) {
    ebony_error_t err = {0, NULL};
    char sub[1024];
    snprintf(sub, sizeof(sub), "%s/ro", base);

    /* 先用写者建库并写入一条。 */
    ebony_db_t *db = ebony_db_open((const uint8_t *)sub, strlen(sub), 0, 0, &err);
    if (!db) {
        report("ro prepare open", &err);
        return;
    }
    CHECK(ebony_put(db, (const uint8_t *)"k", 1, (const uint8_t *)"v", 1, &err) == 0, "ro put");
    report("ro put", &err);
    ebony_db_free(db, &err);
    report("ro prepare free", &err);

    /* 只读打开：能读，写入必须被拒。 */
    ebony_options_t *o = ebony_options_new();
    CHECK(o != NULL, "ro options_new");
    if (!o) {
        return;
    }
    CHECK(ebony_options_set_u64(o, EBONY_OPT_READ_ONLY, 1, &err) == 0, "set read_only");
    report("set read_only", &err);
    ebony_db_t *ro = ebony_db_open_with_options_at(o, (const uint8_t *)sub, strlen(sub), &err);
    CHECK(ro != NULL, "只读打开应成功");
    report("readonly open", &err);
    if (ro) {
        uint8_t *val = NULL;
        size_t len = 0;
        int32_t found = -1;
        CHECK(ebony_get(ro, (const uint8_t *)"k", 1, &val, &len, &found, &err) == 0, "ro get");
        report("ro get", &err);
        CHECK(found == 1 && len == 1 && val && val[0] == 'v', "只读库应读到最后一次 ack 的数据");
        ebony_bytes_free(val, len);

        err.code = 0;
        CHECK(ebony_put(ro, (const uint8_t *)"k", 1, (const uint8_t *)"x", 1, &err) ==
                  EBONY_ERR_READ_ONLY,
              "只读库写入必须报 READ_ONLY");
        ebony_error_free(&err);
        err.code = 0;
        CHECK(ebony_flush(ro, &err) == EBONY_ERR_READ_ONLY, "只读库 flush 必须报 READ_ONLY");
        ebony_error_free(&err);
        err.code = 0;
        CHECK(ebony_vlog_gc(ro, &val, &len, &err) == EBONY_ERR_READ_ONLY,
              "只读库 GC 必须报 READ_ONLY");
        ebony_error_free(&err);

        /* 只读者持共享锁 ⇒ 再开写者必须 LOCKED（默认 lock_timeout=0 立即失败）。 */
        err.code = 0;
        ebony_db_t *writer = ebony_db_open((const uint8_t *)sub, strlen(sub), 0, 0, &err);
        CHECK(writer == NULL, "只读者占用时写者必须打开失败");
        CHECK(err.code == EBONY_ERR_LOCKED, "应报 EBONY_ERR_LOCKED（可重试）");
        ebony_error_free(&err);
        ebony_db_free(ro, &err);
        report("ro free", &err);
    }
    ebony_options_free(o);

    /* 释放后写者应能重新打开（锁不残留）。 */
    db = ebony_db_open((const uint8_t *)sub, strlen(sub), 0, 0, &err);
    CHECK(db != NULL, "只读者关闭后写者应可重新打开");
    report("reopen after readonly", &err);
    if (db) {
        ebony_db_free(db, &err);
        report("reopen free", &err);
    }
}

static void test_basic_crud(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};

    CHECK(ebony_put(db, (const uint8_t *)"a", 1, (const uint8_t *)"1", 1, &err) == 0,
          "put a");
    report("put", &err);

    uint8_t *val = NULL;
    size_t len = 0;
    int32_t found = -1;
    CHECK(ebony_get(db, (const uint8_t *)"a", 1, &val, &len, &found, &err) == 0, "get a");
    report("get", &err);
    CHECK(found == 1, "a 应存在");
    CHECK(len == 1 && val && val[0] == '1', "a 的值应为 1");
    ebony_bytes_free(val, len); /* 必须归还，否则 LSAN 报泄漏 */

    CHECK(ebony_delete(db, (const uint8_t *)"a", 1, &err) == 0, "delete a");
    report("delete", &err);

    val = NULL;
    len = 0;
    found = -1;
    CHECK(ebony_get(db, (const uint8_t *)"a", 1, &val, &len, &found, &err) == 0, "get a again");
    report("get", &err);
    CHECK(found == 0, "a 应已删除");
    CHECK(val == NULL && len == 0, "未命中时必须返回 NULL/0");

    CHECK(ebony_flush(db, &err) == 0, "flush");
    report("flush", &err);
}

static void test_batch(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};

    const char *keys[3] = {"b1", "b2", "b3"};
    const char *vals[3] = {"x", "y", "z"};
    ebony_op_t ops[3];
    memset(ops, 0, sizeof(ops));
    for (int i = 0; i < 3; i++) {
        ops[i].key = (const uint8_t *)keys[i];
        ops[i].key_len = strlen(keys[i]);
        ops[i].value = (const uint8_t *)vals[i];
        ops[i].value_len = strlen(vals[i]);
        ops[i].is_delete = 0;
    }
    CHECK(ebony_write_batch(db, ops, 3, &err) == 0, "write_batch");
    report("write_batch", &err);

    /* 批量读：out 由调用方分配。 */
    ebony_slice_t ks[3];
    for (int i = 0; i < 3; i++) {
        ks[i].ptr = (const uint8_t *)keys[i];
        ks[i].len = strlen(keys[i]);
    }
    ebony_kv_t out[3];
    memset(out, 0, sizeof(out));
    CHECK(ebony_multi_get(db, ks, 3, out, &err) == 0, "multi_get");
    report("multi_get", &err);
    for (int i = 0; i < 3; i++) {
        CHECK(out[i].value != NULL, "multi_get 应命中");
        if (out[i].value) {
            CHECK(out[i].value_len == strlen(vals[i]), "multi_get 值长度不符");
            CHECK(memcmp(out[i].value, vals[i], out[i].value_len) == 0, "multi_get 值不符");
            ebony_bytes_free(out[i].value, out[i].value_len);
        }
    }

    /* 批量删除其中两个，验证 is_delete 路径。 */
    ops[0].is_delete = 1;
    ops[2].is_delete = 1;
    CHECK(ebony_write_batch(db, ops, 3, &err) == 0, "write_batch delete");
    report("write_batch delete", &err);
}

static void test_cursor(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};

    /* 先铺 20 条。 */
    for (int i = 0; i < 20; i++) {
        char k[16];
        int n = snprintf(k, sizeof(k), "c%02d", i);
        CHECK(ebony_put(db, (const uint8_t *)k, (size_t)n, (const uint8_t *)"v", 1, &err) == 0,
              "put for cursor");
        report("put", &err);
    }
    CHECK(ebony_flush(db, &err) == 0, "flush before cursor");
    report("flush", &err);

    /* 半开区间 [c05, c15)。 */
    ebony_cursor_t *cur = ebony_cursor_new(db, (const uint8_t *)"c05", 3,
                                          (const uint8_t *)"c15", 3, &err);
    CHECK(cur != NULL, "创建游标");
    report("cursor_new", &err);
    if (!cur) {
        return;
    }

    int total = 0;
    int batches = 0;
    int last_was_empty = 0;
    for (;;) {
        ebony_kv_t *kvs = NULL;
        size_t n = 0;
        CHECK(ebony_cursor_next_n(cur, 3, &kvs, &n, &err) == 0, "cursor_next_n");
        report("cursor_next_n", &err);
        if (n == 0) {
            last_was_empty = 1;
            break;
        }
        CHECK(n <= 3, "批大小不得超过请求值");
        /* 逐项校验 key 落在 [c05, c15) 内且严格升序。 */
        for (size_t i = 0; i < n; i++) {
            CHECK(kvs[i].key != NULL && kvs[i].key_len == 3, "key 形状");
            if (i > 0) {
                CHECK(memcmp(kvs[i - 1].key, kvs[i].key, 3) < 0, "游标结果必须严格升序");
            }
            CHECK(memcmp(kvs[i].key, "c05", 3) >= 0, "不得低于 lo");
            CHECK(memcmp(kvs[i].key, "c15", 3) < 0, "必须小于 hi（右开）");
        }
        total += (int)n;
        batches++;
        ebony_kv_array_free(kvs, n); /* 必须归还，否则 LSAN 报泄漏 */
    }
    CHECK(last_was_empty, "游标应以空批结束");
    CHECK(total == 10, "区间 [c05,c15) 应有 10 条");
    CHECK(batches == 4, "batch=3 时 10 条应分 4 批");
    CHECK(ebony_cursor_is_done(cur) != 0, "结束后 is_done 应为真");

    ebony_cursor_free(cur);

    /* ---- 反向游标 + seek（M3） ---- */
    ebony_cursor_t *rev = ebony_cursor_new_v2(db, (const uint8_t *)"c05", 3,
                                              (const uint8_t *)"c15", 3, 1, &err);
    CHECK(rev != NULL, "创建反向游标");
    report("cursor_new_v2", &err);
    if (!rev) {
        return;
    }
    ebony_kv_t *kvs = NULL;
    size_t n = 0;
    CHECK(ebony_cursor_next_n(rev, 4, &kvs, &n, &err) == 0, "rev next_n");
    report("rev_next_n", &err);
    CHECK(n == 4, "反向首批应有 4 条");
    /* 反向：第一条是区间内最大键 c14，且逐项严格降序。 */
    CHECK(memcmp(kvs[0].key, "c14", 3) == 0, "反向首条必须是 c14");
    for (size_t i = 1; i < n; i++) {
        CHECK(memcmp(kvs[i - 1].key, kvs[i].key, 3) > 0, "反向结果必须严格降序");
    }
    ebony_kv_array_free(kvs, n);
    kvs = NULL;

    /* seek 到 c10 ⇒ 下一个是最后一个 < c10 的键，即 c09。 */
    CHECK(ebony_cursor_seek(rev, (const uint8_t *)"c10", 3, &err) == 0, "rev seek");
    report("cursor_seek", &err);
    CHECK(ebony_cursor_next_n(rev, 1, &kvs, &n, &err) == 0, "rev next after seek");
    CHECK(n == 1 && memcmp(kvs[0].key, "c09", 3) == 0, "反向 seek 语义错误");
    ebony_kv_array_free(kvs, n);
    ebony_cursor_free(rev);

    /* 正向 seek：seek 到 c12 ⇒ 下一个就是 c12；seek 到 0 长度 ⇒ 回到 lo。 */
    ebony_cursor_t *fwd = ebony_cursor_new_v2(db, (const uint8_t *)"c05", 3,
                                              (const uint8_t *)"c15", 3, 0, &err);
    CHECK(fwd != NULL, "创建正向游标 v2");
    CHECK(ebony_cursor_seek(fwd, (const uint8_t *)"c12", 3, &err) == 0, "fwd seek");
    kvs = NULL;
    CHECK(ebony_cursor_next_n(fwd, 1, &kvs, &n, &err) == 0, "fwd next after seek");
    CHECK(n == 1 && memcmp(kvs[0].key, "c12", 3) == 0, "正向 seek 语义错误");
    ebony_kv_array_free(kvs, n);
    CHECK(ebony_cursor_seek(fwd, NULL, 0, &err) == 0, "fwd reset");
    kvs = NULL;
    CHECK(ebony_cursor_next_n(fwd, 1, &kvs, &n, &err) == 0, "fwd next after reset");
    CHECK(n == 1 && memcmp(kvs[0].key, "c05", 3) == 0, "key_len=0 应回到起点");
    ebony_kv_array_free(kvs, n);
    ebony_cursor_free(fwd);
}

static void test_error_paths(void) {
    ebony_error_t err = {0, NULL};

    /* 空句柄必须被拒绝而不是崩溃。 */
    CHECK(ebony_flush(NULL, &err) != 0, "null db 必须报错");
    CHECK(err.code != 0, "null db 必须有错误码");
    ebony_error_free(&err);

    /* 不可写路径必须打开失败。 */
    const char *bad = "/proc/definitely/not/writable/ebony";
    ebony_db_t *db = ebony_db_open((const uint8_t *)bad, strlen(bad), 0, 0, &err);
    CHECK(db == NULL, "不可写路径必须打开失败");
    CHECK(err.code != 0 && err.message != NULL, "必须写回错误");
    /* 必须是 IO 而不是 CORRUPT：路径不可写是环境问题（DD-084）。 */
    CHECK(err.code == EBONY_ERR_IO, "不可写路径应归类为 EBONY_ERR_IO");
    ebony_error_free(&err);
}

typedef struct {
    const uint8_t *p;
    size_t len;
    size_t off;
} read_ctx;

static int64_t stream_read_cb(void *ctx, uint8_t *buf, size_t len) {
    read_ctx *c = (read_ctx *)ctx;
    size_t n = c->len - c->off;
    if (n > len) {
        n = len;
    }
    if (n == 0) {
        return 0; /* EOF */
    }
    memcpy(buf, c->p + c->off, n);
    c->off += n;
    return (int64_t)n;
}

typedef struct {
    uint8_t *p;
    size_t cap;
    size_t len;
} write_ctx;

static int32_t stream_write_cb(void *ctx, const uint8_t *buf, size_t len) {
    write_ctx *c = (write_ctx *)ctx;
    if (c->len + len > c->cap) {
        return 1; /* 容量不足 = 失败 */
    }
    memcpy(c->p + c->len, buf, len);
    c->len += len;
    return 0;
}

/* M2：目录式 + 流式备份恢复的端到端契约。 */
static void test_backup(const char *dir) {
    ebony_error_t err = {0, NULL};
    char src[512], bkroot[512], restored[512], streamed[512];
    snprintf(src, sizeof src, "%s-bksrc-%d", dir, (int)getpid());
    snprintf(bkroot, sizeof bkroot, "%s-bkroot-%d", dir, (int)getpid());
    snprintf(restored, sizeof restored, "%s-bkdir-%d", dir, (int)getpid());
    snprintf(streamed, sizeof streamed, "%s-bkstream-%d", dir, (int)getpid());

    ebony_db_t *db = ebony_db_open((const uint8_t *)src, strlen(src), 0, 64 * 1024, &err);
    CHECK(db != NULL, "备份源库打开失败");
    report("backup_open", &err);
    if (!db) {
        return;
    }
    CHECK(ebony_put(db, (const uint8_t *)"bk1", 3, (const uint8_t *)"v1", 2, &err) == 0,
          "写入 bk1");
    report("backup_put1", &err);
    CHECK(ebony_put(db, (const uint8_t *)"bk2", 3, (const uint8_t *)"v2", 2, &err) == 0,
          "写入 bk2");
    report("backup_put2", &err);

    /* 目录式 */
    CHECK(ebony_backup(db, (const uint8_t *)bkroot, strlen(bkroot), &err) == 0,
          "目录式备份失败");
    report("backup_dir", &err);

    /* 流式 */
    size_t cap = 1u << 20;
    uint8_t *buf = (uint8_t *)malloc(cap);
    CHECK(buf != NULL, "流式缓冲分配失败");
    write_ctx wc = {buf, cap, 0};
    if (buf) {
        CHECK(ebony_backup_stream(db, stream_write_cb, &wc, &err) == 0,
              "流式备份失败");
        report("backup_stream", &err);
        CHECK(wc.len > 4 && memcmp(buf, "EBAK", 4) == 0, "流式容器 magic 必须是 EBAK");
    }
    ebony_db_free(db, &err);
    report("backup_db_free", &err);

    /* 目录式恢复 → 打开 → 读回 */
    char bkdir[512] = {0};
    DIR *d = opendir(bkroot);
    CHECK(d != NULL, "备份根目录不存在");
    if (d) {
        struct dirent *e;
        while ((e = readdir(d)) != NULL) {
            if (strncmp(e->d_name, "ebony-", 6) == 0) {
                snprintf(bkdir, sizeof bkdir, "%s/%s", bkroot, e->d_name);
                break;
            }
        }
        closedir(d);
    }
    CHECK(bkdir[0] != 0, "备份目录名必须是 ebony-<seqno>");
    if (bkdir[0] != 0) {
        CHECK(ebony_restore((const uint8_t *)bkdir, strlen(bkdir),
                            (const uint8_t *)restored, strlen(restored), &err) == 0,
              "目录式恢复失败");
        report("restore_dir", &err);
    }
    ebony_db_t *r1 = ebony_db_open((const uint8_t *)restored, strlen(restored), 0, 0, &err);
    CHECK(r1 != NULL, "恢复出的库必须能打开");
    report("restore_open1", &err);
    if (r1) {
        uint8_t *v = NULL;
        size_t vlen = 0;
        int32_t found = 0;
        CHECK(ebony_get(r1, (const uint8_t *)"bk2", 3, &v, &vlen, &found, &err) == 0 && found == 1,
              "恢复后 bk2 存在");
        CHECK(vlen == 2 && v && memcmp(v, "v2", 2) == 0, "恢复后 bk2 的值一致");
        if (v) {
            ebony_bytes_free(v, vlen);
        }
        report("restore_get", &err);
        ebony_db_free(r1, &err);
        report("restore_free1", &err);
    }

    /* 流式恢复 → 打开 → 读回 */
    if (buf) {
        read_ctx rc = {buf, wc.len, 0};
        CHECK(ebony_restore_stream(stream_read_cb, &rc,
                                   (const uint8_t *)streamed, strlen(streamed), &err) == 0,
              "流式恢复失败");
        report("restore_stream", &err);
        ebony_db_t *r2 = ebony_db_open((const uint8_t *)streamed, strlen(streamed), 0, 0, &err);
        CHECK(r2 != NULL, "流式恢复出的库必须能打开");
        report("restore_open2", &err);
        if (r2) {
            uint8_t *v = NULL;
            size_t vlen = 0;
            int32_t found = 0;
            CHECK(ebony_get(r2, (const uint8_t *)"bk1", 3, &v, &vlen, &found, &err) == 0 &&
                      found == 1,
                  "流式恢复后 bk1 存在");
            if (v) {
                ebony_bytes_free(v, vlen);
            }
            report("restore_get2", &err);
            ebony_db_free(r2, &err);
            report("restore_free2", &err);
        }
        free(buf);
    }

    /* 空指针契约 */
    CHECK(ebony_backup(NULL, (const uint8_t *)bkroot, strlen(bkroot), &err) ==
              EBONY_ERR_INVALID_OPTIONS,
          "db=NULL 必须 INVALID_OPTIONS");
    ebony_error_free(&err);
}

/* M6：纯内存模式。不建目录、不落盘、不抢 LOCK；备份产物是普通磁盘库。 */
static void test_in_memory(const char *base) {
    ebony_error_t err = {0, NULL};
    char memdir[1024], bkroot[1024];
    snprintf(memdir, sizeof memdir, "%s-mem-%d", base, (int)getpid());
    snprintf(bkroot, sizeof bkroot, "%s-membk-%d", base, (int)getpid());

    /* 目录故意不创建：内存库不该碰真实文件系统。 */
    ebony_options_t *o = ebony_options_new();
    CHECK(o != NULL, "mem options_new");
    if (!o) {
        return;
    }
    CHECK(ebony_options_set_u64(o, EBONY_OPT_IN_MEMORY, 1, &err) == 0, "set in_memory");
    report("set in_memory", &err);
    CHECK(ebony_options_set_u64(o, EBONY_OPT_SYNC_WRITES, 0, &err) == 0, "set mem sync_writes");
    report("set mem sync_writes", &err);

    ebony_db_t *db =
        ebony_db_open_with_options_at(o, (const uint8_t *)memdir, strlen(memdir), &err);
    CHECK(db != NULL, "内存库打开失败");
    report("mem open", &err);
    ebony_options_free(o);
    if (!db) {
        return;
    }

    for (int i = 0; i < 32; i++) {
        char k[32], v[32];
        int kn = snprintf(k, sizeof k, "m%02d", i);
        int vn = snprintf(v, sizeof v, "v%02d", i);
        CHECK(ebony_put(db, (const uint8_t *)k, (size_t)kn, (const uint8_t *)v, (size_t)vn,
                        &err) == 0,
              "mem put");
        report("mem put", &err);
    }
    CHECK(ebony_flush(db, &err) == 0, "mem flush");
    report("mem flush", &err);

    uint8_t *val = NULL;
    size_t vlen = 0;
    int32_t found = -1;
    CHECK(ebony_get(db, (const uint8_t *)"m07", 3, &val, &vlen, &found, &err) == 0 && found == 1,
          "mem get 命中");
    report("mem get", &err);
    CHECK(vlen == 3 && val && memcmp(val, "v07", 3) == 0, "mem get 值一致");
    if (val) {
        ebony_bytes_free(val, vlen);
        val = NULL;
    }

    /* 关键断言：目录绝不能被创建。 */
    DIR *d = opendir(memdir);
    CHECK(d == NULL, "内存模式不得创建目录");
    if (d) {
        closedir(d);
    }

    /* 备份到真实目录：产物必须是普通磁盘库能直接打开的目录。 */
    CHECK(ebony_backup(db, (const uint8_t *)bkroot, strlen(bkroot), &err) == 0, "mem backup");
    report("mem backup", &err);
    ebony_db_free(db, &err);
    report("mem db_free", &err);

    char bkdir[1024] = {0};
    d = opendir(bkroot);
    CHECK(d != NULL, "内存库备份根目录应存在");
    if (d) {
        struct dirent *e;
        while ((e = readdir(d)) != NULL) {
            if (strncmp(e->d_name, "ebony-", 6) == 0) {
                snprintf(bkdir, sizeof bkdir, "%s/%s", bkroot, e->d_name);
                break;
            }
        }
        closedir(d);
    }
    CHECK(bkdir[0] != 0, "备份目录名必须是 ebony-<seqno>");
    if (bkdir[0] != 0) {
        ebony_db_t *disk = ebony_db_open((const uint8_t *)bkdir, strlen(bkdir), 0, 0, &err);
        CHECK(disk != NULL, "内存库备份产物必须能被普通库打开");
        report("mem bkdir open", &err);
        if (disk) {
            found = -1;
            CHECK(ebony_get(disk, (const uint8_t *)"m31", 3, &val, &vlen, &found, &err) == 0 &&
                      found == 1,
                  "内存库备份后能读回 m31");
            if (val) {
                ebony_bytes_free(val, vlen);
                val = NULL;
            }
            report("mem bkdir get", &err);
            ebony_db_free(disk, &err);
            report("mem bkdir free", &err);
        }
    }
}

/* 自增序列（M4）：首次 1、步长、set、get、保留前缀拒写。 */
static void test_sequence(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};
    uint64_t v = 0;
    const char *name = "order";
    size_t nlen = strlen(name);

    CHECK(ebony_sequence_get(db, (const uint8_t *)name, nlen, &v, &err) == 0,
          "sequence_get 初始");
    report("seq_get_initial", &err);
    CHECK(v == 0, "不存在的序列应为 0");

    CHECK(ebony_sequence_next(db, (const uint8_t *)name, nlen, 1, &v, &err) == 0,
          "sequence_next");
    report("seq_next", &err);
    CHECK(v == 1, "首次 next 应为 1");
    CHECK(ebony_sequence_next(db, (const uint8_t *)name, nlen, 10, &v, &err) == 0,
          "sequence_next step");
    CHECK(v == 11, "step=10 后应为 11");

    CHECK(ebony_sequence_set(db, (const uint8_t *)name, nlen, 1000, &err) == 0,
          "sequence_set");
    CHECK(ebony_sequence_get(db, (const uint8_t *)name, nlen, &v, &err) == 0 && v == 1000,
          "set 后应读到 1000");

    /* step=0 只读不写 */
    CHECK(ebony_sequence_next(db, (const uint8_t *)name, nlen, 0, &v, &err) == 0 && v == 1000,
          "step=0 应返回当前值");

    /* 用户 key 以 0x00/0x01 开头 ⇒ 写入拒绝 */
    const uint8_t bad[3] = {0x00, 'a', 'b'};
    CHECK(ebony_put(db, bad, sizeof(bad), (const uint8_t *)"v", 1, &err) ==
              EBONY_ERR_INVALID_OPTIONS,
          "保留前缀 key 必须拒写");
    ebony_error_free(&err);

    /* 空序列名 ⇒ INVALID_OPTIONS */
    CHECK(ebony_sequence_next(db, NULL, 0, 1, &v, &err) == EBONY_ERR_INVALID_OPTIONS,
          "空序列名必须拒绝");
    ebony_error_free(&err);
}

/* 命名空间（M4）：前缀由 C 侧返回，写必须走 namespace_put。 */
static void test_namespace(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};
    const char *ns = "orders";
    size_t nlen = strlen(ns);

    uint8_t *prefix = NULL;
    size_t plen = 0;
    CHECK(ebony_namespace_open(db, (const uint8_t *)ns, nlen, &prefix, &plen, &err) == 0,
          "namespace_open");
    report("ns_open", &err);
    CHECK(prefix && plen == 2 + nlen, "前缀长度应为 2 + 名字长度");
    if (!prefix) {
        return;
    }
    CHECK(prefix[0] == 0x01 && prefix[1] == (uint8_t)nlen, "前缀首字节应为 0x01/长度");

    CHECK(ebony_namespace_put(db, (const uint8_t *)ns, nlen, (const uint8_t *)"k1", 2,
                              (const uint8_t *)"v1", 2, &err) == 0,
          "namespace_put");
    report("ns_put", &err);

    /* 读路径不校验保留字节：用前缀拼 key 直接 get。 */
    uint8_t key[2 + 255 + 8];
    CHECK(plen + 2 <= sizeof(key), "测试 key 缓冲足够");
    memcpy(key, prefix, plen);
    memcpy(key + plen, "k1", 2);
    uint8_t *val = NULL;
    size_t vlen = 0;
    int32_t found = -1;
    CHECK(ebony_get(db, key, plen + 2, &val, &vlen, &found, &err) == 0, "ns get");
    report("ns_get", &err);
    CHECK(found == 1 && vlen == 2 && val && memcmp(val, "v1", 2) == 0, "命名空间读应命中");
    if (val) {
        ebony_bytes_free(val, vlen);
    }

    CHECK(ebony_namespace_delete(db, (const uint8_t *)ns, nlen, (const uint8_t *)"k1", 2,
                                 &err) == 0,
          "namespace_delete");
    report("ns_delete", &err);
    found = -1;
    CHECK(ebony_get(db, key, plen + 2, &val, &vlen, &found, &err) == 0 && found == 0,
          "删除后不应命中");
    if (val) {
        ebony_bytes_free(val, vlen);
    }

    /* drop 返回统计 JSON（字段同 drop_prefix）。 */
    uint8_t *json = NULL;
    size_t jlen = 0;
    CHECK(ebony_namespace_drop(db, (const uint8_t *)ns, nlen, &json, &jlen, &err) == 0,
          "namespace_drop");
    report("ns_drop", &err);
    CHECK(json && json_has(json, jlen, "\"files_removed\""), "ns drop JSON 字段");
    ebony_bytes_free(json, jlen);

    /* 空名字必须被拒。 */
    CHECK(ebony_namespace_open(db, NULL, 0, &prefix, &plen, &err) ==
              EBONY_ERR_INVALID_OPTIONS,
          "空命名空间名必须拒绝");
    ebony_error_free(&err);

    /* 归还前缀（ASAN 会检查这里有没有漏）。 */
    ebony_bytes_free(prefix, plen);
}

/* 变更订阅（M5）：回调在引擎投递线程上跑，回调内写必须返回 STALLED。 */
typedef struct {
    volatile size_t batches;
    volatile size_t ops;
    volatile int stalled_seen;
    ebony_db_t *db; /* 只测一次重入，之后置 NULL */
    char last_key[32];
} sub_ctx_t;

static void on_change(void *ctx, const ebony_op_t *ops, size_t n, uint64_t seqno) {
    sub_ctx_t *c = (sub_ctx_t *)ctx;
    (void)seqno;
    c->batches++;
    c->ops += n;
    if (n > 0) {
        size_t klen = ops[n - 1].key_len < sizeof(c->last_key) - 1 ? ops[n - 1].key_len
                                                                  : sizeof(c->last_key) - 1;
        memcpy(c->last_key, ops[n - 1].key, klen);
        c->last_key[klen] = '\0';
        CHECK(ops[n - 1].value != NULL && ops[n - 1].value_len == 1,
              "include_values=1 时回调应带 value");
    }
    if (c->db) {
        ebony_db_t *db = c->db;
        c->db = NULL;
        ebony_error_t e = {0, NULL};
        int32_t rc = ebony_put(db, (const uint8_t *)"in-cb", 5, (const uint8_t *)"v", 1, &e);
        if (rc == EBONY_ERR_STALLED) {
            c->stalled_seen = 1;
        }
        ebony_error_free(&e);
    }
}

static void test_subscribe(ebony_db_t *db) {
    ebony_error_t err = {0, NULL};
    sub_ctx_t c;
    memset(&c, 0, sizeof(c));
    c.db = db;

    ebony_subscription_t *s = ebony_subscribe(db, 1, 64, on_change, &c, &err);
    CHECK(s != NULL, "subscribe");
    report("subscribe", &err);
    if (!s) {
        return;
    }

    int i;
    for (i = 0; i < 10; i++) {
        char k[16];
        snprintf(k, sizeof(k), "s%02d", i);
        CHECK(ebony_put(db, (const uint8_t *)k, strlen(k), (const uint8_t *)"v", 1, &err) == 0,
              "sub put");
        report("sub put", &err);
    }

    /* 等投递线程追上来（最多 5s）。 */
    long waited;
    for (waited = 0; waited < 5000 && c.ops < 10; waited++) {
        usleep(1000);
    }
    CHECK(c.ops == 10, "应收到 10 条变更");
    CHECK(c.batches == 10, "单条写 = 单批");
    CHECK(c.stalled_seen == 1, "回调内写必须返回 EBONY_ERR_STALLED");
    CHECK(strcmp(c.last_key, "s09") == 0, "最后一条应是 s09");
    CHECK(ebony_subscription_dropped(s) == 0, "队列足够时不应丢");

    ebony_subscription_free(s);

    /* 归还之后不应再有任何回调。 */
    CHECK(ebony_put(db, (const uint8_t *)"after", 5, (const uint8_t *)"v", 1, &err) == 0,
          "after put");
    report("after put", &err);
    usleep(100000);
    CHECK(c.ops == 10, "free 之后不应再有回调");
}

int main(int argc, char **argv) {
    const char *dir = (argc > 1) ? argv[1] : "/tmp/ebony-capi-smoke";

    test_version();
    test_error_paths();
    test_options_stats_and_verify(dir);
    test_snapshot(dir);
    test_readonly_and_lock(dir);
    test_backup(dir);
    test_in_memory(dir);

    ebony_error_t err = {0, NULL};
    ebony_db_t *db = ebony_db_open((const uint8_t *)dir, strlen(dir), 0, 64 * 1024, &err);
    if (!db) {
        fprintf(stderr, "打开 %s 失败: code=%d msg=%s\n", dir, (int)err.code,
                err.message ? err.message : "<null>");
        ebony_error_free(&err);
        return 2;
    }

    test_basic_crud(db);
    test_batch(db);
    test_cursor(db);
    test_sequence(db);
    test_namespace(db);
    test_subscribe(db);

    ebony_db_free(db, &err);
    report("db_free", &err);

    if (failures == 0) {
        printf("C ABI 冒烟测试通过（无失败、无泄漏）\n");
        return 0;
    }
    fprintf(stderr, "C ABI 冒烟测试失败：%d 项\n", failures);
    return 1;
}
