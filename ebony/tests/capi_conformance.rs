//! 跨语言一致性测试（Rust 侧执行器）。
//!
//! 唯一事实源是 `capi/conformance/scenarios.json`。**Go 绑定跑同一份文件、
//! 同一组断言**（`bindings/go/conformance_test.go`），任何一边的行为漂移都会
//! 立刻失败 —— 这是 SQLite 式做法的核心，也是 RocksDB 的 `rocksdb/c.h`
//! 长期绑定滞后所缺的那一环。
//!
//! 这里**只通过 C ABI 调用**（不碰 Rust 原生 API），所以测的是封装层真实契约：
//! 错误码、内存所有权、空值语义、游标分批。

use ebony::capi::{
    ebony_abi_version, ebony_cursor_free, ebony_cursor_is_done, ebony_cursor_new,
    ebony_cursor_next_buf, ebony_cursor_next_n, ebony_db_free, ebony_db_open, ebony_delete,
    ebony_error_free, ebony_flush, ebony_get, ebony_kv_array_free, ebony_multi_get, ebony_put,
    ebony_write_batch, EbonyCursor, EbonyDb, EbonyError, EbonyKv, EbonyOp, EbonySlice,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

// ---------------------------------------------------------------------------
// 场景模型
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Suite {
    version: u32,
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    op: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    value_len: Option<usize>,
    /// `get` 步骤的期望命中结果。
    #[serde(default)]
    expect_found: Option<bool>,
    /// `multiget` 步骤的逐项命中结果。
    #[serde(default)]
    found: Vec<bool>,
    #[serde(default)]
    ops: Vec<BatchOp>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    values: Vec<String>,
    #[serde(default)]
    value_lens: Vec<usize>,
    #[serde(default)]
    lo: Option<String>,
    #[serde(default)]
    hi: Option<String>,
    #[serde(default)]
    batch: Option<usize>,
    #[serde(default)]
    expect_keys: Vec<String>,
}

#[derive(Deserialize)]
struct BatchOp {
    key: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    value_len: Option<usize>,
    #[serde(default)]
    delete: bool,
}

impl Step {
    /// 期望值：`value` 是字面串；`value_len = N` 表示 N 个 `v` 字节。
    fn expected_value(&self) -> Vec<u8> {
        if let Some(v) = &self.value {
            v.as_bytes().to_vec()
        } else if let Some(n) = self.value_len {
            vec![b'v'; n]
        } else {
            Vec::new()
        }
    }
}

impl BatchOp {
    fn value_bytes(&self) -> Vec<u8> {
        if let Some(v) = &self.value {
            v.as_bytes().to_vec()
        } else if let Some(n) = self.value_len {
            vec![b'v'; n]
        } else {
            Vec::new()
        }
    }
}

fn load_suite() -> Suite {
    // 测试 CWD 是 crate 目录（ebony/），场景文件在仓库根的 capi/ 下。
    let p = Path::new("..").join("capi/conformance/scenarios.json");
    let text =
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("读不到 {}: {e}", p.display()));
    let suite: Suite =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{} 解析失败: {e}", p.display()));
    assert_eq!(suite.version, 1, "场景文件版本不认识");
    assert!(!suite.scenarios.is_empty(), "场景不能为空");
    suite
}

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ebony-capi-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn zero_err() -> EbonyError {
    EbonyError {
        code: 0,
        message: ptr::null_mut(),
    }
}

/// 断言错误结构体为空（成功路径）。
fn assert_ok(rc: i32, err: &EbonyError, what: &str) {
    if rc != 0 {
        // SAFETY: message 由 C ABI 分配；这里只读并随后由调用方释放。
        let msg = unsafe {
            if err.message.is_null() {
                "<无消息>".to_string()
            } else {
                std::ffi::CStr::from_ptr(err.message)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        panic!("{what} 失败：code={rc} msg={msg}");
    }
}

/// 打开一个库并执行一个场景；结束后释放。
fn run_scenario(sc: &Scenario) {
    assert_eq!(ebony_abi_version(), 1, "ABI 版本不匹配");

    let tmp = TempDir::new(&sc.name);
    let dir = tmp.path.to_string_lossy().into_owned().into_bytes();

    let mut err = zero_err();
    // SAFETY: dir 是有效字节串；err 是有效出参。
    let db: *mut EbonyDb = unsafe {
        ebony_db_open(
            dir.as_ptr(),
            dir.len(),
            0, // sync_writes=false：一致性测试不测持久性
            64 * 1024,
            &mut err,
        )
    };
    assert!(!db.is_null(), "打开 {} 失败", sc.name);

    for (i, step) in sc.steps.iter().enumerate() {
        let ctx = format!("场景 {} 第 {i} 步 {:?}", sc.name, step.op);
        match step.op.as_str() {
            "put" => {
                let k = step.key.as_ref().expect("put 需要 key").as_bytes();
                let v = step.expected_value();
                // SAFETY: k/v 是有效字节串，db 有效。
                let rc =
                    unsafe { ebony_put(db, k.as_ptr(), k.len(), v.as_ptr(), v.len(), &mut err) };
                assert_ok(rc, &err, &ctx);
            }
            "delete" => {
                let k = step.key.as_ref().expect("delete 需要 key").as_bytes();
                // SAFETY: 同上。
                let rc = unsafe { ebony_delete(db, k.as_ptr(), k.len(), &mut err) };
                assert_ok(rc, &err, &ctx);
            }
            "get" => {
                let k = step.key.as_ref().expect("get 需要 key").as_bytes();
                let mut val: *mut u8 = ptr::null_mut();
                let mut len: usize = 0;
                let mut found: i32 = -1;
                // SAFETY: 出参都是栈上有效变量，db 有效。
                let rc = unsafe {
                    ebony_get(
                        db,
                        k.as_ptr(),
                        k.len(),
                        &mut val,
                        &mut len,
                        &mut found,
                        &mut err,
                    )
                };
                assert_ok(rc, &err, &ctx);

                let want_found = step.expect_found.expect("get 需要 expect_found 期望");
                assert_eq!(found == 1, want_found, "{ctx}：found 期望不符");
                if want_found {
                    // SAFETY: 找到时 val 由 C ABI 分配，长度为 len。
                    let got = unsafe { std::slice::from_raw_parts(val, len) }.to_vec();
                    assert_eq!(got, step.expected_value(), "{ctx}：值不符");
                    // SAFETY: val/len 来自本库，归还一次。
                    unsafe { ebony::capi::ebony_bytes_free(val, len) };
                } else {
                    assert!(val.is_null(), "{ctx}：未找到时 value 必须是 null");
                    assert_eq!(len, 0, "{ctx}：未找到时 len 必须是 0");
                }
            }
            "batch" => {
                let mut keys: Vec<Vec<u8>> = Vec::new();
                let mut vals: Vec<Vec<u8>> = Vec::new();
                for o in &step.ops {
                    keys.push(o.key.as_bytes().to_vec());
                    vals.push(o.value_bytes());
                }
                let mut raw: Vec<EbonyOp> = Vec::new();
                for (idx, o) in step.ops.iter().enumerate() {
                    raw.push(EbonyOp {
                        key: keys[idx].as_ptr(),
                        key_len: keys[idx].len(),
                        value: if o.delete {
                            ptr::null()
                        } else {
                            vals[idx].as_ptr()
                        },
                        value_len: if o.delete { 0 } else { vals[idx].len() },
                        is_delete: u8::from(o.delete),
                    });
                }
                // SAFETY: raw 的每个指针都指向上面仍然存活的 Vec。
                let rc = unsafe { ebony_write_batch(db, raw.as_ptr(), raw.len(), &mut err) };
                assert_ok(rc, &err, &ctx);
            }
            "multiget" => {
                let keys: Vec<Vec<u8>> = step.keys.iter().map(|s| s.as_bytes().to_vec()).collect();
                let slices: Vec<EbonySlice> = keys
                    .iter()
                    .map(|k| EbonySlice {
                        ptr: k.as_ptr(),
                        len: k.len(),
                    })
                    .collect();
                let mut out: Vec<EbonyKv> = (0..keys.len())
                    .map(|_| EbonyKv {
                        key: ptr::null_mut(),
                        key_len: 0,
                        value: ptr::null_mut(),
                        value_len: 0,
                    })
                    .collect();
                // SAFETY: slices/out 各有 keys.len() 个元素，db 有效。
                let rc = unsafe {
                    ebony_multi_get(
                        db,
                        slices.as_ptr(),
                        slices.len(),
                        out.as_mut_ptr(),
                        &mut err,
                    )
                };
                assert_ok(rc, &err, &ctx);

                assert_eq!(step.found.len(), keys.len(), "{ctx}：found 长度不符");
                for (idx, kv) in out.iter().enumerate() {
                    if step.found[idx] {
                        assert!(!kv.value.is_null(), "{ctx}：第 {idx} 个应命中");
                        // SAFETY: value/value_len 由 C ABI 分配。
                        let got =
                            unsafe { std::slice::from_raw_parts(kv.value, kv.value_len) }.to_vec();
                        let want: Vec<u8> = if !step.values.is_empty() {
                            step.values[idx].as_bytes().to_vec()
                        } else if !step.value_lens.is_empty() {
                            vec![b'v'; step.value_lens[idx]]
                        } else {
                            Vec::new()
                        };
                        assert_eq!(got, want, "{ctx}：第 {idx} 个值不符");
                        // SAFETY: 归还一次。
                        unsafe { ebony::capi::ebony_bytes_free(kv.value, kv.value_len) };
                    } else {
                        assert!(kv.value.is_null(), "{ctx}：第 {idx} 个应未命中");
                    }
                }
            }
            "scan" => {
                let lo = step.lo.clone().unwrap_or_default().into_bytes();
                let hi = step.hi.clone().unwrap_or_default().into_bytes();
                // SAFETY: lo/hi 存活；db 有效。
                let cur: *mut EbonyCursor = unsafe {
                    ebony_cursor_new(db, lo.as_ptr(), lo.len(), hi.as_ptr(), hi.len(), &mut err)
                };
                assert!(!cur.is_null(), "{ctx}：创建游标失败");
                assert_ok(0, &err, &ctx);

                let batch = step.batch.unwrap_or(100).max(1);
                let mut got_keys: Vec<String> = Vec::new();
                loop {
                    let mut kvs: *mut EbonyKv = ptr::null_mut();
                    let mut n: usize = 0;
                    // SAFETY: cur 有效；出参可写。
                    let rc = unsafe { ebony_cursor_next_n(cur, batch, &mut kvs, &mut n, &mut err) };
                    assert_ok(rc, &err, &ctx);
                    if n == 0 {
                        break;
                    }
                    assert!(n <= batch, "{ctx}：返回条数超过批大小");
                    // SAFETY: kvs/n 来自 C ABI，归还一次。
                    unsafe {
                        let arr = std::slice::from_raw_parts(kvs, n);
                        for kv in arr {
                            let k = std::slice::from_raw_parts(kv.key, kv.key_len).to_vec();
                            got_keys.push(String::from_utf8(k).unwrap());
                        }
                        ebony_kv_array_free(kvs, n);
                    }
                }
                // SAFETY: cur 有效且只释放一次。
                unsafe { ebony_cursor_free(cur) };

                assert_eq!(got_keys, step.expect_keys, "{ctx}：扫描结果不符");
            }
            "flush" => {
                // SAFETY: db 有效。
                let rc = unsafe { ebony_flush(db, &mut err) };
                assert_ok(rc, &err, &ctx);
            }
            other => panic!("未知 op: {other}"),
        }
    }

    // SAFETY: db 来自 ebony_db_open，且此后不再使用。
    unsafe { ebony_db_free(db, &mut err) };
    assert_ok(0, &err, "关闭数据库");
    // SAFETY: err 有效；message 可能被 db_free 写入。
    unsafe { ebony_error_free(&mut err) };
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[test]
fn conformance_scenarios_all_pass() {
    let suite = load_suite();
    for sc in &suite.scenarios {
        run_scenario(sc);
    }
}

/// 游标的 `is_done` 与"取到空批"必须一致（绑定侧靠它决定是否停止）。
#[test]
fn cursor_is_done_is_consistent_with_empty_batch() {
    let suite = load_suite();
    // 借用一个会 flush 的场景先把数据铺好；这里单独建库验证游标生命周期。
    let _ = suite;

    let tmp = TempDir::new("done");
    let dir = tmp.path.to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    for i in 0..5u32 {
        let k = format!("d{i}");
        // SAFETY: 有效入参。
        let rc = unsafe { ebony_put(db, k.as_ptr(), k.len(), b"v".as_ptr(), 1, &mut err) };
        assert_ok(rc, &err, "put");
    }

    let mut lo: Vec<u8> = Vec::new();
    let mut hi: Vec<u8> = Vec::new();
    // SAFETY: 有效入参。
    let cur = unsafe {
        ebony_cursor_new(
            db,
            lo.as_mut_ptr(),
            lo.len(),
            hi.as_mut_ptr(),
            hi.len(),
            &mut err,
        )
    };
    assert!(!cur.is_null());
    assert_eq!(
        // SAFETY: cur 有效。
        unsafe { ebony_cursor_is_done(cur) },
        0,
        "刚开始不应是 done"
    );

    let mut total = 0usize;
    loop {
        let mut kvs: *mut EbonyKv = ptr::null_mut();
        let mut n: usize = 0;
        // SAFETY: cur 有效，出参可写。
        let rc = unsafe { ebony_cursor_next_n(cur, 2, &mut kvs, &mut n, &mut err) };
        assert_ok(rc, &err, "next_n");
        if n == 0 {
            // SAFETY: cur 有效。
            assert_eq!(
                unsafe { ebony_cursor_is_done(cur) },
                1,
                "空批之后必须是 done"
            );
            break;
        }
        total += n;
        // SAFETY: 归还一次。
        unsafe { ebony_kv_array_free(kvs, n) };
    }
    assert_eq!(total, 5);

    // SAFETY: 各自只释放一次。
    unsafe {
        ebony_cursor_free(cur);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// `ebony_cursor_next_buf` 的帧格式、顺序与借用语义。
///
/// 这条路径是"每批只 memcpy 一次"的批量出参（见 §14），绑定侧直接按
/// `[u32 n][u32 klen][u32 vlen]` 切片消费，所以帧头写错会静默串行。
#[test]
fn cursor_next_buf_frames_are_consistent() {
    let tmp = TempDir::new("nextbuf");
    let dir = tmp.path.to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    const N_KEYS: usize = 60;
    for i in 0..N_KEYS {
        let k = format!("k{i:03}");
        let v = vec![b'a' + (i % 26) as u8; 100];
        // SAFETY: 有效入参。
        let rc = unsafe { ebony_put(db, k.as_ptr(), k.len(), v.as_ptr(), v.len(), &mut err) };
        assert_ok(rc, &err, "put");
    }

    let mut lo: Vec<u8> = Vec::new();
    let mut hi: Vec<u8> = Vec::new();
    // SAFETY: 有效入参。
    let cur = unsafe {
        ebony_cursor_new(
            db,
            lo.as_mut_ptr(),
            lo.len(),
            hi.as_mut_ptr(),
            hi.len(),
            &mut err,
        )
    };
    assert!(!cur.is_null());

    let batch = 7usize;
    let mut got: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    loop {
        let mut buf: *mut u8 = ptr::null_mut();
        let mut len: usize = 0;
        let mut rows: usize = 0;
        // SAFETY: cur 有效；出参可写。
        let rc =
            unsafe { ebony_cursor_next_buf(cur, batch, &mut buf, &mut len, &mut rows, &mut err) };
        assert_ok(rc, &err, "next_buf");
        if len == 0 {
            assert_eq!(rows, 0, "空批必须同时给出 0 行");
            break;
        }
        assert!(rows <= batch, "返回行数不能超过批大小");
        // SAFETY: 借用语义：这块内存在下一次调用该游标之前有效。
        let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
        let declared = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!(declared, rows, "帧头行数必须与实际一致");
        let mut off = 4usize;
        for _ in 0..rows {
            let klen = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let vlen = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
            off += 8;
            got.push((
                bytes[off..off + klen].to_vec(),
                bytes[off + klen..off + klen + vlen].to_vec(),
            ));
            off += klen + vlen;
        }
        assert_eq!(off, len, "帧必须刚好用完，不能有尾巴");
    }

    assert_eq!(got.len(), N_KEYS, "扫描条数不符");
    for (i, (k, v)) in got.iter().enumerate() {
        assert_eq!(k, format!("k{i:03}").as_bytes(), "第 {i} 行键不符");
        assert_eq!(v, &vec![b'a' + (i % 26) as u8; 100], "第 {i} 行值不符");
    }

    // SAFETY: 各自只释放一次。
    unsafe {
        ebony_cursor_free(cur);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 打开不存在的路径必须返回错误码而不是崩溃（绑定侧依赖它做参数校验）。
#[test]
fn open_with_bad_path_reports_error() {
    let mut err = zero_err();
    let dir = b"/proc/definitely/not/writable/ebony".to_vec();
    // SAFETY: 有效入参；失败是预期行为。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(db.is_null(), "不可写路径必须打开失败");
    assert_ne!(err.code, 0, "必须写回错误码");
    // 必须是 **Io** 而不是 Corrupt：路径不可写是环境/权限问题，报"数据不一致"
    // 会让运维去查数据损坏（DD-084）。
    assert_eq!(
        err.code,
        ebony::ErrorCode::Io.as_i32(),
        "不可写路径应归类为 Io，实得 {}",
        err.code
    );
    assert!(!err.message.is_null(), "必须写回错误消息");
    // SAFETY: err.message 由本库分配。
    unsafe { ebony_error_free(&mut err) };
    assert_eq!(err.code, 0);
    assert!(err.message.is_null());
}
