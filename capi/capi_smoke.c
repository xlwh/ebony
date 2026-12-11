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

int main(int argc, char **argv) {
    const char *dir = (argc > 1) ? argv[1] : "/tmp/ebony-capi-smoke";

    test_version();
    test_error_paths();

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

    ebony_db_free(db, &err);
    report("db_free", &err);

    if (failures == 0) {
        printf("C ABI 冒烟测试通过（无失败、无泄漏）\n");
        return 0;
    }
    fprintf(stderr, "C ABI 冒烟测试失败：%d 项\n", failures);
    return 1;
}
