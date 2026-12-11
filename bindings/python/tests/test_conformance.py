"""跨语言一致性测试（Python 侧执行器）。

唯一事实源是 `capi/conformance/scenarios.json` —— 与 Rust
(`ebony/tests/capi_conformance.rs`) 和 Go (`bindings/go/conformance_test.go`)
**跑同一份文件、同一组断言**。任何一边行为漂移都会立刻失败。

运行：
    python3 -m unittest discover -s bindings/python/tests -v
或：
    python3 bindings/python/tests/test_conformance.py
"""

from __future__ import annotations

import gc
import json
import os
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.abspath(os.path.join(_HERE, "..")))

import ebony  # noqa: E402

_SCENARIOS = os.path.abspath(
    os.path.join(_HERE, "..", "..", "..", "capi", "conformance", "scenarios.json")
)


def load_scenarios():
    with open(_SCENARIOS, encoding="utf-8") as f:
        suite = json.load(f)
    assert suite["version"] == 1, "场景文件版本不认识"
    assert suite["scenarios"], "场景不能为空"
    return suite["scenarios"]


def gen_value(lit, n):
    """复现场景文件的取值约定：value 是字面串；value_len = N 表示 N 个 'v'。"""
    if lit is not None:
        return lit.encode()
    if n is not None:
        return b"v" * n
    return b""


class ConformanceTest(unittest.TestCase):
    """逐场景执行 capi/conformance/scenarios.json。"""

    def test_abi(self):
        self.assertEqual(ebony.abi_version(), ebony.ABI_VERSION)
        self.assertTrue(ebony.engine_version())

    def test_scenarios(self):
        for sc in load_scenarios():
            with self.subTest(scenario=sc["name"]):
                self._run(sc)

    def _run(self, sc):
        with tempfile.TemporaryDirectory(prefix="ebony-py-") as d:
            with ebony.DB.open(d) as db:
                for i, st in enumerate(sc["steps"]):
                    ctx = f"第 {i} 步 {st['op']!r}"
                    op = st["op"]

                    if op == "put":
                        db.put(st["key"].encode(), gen_value(st.get("value"), st.get("value_len")))

                    elif op == "delete":
                        db.delete(st["key"].encode())

                    elif op == "get":
                        self.assertIn("expect_found", st, f"{ctx}: 缺 expect_found")
                        got = db.get(st["key"].encode())
                        want_found = st["expect_found"]
                        self.assertEqual(
                            got is not None, want_found,
                            f"{ctx}: 命中期望不符（got={got!r}）",
                        )
                        if want_found:
                            self.assertEqual(
                                got, gen_value(st.get("value"), st.get("value_len")),
                                f"{ctx}: 值不符",
                            )

                    elif op == "batch":
                        ops = [
                            ebony.Op(
                                o["key"].encode(),
                                gen_value(o.get("value"), o.get("value_len")),
                                bool(o.get("delete", False)),
                            )
                            for o in st["ops"]
                        ]
                        db.write_batch(ops)

                    elif op == "multiget":
                        keys = [k.encode() for k in st["keys"]]
                        got = db.multi_get(keys)
                        self.assertEqual(
                            len(st["found"]), len(keys), f"{ctx}: found 长度不符"
                        )
                        for j, hit in enumerate(st["found"]):
                            if hit:
                                self.assertIsNotNone(got[j], f"{ctx}: 第 {j} 项应命中")
                                if st.get("values"):
                                    want = st["values"][j].encode()
                                elif st.get("value_lens"):
                                    want = b"v" * st["value_lens"][j]
                                else:
                                    want = b""
                                self.assertEqual(got[j], want, f"{ctx}: 第 {j} 项值不符")
                            else:
                                self.assertIsNone(got[j], f"{ctx}: 第 {j} 项应未命中")

                    elif op == "scan":
                        batch = max(1, int(st.get("batch") or 100))
                        got_keys = []
                        with db.cursor(
                            st.get("lo", "").encode() or None,
                            st.get("hi", "").encode() or None,
                        ) as cur:
                            while True:
                                part = cur.next_batch(batch)
                                if not part:
                                    break
                                self.assertLessEqual(len(part), batch, f"{ctx}: 超批大小")
                                got_keys.extend(kv.key.decode() for kv in part)
                        self.assertEqual(
                            got_keys, st["expect_keys"], f"{ctx}: 扫描结果不符"
                        )

                    elif op == "flush":
                        db.flush()

                    else:
                        self.fail(f"未知 op: {op!r}")


class RobustnessTest(unittest.TestCase):
    """边界与资源管理。"""

    def test_bad_path_raises(self):
        with self.assertRaises(ebony.Error) as cm:
            ebony.DB.open("/proc/definitely/not/writable/ebony")
        self.assertNotEqual(cm.exception.code, 0)
        # 必须是 IO 而不是 CORRUPT：路径不可写是环境问题（DD-084）
        self.assertEqual(
            cm.exception.code, ebony.ErrorCode.IO,
            f"不可写路径应归类为 IO，实得 {cm.exception.code}",
        )
        self.assertTrue(cm.exception.message)

    def test_closed_db_raises(self):
        with tempfile.TemporaryDirectory(prefix="ebony-py-") as d:
            db = ebony.DB.open(d)
            db.close()
            db.close()  # 幂等
            with self.assertRaises(ebony.Error):
                db.put(b"k", b"v")

    def test_cursor_done_matches_empty_batch(self):
        with tempfile.TemporaryDirectory(prefix="ebony-py-") as d:
            with ebony.DB.open(d) as db:
                for i in range(5):
                    db.put(f"d{i}".encode(), b"v")
                with db.cursor() as cur:
                    self.assertFalse(cur.done)
                    total = 0
                    while True:
                        part = cur.next_batch(2)
                        if not part:
                            self.assertTrue(cur.done, "空批之后必须是 done")
                            break
                        total += len(part)
                    self.assertEqual(total, 5)

    def test_empty_key_and_value(self):
        with tempfile.TemporaryDirectory(prefix="ebony-py-") as d:
            with ebony.DB.open(d) as db:
                db.put(b"", b"")
                self.assertEqual(db.get(b""), b"")
                db.put(b"z", b"")
                self.assertEqual(db.get(b"z"), b"")
                self.assertEqual([kv.key for kv in db.scan()], [b"", b"z"])

    def test_repeated_calls_do_not_grow_memory(self):
        """简易泄漏检查：反复调用后 RSS 不应持续增长。

        真正的泄漏检查由 C 侧 valgrind 负责（982 allocs / 982 frees / 0 errors）。
        这里守的是 Python 封装层没漏掉 `ebony_bytes_free` —— 漏了的话每次
        `get` 都会在 Rust 堆上留一个 4KB 块，几万次后 RSS 明显上涨。
        """
        import resource

        with tempfile.TemporaryDirectory(prefix="ebony-py-") as d:
            with ebony.DB.open(d) as db:
                val = b"x" * 4096
                for i in range(200):
                    db.put(f"m{i:04d}".encode(), val)
                keys = [f"m{i:04d}".encode() for i in range(200)]

                def rss_kib() -> int:
                    # Linux 用 /proc，macOS 用 ru_maxrss（单位是字节）
                    if os.path.exists("/proc/self/status"):
                        with open("/proc/self/status") as f:
                            for line in f:
                                if line.startswith("VmRSS:"):
                                    return int(line.split()[1])
                        return 0
                    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024

                # 预热，让分配器稳定下来
                for _ in range(50):
                    for k in keys:
                        db.get(k)
                    db.multi_get(keys)
                gc.collect()
                before = rss_kib()

                for _ in range(300):
                    for k in keys:
                        db.get(k)
                    db.multi_get(keys)
                gc.collect()
                after = rss_kib()

                # 300 轮 × 200 键 × 2 条路径 × 4KB ≈ 480MB 若真漏，必然爆。
                # 允许 32MiB 的分配器抖动。
                growth = after - before
                self.assertLess(
                    growth, 32 * 1024,
                    f"反复调用后 RSS 增长 {growth} KiB（疑似未释放 C 侧内存）",
                )


if __name__ == "__main__":
    unittest.main(verbosity=2)
