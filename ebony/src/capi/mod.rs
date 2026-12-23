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
//! `ebony_multi_get` / `ebony_cursor_next_buf`，**并且刻意不提供"逐条批量循环"的
//! 便利函数** —— 避免调用方顺手写成 `for k in keys { get(k) }`。
//!
//! # 线程安全
//!
//! [`Db`] 可跨线程使用（内部 `RwLock`，读并发）。但**同一个 `EbonyDb*` 的
//! `ebony_db_free` 必须在其所有其他调用都返回之后再调** —— 句柄释放后指针即失效。

use crate::{Error, ErrorCode, Options, WriteOp, DB};
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration;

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
    /// 独立读句柄（DD-130）：游标不借 `db`，因此**可以比 `ebony_db_t` 活得久**。
    reader: crate::db::ReadHandle,
    /// 创建游标时的扫描快照：文件集合与 memtable 身份都冻结（DD-083）。
    snapshot: crate::ScanSnapshot,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
    /// 续扫边界：正向是**排他下界**（上一批最大 key），反向是**排他上界**（上一批最小 key）。
    after: Option<Vec<u8>>,
    /// [`ebony_cursor_seek`] 设置的**含**起点（仅正向使用）。
    at: Option<Vec<u8>>,
    /// 反向游标（`ebony_cursor_new_v2` 的 `reverse != 0`）。
    reverse: bool,
    /// key-only 游标（`ebony_cursor_new_v3` / `ebony_snapshot_cursor_new_v2`）：
    /// 只返回值列空、跳过值体读取；必须配 [`ebony_cursor_next_buf_v2`] 使用。
    key_only: bool,
    /// 批量输出的复用缓冲（借用给 C，见 [`ebony_cursor_next_buf`]）。
    buf: Vec<u8>,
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
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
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
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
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

/// 单条写入并设置相对 TTL（毫秒，DD-095）。
///
/// `ttl_ms = 0` 表示"立刻过期"（写入成功但立刻不可见），不是"永不过期"；
/// 永不过期请用 [`ebony_put`]。
///
/// # Safety
///
/// `key`/`value` 各指向至少 `*_len` 个可读字节（长度为 0 时可为 null）；
/// `db` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_put_ttl(
    db: *mut EbonyDb,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
    ttl_ms: u64,
    err: *mut EbonyError,
) -> c_int {
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
    let r = guard(err, || {
        let k = byte_slice(key, key_len, "key")?;
        let v = byte_slice(value, value_len, "value")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.put_with_ttl(k, v, std::time::Duration::from_millis(ttl_ms))
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// **批量写入 + 整批同一个 TTL**（毫秒，DD-095）。
///
/// 逐条不同 TTL 走多次 [`ebony_put_ttl`] 或 Rust 侧 `WriteBatch::put_with_ttl`；
/// 这里只提供最常见的"一批缓存项同一个过期时间"。
///
/// # Safety
///
/// `ops` 指向至少 `n` 个有效的 [`EbonyOp`]；`db` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_write_batch_ttl(
    db: *mut EbonyDb,
    ops: *const EbonyOp,
    n: usize,
    ttl_ms: u64,
    err: *mut EbonyError,
) -> c_int {
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
    let r = guard(err, || {
        if n == 0 {
            return Ok(());
        }
        // SAFETY: 调用方契约保证 `ops` 有 `n` 个元素。
        let raw = unsafe { std::slice::from_raw_parts(ops, n) };
        let ttl = std::time::Duration::from_millis(ttl_ms);
        let mut batch = crate::WriteBatch::new();
        for op in raw {
            let k = byte_slice(op.key, op.key_len, "op.key")?;
            if op.is_delete != 0 {
                batch.delete(k);
            } else {
                let v = byte_slice(op.value, op.value_len, "op.value")?;
                batch.put_with_ttl(k, v, ttl);
            }
        }
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.write_batch(&batch)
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
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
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
// 组提交（F3 / DD-132）
// ---------------------------------------------------------------------------

/// **异步批量写入**：返回即表示已可见、已进页缓存，但**未 fsync**。
///
/// `*out_seqno` 拿到本批的提交 seqno，之后用 [`ebony_wait_durable`] 等它持久化
/// （或由其它同步写 / flush / close 顺带刷掉）。崩溃时最多丢失"尚未被任何一次
/// WAL fsync 覆盖"的批次。
///
/// # Safety
///
/// `ops` 指向至少 `n` 个有效的 [`EbonyOp`]；`out_seqno` 必须可写；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_write_async(
    db: *mut EbonyDb,
    ops: *const EbonyOp,
    n: usize,
    out_seqno: *mut u64,
    err: *mut EbonyError,
) -> c_int {
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
    let r = guard(err, || {
        if n == 0 {
            return Ok(());
        }
        // SAFETY: 调用方契约保证 `ops` 有 `n` 个元素、`out_seqno` 可写。
        let raw = unsafe { std::slice::from_raw_parts(ops, n) };
        let mut batch = crate::WriteBatch::new();
        for op in raw {
            let k = byte_slice(op.key, op.key_len, "op.key")?;
            if op.is_delete != 0 {
                batch.delete(k);
            } else {
                let v = byte_slice(op.value, op.value_len, "op.value")?;
                batch.put(k, v);
            }
        }
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let seqno = h.db.write_async(&batch)?.seqno();
        if !out_seqno.is_null() {
            // SAFETY: 调用方契约保证可写。
            unsafe { *out_seqno = seqno };
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 等到 `seqno` 持久化。
///
/// `timeout_ms < 0` 表示一直等；否则最多等这么多毫秒。
/// 超时不是错误：`*out_done = 0`；DB 已关闭返回 15（`EBONY_ERR_CLOSED`）。
///
/// # Safety
///
/// `db` 有效；`out_done` 必须可写；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_wait_durable(
    db: *mut EbonyDb,
    seqno: u64,
    timeout_ms: i64,
    out_done: *mut u8,
    err: *mut EbonyError,
) -> c_int {
    if let Some(c) = reject_in_callback(err) {
        return c;
    }
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let timeout =
            (timeout_ms >= 0).then(|| std::time::Duration::from_millis(timeout_ms as u64));
        let done = h.db.wait_durable(seqno, timeout)?;
        if !out_done.is_null() {
            // SAFETY: 调用方契约保证可写。
            unsafe { *out_done = done as u8 };
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 当前已持久化的最大 seqno（`seqno <= 它` 的写掉电后可恢复）。
///
/// # Safety
///
/// `db` 有效（null 返回 0）。
#[no_mangle]
pub unsafe extern "C" fn ebony_durable_seqno(db: *const EbonyDb) -> u64 {
    // SAFETY: 调用方契约保证 `db` 有效；null 走保守返回。
    match unsafe { db.as_ref() } {
        Some(h) => h.db.durable_seqno(),
        None => 0,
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

/// 点查并**同时返回过期时刻**（DD-122）。
///
/// `*out_expires_at`：找到且带 TTL 时为绝对过期时刻（unix 毫秒），否则 0；
/// 未找到时（`*out_found == 0`）也为 0。已过期的 key 按"未找到"处理，
/// 与 [`ebony_get`] 语义一致。
///
/// # Safety
///
/// 同 [`ebony_get`]；`out_expires_at` 可写。
#[no_mangle]
pub unsafe extern "C" fn ebony_get_with_expiry(
    db: *mut EbonyDb,
    key: *const u8,
    key_len: usize,
    out_val: *mut *mut u8,
    out_len: *mut usize,
    out_found: *mut c_int,
    out_expires_at: *mut u64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证指针可读。
        let k = unsafe { std::slice::from_raw_parts(key, key_len) };
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let got = h.db.get_with_expiry(k)?;
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            match got {
                Some((v, at)) => {
                    let (p, len) = into_raw_bytes(v);
                    *out_val = p;
                    *out_len = len;
                    *out_found = 1;
                    *out_expires_at = at.unwrap_or(0);
                }
                None => {
                    *out_val = ptr::null_mut();
                    *out_len = 0;
                    *out_found = 0;
                    *out_expires_at = 0;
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
    // SAFETY: 契约由调用方保证（见函数文档）。
    unsafe { make_cursor(db, lo, lo_len, hi, hi_len, false, false, err) }
}

/// 创建游标 v2：在 [`ebony_cursor_new`] 上增加 `reverse`（M3）。
///
/// `reverse != 0` 时游标按键**降序**遍历 `[lo, hi)`，`ebony_cursor_next_n` 返回的
/// `rows` 也是降序（也就是说"最早的是 `hi` 侧"）。
///
/// # Safety
///
/// 同 [`ebony_cursor_new`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_new_v2(
    db: *const EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    reverse: c_int,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    // SAFETY: 契约由调用方保证。
    unsafe { make_cursor(db, lo, lo_len, hi, hi_len, reverse != 0, false, err) }
}

/// 创建游标 v3：`reverse` + `key_only`（DD-123）。
///
/// `key_only != 0` 时游标只产出键：引擎不读 vLog、不复制值体。TTL 行仍会被正确
/// 过滤（过期键不出现）。**key-only 游标必须用 [`ebony_cursor_next_buf_v2`]
/// 或 [`ebony_cursor_next_n`] 取数**：v1 帧（`ebony_cursor_next_buf`）无法区分
/// "没有值"和"空值"，会直接报错。
///
/// # Safety
///
/// 同 [`ebony_cursor_new`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_new_v3(
    db: *const EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    reverse: c_int,
    key_only: c_int,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    // SAFETY: 契约由调用方保证。
    unsafe { make_cursor(db, lo, lo_len, hi, hi_len, reverse != 0, key_only != 0, err) }
}

/// 游标 `new` / `new_v2` 的共同实现。
///
/// # Safety
///
/// `db` 有效；`lo`/`hi` 若非空则各指向至少 `lo_len`/`hi_len` 个可读字节。
unsafe fn make_cursor(
    db: *const EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    reverse: bool,
    key_only: bool,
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
        // SAFETY: 上面已判 `db` 非空；`read_handle` 只是 clone 一个 Arc，
        // 之后游标可以比 db 活得久（DD-130）。
        let reader = unsafe { (*db).db.read_handle() };
        Ok(Box::into_raw(Box::new(EbonyCursor {
            reader,
            snapshot,
            lo: lo_v,
            hi: hi_v,
            after: None,
            at: None,
            reverse,
            key_only,
            buf: Vec::new(),
            done: false,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 游标重新定位（M3）：`key` 为空（`key_len == 0`）表示从头开始。
///
/// - 正向游标：定位到第一个 `>= key` 的键；
/// - 反向游标：定位到最后一个 `< key` 的键（反向语义的先"前"）。
///
/// # Safety
///
/// `cur` 有效；`key` 若非空则指向至少 `key_len` 个可读字节。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_seek(
    cur: *mut EbonyCursor,
    key: *const u8,
    key_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cur.is_null() {
            return Err(Error::InvalidOptions("cursor 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证 `cur` 有效。
        let c = unsafe { &mut *cur };
        if key_len == 0 {
            c.after = None;
            c.at = None;
        } else {
            if key.is_null() {
                return Err(Error::InvalidOptions("key 为 null 但 key_len > 0".into()));
            }
            // SAFETY: 调用方契约保证可读 `key_len` 字节。
            let k = unsafe { std::slice::from_raw_parts(key, key_len) }.to_vec();
            if c.reverse {
                c.after = Some(k);
            } else {
                c.after = None;
                c.at = Some(k);
            }
        }
        c.done = false;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(code) => code,
    }
}

/// 取下一批（最多 `n` 条）。`*out_n == 0` 表示已扫完。
///
/// `*out_kvs` 由 Rust 分配，必须用 [`ebony_kv_array_free`] 归还。
/// 新代码优先用 [`ebony_cursor_next_buf`]（每批一次拷贝）；本函数保留给既有绑定。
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
        let limit = n.max(1);
        let (rows, has_more) = if c.reverse {
            c.reader.scan_page_rev_key_only_with(
                &c.snapshot,
                c.lo.as_deref(),
                c.after.as_deref(),
                c.hi.as_deref(),
                limit,
                c.key_only,
            )?
        } else {
            // seek 的含起点与 `lo` 取较大者（seek 不能把游标带出区间）。
            let lo_eff: Option<Vec<u8>> = match (&c.at, &c.lo) {
                (Some(a), Some(l)) => Some(if a > l { a.clone() } else { l.clone() }),
                (Some(a), None) => Some(a.clone()),
                (None, Some(l)) => Some(l.clone()),
                (None, None) => None,
            };
            c.reader.scan_page_key_only_with(
                &c.snapshot,
                lo_eff.as_deref(),
                c.after.as_deref(),
                c.hi.as_deref(),
                limit,
                c.key_only,
            )?
        };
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

/// 取下一批（最多 `n` 条），**序列化成一段连续字节**返回。
///
/// 布局（小端）：`[u32 n_rows]` + 每行 `[u32 klen][u32 vlen][key…][value…]`，
/// `*out_n` 是行数，`*out_len` 是字节数；`*out_len == 0` 表示已扫完。
///
/// **缓冲归游标所有（借用语义）**：`*out_buf` 指到游标内部可复用的 `Vec`，
/// 只在**下一次对本游标调用**或 `ebony_cursor_close` 之前有效，调用方不要 free。
/// 这样每批省掉"分配 + 扩容 + 收缩 + 释放"，4KB 值下每行少两次 memcpy。
///
/// 为什么是"一整段"而不是 KV 数组：数组形态要求每行两次 `malloc`、调用方再逐项
/// 拷贝（每行两次跨语言 memcpy），100B 值下光这一项就吃掉一半扫描吞吐。
///
/// # Safety
///
/// `cur` 有效（且其 `db` 仍有效）；`out_buf`/`out_len`/`out_n` 可写。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_next_buf(
    cur: *mut EbonyCursor,
    n: usize,
    out_buf: *mut *mut u8,
    out_len: *mut usize,
    out_n: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cur.is_null() {
            return Err(Error::InvalidOptions("cursor 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_buf = ptr::null_mut();
            *out_len = 0;
            *out_n = 0;
        }
        // SAFETY: 调用方契约保证 `cur` 有效。
        let c = unsafe { &mut *cur };
        if c.key_only {
            return Err(Error::InvalidOptions(
                "key-only 游标请用 ebony_cursor_next_buf_v2 / ebony_cursor_next_n（v1 帧无法表达“没有值”）"
                    .into(),
            ));
        }
        if c.done {
            return Ok(());
        }
        let limit = n.max(1);
        // seek 的含起点与 `lo` 取较大者（seek 不能把游标带出区间）。
        let lo_eff: Option<Vec<u8>> = if c.reverse {
            c.lo.clone()
        } else {
            match (&c.at, &c.lo) {
                (Some(a), Some(l)) => Some(if a > l { a.clone() } else { l.clone() }),
                (Some(a), None) => Some(a.clone()),
                (None, Some(l)) => Some(l.clone()),
                (None, None) => None,
            }
        };
        // 复用游标自带缓冲：每批只 `clear`，容量沿用上一批（新游标首次给 16KB），
        // 常见 workload 下这条路径不再有"每批一次分配 + 扩容 + 收缩"。
        if c.buf.capacity() == 0 {
            c.buf = Vec::with_capacity(16 * 1024);
        }
        let mut last_key: Vec<u8> = Vec::new();
        let (count, has_more) = c.reader.scan_serialize_with(
            &c.snapshot,
            lo_eff.as_deref(),
            c.after.as_deref(),
            c.hi.as_deref(),
            limit,
            c.reverse,
            &mut c.buf,
            Some(&mut last_key),
        )?;
        if count > 0 {
            c.after = Some(last_key);
        }
        if !has_more {
            c.done = true;
        }
        // SAFETY: 调用方契约保证出参可写；缓冲在下次调用前一直有效。
        unsafe {
            *out_buf = c.buf.as_mut_ptr();
            *out_len = c.buf.len();
            *out_n = count;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 取下一批（最多 `n` 条），返回 **v2 帧**（DD-122）：
/// `[u32 n_rows]` + 每行 `[u32 klen][u32 vlen][u64 expires_at][key…][value…]`。
///
/// - `expires_at = 0`：该行无 TTL，否则是绝对过期时刻（unix 毫秒）；
/// - key-only 游标（[`ebony_cursor_new_v3`] / [`ebony_snapshot_cursor_new_v2`]）
///   下 `vlen = 0`、`expires_at` 仍然有效；
/// - 缓冲借用语义与 [`ebony_cursor_next_buf`] 相同（游标所有，下次调用前有效）。
///
/// # Safety
///
/// `cur` 有效（且其 `db` 仍有效）；`out_buf`/`out_len`/`out_n` 可写。
#[no_mangle]
pub unsafe extern "C" fn ebony_cursor_next_buf_v2(
    cur: *mut EbonyCursor,
    n: usize,
    out_buf: *mut *mut u8,
    out_len: *mut usize,
    out_n: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cur.is_null() {
            return Err(Error::InvalidOptions("cursor 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_buf = ptr::null_mut();
            *out_len = 0;
            *out_n = 0;
        }
        // SAFETY: 调用方契约保证 `cur` 有效。
        let c = unsafe { &mut *cur };
        if c.done {
            return Ok(());
        }
        let limit = n.max(1);
        let lo_eff: Option<Vec<u8>> = if c.reverse {
            c.lo.clone()
        } else {
            match (&c.at, &c.lo) {
                (Some(a), Some(l)) => Some(if a > l { a.clone() } else { l.clone() }),
                (Some(a), None) => Some(a.clone()),
                (None, Some(l)) => Some(l.clone()),
                (None, None) => None,
            }
        };
        if c.buf.capacity() == 0 {
            c.buf = Vec::with_capacity(16 * 1024);
        }
        let mut last_key: Vec<u8> = Vec::new();
        let (count, has_more) = c.reader.scan_serialize_v2(
            &c.snapshot,
            lo_eff.as_deref(),
            c.after.as_deref(),
            c.hi.as_deref(),
            limit,
            c.reverse,
            c.key_only,
            &mut c.buf,
            Some(&mut last_key),
        )?;
        if count > 0 {
            c.after = Some(last_key);
        }
        if !has_more {
            c.done = true;
        }
        // SAFETY: 调用方契约保证出参可写；缓冲在下次调用前一直有效。
        unsafe {
            *out_buf = c.buf.as_mut_ptr();
            *out_len = c.buf.len();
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
// 变更订阅（M5，DD-110）
// ---------------------------------------------------------------------------

/// C 侧变更回调。`ops` 只在**回调期间**有效（回调返回即失效），
/// 想留就自己拷贝。`seqno` 是本进程内的投递批次号（不是落盘 seqno）。
pub type EbonyChangeCb =
    Option<unsafe extern "C" fn(ctx: *mut c_void, ops: *const EbonyOp, n: usize, seqno: u64)>;

thread_local! {
    /// 投递线程调用 C 回调期间置位：此时再调写接口就是重入。
    static IN_CALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 回调上下文指针的 `Send` 包装。
///
/// `*mut c_void` 不是 `Send`，但投递线程只把它**原样**回传给 C 回调；跨线程
/// 使用是否安全由调用方保证（这是 C ABI 契约的一部分，与 `glutin`/`wgpu`
/// 的 user-data 指针同一路数）。
struct CtxPtr(*mut c_void);
// SAFETY: `CtxPtr` 从不解引用 `ctx`：投递线程只把它原样回传给 C 回调
// （见 `ebony_subscribe` 的回调调用点）。“该指针可跨线程使用”是调用方在 C ABI
// 契约里承诺的（`ebony_subscribe` 的 `# Safety`），这里只是把这个承诺传达给类型系统。
unsafe impl Send for CtxPtr {}

impl CtxPtr {
    /// 取原始指针。**必须**经由方法取——直接写 `cctx.0` 会让 Rust 2021 的
    /// 分离捕获（disjoint capture）只捕获裸指针字段，绕过上面的 `Send`。
    fn get(&self) -> *mut c_void {
        self.0
    }
}

/// 回调重入检测。返回 `Some(code)` 表示已拒绝（写进了 `err`）。
fn reject_in_callback(err: *mut EbonyError) -> Option<c_int> {
    if !IN_CALLBACK.with(|f| f.get()) {
        return None;
    }
    let code = ErrorCode::Stalled.as_i32();
    write_error(
        err,
        code,
        "订阅回调内不能调用写接口（会重入写路径）：请把写操作交给其他线程",
    );
    Some(code)
}

/// 不透明订阅句柄。
pub struct EbonySubscription {
    sub: Arc<crate::Subscription>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// 订阅变更。
///
/// 投递由**引擎内部的投递线程**完成（每订阅一条），回调在写路径之外执行 ⇒
/// 慢回调只会让队列堆积（满了丢最旧），不会拖慢写。
///
/// `include_values != 0` 时回调里的 `value` 非空；`buffer` 是队列容量
/// （0 按 1 处理），满了丢最旧并计入 [`ebony_subscription_dropped`]。
///
/// 回调里**禁止调用写接口**：会返回 `EBONY_ERR_STALLED`。
///
/// # Safety
///
/// `cb` 必须指向一个在 `ebony_subscription_free` 之前始终可调用的函数；
/// `ctx` 原样回传，可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_subscribe(
    db: *mut EbonyDb,
    include_values: c_int,
    buffer: usize,
    cb: EbonyChangeCb,
    ctx: *mut c_void,
    err: *mut EbonyError,
) -> *mut EbonySubscription {
    // SAFETY: 契约由调用方保证。
    unsafe { make_subscription(db, include_values != 0, buffer, None, cb, ctx, err) }
}

/// 带**前缀过滤**的订阅（DD-124）：只投递 key 以 `prefix` 开头的变更。
///
/// 过滤在引擎内完成（不在 Go 侧）：一条都没命中的写不会进入队列，因此
/// [`ebony_subscription_dropped`] 仍然只统计"队列满丢掉的批次"。
/// `prefix_len == 0` 等价于不过滤。
///
/// # Safety
///
/// 同 [`ebony_subscribe`]；`prefix` 非空时指向至少 `prefix_len` 个可读字节。
#[no_mangle]
pub unsafe extern "C" fn ebony_subscribe_v2(
    db: *mut EbonyDb,
    prefix: *const u8,
    prefix_len: usize,
    include_values: c_int,
    buffer: usize,
    cb: EbonyChangeCb,
    ctx: *mut c_void,
    err: *mut EbonyError,
) -> *mut EbonySubscription {
    let p = if prefix_len == 0 {
        None
    } else if prefix.is_null() {
        let e = Error::InvalidOptions("prefix 为 null 但 prefix_len > 0".into());
        write_error(err, e.code().as_i32(), &e.to_string());
        return ptr::null_mut();
    } else {
        // SAFETY: 调用方契约保证可读 `prefix_len` 字节。
        Some(unsafe { std::slice::from_raw_parts(prefix, prefix_len) })
    };
    // SAFETY: 契约由调用方保证。
    unsafe { make_subscription(db, include_values != 0, buffer, p, cb, ctx, err) }
}

/// [`ebony_subscribe`] / [`ebony_subscribe_v2`] 的共同实现。
///
/// # Safety
///
/// `db` 有效；`cb` 可调用；`ctx` 原样回传。
unsafe fn make_subscription(
    db: *mut EbonyDb,
    include_values: bool,
    buffer: usize,
    prefix: Option<&[u8]>,
    cb: EbonyChangeCb,
    ctx: *mut c_void,
    err: *mut EbonyError,
) -> *mut EbonySubscription {
    let r = guard(err, || {
        let cb = cb.ok_or_else(|| Error::InvalidOptions("ebony_subscribe 需要回调函数".into()))?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let sub = Arc::new(match prefix {
            Some(p) => h.db.subscribe_prefix(buffer, include_values, p),
            None => h.db.subscribe(buffer, include_values),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let tsub = Arc::clone(&sub);
        let tstop = Arc::clone(&stop);
        let cctx = CtxPtr(ctx);
        let handle = std::thread::Builder::new()
            .name("ebony-watch".into())
            .spawn(move || {
                while !tstop.load(AtomicOrdering::Relaxed) {
                    let Some(batch) = tsub.recv_timeout(Duration::from_secs(1)) else {
                        // 超时或订阅已关：两种情况都只需回头看一眼 stop。
                        continue;
                    };
                    if tstop.load(AtomicOrdering::Relaxed) {
                        break;
                    }
                    // 指针只在回调期间有效：`batch`（以及其中每条 key/value）
                    // 活到本作用域结束，正好覆盖回调。
                    let ops: Vec<EbonyOp> = batch
                        .changes
                        .iter()
                        .map(|c| EbonyOp {
                            key: c.key.as_ptr(),
                            key_len: c.key.len(),
                            value: c
                                .value
                                .as_deref()
                                .map_or(ptr::null(), |v: &[u8]| v.as_ptr()),
                            value_len: c.value.as_ref().map_or(0, |v| v.len()),
                            is_delete: u8::from(c.kind == crate::ChangeKind::Delete),
                        })
                        .collect();
                    IN_CALLBACK.with(|f| f.set(true));
                    // SAFETY: 调用方契约保证 `cb` 可调用；`ops` 在调用期间有效。
                    unsafe { cb(cctx.get(), ops.as_ptr(), ops.len(), batch.seqno) };
                    IN_CALLBACK.with(|f| f.set(false));
                }
            })
            .map_err(|e| {
                Error::Io(
                    crate::io::IoError::new(crate::io::IoErrorKind::Io, "spawn")
                        .with_detail(format!("创建订阅投递线程失败：{e}")),
                )
            })?;
        Ok(Box::into_raw(Box::new(EbonySubscription {
            sub,
            stop,
            thread: Some(handle),
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 因队列满被丢弃的批次数（不是条目数）。
///
/// # Safety
///
/// `sub` 必须来自 [`ebony_subscribe`] 且未被归还。
#[no_mangle]
pub unsafe extern "C" fn ebony_subscription_dropped(sub: *const EbonySubscription) -> u64 {
    if sub.is_null() {
        return 0;
    }
    // SAFETY: 调用方契约保证 `sub` 有效。
    unsafe { (*sub).sub.dropped_events() }
}

/// 归还订阅：停止投递线程并注销，**返回后不会再有任何回调**。
///
/// 可以在回调内部调用（此时不 join 自己，线程自行退出）。
///
/// # Safety
///
/// `sub` 必须来自 [`ebony_subscribe`] 且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_subscription_free(sub: *mut EbonySubscription) {
    if sub.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `sub` 来自 `Box::into_raw` 且只归还一次。
    let mut boxed = unsafe { Box::from_raw(sub) };
    boxed.stop.store(true, AtomicOrdering::Relaxed);
    // 叫醒可能卡在 recv_timeout 的投递线程。
    boxed.sub.close();
    if IN_CALLBACK.with(|f| f.get()) {
        // 回调里释放自己：join 会死等自己，直接 detach（线程看到 stop 后退出）。
        drop(boxed.thread.take());
        return;
    }
    if let Some(h) = boxed.thread.take() {
        let _ = h.join();
    }
}

/// 带历史补齐的变更游标句柄（DD-131）。
pub struct EbonyWatch {
    w: crate::Watcher,
}

/// 创建带历史补齐的变更游标。
///
/// `since_seqno` 为起始位置（`u64::MAX` = 只看新写）；早于回收下界返回
/// `EBONY_ERR_SEQNO_TOO_OLD`(16)。
///
/// # Safety
///
/// `db` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_watch_new(
    db: *mut EbonyDb,
    since_seqno: u64,
    err: *mut EbonyError,
) -> *mut EbonyWatch {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        Ok(Box::into_raw(Box::new(EbonyWatch {
            w: h.db.watch(since_seqno)?,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 轮询一批变更。
///
/// 返回 `1` = 已回调一批；`0` = 超时无变更；负值 = 错误码。
/// `ops` 只在回调期间有效；补齐批次的 `value` 恒为空（只给 key + 增删）。
///
/// # Safety
///
/// `w` 来自 [`ebony_watch_new`] 且未归还；`cb` 在回调期间可调用。
#[no_mangle]
pub unsafe extern "C" fn ebony_watch_poll(
    w: *mut EbonyWatch,
    timeout_ms: u64,
    cb: EbonyChangeCb,
    ctx: *mut c_void,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if w.is_null() {
            return Err(Error::InvalidOptions("watch 句柄为 null".into()));
        }
        let cb = cb.ok_or_else(|| Error::InvalidOptions("ebony_watch_poll 需要回调函数".into()))?;
        // SAFETY: 调用方契约保证 `w` 有效。
        let h = unsafe { &mut *w };
        let Some(batch) = h.w.poll(Duration::from_millis(timeout_ms)) else {
            return Ok(0);
        };
        let ops: Vec<EbonyOp> = batch
            .changes
            .iter()
            .map(|c| EbonyOp {
                key: c.key.as_ptr(),
                key_len: c.key.len(),
                value: c
                    .value
                    .as_deref()
                    .map_or(ptr::null(), |v: &[u8]| v.as_ptr()),
                value_len: c.value.as_ref().map_or(0, |v| v.len()),
                is_delete: u8::from(c.kind == crate::ChangeKind::Delete),
            })
            .collect();
        IN_CALLBACK.with(|f| f.set(true));
        // SAFETY: 调用方契约保证 `cb` 可调用；`ops` 在调用期间有效。
        unsafe { cb(ctx, ops.as_ptr(), ops.len(), batch.seqno) };
        IN_CALLBACK.with(|f| f.set(false));
        Ok(1)
    });
    match r {
        Ok(v) => v,
        Err(c) => c,
    }
}

/// 归还变更游标句柄。
///
/// # Safety
///
/// `w` 必须来自 [`ebony_watch_new`]，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_watch_free(w: *mut EbonyWatch) {
    if w.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证 `w` 来自 `Box::into_raw` 且只归还一次。
    drop(unsafe { Box::from_raw(w) });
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

// ---------------------------------------------------------------------------
// Options 句柄（M0.1）
// ---------------------------------------------------------------------------

/// `ebony_options_set_*` 的字段编号。**数值枚举，只增不改**（DD-092）。
///
/// 为什么不用 `repr(C)` 结构体：`Options` 有 29 个字段且还在加，结构体每加一项
/// 就是一次 ABI 破裂；数值枚举 + setter 加字段既不改符号也不改布局。
pub const EBONY_OPT_SYNC_WRITES: i32 = 1;
pub const EBONY_OPT_WRITE_BUFFER_BYTES: i32 = 2;
pub const EBONY_OPT_BLOCK_BYTES: i32 = 3;
pub const EBONY_OPT_BLOOM_BITS_PER_KEY: i32 = 4;
pub const EBONY_OPT_INLINE_MAX_BYTES: i32 = 5;
pub const EBONY_OPT_VLOG_ENABLED: i32 = 6;
pub const EBONY_OPT_VLOG_SEGMENT_BYTES: i32 = 7;
pub const EBONY_OPT_TARGET_FILE_BYTES: i32 = 8;
pub const EBONY_OPT_BASE_LEVEL_BYTES: i32 = 9;
pub const EBONY_OPT_LEVEL_MULTIPLIER: i32 = 10;
pub const EBONY_OPT_MAX_LEVEL: i32 = 11;
pub const EBONY_OPT_L0_SOFT_FILES: i32 = 12;
pub const EBONY_OPT_L0_SLOW_FILES: i32 = 13;
pub const EBONY_OPT_L0_STOP_FILES: i32 = 14;
pub const EBONY_OPT_TABLE_CACHE_OPEN_FILES: i32 = 15;
pub const EBONY_OPT_IO_RATE_LIMIT_BYTES_PER_SEC: i32 = 16;
pub const EBONY_OPT_BLOCK_CACHE_BYTES: i32 = 17;
pub const EBONY_OPT_VLOG_VERIFY_ENTRIES: i32 = 18;
pub const EBONY_OPT_RESIDENT_MAX_LEVEL: i32 = 19;
pub const EBONY_OPT_VLOG_GC_MIN_BYTES: i32 = 20;
pub const EBONY_OPT_WAL_FILE_BYTES: i32 = 21;
pub const EBONY_OPT_MAX_BATCH_BYTES: i32 = 22;
pub const EBONY_OPT_CREATE_IF_MISSING: i32 = 23;
pub const EBONY_OPT_ERROR_IF_EXISTS: i32 = 24;
pub const EBONY_OPT_COMPACTION_ENABLED: i32 = 25;
pub const EBONY_OPT_READ_ONLY: i32 = 26;
pub const EBONY_OPT_LOCK_TIMEOUT_MS: i32 = 27;
pub const EBONY_OPT_ARENA_LIMIT_BYTES: i32 = 28;
pub const EBONY_OPT_DROP_RANGE_MAX_BYTES: i32 = 29;
/// 纯内存模式（M6）：数据只在进程内存里，不落盘、不抢 LOCK。
pub const EBONY_OPT_IN_MEMORY: i32 = 30;
/// vLog 逐条压缩（P2）：0 = 关，1 = zstd。
pub const EBONY_OPT_VLOG_COMPRESSION: i32 = 31;
/// vLog 压缩级别（负数 = zstd fast 档）；用 `ebony_options_set_i32`。
pub const EBONY_OPT_VLOG_COMPRESSION_LEVEL: i32 = 32;
/// 小于该长度的值不压缩（字节）。
pub const EBONY_OPT_VLOG_COMPRESSION_MIN_LEN: i32 = 33;
/// vLog 整值去重（内容感知编码，可跨段）：0 = 关，1 = 开。
pub const EBONY_OPT_VLOG_DEDUP: i32 = 34;
/// 小于该长度的值不参与去重（字节，[64, 65536]）。
pub const EBONY_OPT_VLOG_DEDUP_MIN_LEN: i32 = 35;
/// vLog CDC 分块去重：0 = 关，1 = 开。
pub const EBONY_OPT_VLOG_CDC: i32 = 36;
/// 小于该长度的值不做 CDC 切块（字节，[64, 1048576]）。
pub const EBONY_OPT_VLOG_CDC_MIN_LEN: i32 = 37;
/// CDC 目标平均块长（字节，[256, 65536]）。
pub const EBONY_OPT_VLOG_CDC_CHUNK: i32 = 38;
/// vLog 冷段压缩（P2-①）：0 = 关，1 = GC 搬迁冷段时 zstd（热写路径不压）。
pub const EBONY_OPT_VLOG_COLD_COMPRESSION: i32 = 39;
/// CDC 仅对冷数据（GC 搬迁）启用（P1-②）：0 = 关，1 = 开。
pub const EBONY_OPT_VLOG_CDC_COLD_ONLY: i32 = 40;
/// CDC 块同时 zstd 压缩（P1-②）：0 = 关，1 = 开。
pub const EBONY_OPT_VLOG_CDC_COMPRESS: i32 = 41;
/// vLog delta 前缀增量编码（P2-②）：0 = 关，1 = 开。
pub const EBONY_OPT_VLOG_DELTA: i32 = 42;
/// 小于该长度的值不做 delta 编码（字节，[64, 65536]）。
pub const EBONY_OPT_VLOG_DELTA_MIN_LEN: i32 = 43;
/// 并发写分片数（P2）：2 的幂且 ≤ 16，默认 1（关闭快路径）。
pub const EBONY_OPT_WRITE_MEMTABLES: i32 = 44;
/// 只有 `ebony_options_set_f64` 接受它（`vlog_gc_threshold` 是 `(0,1)` 的浮点）。
pub const EBONY_OPT_VLOG_GC_THRESHOLD: i32 = 100;

/// 不透明 Options 句柄。`ebony_options_new` 创建，`ebony_db_open_with_options_at`
/// 消费（**不**消耗，可重复用），`ebony_options_free` 归还。
pub struct EbonyOptions {
    opts: Options,
}

/// 不透明快照句柄（M0.4 / DD-130）：冻结创建时刻的读视图。
///
/// 只持 [`ReadHandle`](crate::db::ReadHandle) + [`ScanSnapshot`](crate::ScanSnapshot)：
/// `ebony_snapshot_new_at` 取到的是**时间点快照**（格式 v2 起支持），
/// 且句柄**可以比 `ebony_db_t` 活得久**（各自归还即可，无需先归还 db）。
pub struct EbonySnapshot {
    reader: crate::db::ReadHandle,
    snap: crate::ScanSnapshot,
}

fn unknown_field(field: i32) -> Error {
    Error::InvalidOptions(format!("未知的 options 字段编号 {field}"))
}

fn as_usize(name: &'static str, v: u64) -> Result<usize, Error> {
    usize::try_from(v)
        .map_err(|_| Error::InvalidOptions(format!("参数 {name} 超出 usize 范围：{v}")))
}

fn as_u8(name: &'static str, v: u64) -> Result<u8, Error> {
    u8::try_from(v).map_err(|_| Error::InvalidOptions(format!("参数 {name} 必须在 [0,255]：{v}")))
}

fn as_u32(name: &'static str, v: u64) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::InvalidOptions(format!("参数 {name} 超出 u32 范围：{v}")))
}

/// 写一个 u64 字段。未知编号 / 类型不匹配一律 `INVALID_OPTIONS`。
fn set_u64_field(o: &mut Options, field: i32, v: u64) -> Result<(), Error> {
    match field {
        EBONY_OPT_SYNC_WRITES => o.sync_writes = v != 0,
        EBONY_OPT_WRITE_BUFFER_BYTES => o.write_buffer_bytes = as_usize("write_buffer_bytes", v)?,
        EBONY_OPT_WRITE_MEMTABLES => o.write_memtables = as_usize("write_memtables", v)?,
        EBONY_OPT_BLOCK_BYTES => o.block_bytes = as_usize("block_bytes", v)?,
        EBONY_OPT_BLOOM_BITS_PER_KEY => o.bloom_bits_per_key = as_u8("bloom_bits_per_key", v)?,
        EBONY_OPT_INLINE_MAX_BYTES => o.inline_max_bytes = as_usize("inline_max_bytes", v)?,
        EBONY_OPT_VLOG_ENABLED => o.vlog_enabled = v != 0,
        EBONY_OPT_VLOG_SEGMENT_BYTES => o.vlog_segment_bytes = v,
        EBONY_OPT_TARGET_FILE_BYTES => o.target_file_bytes = v,
        EBONY_OPT_BASE_LEVEL_BYTES => o.levels.base_level_bytes = v,
        EBONY_OPT_LEVEL_MULTIPLIER => o.levels.level_multiplier = v,
        EBONY_OPT_MAX_LEVEL => o.levels.max_level = as_u8("levels.max_level", v)?,
        EBONY_OPT_L0_SOFT_FILES => o.levels.l0_soft_files = as_usize("l0_soft_files", v)?,
        EBONY_OPT_L0_SLOW_FILES => o.levels.l0_slow_files = as_usize("l0_slow_files", v)?,
        EBONY_OPT_L0_STOP_FILES => o.levels.l0_stop_files = as_usize("l0_stop_files", v)?,
        EBONY_OPT_TABLE_CACHE_OPEN_FILES => {
            o.table_cache_open_files = as_usize("table_cache_open_files", v)?
        }
        EBONY_OPT_IO_RATE_LIMIT_BYTES_PER_SEC => o.io_rate_limit_bytes_per_sec = v,
        EBONY_OPT_BLOCK_CACHE_BYTES => o.block_cache_bytes = as_usize("block_cache_bytes", v)?,
        EBONY_OPT_VLOG_VERIFY_ENTRIES => {
            o.vlog_verify_entries = as_usize("vlog_verify_entries", v)?
        }
        EBONY_OPT_RESIDENT_MAX_LEVEL => o.resident_max_level = as_u8("resident_max_level", v)?,
        EBONY_OPT_VLOG_GC_MIN_BYTES => o.vlog_gc_min_bytes = v,
        EBONY_OPT_WAL_FILE_BYTES => o.wal_file_bytes = as_usize("wal_file_bytes", v)?,
        EBONY_OPT_MAX_BATCH_BYTES => o.max_batch_bytes = v,
        EBONY_OPT_CREATE_IF_MISSING => o.create_if_missing = v != 0,
        EBONY_OPT_ERROR_IF_EXISTS => o.error_if_exists = v != 0,
        EBONY_OPT_COMPACTION_ENABLED => o.compaction_enabled = v != 0,
        EBONY_OPT_READ_ONLY => o.read_only = v != 0,
        EBONY_OPT_LOCK_TIMEOUT_MS => {
            o.lock_timeout = if v == u64::MAX {
                std::time::Duration::MAX
            } else {
                std::time::Duration::from_millis(v)
            }
        }
        EBONY_OPT_ARENA_LIMIT_BYTES => {
            o.arena_limit_bytes = if v == 0 {
                None
            } else {
                Some(as_usize("arena_limit_bytes", v)?)
            };
        }
        EBONY_OPT_DROP_RANGE_MAX_BYTES => o.drop_range_max_bytes = v,
        EBONY_OPT_IN_MEMORY => o.in_memory = v != 0,
        EBONY_OPT_VLOG_COMPRESSION => o.vlog_compression = as_u8("vlog_compression", v)?,
        EBONY_OPT_VLOG_COMPRESSION_MIN_LEN => {
            o.vlog_compression_min_len = as_u32("vlog_compression_min_len", v)?
        }
        EBONY_OPT_VLOG_DEDUP => o.vlog_dedup = as_u8("vlog_dedup", v)?,
        EBONY_OPT_VLOG_DEDUP_MIN_LEN => {
            o.vlog_dedup_min_len = as_u32("vlog_dedup_min_len", v)?
        }
        EBONY_OPT_VLOG_CDC => o.vlog_cdc = as_u8("vlog_cdc", v)?,
        EBONY_OPT_VLOG_CDC_MIN_LEN => o.vlog_cdc_min_len = as_u32("vlog_cdc_min_len", v)?,
        EBONY_OPT_VLOG_CDC_CHUNK => o.vlog_cdc_chunk = as_u32("vlog_cdc_chunk", v)?,
        EBONY_OPT_VLOG_COLD_COMPRESSION => {
            o.vlog_cold_compression = as_u8("vlog_cold_compression", v)?
        }
        EBONY_OPT_VLOG_CDC_COLD_ONLY => {
            o.vlog_cdc_cold_only = as_u8("vlog_cdc_cold_only", v)?
        }
        EBONY_OPT_VLOG_CDC_COMPRESS => {
            o.vlog_cdc_compress = as_u8("vlog_cdc_compress", v)?
        }
        EBONY_OPT_VLOG_DELTA => o.vlog_delta = as_u8("vlog_delta", v)?,
        EBONY_OPT_VLOG_DELTA_MIN_LEN => {
            o.vlog_delta_min_len = as_u32("vlog_delta_min_len", v)?
        }
        EBONY_OPT_VLOG_GC_THRESHOLD => {
            return Err(Error::InvalidOptions(
                "参数 vlog_gc_threshold 是浮点，请用 ebony_options_set_f64".into(),
            ))
        }
        _ => return Err(unknown_field(field)),
    }
    Ok(())
}

fn set_i32_field(o: &mut Options, field: i32, v: i32) -> Result<(), Error> {
    // 压缩级别是唯一允许负数的 i32 字段（负数 = zstd `--fast=N`）。
    if field == EBONY_OPT_VLOG_COMPRESSION_LEVEL {
        o.vlog_compression_level = v;
        return Ok(());
    }
    let u = u64::try_from(v)
        .map_err(|_| Error::InvalidOptions(format!("字段 {field} 不接受负数：{v}")))?;
    set_u64_field(o, field, u)
}

/// 新建 Options 句柄，默认值 = [`Options::new`]。
#[no_mangle]
pub extern "C" fn ebony_options_new() -> *mut EbonyOptions {
    Box::into_raw(Box::new(EbonyOptions {
        opts: Options::new(PathBuf::new()),
    }))
}

/// 归还 Options 句柄。
///
/// # Safety
///
/// `o` 必须来自 [`ebony_options_new`]，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_options_free(o: *mut EbonyOptions) {
    if o.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证来自 `Box::into_raw` 且只归还一次。
    drop(unsafe { Box::from_raw(o) });
}

/// 设置一个 u64 字段。成功返回 0；未知字段 / 非法值返回 `EBONY_ERR_INVALID_OPTIONS`。
///
/// # Safety
///
/// `o` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_options_set_u64(
    o: *mut EbonyOptions,
    field: i32,
    v: u64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_ref(o)? };
        set_u64_field(&mut h.opts, field, v)
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 设置一个 i32 字段（负数一律拒绝）。
///
/// # Safety
///
/// `o` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_options_set_i32(
    o: *mut EbonyOptions,
    field: i32,
    v: i32,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_ref(o)? };
        set_i32_field(&mut h.opts, field, v)
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 设置一个 f64 字段（目前只有 `EBONY_OPT_VLOG_GC_THRESHOLD`）。
///
/// # Safety
///
/// `o` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_options_set_f64(
    o: *mut EbonyOptions,
    field: i32,
    v: f64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_ref(o)? };
        match field {
            EBONY_OPT_VLOG_GC_THRESHOLD => {
                h.opts.vlog_gc_threshold = v;
                Ok(())
            }
            f if (1..=33).contains(&f) => Err(Error::InvalidOptions(format!(
                "字段 {f} 是整数，请用 ebony_options_set_u64/set_i32"
            ))),
            _ => Err(unknown_field(field)),
        }
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 设置第 `level` 层的 zstd 级别（0 = 不压缩；越大越慢、压得越狠）。
///
/// 之所以单独一个符号：`level_compression` 是变长数组，塞不进标量 setter。
///
/// # Safety
///
/// `o` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_options_set_level_compression(
    o: *mut EbonyOptions,
    level: usize,
    zstd_level: i32,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_ref(o)? };
        if level > 32 {
            return Err(Error::InvalidOptions(format!("层号过大：{level}")));
        }
        if !(0..=22).contains(&zstd_level) {
            return Err(Error::InvalidOptions(format!(
                "zstd 级别应在 [0,22]：{zstd_level}"
            )));
        }
        let v = &mut h.opts.level_compression;
        if v.len() <= level {
            // 中间层用默认的 3（L2+ 默认 zstd 3），保持与 Options::new 一致。
            v.resize(level + 1, 3);
        }
        v[level] = zstd_level;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 用 Options 句柄打开库（目录取句柄里的 `dir`，必须通过 `_at` 变体传入）。
///
/// **实践中请用 [`ebony_db_open_with_options_at`]** —— 本符号保留是为了与设计
/// 文档的 ABI 清单一致：字符串参数不进 setter，只走 `_at` 兄弟符号。
///
/// # Safety
///
/// `o` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_db_open_with_options(
    o: *const EbonyOptions,
    err: *mut EbonyError,
) -> *mut EbonyDb {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_const_ref(o)? };
        if h.opts.dir.as_os_str().is_empty() {
            return Err(Error::InvalidOptions(
                "未设置目录：请用 ebony_db_open_with_options_at".into(),
            ));
        }
        Ok(Box::into_raw(Box::new(EbonyDb {
            db: DB::open(h.opts.clone())?,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 用 Options 句柄 + 显式目录打开库（推荐入口）。
///
/// # Safety
///
/// `o` 有效；`dir` 至少 `dir_len` 字节可读；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_db_open_with_options_at(
    o: *const EbonyOptions,
    dir: *const u8,
    dir_len: usize,
    err: *mut EbonyError,
) -> *mut EbonyDb {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `o` 指向一个有效的 `EbonyOptions`。
        let h = unsafe { options_const_ref(o)? };
        // SAFETY: 调用方契约保证 `dir` 至少 `dir_len` 字节可读。
        let raw = unsafe { std::slice::from_raw_parts(dir, dir_len) };
        let path = std::str::from_utf8(raw)
            .map_err(|e| Error::InvalidOptions(format!("路径不是合法 UTF-8: {e}")))?;
        let mut opts = h.opts.clone();
        opts.dir = PathBuf::from(path);
        Ok(Box::into_raw(Box::new(EbonyDb {
            db: DB::open(opts)?,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 校验并解引用 Options 句柄。
///
/// # Safety
///
/// `o` 非 null 时必须指向有效句柄。
unsafe fn options_ref<'a>(o: *mut EbonyOptions) -> Result<&'a mut EbonyOptions, Error> {
    if o.is_null() {
        return Err(Error::InvalidOptions("options 句柄为 null".into()));
    }
    // SAFETY: 调用方契约保证非 null 时指向有效句柄。
    Ok(unsafe { &mut *o })
}

/// # Safety
///
/// 同 [`options_ref`]。
unsafe fn options_const_ref<'a>(o: *const EbonyOptions) -> Result<&'a EbonyOptions, Error> {
    if o.is_null() {
        return Err(Error::InvalidOptions("options 句柄为 null".into()));
    }
    // SAFETY: 调用方契约保证非 null 时指向有效句柄。
    Ok(unsafe { &*o })
}

// ---------------------------------------------------------------------------
// 统计 / 校验 / vLog GC（M0.3）
// ---------------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn json_u64_slice(v: &[u64]) -> String {
    let mut s = String::from("[");
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

/// 把 `MetricsSnapshot` 渲染成 JSON 对象。
///
/// **复用 `render_prometheus()` 的输出**而不是手写 28 个字段：`metrics_audit.rs`
/// 已经在审计那份命名表，从这里解析能保证 CLI、Prometheus、JSON 三处永远不会
/// 出现"字段名对不上"的漂移。
fn metrics_json(m: &crate::metrics::MetricsSnapshot) -> String {
    let text = m.render_prometheus();
    let mut out = String::with_capacity(1024);
    out.push('{');
    let mut first = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(name), Some(val)) = (it.next(), it.next()) else {
            continue;
        };
        if !first {
            out.push(',');
        }
        first = false;
        out.push('"');
        out.push_str(name);
        out.push_str("\":");
        if val.parse::<u64>().is_ok() || val.parse::<f64>().is_ok() {
            out.push_str(val);
        } else {
            out.push('0');
        }
    }
    out.push('}');
    out
}

fn stats_json(db: &DB) -> String {
    let s = db.stats();
    let m = db.metrics();
    let files: Vec<u64> = s.level_files.iter().map(|x| *x as u64).collect();
    let ratio = db.block_cache_hit_ratio();
    let mut out = String::with_capacity(2048);
    out.push_str("{\"schema\":1,\"level_files\":");
    out.push_str(&json_u64_slice(&files));
    out.push_str(",\"level_bytes\":");
    out.push_str(&json_u64_slice(&s.level_bytes));
    out.push_str(&format!(
        ",\"sst_bytes\":{},\"memtable_bytes\":{},\"vlog_live_bytes\":{},\"vlog_garbage_bytes\":{},\"vlog_segments\":{},\"open_tables\":{},\"seqno\":{},\"snapshot_count\":{},\"min_retained_seqno\":{},\"retained_versions\":{},\"watcher_count\":{}",
        s.sst_bytes,
        s.memtable_bytes,
        s.vlog_live_bytes,
        s.vlog_garbage_bytes,
        s.vlog_segments,
        s.open_tables,
        s.seqno,
        s.snapshot_count,
        s.min_retained_seqno,
        s.retained_versions,
        s.watcher_count
    ));
    out.push_str(&format!(
        ",\"block_cache\":{{\"hits\":{},\"misses\":{},\"ratio\":{},\"used_bytes\":{},\"inserts\":{},\"evictions\":{}}}",
        s.block_cache.hits,
        s.block_cache.misses,
        ratio,
        s.block_cache.bytes_used,
        s.block_cache.inserts,
        s.block_cache.evictions
    ));
    out.push_str(",\"metrics\":");
    out.push_str(&metrics_json(&m));
    out.push('}');
    out
}

fn verify_json(report: &crate::verify::VerifyReport) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(&format!("{{\"schema\":1,\"ok\":{},", report.ok()));
    out.push_str("\"checks\":[");
    for (i, c) in report.checks.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":\"{}\",\"ok\":{},\"detail\":\"{}\"}}",
            json_escape(c.name),
            c.ok,
            json_escape(&c.detail)
        ));
    }
    out.push_str("]}");
    out
}

/// 导出统计（JSON）。内存由 Rust 分配，用 [`ebony_bytes_free`] 归还。
///
/// # Safety
///
/// `db` 有效；`out_json`/`out_len` 可写；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_stats(
    db: *mut EbonyDb,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let json = stats_json(&h.db);
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 跑一致性校验（JSON，只读）。
///
/// # Safety
///
/// 同 [`ebony_stats`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_verify(
    db: *mut EbonyDb,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let report = h.db.verify();
        let json = verify_json(&report);
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 手动跑一次 vLog GC（JSON）。只读库返回 `EBONY_ERR_READ_ONLY`。
///
/// # Safety
///
/// 同 [`ebony_stats`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_vlog_gc(
    db: *mut EbonyDb,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let before = h.db.stats().vlog_garbage_bytes;
        let outcome = h.db.gc_once()?;
        let after = h.db.stats().vlog_garbage_bytes;
        let json = match outcome {
            None => format!(
                "{{\"schema\":1,\"ran\":false,\"segments_considered\":0,\"segments_rewritten\":0,\"moved_bytes\":0,\"garbage_before\":{before},\"garbage_after\":{after}}}"
            ),
            Some(g) => format!(
                "{{\"schema\":1,\"ran\":true,\"seg_id\":{},\"segments_considered\":1,\"segments_rewritten\":{},\"scanned_entries\":{},\"moved_entries\":{},\"moved_bytes\":{},\"freed_bytes\":{},\"garbage_before\":{before},\"garbage_after\":{after},\"dead\":{}}}",
                g.seg_id,
                u8::from(g.moved_bytes > 0),
                g.scanned_entries,
                g.moved_entries,
                g.moved_bytes,
                g.freed_bytes,
                g.dead
            ),
        };
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 范围删除（M1a / DD-096）
// ---------------------------------------------------------------------------

fn drop_range_json(o: &crate::DropOutcome) -> String {
    format!(
        "{{\"schema\":1,\"files_removed\":{},\"files_rewritten\":{},\"bytes_rewritten\":{},\"memtable_entries_dropped\":{}}}",
        o.files_removed, o.files_rewritten, o.bytes_rewritten, o.memtable_entries_dropped
    )
}

fn byte_slice<'a>(p: *const u8, len: usize, name: &str) -> Result<&'a [u8], Error> {
    if p.is_null() {
        if len == 0 {
            return Ok(&[]);
        }
        return Err(Error::InvalidOptions(format!(
            "{name} 指针为 null 但长度为 {len}"
        )));
    }
    // SAFETY: 调用方契约保证 `p` 指向至少 `len` 个可读字节。
    Ok(unsafe { std::slice::from_raw_parts(p, len) })
}

/// 物理删除 `[lo, hi)`（DD-096）。返回 JSON 统计，用 [`ebony_bytes_free`] 归还。
///
/// 只读库返回 `EBONY_ERR_READ_ONLY`；超过 `drop_range_max_bytes` 返回
/// `EBONY_ERR_STALLED`（可重试，或分批）。
///
/// # Safety
///
/// `lo`/`hi` 各指向至少 `*_len` 个可读字节（长度为 0 时可为 null）；`db` 有效；
/// `out_json`/`out_len` 可写；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_drop_range(
    db: *mut EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let lo = byte_slice(lo, lo_len, "lo")?;
        let hi = byte_slice(hi, hi_len, "hi")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let json = drop_range_json(&h.db.drop_range(lo, hi)?);
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 物理删除某前缀下的所有键（DD-096）。
///
/// # Safety
///
/// 同 [`ebony_drop_range`]（`prefix`/`prefix_len` 替代 `lo`/`hi`）。
#[no_mangle]
pub unsafe extern "C" fn ebony_drop_prefix(
    db: *mut EbonyDb,
    prefix: *const u8,
    prefix_len: usize,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let prefix = byte_slice(prefix, prefix_len, "prefix")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let json = drop_range_json(&h.db.drop_prefix(prefix)?);
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 手动压缩 / vLog 计量重算 / Prometheus 文本（S4）
// ---------------------------------------------------------------------------

/// 强制压缩 `[lo, hi)` 区间（JSON）。
///
/// 语义与 Rust 侧 [`crate::db::DB::compact_range`] 一致：该区间涉及的文件逐层下压一级，
/// **不改变可见性**；返回 `{"schema":1,"input_files":N}`，`N` 是参与压缩的输入文件数
/// （区间写反时 `N = 0`，仍是成功）。
///
/// 与 `ebony_drop_range` 的区别：它只搬数据，不删数据。
///
/// # Safety
///
/// 同 [`ebony_drop_range`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_compact_range(
    db: *mut EbonyDb,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let lo = byte_slice(lo, lo_len, "lo")?;
        let hi = byte_slice(hi, hi_len, "hi")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let input_files = h.db.compact_range(lo, hi)?;
        let json = format!("{{\"schema\":1,\"input_files\":{input_files}}}");
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 逐段重算 vLog 存活字节（JSON，只读扫描 + 可修正计量）。
///
/// 返回 `{"schema":1,"deviation_bytes":N,"segments":[{"seg_id":1,
/// "recorded_live":N,"exact_live":N}, …]}`：`recorded_live` 是增量计量的记录值，
/// `exact_live` 是逐条扫描 + `current_ref` 判定得到的权威值，`deviation_bytes`
/// 是所有段的绝对偏差之和（健康库应长期为 0）。
///
/// 崩溃恢复后计量被标记不可信时，本调用会以权威值覆盖记录值，并清掉标记。
///
/// # Safety
///
/// 同 [`ebony_stats`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_recount_vlog(
    db: *mut EbonyDb,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let segs = h.db.recount_vlog()?;
        let deviation: u64 = segs
            .iter()
            .map(|s| s.recorded_live.abs_diff(s.exact_live))
            .sum();
        let mut json = format!("{{\"schema\":1,\"deviation_bytes\":{deviation},\"segments\":[");
        for (i, s) in segs.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"seg_id\":{},\"recorded_live\":{},\"exact_live\":{}}}",
                s.seg_id, s.recorded_live, s.exact_live
            ));
        }
        json.push_str("]}");
        let (p, len) = into_raw_bytes(json.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_json = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 以 Prometheus 文本曝光格式返回全部计数器（**不是** JSON，是 `text/plain`）。
///
/// 内容与 Rust 侧 [`crate::db::DB::metrics`] 的 `render_prometheus()` 完全相同
/// （`ebony_stats` 里的 `metrics` 段就是解析它生成的，两处不会漂移）。
/// 直接喂给 node_exporter 的 textfile collector 或任意 pull 型抓取器即可。
///
/// # Safety
///
/// 同 [`ebony_stats`]：`out_text`/`out_len` 必须可写，返回的缓冲区由
/// `ebony_bytes_free` 归还。
#[no_mangle]
pub unsafe extern "C" fn ebony_metrics_prometheus(
    db: *mut EbonyDb,
    out_text: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let text = h.db.metrics().render_prometheus();
        let (p, len) = into_raw_bytes(text.into_bytes());
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            *out_text = p;
            *out_len = len;
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 备份 / 恢复（M2，DD-106）
// ---------------------------------------------------------------------------

/// 备份输出回调：把 `buf` 全部写出。返回 0 表示成功，非 0 表示失败（中止备份）。
pub type EbonyWriteCb = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int>;

/// 恢复输入回调：读至多 `len` 字节到 `buf`。
/// 返回 >0 = 读到的字节数；0 = EOF；<0 = 出错（中止恢复）。
pub type EbonyReadCb = Option<unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> i64>;

struct CbWriter {
    cb: EbonyWriteCb,
    ctx: *mut c_void,
}

impl std::io::Write for CbWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(f) = self.cb else {
            return Err(std::io::Error::other("备份回调为 null"));
        };
        // SAFETY: 回调由调用方提供，契约见 ebony.h。
        let rc = unsafe { f(self.ctx, buf.as_ptr(), buf.len()) };
        if rc == 0 {
            Ok(buf.len())
        } else {
            Err(std::io::Error::other(format!("备份回调返回 {rc}")))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct CbReader {
    cb: EbonyReadCb,
    ctx: *mut c_void,
}

impl std::io::Read for CbReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(f) = self.cb else {
            return Ok(0);
        };
        // SAFETY: 回调由调用方提供，契约见 ebony.h。
        let n = unsafe { f(self.ctx, buf.as_mut_ptr(), buf.len()) };
        if n < 0 {
            Err(std::io::Error::other(format!("恢复回调返回 {n}")))
        } else {
            Ok((n as usize).min(buf.len()))
        }
    }
}

/// 把 C 侧路径字节串转成 `PathBuf`（必须是合法 UTF-8）。
fn path_arg(p: *const u8, len: usize, what: &str) -> Result<PathBuf, Error> {
    let b = if len == 0 {
        return Err(Error::InvalidOptions(format!("{what} 为空")));
    } else {
        // SAFETY: 调用方契约保证 `p` 至少 `len` 字节可读。
        unsafe { std::slice::from_raw_parts(p, len) }
    };
    let s = std::str::from_utf8(b)
        .map_err(|_| Error::InvalidOptions(format!("{what} 不是合法 UTF-8")))?;
    Ok(PathBuf::from(s))
}

/// 目录式备份到 `dst`（产物 `dst/ebony-<seqno>/`，可直接 open）。
///
/// # Safety
///
/// `db` 有效；`dst` 指向 `dst_len` 字节的可读路径；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_backup(
    db: *mut EbonyDb,
    dst: *const u8,
    dst_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let dst = path_arg(dst, dst_len, "dst")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.backup_to(&dst)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 流式备份：`EBONY-BACKUP v1` 容器通过 `cb` 写出。
///
/// # Safety
///
/// `db` 有效；`cb` 与 `ctx` 的契约由调用方保证；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_backup_stream(
    db: *mut EbonyDb,
    cb: EbonyWriteCb,
    ctx: *mut c_void,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cb.is_none() {
            return Err(Error::InvalidOptions("备份回调为 null".into()));
        }
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let mut w = CbWriter { cb, ctx };
        h.db.backup_to_writer(&mut w)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 从目录式备份 `src` 恢复到 `dst`（`dst` 必须不存在或为空目录）。
///
/// # Safety
///
/// `src`/`dst` 各自指向 `*_len` 字节的可读路径；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_restore(
    src: *const u8,
    src_len: usize,
    dst: *const u8,
    dst_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let src = path_arg(src, src_len, "src")?;
        let dst = path_arg(dst, dst_len, "dst")?;
        let io = crate::io::SyncIo::new();
        crate::backup::restore_from_dir(&io, &src, &dst)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 从流式备份恢复到 `dst`（容器由 `cb` 逐段提供）。
///
/// # Safety
///
/// `cb`/`ctx` 的契约由调用方保证；`dst` 指向 `dst_len` 字节的可读路径。
#[no_mangle]
pub unsafe extern "C" fn ebony_restore_stream(
    cb: EbonyReadCb,
    ctx: *mut c_void,
    dst: *const u8,
    dst_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if cb.is_none() {
            return Err(Error::InvalidOptions("恢复回调为 null".into()));
        }
        let dst = path_arg(dst, dst_len, "dst")?;
        let io = crate::io::SyncIo::new();
        let mut reader = CbReader { cb, ctx };
        crate::backup::restore_from_reader(&io, &mut reader, &dst)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 快照（M0.4：当前视图，不含时间点读）
// ---------------------------------------------------------------------------

/// 创建快照：冻结当前 Version 与 memtable 身份（DD-083）。
///
/// # Safety
///
/// `db` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_new(
    db: *const EbonyDb,
    err: *mut EbonyError,
) -> *mut EbonySnapshot {
    let r = guard(err, || {
        if db.is_null() {
            return Err(Error::InvalidOptions("db 句柄为 null".into()));
        }
        // SAFETY: 上面已判非空。
        let h = unsafe { &*db };
        Ok(Box::into_raw(Box::new(EbonySnapshot {
            reader: h.db.read_handle(),
            snap: h.db.scan_snapshot(),
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 在指定 seqno 上创建历史快照（DD-130）。
///
/// `seqno >= 当前` 取当前；早于回收下界返回 `EBONY_ERR_SNAPSHOT_TOO_OLD`(14)。
///
/// # Safety
///
/// `db` 有效；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_new_at(
    db: *const EbonyDb,
    seqno: u64,
    err: *mut EbonyError,
) -> *mut EbonySnapshot {
    let r = guard(err, || {
        if db.is_null() {
            return Err(Error::InvalidOptions("db 句柄为 null".into()));
        }
        // SAFETY: 上面已判非空。
        let h = unsafe { &*db };
        Ok(Box::into_raw(Box::new(EbonySnapshot {
            reader: h.db.read_handle(),
            snap: h.db.snapshot_at(seqno)?,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 快照读位置（创建时的 `read_seq`）。
///
/// # Safety
///
/// `snap` 有效。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_seqno(snap: *const EbonySnapshot) -> u64 {
    if snap.is_null() {
        return 0;
    }
    // SAFETY: 调用方契约保证 `snap` 有效。
    unsafe { (&*snap).snap.read_seq }
}

/// 快照上的点查。命中时 `*out_value` 非空，需用 [`ebony_bytes_free`] 归还。
///
/// 实现上借用扫描路径（区间 `[key, key||0x00)` 恰好只含该 key），因此与
/// `ebony_snapshot_cursor_new` 完全同一份可见性规则。
///
/// # Safety
///
/// `snap` 有效（句柄独立持 `core`，db 已归还也安全）；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_get(
    snap: *const EbonySnapshot,
    key: *const u8,
    key_len: usize,
    out_value: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if snap.is_null() {
            return Err(Error::InvalidOptions("snapshot 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证 `snap` 有效。
        let s = unsafe { &*snap };
        // SAFETY: 调用方契约保证 `key` 可读。
        let k = unsafe { std::slice::from_raw_parts(key, key_len) };
        let mut hi = Vec::with_capacity(k.len() + 1);
        hi.extend_from_slice(k);
        hi.push(0);
        // SAFETY: 句柄独立持 `core`，不借 db。
        let (rows, _) = s
            .reader
            .scan_page_with(&s.snap, Some(k), None, Some(&hi), 1)?;
        // SAFETY: 调用方契约保证出参可写。
        unsafe {
            match rows.into_iter().next() {
                Some((_, v)) => {
                    let (p, len) = into_raw_bytes(v);
                    *out_value = p;
                    *out_len = len;
                }
                None => {
                    *out_value = ptr::null_mut();
                    *out_len = 0;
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

/// 快照上的批量点查（`out` 的契约与 [`ebony_multi_get`] 相同）。
///
/// # Safety
///
/// 同 [`ebony_snapshot_get`]；`keys`/`out` 各 `n` 个元素。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_multi_get(
    snap: *const EbonySnapshot,
    keys: *const EbonySlice,
    n: usize,
    out: *mut EbonyKv,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        if snap.is_null() {
            return Err(Error::InvalidOptions("snapshot 句柄为 null".into()));
        }
        if n == 0 {
            return Ok(());
        }
        // SAFETY: 调用方契约保证 `keys`/`out` 各有 `n` 个元素。
        let ks = unsafe { std::slice::from_raw_parts(keys, n) };
        // SAFETY: 同上。
        let os = unsafe { std::slice::from_raw_parts_mut(out, n) };
        // SAFETY: 调用方契约保证 `snap` 有效。
        let s = unsafe { &*snap };
        for (i, ksl) in ks.iter().enumerate() {
            // SAFETY: 调用方契约保证每个 slice 可读。
            let k = unsafe { slice_ref(ksl) };
            let mut hi = Vec::with_capacity(k.len() + 1);
            hi.extend_from_slice(k);
            hi.push(0);
            let (rows, _) = s
                .reader
                .scan_page_with(&s.snap, Some(k), None, Some(&hi), 1)?;
            os[i].key = ptr::null_mut();
            os[i].key_len = 0;
            match rows.into_iter().next() {
                Some((_, v)) => {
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

/// 在快照上建游标（`lo` 含、`hi` 不含）。
///
/// # Safety
///
/// 同 [`ebony_cursor_new`]；`snap` 有效。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_cursor_new(
    snap: *const EbonySnapshot,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    // SAFETY: 契约由调用方保证。
    unsafe { make_snapshot_cursor(snap, lo, lo_len, hi, hi_len, false, false, err) }
}

/// 在快照上建游标 v2：`reverse` + `key_only`（DD-123）。
///
/// 反向遍历（`reverse != 0`）按 `[lo, hi)` 降序产出，与 [`ebony_cursor_new_v2`]
/// 的语义一致；`key_only` 同 [`ebony_cursor_new_v3`]（必须配 v2 帧取数）。
///
/// # Safety
///
/// 同 [`ebony_snapshot_cursor_new`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_cursor_new_v2(
    snap: *const EbonySnapshot,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    reverse: c_int,
    key_only: c_int,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    // SAFETY: 契约由调用方保证。
    unsafe {
        make_snapshot_cursor(
            snap,
            lo,
            lo_len,
            hi,
            hi_len,
            reverse != 0,
            key_only != 0,
            err,
        )
    }
}

/// 快照游标的共同实现。
///
/// # Safety
///
/// `snap` 有效；`lo`/`hi` 非空时各指向至少 `lo_len`/`hi_len` 个可读字节。
unsafe fn make_snapshot_cursor(
    snap: *const EbonySnapshot,
    lo: *const u8,
    lo_len: usize,
    hi: *const u8,
    hi_len: usize,
    reverse: bool,
    key_only: bool,
    err: *mut EbonyError,
) -> *mut EbonyCursor {
    let r = guard(err, || {
        if snap.is_null() {
            return Err(Error::InvalidOptions("snapshot 句柄为 null".into()));
        }
        // SAFETY: 调用方契约保证 `snap` 有效。
        let s = unsafe { &*snap };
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
        Ok(Box::into_raw(Box::new(EbonyCursor {
            reader: s.reader.clone(),
            snapshot: s.snap.clone(),
            lo: lo_v,
            hi: hi_v,
            after: None,
            at: None,
            reverse,
            key_only,
            buf: Vec::new(),
            done: false,
        })))
    });
    match r {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

/// 归还快照句柄。
///
/// 顺序无关：句柄独立持 `core`（[`ReadHandle`](crate::db::ReadHandle)），
/// **可以晚于 `ebony_db_free` 归还**，只是晚归还期间水位一直钉着（见
/// `ebony_stats` JSON 的 `snapshot_count`）。
///
/// # Safety
///
/// `snap` 必须来自 [`ebony_snapshot_new`]，且只能归还一次。
#[no_mangle]
pub unsafe extern "C" fn ebony_snapshot_free(snap: *mut EbonySnapshot) {
    if snap.is_null() {
        return;
    }
    // SAFETY: 调用方契约保证来自 `Box::into_raw` 且只归还一次。
    drop(unsafe { Box::from_raw(snap) });
}

// ---------------------------------------------------------------------------
// 自增序列（M4，DD-109）
// ---------------------------------------------------------------------------

/// 取序列 `name` 的下一个值（`当前值 + step`）。
///
/// 序列就是保留前缀 `\x00ebony/seq/` 下的普通 key ⇒ WAL / flush / 备份语义
/// 与普通写完全一致。`step` 传 0 只读不写。`*out_value` 由调用方分配。
///
/// # Safety
///
/// `name` 必须指向至少 `name_len` 个可读字节；`out_value`/`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_sequence_next(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    step: u64,
    out_value: *mut u64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let v = h.db.next_sequence(name, step)?;
        if !out_value.is_null() {
            // SAFETY: 调用方契约保证出参可写。
            unsafe { *out_value = v };
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 把序列设为 `value`（迁移/回滚用）。
///
/// # Safety
///
/// 同 [`ebony_sequence_next`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_sequence_set(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    value: u64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        h.db.set_sequence(name, value)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 读序列当前值（不存在写 0）。
///
/// # Safety
///
/// 同 [`ebony_sequence_next`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_sequence_get(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    out_value: *mut u64,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let v = h.db.get_sequence(name)?;
        if !out_value.is_null() {
            // SAFETY: 调用方契约保证出参可写。
            unsafe { *out_value = v };
        }
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

// ---------------------------------------------------------------------------
// 命名空间（M4，DD-109）
// ---------------------------------------------------------------------------
//
// 命名空间数据 key 的首字节是保留字节 `0x01`，公开写接口（`ebony_put` 等）
// 会拒绝它 ⇒ 绑定侧无法自己拼 key 写入，必须走这三个符号。读路径不校验保留
// 字节，所以点查 / 游标可以直接用 `ebony_namespace_open` 返回的前缀拼 key。

/// 打开（不存在则创建）命名空间，并通过 `out_prefix` 返回数据 key 前缀
/// （`[0x01][name_len][name]`，用 `ebony_bytes_free` 归还）。
///
/// 绑定侧拿到前缀后：读 = `ebony_get(prefix || key)`、扫 = 游标区间
/// `[prefix, prefix_upper)`（`prefix_upper` 由绑定侧按"末字节 +1"计算）；
/// 写 / 删必须用 [`ebony_namespace_put`] / [`ebony_namespace_delete`]。
///
/// 名字为空或超过 255 字节返回 `EBONY_ERR_INVALID_OPTIONS`。
///
/// # Safety
///
/// `name` 必须指向至少 `name_len` 个可读字节；`out_prefix`/`out_len`/`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_namespace_open(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    out_prefix: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let ns = crate::namespace::Namespace::open(&h.db, name)?;
        if !out_prefix.is_null() {
            let (p, len) = into_raw_bytes(ns.prefix().to_vec());
            // SAFETY: 调用方契约保证出参可写。
            unsafe {
                *out_prefix = p;
                if !out_len.is_null() {
                    *out_len = len;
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

/// 在命名空间里写一个键值（内部写入口，跳过保留前缀校验）。
///
/// # Safety
///
/// `name`/`key`/`value` 必须指向至少各自长度个可读字节；`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_namespace_put(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        let key = byte_slice(key, key_len, "key")?;
        let value = byte_slice(value, value_len, "value")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let mut k = crate::namespace::data_prefix(name)?;
        k.extend_from_slice(key);
        h.db.put_internal(&k, value)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 在命名空间里删一个键（不存在也成功）。
///
/// # Safety
///
/// 同 [`ebony_namespace_put`]。
#[no_mangle]
pub unsafe extern "C" fn ebony_namespace_delete(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    key: *const u8,
    key_len: usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        let key = byte_slice(key, key_len, "key")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let mut k = crate::namespace::data_prefix(name)?;
        k.extend_from_slice(key);
        h.db.delete_internal(&k)?;
        Ok(())
    });
    match r {
        Ok(()) => 0,
        Err(c) => c,
    }
}

/// 物理删除整个命名空间（数据 `drop_prefix` + 删元数据），返回统计 JSON
/// （字段同 [`ebony_drop_prefix`]，用 `ebony_bytes_free` 归还）。
///
/// # Safety
///
/// `name` 必须指向至少 `name_len` 个可读字节；`out_json`/`out_len`/`err` 可为 null。
#[no_mangle]
pub unsafe extern "C" fn ebony_namespace_drop(
    db: *mut EbonyDb,
    name: *const u8,
    name_len: usize,
    out_json: *mut *mut u8,
    out_len: *mut usize,
    err: *mut EbonyError,
) -> c_int {
    let r = guard(err, || {
        let name = byte_slice(name, name_len, "name")?;
        // SAFETY: 调用方契约保证 `db` 有效（null 会被拒绝）。
        let h = unsafe { db_ref(db)? };
        let prefix = crate::namespace::data_prefix(name)?;
        let out = h.db.drop_prefix(&prefix)?;
        h.db.delete_internal(&crate::namespace::meta_key(name)?)?;
        let json = drop_range_json(&out);
        if !out_json.is_null() {
            let (p, len) = into_raw_bytes(json.into_bytes());
            // SAFETY: 调用方契约保证出参可写。
            unsafe {
                *out_json = p;
                if !out_len.is_null() {
                    *out_len = len;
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

    #[test]
    fn options_handle_roundtrip_and_stats() {
        let dir = std::env::temp_dir().join(format!("ebony-capi-opts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut err = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        // SAFETY: 全部指针来自本模块的分配函数，按契约成对使用。
        unsafe {
            let o = ebony_options_new();
            assert!(!o.is_null());
            assert_eq!(
                ebony_options_set_u64(o, EBONY_OPT_SYNC_WRITES, 1, &mut err),
                0
            );
            assert_eq!(
                ebony_options_set_u64(o, EBONY_OPT_WRITE_BUFFER_BYTES, 1 << 20, &mut err),
                0
            );
            // 未知字段必须被拒而不是静默忽略。
            assert_eq!(
                ebony_options_set_u64(o, 9999, 1, &mut err),
                ErrorCode::InvalidOptions.as_i32()
            );
            // 浮点字段不能用 set_u64。
            assert_eq!(
                ebony_options_set_u64(o, EBONY_OPT_VLOG_GC_THRESHOLD, 0, &mut err),
                ErrorCode::InvalidOptions.as_i32()
            );
            assert_eq!(
                ebony_options_set_f64(o, EBONY_OPT_VLOG_GC_THRESHOLD, 0.5, &mut err),
                0
            );

            let raw = dir.to_string_lossy().into_owned().into_bytes();
            let db = ebony_db_open_with_options_at(o, raw.as_ptr(), raw.len(), &mut err);
            assert!(!db.is_null(), "打开失败，code={}", err.code);

            let (k, v) = (&b"k"[..], &b"v"[..]);
            assert_eq!(
                ebony_put(db, k.as_ptr(), k.len(), v.as_ptr(), v.len(), &mut err),
                0
            );

            let mut json: *mut u8 = ptr::null_mut();
            let mut len = 0usize;
            assert_eq!(ebony_stats(db, &mut json, &mut len, &mut err), 0);
            let s = String::from_utf8_lossy(std::slice::from_raw_parts(json, len)).into_owned();
            ebony_bytes_free(json, len);
            assert!(s.contains("\"level_files\""), "{s}");
            assert!(s.contains("\"metrics\""), "{s}");

            let mut vj: *mut u8 = ptr::null_mut();
            let mut vlen = 0usize;
            assert_eq!(ebony_verify(db, &mut vj, &mut vlen, &mut err), 0);
            let vs = String::from_utf8_lossy(std::slice::from_raw_parts(vj, vlen)).into_owned();
            ebony_bytes_free(vj, vlen);
            assert!(vs.starts_with("{\"schema\":1,\"ok\":true"), "{vs}");

            // 快照点查：读到刚写入的值，且释放路径成对。
            let snap = ebony_snapshot_new(db, &mut err);
            assert!(!snap.is_null());
            let mut out: *mut u8 = ptr::null_mut();
            let mut olen = 0usize;
            assert_eq!(
                ebony_snapshot_get(snap, k.as_ptr(), k.len(), &mut out, &mut olen, &mut err),
                0
            );
            assert_eq!(std::slice::from_raw_parts(out, olen), b"v");
            ebony_bytes_free(out, olen);
            ebony_snapshot_free(snap);

            ebony_bytes_free(ptr::null_mut(), 0);
            ebony_db_free(db, &mut err);
            ebony_options_free(o);
            ebony_error_free(&mut err);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_range_recount_and_prometheus() {
        let dir = std::env::temp_dir().join(format!("ebony-capi-s4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut err = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        let raw = dir.to_string_lossy().into_owned().into_bytes();
        // SAFETY: 指针均来自本模块分配函数 / 栈上有效数据，按契约成对使用。
        unsafe {
            let db = ebony_db_open(raw.as_ptr(), raw.len(), 1, 0, &mut err);
            assert!(!db.is_null(), "打开失败，code={}", err.code);
            for i in 0u32..200 {
                let k = format!("k{i:04}");
                let v = vec![b'v'; 512];
                assert_eq!(
                    ebony_put(db, k.as_ptr(), k.len(), v.as_ptr(), v.len(), &mut err),
                    0
                );
            }

            // 手动压缩：只搬不删，返回参与压缩的文件数（可能为 0，取决于层内是否有文件）。
            let (lo, hi) = (&b"k0000"[..], &b"k9999"[..]);
            let mut pre_out: *mut u8 = ptr::null_mut();
            let mut pre_len = 0usize;
            let mut pre_found: c_int = -1;
            let pre_k = b"k0100";
            assert_eq!(
                ebony_get(
                    db,
                    pre_k.as_ptr(),
                    pre_k.len(),
                    &mut pre_out,
                    &mut pre_len,
                    &mut pre_found,
                    &mut err
                ),
                0
            );
            assert_eq!(pre_found, 1, "压缩前就该能读到（out_found=1 表示命中）");
            ebony_bytes_free(pre_out, pre_len);
            let mut json: *mut u8 = ptr::null_mut();
            let mut len = 0usize;
            assert_eq!(
                ebony_compact_range(
                    db,
                    lo.as_ptr(),
                    lo.len(),
                    hi.as_ptr(),
                    hi.len(),
                    &mut json,
                    &mut len,
                    &mut err
                ),
                0
            );
            let s = String::from_utf8_lossy(std::slice::from_raw_parts(json, len)).into_owned();
            ebony_bytes_free(json, len);
            assert!(s.starts_with("{\"schema\":1,\"input_files\":"), "{s}");

            // 数据没被删：压缩后仍可读。
            let mut out: *mut u8 = ptr::null_mut();
            let mut olen = 0usize;
            let mut found: c_int = -1;
            let k = b"k0100";
            assert_eq!(
                ebony_get(
                    db,
                    k.as_ptr(),
                    k.len(),
                    &mut out,
                    &mut olen,
                    &mut found,
                    &mut err
                ),
                0
            );
            assert_eq!(found, 1, "压缩后 k0100 必须还在（out_found=1 表示命中）");
            assert_eq!(olen, 512);
            ebony_bytes_free(out, olen);

            // 计量重算：活跃段不参与，偏差应为 0。
            let mut rj: *mut u8 = ptr::null_mut();
            let mut rlen = 0usize;
            assert_eq!(ebony_recount_vlog(db, &mut rj, &mut rlen, &mut err), 0);
            let rs = String::from_utf8_lossy(std::slice::from_raw_parts(rj, rlen)).into_owned();
            ebony_bytes_free(rj, rlen);
            assert!(rs.contains("\"deviation_bytes\":0"), "{rs}");

            // Prometheus 文本：不是 JSON，含已知指标名与 HELP/TYPE 行。
            let mut tp: *mut u8 = ptr::null_mut();
            let mut tlen = 0usize;
            assert_eq!(
                ebony_metrics_prometheus(db, &mut tp, &mut tlen, &mut err),
                0
            );
            let text = String::from_utf8_lossy(std::slice::from_raw_parts(tp, tlen)).into_owned();
            ebony_bytes_free(tp, tlen);
            assert!(text.contains("# TYPE ebony_puts_total counter"), "{text}");
            assert!(!text.starts_with('{'), "Prometheus 输出不应是 JSON：{text}");

            ebony_db_free(db, &mut err);
            ebony_error_free(&mut err);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn null_options_handle_is_rejected() {
        let mut err = EbonyError {
            code: 0,
            message: ptr::null_mut(),
        };
        // SAFETY: 传 null 句柄，函数内部会拒绝（这是被测行为）。
        unsafe {
            let rc = ebony_options_set_u64(ptr::null_mut(), EBONY_OPT_SYNC_WRITES, 1, &mut err);
            assert_eq!(rc, ErrorCode::InvalidOptions.as_i32());
            ebony_error_free(&mut err);
            let db =
                ebony_db_open_with_options_at(ptr::null(), b"/tmp".as_ptr(), 4, ptr::null_mut());
            assert!(db.is_null());
        }
    }
}
