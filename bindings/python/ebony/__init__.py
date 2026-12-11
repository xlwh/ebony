"""Ebony 嵌入式 KV 引擎的 Python 绑定（ctypes over C ABI）。

# 为什么是 ctypes 而不是 PyO3

- 零构建步骤：不需要 maturin，不需要为每个 Python 版本出 wheel；
- **直接检验 C ABI 本身**（PyO3 会绕过 C ABI 直接调 Rust，测不到封装层）；
- 任意 Python 3 可用。

`ctypes.CDLL` 在调用期间**默认释放 GIL**（只有 `PyDLL` 会持有），所以阻塞的
`get` / 扫描不会卡住其他 Python 线程。

# 批量优先

FFI 调用开销典型 50–200ns/次。点查命中 ~10µs 时无所谓，但**负查询只有 ~0.2µs**，
逐条调用会占 20% 以上。因此主路径是批量接口：

    db.write_batch([...])     而不是 for k in keys: db.put(k, v)
    db.multi_get(keys)        而不是 for k in keys: db.get(k)
    with db.cursor() as c: c.next_batch(n)   而不是一次性全量 scan

# 内存

所有返回值都是 Python `bytes` 副本，C 侧内存在返回前已由本层释放。
调用方不需要（也不能）手动 free 任何东西。
"""

from __future__ import annotations

import ctypes
import os
import sys
from ctypes import (
    POINTER,
    Structure,
    byref,
    c_char_p,
    c_int32,
    c_size_t,
    c_uint8,
    c_uint32,
    c_void_p,
)
from typing import Iterator, List, Optional, Sequence, Tuple

__all__ = [
    "ABI_VERSION",
    "Error",
    "ErrorCode",
    "DB",
    "Cursor",
    "Op",
    "KV",
    "abi_version",
    "engine_version",
]

ABI_VERSION = 1

# 错误码（与 capi/ebony.h 的 enum 一一对应；只增不改、永不复用）
OK = 0
ERR_IO = 1
ERR_MANIFEST = 2
ERR_WAL = 3
ERR_SST = 4
ERR_VLOG = 5
ERR_COMPACTION = 6
ERR_CORRUPT = 7
ERR_INVALID_OPTIONS = 8
ERR_READ_ONLY = 9
ERR_STALLED = 10
ERR_INTERNAL_PANIC = 11


class ErrorCode:
    """错误码常量（与 C 头文件一致）。"""

    OK = OK
    IO = ERR_IO
    MANIFEST = ERR_MANIFEST
    WAL = ERR_WAL
    SST = ERR_SST
    VLOG = ERR_VLOG
    COMPACTION = ERR_COMPACTION
    CORRUPT = ERR_CORRUPT
    INVALID_OPTIONS = ERR_INVALID_OPTIONS
    READ_ONLY = ERR_READ_ONLY
    STALLED = ERR_STALLED
    INTERNAL_PANIC = ERR_INTERNAL_PANIC


class Error(Exception):
    """C ABI 错误码的 Python 表示。"""

    def __init__(self, code: int, message: str) -> None:
        super().__init__(f"ebony: code={code} {message}")
        self.code = code
        self.message = message

    @property
    def retryable(self) -> bool:
        """写入被水位拒绝时可以重试（目前只有这一种）。"""
        return self.code == ERR_STALLED


# ----------------------------------------------------------------- 结构体


class _CError(Structure):
    _fields_ = [("code", c_int32), ("message", c_char_p)]


class _CSlice(Structure):
    _fields_ = [("ptr", POINTER(c_uint8)), ("len", c_size_t)]


class _CKv(Structure):
    _fields_ = [
        ("key", POINTER(c_uint8)),
        ("key_len", c_size_t),
        ("value", POINTER(c_uint8)),
        ("value_len", c_size_t),
    ]


class _COp(Structure):
    _fields_ = [
        ("key", POINTER(c_uint8)),
        ("key_len", c_size_t),
        ("value", POINTER(c_uint8)),
        ("value_len", c_size_t),
        ("is_delete", c_uint8),
    ]


# ----------------------------------------------------------------- 加载库


def _candidates() -> List[str]:
    here = os.path.dirname(os.path.abspath(__file__))
    # bindings/python/ebony -> 仓库根
    root = os.path.abspath(os.path.join(here, "..", "..", ".."))
    names = (
        ["libebony.dylib", "libebony.so", "ebony.dll"]
        if sys.platform != "linux"
        else ["libebony.so", "libebony.dylib"]
    )
    out: List[str] = []
    env = os.environ.get("EBONY_LIB")
    if env:
        out.append(env)
    for profile in ("release", "debug"):
        for n in names:
            out.append(os.path.join(root, "target", profile, n))
    for n in names:
        out.append(os.path.join(here, n))
    return out


def _load() -> ctypes.CDLL:
    tried = []
    for p in _candidates():
        tried.append(p)
        if os.path.exists(p):
            return ctypes.CDLL(p)
    raise OSError(
        "找不到 Ebony 动态库。请先运行 ./scripts/build-capi.sh，"
        "或用环境变量 EBONY_LIB 指定路径。已尝试：\n  " + "\n  ".join(tried)
    )


_lib = _load()

_lib.ebony_abi_version.restype = c_uint32
_lib.ebony_abi_version.argtypes = []

_lib.ebony_version.restype = c_char_p
_lib.ebony_version.argtypes = []

_lib.ebony_db_open.restype = c_void_p
_lib.ebony_db_open.argtypes = [
    POINTER(c_uint8),
    c_size_t,
    c_int32,
    c_size_t,
    POINTER(_CError),
]

_lib.ebony_db_free.restype = None
_lib.ebony_db_free.argtypes = [c_void_p, POINTER(_CError)]

_lib.ebony_put.restype = c_int32
_lib.ebony_put.argtypes = [
    c_void_p,
    POINTER(c_uint8),
    c_size_t,
    POINTER(c_uint8),
    c_size_t,
    POINTER(_CError),
]

_lib.ebony_delete.restype = c_int32
_lib.ebony_delete.argtypes = [c_void_p, POINTER(c_uint8), c_size_t, POINTER(_CError)]

_lib.ebony_write_batch.restype = c_int32
_lib.ebony_write_batch.argtypes = [
    c_void_p,
    POINTER(_COp),
    c_size_t,
    POINTER(_CError),
]

_lib.ebony_get.restype = c_int32
_lib.ebony_get.argtypes = [
    c_void_p,
    POINTER(c_uint8),
    c_size_t,
    POINTER(POINTER(c_uint8)),
    POINTER(c_size_t),
    POINTER(c_int32),
    POINTER(_CError),
]

_lib.ebony_multi_get.restype = c_int32
_lib.ebony_multi_get.argtypes = [
    c_void_p,
    POINTER(_CSlice),
    c_size_t,
    POINTER(_CKv),
    POINTER(_CError),
]

_lib.ebony_cursor_new.restype = c_void_p
_lib.ebony_cursor_new.argtypes = [
    c_void_p,
    POINTER(c_uint8),
    c_size_t,
    POINTER(c_uint8),
    c_size_t,
    POINTER(_CError),
]

_lib.ebony_cursor_next_n.restype = c_int32
_lib.ebony_cursor_next_n.argtypes = [
    c_void_p,
    c_size_t,
    POINTER(POINTER(_CKv)),
    POINTER(c_size_t),
    POINTER(_CError),
]

_lib.ebony_cursor_is_done.restype = c_int32
_lib.ebony_cursor_is_done.argtypes = [c_void_p]

_lib.ebony_cursor_free.restype = None
_lib.ebony_cursor_free.argtypes = [c_void_p]

_lib.ebony_flush.restype = c_int32
_lib.ebony_flush.argtypes = [c_void_p, POINTER(_CError)]

_lib.ebony_bytes_free.restype = None
_lib.ebony_bytes_free.argtypes = [POINTER(c_uint8), c_size_t]

_lib.ebony_kv_array_free.restype = None
_lib.ebony_kv_array_free.argtypes = [POINTER(_CKv), c_size_t]

_lib.ebony_error_free.restype = None
_lib.ebony_error_free.argtypes = [POINTER(_CError)]


# ----------------------------------------------------------------- 工具


def abi_version() -> int:
    """库的 ABI 版本（应与本模块的 ABI_VERSION 一致）。"""
    return int(_lib.ebony_abi_version())


def engine_version() -> str:
    """引擎语义版本。"""
    v = _lib.ebony_version()
    return v.decode() if v else ""


def _check_abi() -> None:
    got = abi_version()
    if got != ABI_VERSION:
        raise Error(
            ERR_INVALID_OPTIONS, f"ABI 版本不匹配：库={got} 绑定={ABI_VERSION}"
        )


def _ptr(b: bytes) -> Tuple[Optional[POINTER(c_uint8)], Optional[c_char_p]]:
    """把 bytes 转成 `POINTER(c_uint8)`，同时返回 keepalive。

    ctypes 的 `c_char_p(b)` 持有对 `b` 的引用，因此在调用期间底层缓冲不会被回收；
    调用方必须把 keepalive 保持到调用结束（否则就是悬垂指针）。
    空 bytes 返回 `(None, None)`，C 侧按 `len == 0` 处理。
    """
    if not b:
        return None, None
    holder = c_char_p(b)
    return ctypes.cast(holder, POINTER(c_uint8)), holder


class _Err:
    """一次调用用的错误出参，用完必须 free。"""

    __slots__ = ("c",)

    def __init__(self) -> None:
        self.c = _CError()

    def raise_if(self, code: int) -> None:
        if code == OK:
            return
        msg = ""
        if self.c.message is not None:
            msg = self.c.message.decode(errors="replace")
        _lib.ebony_error_free(byref(self.c))
        raise Error(code, msg)

    def raise_stored(self) -> None:
        """按 **C 侧写回的** 错误码抛出（0 表示成功）。

        为什么不能用自造的常量：`ebony_db_open` / `ebony_cursor_new` 失败时
        返回值是 NULL，真实原因只在 `err` 结构体里。若拿一个"兜底码"去抛，
        调用方看到的是 `INTERNAL_PANIC`，而真实原因（例如 IO）被掩盖 ——
        这正是 DD-084 修掉的那类错误。
        """
        code = int(self.c.code)
        if code == OK:
            self.free()
            return
        msg = ""
        if self.c.message is not None:
            msg = self.c.message.decode(errors="replace")
        _lib.ebony_error_free(byref(self.c))
        raise Error(code, msg)

    def free(self) -> None:
        if self.c.message is not None:
            _lib.ebony_error_free(byref(self.c))


# ----------------------------------------------------------------- 数据类型


class Op:
    """一次写操作。`delete=True` 时忽略 `value`。"""

    __slots__ = ("key", "value", "delete")

    def __init__(self, key: bytes, value: bytes = b"", delete: bool = False) -> None:
        self.key = key
        self.value = value
        self.delete = delete

    def __repr__(self) -> str:  # pragma: no cover - 便于调试
        kind = "del" if self.delete else "put"
        return f"Op({kind} {self.key!r})"


class KV:
    """游标返回的一个键值对。"""

    __slots__ = ("key", "value")

    def __init__(self, key: bytes, value: bytes) -> None:
        self.key = key
        self.value = value

    def __iter__(self) -> Iterator[bytes]:
        yield self.key
        yield self.value

    def __repr__(self) -> str:  # pragma: no cover
        return f"KV({self.key!r}, {len(self.value)} bytes)"


# ----------------------------------------------------------------- DB


class DB:
    """一个打开的数据库。**可被多个线程使用**（内部读并发 + 单写者串行）。

    支持 `with` 语句（退出时自动 close）。
    """

    __slots__ = ("_ptr",)

    def __init__(self, ptr: int) -> None:
        self._ptr = ptr

    # -- 打开/关闭 --

    @classmethod
    def open(
        cls,
        path: str,
        *,
        sync_writes: bool = False,
        write_buffer_bytes: int = 0,
    ) -> "DB":
        """打开（或创建）`path` 下的数据库。

        `sync_writes=True` 时每次写都 fsync（掉电不丢已 ack 数据，但慢得多）。
        """
        _check_abi()
        raw = path.encode()
        p, keep = _ptr(raw)
        err = _Err()
        h = _lib.ebony_db_open(
            p, c_size_t(len(raw)), c_int32(1 if sync_writes else 0),
            c_size_t(write_buffer_bytes), byref(err.c),
        )
        del keep  # 调用已返回，缓冲可以释放
        if not h:
            # 失败：真实原因只在 err 里，必须按 C 侧写回的码抛出（DD-084）。
            err.raise_stored()
            raise Error(ERR_INTERNAL_PANIC, "打开失败但没有错误码（C 侧未写 err）")
        err.free()
        return cls(h)

    def close(self) -> None:
        """关闭数据库。可重复调用。"""
        if self._ptr:
            err = _Err()
            _lib.ebony_db_free(self._ptr, byref(err.c))
            self._ptr = 0
            err.raise_if(0 if err.c.code == 0 else int(err.c.code))

    def __enter__(self) -> "DB":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:  # pragma: no cover - 兜底
        try:
            self.close()
        except Exception:
            pass

    def _handle(self) -> c_void_p:
        if not self._ptr:
            raise Error(ERR_INVALID_OPTIONS, "数据库已关闭")
        return c_void_p(self._ptr)

    # -- 写 --

    def put(self, key: bytes, value: bytes) -> None:
        """写入单个键值（便利接口；批量请用 `write_batch`）。"""
        kp, kk = _ptr(key)
        vp, vk = _ptr(value)
        err = _Err()
        rc = _lib.ebony_put(
            self._handle(), kp, c_size_t(len(key)), vp, c_size_t(len(value)),
            byref(err.c),
        )
        del kk, vk
        err.raise_if(int(rc))

    def delete(self, key: bytes) -> None:
        """删除单个键。"""
        kp, kk = _ptr(key)
        err = _Err()
        rc = _lib.ebony_delete(self._handle(), kp, c_size_t(len(key)), byref(err.c))
        del kk
        err.raise_if(int(rc))

    def write_batch(self, ops: Sequence[Op]) -> None:
        """**批量写入（推荐）**：一次 FFI 调用完成多条写。

        整个批次在引擎侧是一次 WAL 追加，但**不保证原子可见性**（读者可能看到
        批次的一部分）—— 与设计文档 12 篇 §2.1 的口径一致。
        """
        if not ops:
            return
        n = len(ops)
        arr = (_COp * n)()
        keeps: List[object] = []
        for i, op in enumerate(ops):
            kp, kk = _ptr(op.key)
            arr[i].key = kp
            arr[i].key_len = c_size_t(len(op.key))
            keeps.append(kk)
            if op.delete:
                arr[i].is_delete = 1
                arr[i].value = None
                arr[i].value_len = c_size_t(0)
            else:
                vp, vk = _ptr(op.value)
                arr[i].value = vp
                arr[i].value_len = c_size_t(len(op.value))
                keeps.append(vk)
        err = _Err()
        rc = _lib.ebony_write_batch(self._handle(), arr, c_size_t(n), byref(err.c))
        del keeps
        err.raise_if(int(rc))

    # -- 读 --

    def get(self, key: bytes) -> Optional[bytes]:
        """读取单个键。不存在返回 `None`。"""
        kp, kk = _ptr(key)
        out_val = POINTER(c_uint8)()
        out_len = c_size_t(0)
        out_found = c_int32(0)
        err = _Err()
        rc = _lib.ebony_get(
            self._handle(), kp, c_size_t(len(key)),
            byref(out_val), byref(out_len), byref(out_found), byref(err.c),
        )
        del kk
        err.raise_if(int(rc))
        if not out_found.value:
            return None
        data = ctypes.string_at(out_val, out_len.value)
        _lib.ebony_bytes_free(out_val, out_len)
        return data

    def multi_get(self, keys: Sequence[bytes]) -> List[Optional[bytes]]:
        """**批量读取（推荐）**：返回与 `keys` 一一对应的列表，未命中为 `None`。"""
        if not keys:
            return []
        n = len(keys)
        slices = (_CSlice * n)()
        keeps: List[object] = []
        for i, k in enumerate(keys):
            kp, kk = _ptr(k)
            slices[i].ptr = kp
            slices[i].len = c_size_t(len(k))
            keeps.append(kk)
        out = (_CKv * n)()
        err = _Err()
        rc = _lib.ebony_multi_get(self._handle(), slices, c_size_t(n), out, byref(err.c))
        if rc != OK:
            # 出错时可能有部分 value 已分配，逐个归还避免泄漏。
            for kv in out:
                if kv.value:
                    _lib.ebony_bytes_free(kv.value, kv.value_len)
            err.raise_if(int(rc))
        res: List[Optional[bytes]] = []
        for kv in out:
            if not kv.value:
                res.append(None)
            else:
                res.append(ctypes.string_at(kv.value, kv.value_len))
                _lib.ebony_bytes_free(kv.value, kv.value_len)
        del keeps
        return res

    # -- 游标 --

    def cursor(self, lo: Optional[bytes] = None, hi: Optional[bytes] = None) -> "Cursor":
        """创建 `[lo, hi)` 的流式游标。`None` 表示该端不设界。"""
        lp, lk = _ptr(lo or b"")
        hp, hk = _ptr(hi or b"")
        err = _Err()
        h = _lib.ebony_cursor_new(
            self._handle(), lp, c_size_t(len(lo or b"")), hp, c_size_t(len(hi or b"")),
            byref(err.c),
        )
        del lk, hk
        if not h:
            # 同 open：按 C 侧写回的码抛出，不要用兜底码掩盖真实原因。
            err.raise_stored()
            raise Error(ERR_INTERNAL_PANIC, "创建游标失败但没有错误码（C 侧未写 err）")
        err.free()
        return Cursor(h)

    def scan(self, batch: int = 256) -> Iterator[KV]:
        """全库流式迭代（内部用游标分批）。大范围请直接用 `cursor()`。"""
        with self.cursor() as c:
            while True:
                part = c.next_batch(batch)
                if not part:
                    return
                for kv in part:
                    yield kv

    # -- 维护 --

    def flush(self) -> None:
        """把当前 memtable 落成 L0 SST。"""
        err = _Err()
        rc = _lib.ebony_flush(self._handle(), byref(err.c))
        err.raise_if(int(rc))


class Cursor:
    """流式扫描游标。

    **非线程安全**，且必须在所属 `DB` 关闭之前 close（支持 `with`）。
    峰值内存与批大小成正比，与区间大小无关。
    """

    __slots__ = ("_ptr",)

    def __init__(self, ptr: int) -> None:
        self._ptr = ptr

    def next_batch(self, n: int = 256) -> List[KV]:
        """取下一批（最多 `n` 条）。返回空列表表示已扫完。"""
        if not self._ptr:
            return []
        if n < 1:
            n = 1
        kvs = POINTER(_CKv)()
        cnt = c_size_t(0)
        err = _Err()
        rc = _lib.ebony_cursor_next_n(
            self._ptr, c_size_t(n), byref(kvs), byref(cnt), byref(err.c)
        )
        err.raise_if(int(rc))
        if cnt.value == 0:
            return []
        out: List[KV] = []
        for i in range(cnt.value):
            kv = kvs[i]
            out.append(
                KV(
                    ctypes.string_at(kv.key, kv.key_len),
                    ctypes.string_at(kv.value, kv.value_len),
                )
            )
        _lib.ebony_kv_array_free(kvs, cnt)
        return out

    @property
    def done(self) -> bool:
        """是否已扫完（不消耗数据）。"""
        return not self._ptr or bool(_lib.ebony_cursor_is_done(self._ptr))

    def close(self) -> None:
        """释放游标。可重复调用。"""
        if self._ptr:
            _lib.ebony_cursor_free(self._ptr)
            self._ptr = 0

    def __enter__(self) -> "Cursor":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:  # pragma: no cover - 兜底
        try:
            self.close()
        except Exception:
            pass
