//! C ABI（M1）：多语言接入的唯一底层接口。
//!
//! # 为什么是 C ABI
//!
//! Go（cgo）、Java（Panama / JNI）、Python（ctypes / cffi / PyO3）、C#（P/Invoke）、
//! Ruby（FFI）都能消费 C ABI。写一层 C ABI + 各语言薄封装，比给每种语言写一套
//! 原生绑定省一个数量级的工作量。
//!
//! # 三条铁律
//!
//! 1. **panic 绝不跨边界**：每个 `extern "C"` 入口都用 `catch_unwind` 兜住，
//!    失败时返回 [`ErrorCode::InternalPanic`] 而不是让宿主进程崩溃。
//! 2. **跨边界内存一律由 Rust 分配、Rust 释放**：调用方只能通过 `ebony_*_free`
//!    归还，绝不能用自己那套分配器去 `free` Rust 的指针（分配器不同 = UB）。
//! 3. **不传 Rust 类型**：只用 `#[repr(C)]` 结构与不透明句柄。`Options` 有 24 个
//!    字段，做成 `repr(C)` 结构就是 ABI 陷阱（加字段即破坏兼容）⇒ 用标量参数。
//!
//! # 为什么是 batch-first
//!
//! FFI 调用开销典型 50–200ns/次。点查命中 9.7µs 时占比 1–2% 无所谓，但**负查询
//! 只有 0.7µs**，逐条调用的开销占 15–30%。所以本层提供 `ebony_write_batch` /
//! `ebony_multi_get` / `ebony_cursor_next_n`，**并且刻意不提供"逐条批量循环"的
//! 便利函数** —— 避免调用方顺手写成 `for k in keys { get(k) }`。
//!
//! # 线程安全
//!
//! [`Db`] 可跨线程使用（内部 `RwLock`，读并发）。但**同一个 `EbonyDb*` 的
//! `ebony_db_free` 必须在其所有其他调用都返回之后再调** —— 句柄释放后指针即失效。

use crate::{Error, ErrorCode, Options, WriteOp, DB};
use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;

/// ABI 版本。**不兼容变更必须递增**，绑定侧应在启动时校验。
pub const ABI_VERSION: u32 = 1;

/// C 侧错误出参。`message` 由 Rust 分配，必须用 [`ebony_error_free`] 归还。
#[repr(C)]
#[derive(Debug)]
pub struct EbonyError {
    /// 见 `ErrorCode`（1~10 为引擎错误，11 = 边界 panic）。
    pub code: c_int,
    /// NUL 结尾的错误描述；成功时为 null。
    pub message: *mut c_char,
}

/// C 侧的一段字节（入参用）。不拥有内存。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbonySlice {
    pub ptr: *const u8,
    pub len: usize,
}

/// C 侧的一个键值对（出参用）。内存由 Rust 分配，必须用 [`ebony_kv_array_free`]。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbonyKv {
    pub key: *mut u8,
    pub key_len: usize,
    pub value: *mut u8,
    pub value_len: usize,
}

/// C 侧的一次写操作。`is_delete != 0` 时忽略 `value`。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbonyOp {
    pub key: *const u8,
    pub key_len: usize,
    pub value: *const u8,
    pub value_len: usize,
    pub is_delete: u8,
}

/// 不透明数据库句柄。
pub struct EbonyDb {
    db: DB,
}

/// 不透明游标句柄。
///
/// 只保存 `(lo, hi, after)` 三个字节串，每批调用
/// [`DB::scan_page_from`] 重新定位 —— 因此**没有生命周期问题**，也不需要
/// 在 FFI 层做 transmute（那是最容易写出 UB 的地方）。
pub struct EbonyCursor {
    db: *const EbonyDb,
    /// 创建游标时的扫描快照：文件集合与 memtable 身份都冻结（DD-083）。
    snapshot: crate::ScanSnapshot,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    done: bool,
}

// ---------------------------------------------------------------------------
// 内部工具
// ---------------------------------------------------------------------------

/// 把 `Vec<u8>` 交给 C（`Box<[u8]>` 没有额外容量，回收时长度精确匹配）。
fn into_raw_bytes(v: Vec<u8>) -> (*mut u8, usize) {
    let boxed: Box<[u8]> = v.into_boxed_slice();
    let len = boxed.len();
    (Box::into_raw(boxed) as *mut u8, len)
}

/// 归还 [`into_raw_bytes`] 产生的内存。
///
/// # Safety
///
/// `p` 必须是 [`into_raw_bytes`] 返回的指针，且 `len` 必须是同一次返回的长度；
/// 同一指针只能归还一次。
unsafe fn free_raw_bytes(p: *mut u8, len: usize) {
    if p.is_null() {
        return;
    }
    // `slice_from_raw_parts_mut` 只构造裸切片指针、不解引用，因此无需 unsafe。
    let slice = std::ptr::slice_from_raw_parts_mut(p, len);
    // SAFETY: 调用方契约保证 `p` 来自 `Box<[u8]>::into_raw` 且 `len` 与之一致，
    // 因此 `slice` 指向一个由 Box 拥有的、长度为 `len` 的有效切片。
    drop(unsafe { Box::from_raw(slice) });
}

/// 写错误出参（`err` 可为 null，表示调用方不关心详情）。
fn write_error(err: *mut EbonyError, code: i32, message: &str) {
    if err.is_null() {
        return;
    }
    // 先把旧 message 清掉，避免调用方重复使用同一个结构体时泄漏。
    // SAFETY: `err` 非空（上面已判），且调用方契约保证它是有效的 `EbonyError`。
    unsafe {
        let slot = &mut *err;
        if !slot.message.is_null() {
            // SAFETY: 契约要求 `message` 要么是 null，要么来自本模块的 `CString::into_raw`。
            drop(CString::from_raw(slot.message));
        }
        slot.code = code;
        slot.message = match CString::new(message.replace('\0', " ")) {
            Ok(c) => c.into_raw(),
            Err(_) => ptr::null_mut(),
        };
    }
}

/// 统一边界：`catch_unwind` + 错误写回。
///
/// 返回 `Ok(T)` 表示成功；`Err(code)` 表示已把详情写进 `err`。
fn guard<T, F>(err: *mut EbonyError, f: F) -> Result<T, c_int>
where
    F: FnOnce() -> Result<T, Error>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            let code = e.code().as_i32();
            write_error(err, code, &e.to_string());
            Err(code)
        }
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "Rust panic（无法取出消息）".to_string()
            };
            let code = ErrorCode::InternalPanic.as_i32();
            write_error(err, code, &format!("内部 panic 已被兜住: {msg}"));
            Err(code)
        }
    }
}

/// 校验并解引用数据库句柄。
///
/// # Safety
///
/// `db` 若为 null 会被拒绝；非 null 时必须指向一个仍然有效的 `EbonyDb`。
unsafe fn db_ref<'a>(db: *mut EbonyDb) -> Result<&'a EbonyDb, Error> {
    if db.is_null() {
        return Err(Error::InvalidOptions("db 句柄为 null".into()));
    }
    // SAFETY: 调用方契约保证非 null 时指向有效句柄。
    Ok(unsafe { &*db })
}

/// 把 `EbonySlice` 读成 `&[u8]`。
///
/// # Safety
///
/// `s.ptr` 必须指向至少 `s.len` 个可读字节，或在 `s.len == 0` 时为 null。
unsafe fn slice_ref<'a>(s: &EbonySlice) -> &'a [u8] {
    if s.len == 0 || s.ptr.is_null() {
        return &[];
    }
    // SAFETY: 调用方契约保证 `ptr` 至少 `len` 字节可读。
    unsafe { std::slice::from_raw_parts(s.ptr, s.len) }
}

// ---------------------------------------------------------------------------
// 版本与错误
// ---------------------------------------------------------------------------

/// ABI 版本号。绑定侧应在启动时校验它是否与编译期头文件一致。
#[no_mangle]
pub extern "C" fn ebony_abi_version() -> u32 {
    ABI_VERSION
}

/// 引擎语义版本（静态字符串，**不需要**释放）。
#[no_mangle]
pub extern "C" fn ebony_version() -> *const c_char {
    // 用 NUL 结尾的静态字节串，避免每次调用都分配。
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

/// 归还 [`EbonyError`] 里的 message。可对全零结构体调用（幂等）。
///
/// # Safety
///
/// `err` 必须指向一个有效的 `EbonyError`（或为 null）。
#[no_mangle]
pub unsafe extern "C" fn ebony_error_free(err: *mut EbonyError) {
    if err.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `err` 有效。
    unsafe {
        let slot = &mut *err;
        if !slot.message.is_null() {
            // SAFETY: `message` 来自本模块的 `CString::into_raw`。
            drop(CString::from_raw(slot.message));
            slot.message = ptr::null_mut();
        }
        slot.code = 0;
    }
}

/// 归还 [`into_raw_bytes`] 产生的字节缓冲。
///
/// # Safety
///
/// `p`/`len` 必须来自本库的返回值，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_bytes_free(p: *mut u8, len: usize) {
    // SAFETY: 由调用方契约保证。
    unsafe { free_raw_bytes(p, len) };
}

/// 归还 [`ebony_cursor_next_n`] 返回的 KV 数组（连同其中每个 key/value）。
///
/// # Safety
///
/// `kvs`/`n` 必须来自 `ebony_cursor_next_n` 的返回值，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_kv_array_free(kvs: *mut EbonyKv, n: usize) {
    if kvs.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `kvs` 来自 `Box<[EbonyKv]>::into_raw`，长度为 `n`。
    let boxed: Box<[EbonyKv]> =
        unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(kvs, n)) };
    for kv in boxed.iter() {
        // SAFETY: 每个字段都来自 `into_raw_bytes`，长度一一对应。
        unsafe {
            free_raw_bytes(kv.key, kv.key_len);
            free_raw_bytes(kv.value, kv.value_len);
        }
    }
    drop(boxed);
}

// ---------------------------------------------------------------------------
// 打开 / 关闭
// ---------------------------------------------------------------------------

/// 打开数据库。
///
/// 参数用**标量**而不是 `repr(C)` 结构体：`Options` 有 24 个字段，做成结构体后
/// 每加一个字段都要破一次 ABI。标量参数可以只增不改（新增参数走
/// `ebony_db_open_v2` 这类新符号）。
///
/// `dir` 是 UTF-8 路径（不需要 NUL 结尾，长度由 `dir_len` 给出）。
/// `sync_writes != 0` 表示每次写都 fsync（掉电不丢已 ack 数据，但慢得多）。
///
/// # Safety
///
/// `dir` 必须指向至少 `dir_len` 个可读字节；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_db_open(
    dir: *const u8,
    dir_len: usize,
    sync_writes: c_int,
    write_buffer_bytes: usize,
    err: *mut EbonyError,
) -> *mut EbonyDb {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `dir` 至少 `dir_len` 字节可读。
        let raw = unsafe { std::slice::from_raw_parts(dir, dir_len) };
        let path = std::str::from_utf8(raw)
            .map_err(|e| Error::InvalidOptions(format!("路径不是合法 UTF-8: {e}")))?;
        let mut o = Options::new(PathBuf::from(path));
        o.sync_writes = sync_writes != 0;
        if write_buffer_bytes > 0 {
            o.write_buffer_bytes = write_buffer_bytes;
        }
        Ok(Box::into_raw(Box::new(EbonyDb { db: DB::open(o)? })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 打开数据库（v2：多了 vLog 相关参数）。
///
/// **为什么新增符号而不是改 `ebony_db_open`**：改老符号会破坏已发布的 ABI。
/// 按 `capi/ebony.h` 的纪律，加参数一律走 `_v2` 新符号，老符号保留并委托。
///
/// `vlog_enabled != 0` 时才真正启用 KV 分离（大 value 进 vLog 段）。
/// **这一点很重要**：默认是关闭的，等于所有非 Rust 语言此前都跑在"值内联"路径上，
/// 用不到 WiscKey 设计（DD-087 调查时发现）。
///
/// # Safety
///
/// `dir` 必须指向至少 `dir_len` 个可读字节；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_db_open_v2(
    dir: *const u8,
    dir_len: usize,
    sync_writes: c_int,
    write_buffer_bytes: usize,
    vlog_enabled: c_int,
    inline_max_bytes: usize,
    err: *mut EbonyError,
) -> *mut EbonyDb {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `dir` 至少 `dir_len` 字节可读。
        let raw = unsafe { std::slice::from_raw_parts(dir, dir_len) };
        let path = std::str::from_utf8(raw)
            .map_err(|e| Error::InvalidOptions(format!("路径不是合法 UTF-8: {e}")))?;
        let mut o = Options::new(PathBuf::from(path));
        o.sync_writes = sync_writes != 0;
        if write_buffer_bytes > 0 {
            o.write_buffer_bytes = write_buffer_bytes;
        }
        o.vlog_enabled = vlog_enabled != 0;
        if inline_max_bytes > 0 {
            o.inline_max_bytes = inline_max_bytes;
        }
        Ok(Box::into_raw(Box::new(EbonyDb { db: DB::open(o)? })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 关闭并归还句柄。失败时仍会释放句柄（避免泄漏），但错误会写进 `err`。
///
/// # Safety
///
/// `db` 必须来自 `ebony_db_open`，且**之后不得再使用**（包括其它线程）。
#[no_mangle]
pub unsafe extern "C" fn ebony_db_free(db: *mut EbonyDb, err: *mut EbonyError) {
    if db.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `db` 来自 `Box::into_raw` 且只归还一次。
    let boxed = unsafe { Box::from_raw(db) };
    let r = guard(err, || boxed.db.close());
    // 无论 close 成功与否，`boxed` 都已在此作用域结束时释放。
    let _ = r;
}

// ---------------------------------------------------------------------------
// 写
// ---------------------------------------------------------------------------

/// 单条写入（**仅为便利**；批量场景请用 [`ebony_write_batch`]）。
///
/// # Safety
///
/// `key`/`value` 必须分别指向至少 `key_len`/`value_len` 个可读字节。
#[no_mangle]
pub unsafe extern "C" fn ebony_put(
    db: *mut EbonyDb,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证指针可读。
        let (k, v) = unsafe {
            (
                std::slice::from_raw_parts(key, key_len),
                std::slice::from_raw_parts(value, value_len),
            )
        };
        // SAFETY: 调用方契约保证 `db` 在调用期间有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.put(k, v)
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 单条删除。
///
/// # Safety
///
/// `key` 必须指向至少 `key_len` 个可读字节；`db` 必须有效。
#[no_mangle]
pub unsafe extern "C" fn ebony_delete(
    db: *mut EbonyDb,
    key: *const u8,
    key_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证指针可读。
        let k = unsafe { std::slice::from_raw_parts(key, key_len) };
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.delete(k)
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// **批量写入**（推荐的写入入口）。
///
/// 一次 FFI 调用完成 N 条写，把调用开销摊薄到可忽略。
///
/// # Safety
///
/// `ops` 必须指向至少 `n` 个有效的 `EbonyOp`，其中每个指针都要满足各自长度。
#[no_mangle]
pub unsafe extern "C" fn ebony_write_batch(
    db: *mut EbonyDb,
    ops: *const EbonyOp,
    n: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if n == 0 {
            return Ok(());
        }
        // SAFETY: 调用方契约保证 `ops` 有 `n` 个元素。
        let raw = unsafe { std::slice::from_raw_parts(ops, n) };
        let mut batch: Vec<WriteOp> = Vec::with_capacity(n);
        for op in raw {
            // SAFETY: 调用方契约保证每个指针可读。
            let k = unsafe { std::slice::from_raw_parts(op.key, op.key_len) };
            if op.is_delete != 0 {
                batch.push((k.to_vec(), None));
            } else {
                // SAFETY: 同上。
                let v = unsafe { std::slice::from_raw_parts(op.value, op.value_len) };
                batch.push((k.to_vec(), Some(v.to_vec())));
            }
        }
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.write(&batch)
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 读
// ---------------------------------------------------------------------------

/// 单条读取。`*out_found = 0` 表示不存在（此时 `*out_val` 为 null）。
///
/// 找到时 `*out_val` 由 Rust 分配，必须用 [`ebony_bytes_free`] 归还。
///
/// # Safety
///
/// `db` 有效；`out_val`/`out_len`/`out_found` 必须指向可写的对应类型。
#[no_mangle]
pub unsafe extern "C" fn ebony_get(
    db: *mut EbonyDb,
    key: *const u8,
    key_len: usize,
    out_val: *mut *mut u8,
    out_len: *mut usize,
    out_found: *mut c_int,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证指针可读。
        let k = unsafe { std::slice::from_raw_parts(key, key_len) };
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let got = h.db.get(k)?;
        // SAFETY: 调用方契约保证三个出参可写。
        unsafe {
            match got {
                Some(v) => {
                    let (p, len) = into_raw_bytes(v);
                    *out_val = p;
                    *out_len = len;
                    *out_found = 1;
                }
                None => {
                    *out_val = ptr::null_mut();
                    *out_len = 0;
                    *out_found = 0;
                }
            }
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// **批量读取**（推荐的读取入口）：一次 FFI 调用取 N 个键。
///
/// `out` 由**调用方**分配（`n` 个 `EbonyKv`），本函数只填 `value`/`value_len`：
/// 未找到时 `value` 为 null。`key` 字段留空（调用方本来就知道键）。
/// 每个非空 `value` 都要用 [`ebony_bytes_free`] 归还。
///
/// # Safety
///
/// `keys` 有 `n` 个有效元素；`out` 指向至少 `n` 个可写的 `EbonyKv`。
#[no_mangle]
pub unsafe extern "C" fn ebony_multi_get(
    db: *mut EbonyDb,
    keys: *const EbonySlice,
    n: usize,
    out: *mut EbonyKv,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if n == 0 {
            return Ok(());
        }
        // SAFETY: 调用方契约保证 `keys`/`out` 各有 `n` 个元素。
        let ks = unsafe { std::slice::from_raw_parts(keys, n) };
        // SAFETY: 同上。
        let os = unsafe { std::slice::from_raw_parts_mut(out, n) };
        let mut owned: Vec<&[u8]> = Vec::with_capacity(n);
        for k in ks {
            // SAFETY: 调用方契约保证每个 slice 可读。
            owned.push(unsafe { slice_ref(k) });
        }
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let results = h.db.multi_get(&owned);
        for (i, r) in results.into_iter().enumerate() {
            os[i].key = ptr::null_mut();
            os[i].key_len = 0;
            match r? {
                Some(v) => {
                    let (p, len) = into_raw_bytes(v);
                    os[i].value = p;
                    os[i].value_len = len;
                }
                None => {
                    os[i].value = ptr::null_mut();
                    os[i].value_len = 0;
                }
            }
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 游标（流式扫描）
// ---------------------------------------------------------------------------

/// 创建游标。`lo` 含、`hi` 不含；传 null/0 表示该端不设界。
///
/// 游标只保存三个字节串，**不持有数据库的生命周期**，因此必须保证：
/// **`ebony_cursor_free` 先于 `ebony_db_free`**。
///
/// # Safety
///
/// `db` 有效；`lo`/`hi` 若非空则各指向至少 `lo_len`/`hi_len` 个可读字节。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_new(
    db: *const EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    let r = guard(err, || {
        if db.is_null() {
            return Err(Error::InvalidOptions("db 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证指针可读（长度为 0 时允许 null）。
        let lo_v = unsafe {
            if lo_len == 0 {
                None
            } else {
                Some(std::slice::from_raw_parts(lo, lo_len).to_vec())
            }
        };
        // SAFETY: 同上。
        let hi_v = unsafe {
            if hi_len == 0 {
                None
            } else {
                Some(std::slice::from_raw_parts(hi, hi_len).to_vec())
            }
        };
        // SAFETY: 上面已判 `db` 非空；游标创建时立即取快照，
        // 之后即使有 flush/compaction 也不会改变本次扫描的文件集合。
        let snapshot = unsafe { (*db).db.scan_snapshot() };
        Ok(Box::into_raw(Box::new(EbonyCursor {
            db,
            snapshot,
            lo: lo_v,
            hi: hi_v,
            after: None,
            done: false,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 取下一批（最多 `n` 条）。`*out_n == 0` 表示已扫完。
///
/// `*out_kvs` 由 Rust 分配，必须用 [`ebony_kv_array_free`] 归还。
///
/// # Safety
///
/// `cur` 有效（且其 `db` 仍有效）；`out_kvs`/`out_n` 可写。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_next_n(
    cur: *mut EbonyCursor,
    n: usize,
    out_kvs: *mut *mut EbonyKv,
    out_n: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cur.is_null() {
            return Err(Error::InvalidOptions("cursor 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证 `cur` 有效。
        let c = unsafe { &mut *cur };
        if c.done {
            // SAFETY: 调用方契约保证出参可写。
            unsafe {
                *out_kvs = ptr::null_mut();
                *out_n = 0;
            }
            return Ok(());
        }
        // SAFETY: 游标创建时保证 `db` 有效，且文档要求 cursor 先于 db 释放。
        let h = unsafe { &*c.db };
        let (rows, has_more) = h.db.scan_page_with(
            &c.snapshot,
            c.lo.as_deref(),
            c.after.as_deref(),
            c.hi.as_deref(),
            n.max(1),
        )?;
        if let Some((k, _)) = rows.last() {
            c.after = Some(k.clone());
        }
        if !has_more {
            c.done = true;
        }
        let mut boxed: Vec<EbonyKv> = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            let (kp, klen) = into_raw_bytes(k);
            let (vp, vlen) = into_raw_bytes(v);
            boxed.push(EbonyKv {
                key: kp,
                key_len: klen,
                value: vp,
                value_len: vlen,
            });
        }
        let count = boxed.len();
        let arr = boxed.into_boxed_slice();
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_kvs = Box::into_raw(arr) as *mut EbonyKv;
            *out_n = count;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 游标是否已扫完（不消耗数据，可随时调用）。
///
/// # Safety
///
/// `cur` 必须有效。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_is_done(cur: *const EbonyCursor) -> c_int {
    if cur.is_null() {
        return 1;
    }
    // SAFETY: 调用方契约保证 `cur` 有效。
    unsafe { i32::from((*cur).done) }
}

/// 归还游标句柄。
///
/// # Safety
///
/// `cur` 必须来自 `ebony_cursor_new`，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_free(cur: *mut EbonyCursor) {
    if cur.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `cur` 来自 `Box::into_raw` 且只归还一次。
    drop(unsafe { Box::from_raw(cur) });
}

// ---------------------------------------------------------------------------
// 维护
// ---------------------------------------------------------------------------

/// flush 当前 memtable 到 L0。
///
/// # Safety
///
/// `db` 必须有效。
#[no_mangle]
pub unsafe extern "C" fn ebony_flush(db: *mut EbonyDb, err: *mut EbonyError) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.flush()
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_version_and_version_string() {
        assert_eq!(ebony_abi_version(), 1);
        // SAFETY: `ebony_version` 返回静态字符串指针。
        let p = ebony_version();
        assert!(!p.is_null());
        // SAFETY: 该指针指向本 crate 里的静态 NUL 结尾字节串。
        let s = unsafe { std::ffi::CStr::from_ptr(p) };
        assert_eq!(s.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn error_free_is_idempotent_on_zeroed() {
        let mut e = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        // SAFETY: `e` 是栈上有效的 EbonyError。
        unsafe {
            ebony_error_free(&mut e);
            ebony_error_free(&mut e);
        }
        assert_eq!(e.code, 0);
        assert!(e.message.is_null());
    }

    #[test]
    fn null_handles_are_rejected_without_crash() {
        let mut err = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        // SAFETY: 传 null 句柄，函数内部会拒绝（这是被测行为）。
        let rc = unsafe { ebony_flush(ptr::null_mut(), &mut err) };
        assert_eq!(rc, ErrorCode::InvalidOptions.as_i32());
        // SAFETY: `err.message` 来自本模块的 CString。
        unsafe { ebony_error_free(&mut err) };

        // 游标同样要拒绝 null db。
        let mut err2 = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        // SAFETY: 传 null db，被测行为是返回 null 并写错误。
        let c = unsafe { ebony_cursor_new(ptr::null(), ptr::null(), 0, ptr::null(), 0, &mut err2) };
        assert!(c.is_null());
        assert_eq!(err2.code, ErrorCode::InvalidOptions.as_i32());
        // SAFETY: 同上。
        unsafe { ebony_error_free(&mut err2) };
    }
}
