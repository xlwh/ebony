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
    ebony_abi_version, ebony_bytes_free, ebony_cursor_free, ebony_cursor_is_done, ebony_cursor_new,
    ebony_cursor_new_v3, ebony_cursor_next_buf, ebony_cursor_next_buf_v2, ebony_cursor_next_n,
    ebony_db_free, ebony_db_open, ebony_delete, ebony_error_free, ebony_flush, ebony_get,
    ebony_get_with_expiry, ebony_kv_array_free, ebony_multi_get, ebony_put, ebony_put_ttl,
    ebony_snapshot_cursor_new_v2, ebony_snapshot_free, ebony_snapshot_get, ebony_snapshot_new,
    ebony_snapshot_new_at, ebony_snapshot_seqno, ebony_subscribe_v2, ebony_subscription_free,
    ebony_watch_free, ebony_watch_new, ebony_watch_poll, ebony_write_batch, EbonyCursor, EbonyDb,
    EbonyError, EbonyKv, EbonyOp, EbonySlice, EbonySnapshot,
};
use serde::Deserialize;
use std::path::Path;
use std::ptr;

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

mod common;
use common::TempDir;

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
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();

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
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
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
                // SAFETY: 同上一行的理由：`cur` 由 `ebony_cursor_new` 得到且尚未释放，
                // `ebony_cursor_is_done` 只读游标状态、不取得所有权。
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
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    const N_KEYS: usize = 60;
    for i in 0..N_KEYS {
        let k = format!("k{i:03}");
        let v = [b'a' + (i % 26) as u8; 100];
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

// ---------------------------------------------------------------------------
// DD-122 / DD-123 / DD-124：过期时刻、key-only 扫描、订阅前缀过滤
// ---------------------------------------------------------------------------

/// `ebony_get_with_expiry`：无 TTL / 有 TTL / 已过期 / 不存在 四种情况。
#[test]
fn get_with_expiry_reports_ttl() {
    let tmp = TempDir::new("getexp");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put(db, b"plain".as_ptr(), 5, b"v".as_ptr(), 1, &mut err),
            &err,
            "put",
        );
        assert_ok(
            ebony_put_ttl(db, b"ttl".as_ptr(), 3, b"v".as_ptr(), 1, 60_000, &mut err),
            &err,
            "put_ttl",
        );
        assert_ok(
            ebony_put_ttl(db, b"gone".as_ptr(), 4, b"v".as_ptr(), 1, 0, &mut err),
            &err,
            "put_ttl(0)",
        );
    }

    let mut get = |key: &[u8]| {
        let mut val: *mut u8 = ptr::null_mut();
        let mut len: usize = 0;
        let mut found: i32 = -1;
        let mut expires: u64 = 1;
        // SAFETY: 出参都是栈上有效变量，db 有效。
        let rc = unsafe {
            ebony_get_with_expiry(
                db,
                key.as_ptr(),
                key.len(),
                &mut val,
                &mut len,
                &mut found,
                &mut expires,
                &mut err,
            )
        };
        assert_ok(rc, &err, "get_with_expiry");
        if found == 1 {
            // SAFETY: 命中时 val 由 C ABI 分配。
            let v = unsafe { std::slice::from_raw_parts(val, len) }.to_vec();
            // SAFETY: 只归还一次。
            unsafe { ebony::capi::ebony_bytes_free(val, len) };
            (Some(v), expires)
        } else {
            assert!(val.is_null(), "未命中时 value 必须是 null");
            assert_eq!(expires, 0, "未命中时 expires_at 必须是 0");
            (None, expires)
        }
    };

    let (v, exp) = get(b"plain");
    assert_eq!(v.as_deref(), Some(&b"v"[..]));
    assert_eq!(exp, 0, "无 TTL 的行 expires_at 必须是 0");

    let (v, exp) = get(b"ttl");
    assert_eq!(v.as_deref(), Some(&b"v"[..]));
    assert!(
        exp >= before + 60_000,
        "TTL 行必须给出不小于 now+ttl 的绝对时刻，实得 {exp}"
    );

    assert_eq!(get(b"gone").0, None, "ttl_ms=0 必须立刻不可见");
    assert_eq!(get(b"missing").0, None);
}

/// key-only 游标（DD-123）：只产出键、vlen 恒为 0，但它必须配 v2 帧。
#[test]
fn key_only_cursor_skips_values() {
    let tmp = TempDir::new("keyonly");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    for i in 0..10 {
        let k = format!("k{i:02}");
        let v = [b'v'; 200];
        // SAFETY: 有效入参。
        unsafe {
            assert_ok(
                ebony_put(db, k.as_ptr(), k.len(), v.as_ptr(), v.len(), &mut err),
                &err,
                "put",
            );
        }
    }
    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put_ttl(db, b"kt".as_ptr(), 2, b"v".as_ptr(), 1, 60_000, &mut err),
            &err,
            "put_ttl",
        );
    }

    let mut lo: Vec<u8> = Vec::new();
    let mut hi: Vec<u8> = Vec::new();
    // SAFETY: 有效入参。
    let cur = unsafe {
        ebony_cursor_new_v3(
            db,
            lo.as_mut_ptr(),
            lo.len(),
            hi.as_mut_ptr(),
            hi.len(),
            0,
            1,
            &mut err,
        )
    };
    assert!(!cur.is_null());

    // key-only 游标必须拒绝 v1 帧接口（否则调用方会静默丢掉过期时刻）。
    let mut v1buf: *mut u8 = ptr::null_mut();
    let mut v1len: usize = 0;
    let mut v1n: usize = 0;
    // SAFETY: 有效入参。
    let rc = unsafe { ebony_cursor_next_buf(cur, 3, &mut v1buf, &mut v1len, &mut v1n, &mut err) };
    assert_eq!(
        rc,
        ebony::ErrorCode::InvalidOptions.as_i32(),
        "key-only 游标用 v1 帧必须报 InvalidOptions"
    );
    // SAFETY: err.message 由本库分配。
    unsafe { ebony_error_free(&mut err) };

    let mut got: Vec<(Vec<u8>, usize, u64)> = Vec::new();
    loop {
        let mut buf: *mut u8 = ptr::null_mut();
        let mut len: usize = 0;
        let mut rows: usize = 0;
        // SAFETY: cur 有效；出参可写。
        let rc =
            unsafe { ebony_cursor_next_buf_v2(cur, 4, &mut buf, &mut len, &mut rows, &mut err) };
        assert_ok(rc, &err, "next_buf_v2");
        if len == 0 {
            assert_eq!(rows, 0);
            break;
        }
        // SAFETY: 借用语义：这块内存在下一次调用该游标之前有效。
        let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
        let declared = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!(declared, rows);
        let mut off = 4usize;
        for _ in 0..rows {
            let klen = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let vlen = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
            let exp = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
            off += 16;
            got.push((bytes[off..off + klen].to_vec(), vlen, exp));
            off += klen + vlen;
        }
        assert_eq!(off, len, "v2 帧必须刚好用完，不能有尾巴");
    }

    let keys: Vec<Vec<u8>> = got.iter().map(|(k, _, _)| k.clone()).collect();
    let mut want: Vec<Vec<u8>> = (0..10).map(|i| format!("k{i:02}").into_bytes()).collect();
    want.push(b"kt".to_vec());
    assert_eq!(keys, want, "key-only 扫描必须与普通扫描的键集合一致");
    for (k, vlen, _) in &got {
        assert_eq!(*vlen, 0, "key-only 行的 vlen 必须为 0（键 {:?}）", k);
    }
    let ttl_row = got.iter().find(|(k, _, _)| k == b"kt").unwrap();
    assert!(ttl_row.2 > 0, "key-only 行走也要给出 expires_at");

    // SAFETY: 各自只释放一次。
    unsafe {
        ebony_cursor_free(cur);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 快照游标补齐反向（DD-123 的伴随交付）。
#[test]
fn snapshot_cursor_supports_reverse() {
    let tmp = TempDir::new("snaprev");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    for c in [b'a', b'b', b'c', b'd', b'e'] {
        let k = [c];
        // SAFETY: 有效入参。
        unsafe {
            assert_ok(
                ebony_put(db, k.as_ptr(), 1, b"v".as_ptr(), 1, &mut err),
                &err,
                "put",
            );
        }
    }

    // SAFETY: 有效入参。
    let snap = unsafe { ebony_snapshot_new(db, &mut err) };
    assert!(!snap.is_null());

    let mut lo: Vec<u8> = Vec::new();
    let mut hi: Vec<u8> = Vec::new();
    // SAFETY: 有效入参。
    let cur = unsafe {
        ebony_snapshot_cursor_new_v2(
            snap,
            lo.as_mut_ptr(),
            lo.len(),
            hi.as_mut_ptr(),
            hi.len(),
            1,
            0,
            &mut err,
        )
    };
    assert!(!cur.is_null(), "快照反向游标必须能创建");

    let mut keys: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut buf: *mut u8 = ptr::null_mut();
        let mut len: usize = 0;
        let mut rows: usize = 0;
        // SAFETY: cur 有效；出参可写。
        let rc = unsafe { ebony_cursor_next_buf(cur, 2, &mut buf, &mut len, &mut rows, &mut err) };
        assert_ok(rc, &err, "next_buf");
        if len == 0 {
            break;
        }
        // SAFETY: 借用缓冲在下次调用前有效。
        let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
        let mut off = 4usize;
        for _ in 0..rows {
            let klen = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let vlen = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
            off += 8;
            keys.push(bytes[off..off + klen].to_vec());
            off += klen + vlen;
        }
    }
    assert_eq!(
        keys,
        vec![
            b"e".to_vec(),
            b"d".to_vec(),
            b"c".to_vec(),
            b"b".to_vec(),
            b"a".to_vec()
        ],
        "快照反向游标必须按键降序"
    );

    // SAFETY: 各自只释放一次；游标先于快照、快照先于 db。
    unsafe {
        ebony_cursor_free(cur);
        ebony_snapshot_free(snap);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 订阅前缀过滤在引擎内完成（DD-124）：不相干的写不投递、也不占队列。
#[test]
fn subscribe_prefix_filters_in_engine() {
    use std::sync::mpsc;
    use std::sync::Mutex;
    use std::time::Duration;

    struct Sink {
        keys: Mutex<Vec<Vec<u8>>>,
        tx: mpsc::Sender<()>,
    }

    unsafe extern "C" fn on_change(
        ctx: *mut std::os::raw::c_void,
        ops: *const EbonyOp,
        n: usize,
        _seqno: u64,
    ) {
        // SAFETY: ctx 是 Sink 的地址，生命周期覆盖整个订阅（测试内保证）。
        let sink = unsafe { &*(ctx as *const Sink) };
        let mut g = sink.keys.lock().unwrap();
        // SAFETY: 回调期间 `ops` 指向 `n` 个有效的 `EbonyOp`（ABI 契约）。
        for op in unsafe { std::slice::from_raw_parts(ops, n) } {
            // SAFETY: 回调期间 key 有效。
            g.push(unsafe { std::slice::from_raw_parts(op.key, op.key_len) }.to_vec());
        }
        let _ = sink.tx.send(());
    }

    let tmp = TempDir::new("subprefix");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    let (tx, rx) = mpsc::channel();
    let sink = Sink {
        keys: Mutex::new(Vec::new()),
        tx,
    };
    let prefix = b"app/";
    // SAFETY: prefix 有效；sink 活到订阅关闭之后。
    let sub = unsafe {
        ebony_subscribe_v2(
            db,
            prefix.as_ptr(),
            prefix.len(),
            0,
            16,
            Some(on_change),
            &sink as *const Sink as *mut std::os::raw::c_void,
            &mut err,
        )
    };
    assert!(!sub.is_null(), "带前缀的订阅必须能创建");

    for k in [&b"app/1"[..], &b"other/x"[..], &b"app/2"[..]] {
        // SAFETY: 有效入参。
        unsafe {
            assert_ok(
                ebony_put(db, k.as_ptr(), k.len(), b"v".as_ptr(), 1, &mut err),
                &err,
                "put",
            );
        }
    }

    // 等两条事件：不等的话是竞态（投递线程异步）。
    let mut seen = 0usize;
    while seen < 2 {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => seen += 1,
            Err(e) => panic!("等待订阅回调超时：{e}"),
        }
    }
    // 再给一拍，确认不相干的写确实不会迟到。
    let _ = rx.recv_timeout(Duration::from_millis(200));

    let keys = sink.keys.lock().unwrap().clone();
    assert_eq!(
        keys,
        vec![b"app/1".to_vec(), b"app/2".to_vec()],
        "只有命中前缀的写应该被投递"
    );

    // SAFETY: 先停订阅（返回后不会再有回调），再释放库。
    unsafe {
        ebony_subscription_free(sub);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 快照点查的便捷封装：`None` = 未命中。
fn snap_get(snap: *const EbonySnapshot, key: &[u8]) -> Option<Vec<u8>> {
    let mut err = zero_err();
    let mut val: *mut u8 = ptr::null_mut();
    let mut len: usize = 0;
    // SAFETY: snap 由调用方保证有效；出参可写。
    let rc =
        unsafe { ebony_snapshot_get(snap, key.as_ptr(), key.len(), &mut val, &mut len, &mut err) };
    assert_ok(rc, &err, "snapshot_get");
    let out = if val.is_null() {
        None
    } else {
        // SAFETY: val/len 来自引擎分配，直到 ebony_bytes_free 前有效。
        let v = unsafe { std::slice::from_raw_parts(val, len) }.to_vec();
        // SAFETY: 同一块只还一次。
        unsafe { ebony_bytes_free(val, len) };
        Some(v)
    };
    // SAFETY: err 可能被写入，归还一次。
    unsafe { ebony_error_free(&mut err) };
    out
}

/// 时间点快照（DD-130）：读旧值、seqno 可回读、之后的新写不可见。
#[test]
fn snapshot_at_reads_the_value_of_its_seqno() {
    let tmp = TempDir::new("snapat");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put(db, b"k".as_ptr(), 1, b"v1".as_ptr(), 2, &mut err),
            &err,
            "put v1",
        );
    }
    // SAFETY: 有效入参。
    let cur = unsafe { ebony_snapshot_new(db, &mut err) };
    assert!(!cur.is_null());
    // SAFETY: cur 有效。
    let s1 = unsafe { ebony_snapshot_seqno(cur) };
    assert!(s1 >= 1, "写之后 seqno 必须至少是 1");
    // SAFETY: 只释放一次。
    unsafe { ebony_snapshot_free(cur) };

    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put(db, b"k".as_ptr(), 1, b"v2".as_ptr(), 2, &mut err),
            &err,
            "put v2",
        );
    }

    // SAFETY: 有效入参。
    let old = unsafe { ebony_snapshot_new_at(db, s1, &mut err) };
    assert!(!old.is_null(), "刚写过，s1 不该触发 SNAPSHOT_TOO_OLD");
    // SAFETY: old 有效。
    let got = unsafe { ebony_snapshot_seqno(old) };
    assert_eq!(got, s1, "seqno 必须原样回读");
    assert_eq!(
        snap_get(old, b"k").as_deref(),
        Some(&b"v1"[..]),
        "历史快照必须看到 s1 当时的值"
    );

    // 未来 seqno 等价于当前视图。
    // SAFETY: 有效入参。
    let now = unsafe { ebony_snapshot_new_at(db, u64::MAX, &mut err) };
    assert!(!now.is_null());
    assert_eq!(
        snap_get(now, b"k").as_deref(),
        Some(&b"v2"[..]),
        "seqno 超过当前时取最新视图"
    );

    // SAFETY: 各自只释放一次。
    unsafe {
        ebony_snapshot_free(old);
        ebony_snapshot_free(now);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 快照各自独立持引擎状态：db 归还之后读快照仍然安全（DD-130）。
#[test]
fn snapshot_outlives_db() {
    let tmp = TempDir::new("snapafterdb");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());
    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put(db, b"k".as_ptr(), 1, b"v".as_ptr(), 1, &mut err),
            &err,
            "put",
        );
    }
    // SAFETY: 有效入参。
    let snap = unsafe { ebony_snapshot_new(db, &mut err) };
    assert!(!snap.is_null());

    // SAFETY: db 只释放一次；快照之后还会用到。
    unsafe {
        ebony_db_free(db, &mut err);
    }
    // SAFETY: snap 仍持有 core 的引用（正是本测试要验的契约）。
    let v = snap_get(snap, b"k");
    assert_eq!(v.as_deref(), Some(&b"v"[..]), "db 归还后快照读仍应返回原值");

    // SAFETY: 快照只释放一次，且晚于 db。
    unsafe {
        ebony_snapshot_free(snap);
        ebony_error_free(&mut err);
    }
}

/// 变更游标（DD-131）：先补齐历史窗口，再无缝接上实时流。
#[test]
fn watch_catches_up_then_streams_live() {
    use std::sync::Mutex;

    #[allow(clippy::type_complexity)]
    struct Sink {
        seen: Mutex<Vec<(Vec<u8>, Option<Vec<u8>>, u64)>>,
    }

    unsafe extern "C" fn on_change(
        ctx: *mut std::os::raw::c_void,
        ops: *const EbonyOp,
        n: usize,
        seqno: u64,
    ) {
        // SAFETY: ctx 是 Sink 地址；回调期间 ops 指向 n 个有效条目。
        let sink = unsafe { &*(ctx as *const Sink) };
        let mut g = sink.seen.lock().unwrap();
        // SAFETY: 回调期间 ops 指向 n 个有效条目。
        let entries = unsafe { std::slice::from_raw_parts(ops, n) };
        for op in entries {
            // SAFETY: 回调期间 key/value 有效。
            let key = unsafe { std::slice::from_raw_parts(op.key, op.key_len) }.to_vec();
            let val = if op.value.is_null() {
                None
            } else {
                // SAFETY: value/value_len 由引擎在同一回调窗口内保证有效。
                let bytes = unsafe { std::slice::from_raw_parts(op.value, op.value_len) };
                Some(bytes.to_vec())
            };
            g.push((key, val, op.is_delete as u64));
        }
        let _ = seqno;
    }

    let tmp = TempDir::new("watch");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    for k in [&b"a"[..], &b"b"[..], &b"c"[..]] {
        // SAFETY: 有效入参。
        unsafe {
            assert_ok(
                ebony_put(db, k.as_ptr(), k.len(), b"v".as_ptr(), 1, &mut err),
                &err,
                "put",
            );
        }
    }

    let sink = Sink {
        seen: Mutex::new(Vec::new()),
    };
    // SAFETY: db 有效；sink 活到 watch 归还之后。
    let w = unsafe { ebony_watch_new(db, 0, &mut err) };
    assert!(!w.is_null(), "since=0 应当能补齐");
    // SAFETY: w 有效；ctx 指向 sink。
    let rc = unsafe {
        ebony_watch_poll(
            w,
            1000,
            Some(on_change),
            &sink as *const Sink as *mut std::os::raw::c_void,
            &mut err,
        )
    };
    assert_eq!(rc, 1, "补齐窗口必须回调一批：code={}", err.code);
    {
        let g = sink.seen.lock().unwrap();
        let keys: Vec<Vec<u8>> = g.iter().map(|(k, _, _)| k.clone()).collect();
        assert_eq!(
            keys,
            vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()],
            "补齐必须按写入顺序给出全部键"
        );
        assert!(
            g.iter().all(|(_, v, _)| v.is_none()),
            "补齐批次只给 key，value 恒为空"
        );
    }
    sink.seen.lock().unwrap().clear();

    // 补齐之后的新写走实时流，带 value。
    // SAFETY: 有效入参。
    unsafe {
        assert_ok(
            ebony_put(db, b"d".as_ptr(), 1, b"new".as_ptr(), 3, &mut err),
            &err,
            "put d",
        );
    }
    // SAFETY: w 有效。
    let rc = unsafe {
        ebony_watch_poll(
            w,
            1000,
            Some(on_change),
            &sink as *const Sink as *mut std::os::raw::c_void,
            &mut err,
        )
    };
    assert_eq!(rc, 1, "实时写必须回调一批");
    {
        let g = sink.seen.lock().unwrap();
        assert_eq!(g.len(), 1, "补齐与实时不能重叠：{:?}", *g);
        assert_eq!(g[0].0, b"d".to_vec());
        assert_eq!(g[0].1.as_deref(), Some(&b"new"[..]), "实时批次带 value");
    }

    // 超时无变更返回 0（这里只做非阻塞检查）。
    // SAFETY: w 有效。
    let rc = unsafe { ebony_watch_poll(w, 0, Some(on_change), ptr::null_mut(), &mut err) };
    assert_eq!(rc, 0, "没有新写时应当超时返回 0");

    // SAFETY: 各自只释放一次；watch 先于 db。
    unsafe {
        ebony_watch_free(w);
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}

/// 组提交（DD-132）：`write_async` 拿 seqno → `wait_durable` 等它落盘；
/// 关闭后同一次等待返回 `EBONY_ERR_CLOSED`。
#[test]
fn write_async_then_wait_durable_roundtrip() {
    use ebony::capi::{ebony_durable_seqno, ebony_wait_durable, ebony_write_async};

    let tmp = TempDir::new("gcabi");
    let dir = tmp.path().to_string_lossy().into_owned().into_bytes();
    let mut err = zero_err();
    // SAFETY: 有效入参。
    let db = unsafe { ebony_db_open(dir.as_ptr(), dir.len(), 0, 64 * 1024, &mut err) };
    assert!(!db.is_null());

    let key = b"async-k";
    let val = b"async-v";
    let op = EbonyOp {
        key: key.as_ptr(),
        key_len: key.len(),
        value: val.as_ptr(),
        value_len: val.len(),
        is_delete: 0,
    };
    let mut seqno: u64 = 0;
    // SAFETY: ops 指向 1 个有效条目；出参可写。
    let rc = unsafe { ebony_write_async(db, &op, 1, &mut seqno, &mut err) };
    assert_ok(rc, &err, "write_async");
    assert!(seqno > 0, "write_async 必须回填 seqno");

    let mut done: u8 = 0;
    // SAFETY: 有效入参；出参可写。
    let rc = unsafe { ebony_wait_durable(db, seqno, 5000, &mut done, &mut err) };
    assert_ok(rc, &err, "wait_durable");
    assert_eq!(done, 1, "5s 内必须刷到自己的 seqno");
    // SAFETY: db 有效。
    assert!(unsafe { ebony_durable_seqno(db) } >= seqno);

    // 超时不是错误：已落盘的 seqno 即使 0 超时也返回 done=1。
    // SAFETY: 有效入参。
    let rc = unsafe { ebony_wait_durable(db, seqno, 0, &mut done, &mut err) };
    assert_ok(rc, &err, "wait_durable(0)");
    assert_eq!(done, 1);

    // 注：`CLOSED(15)` 只能在"库已关闭"且句柄仍有效时观察；C 侧 `db_free` 之后
    // 再用指针是 UB，所以关闭后的等待语义由 Rust API 用例覆盖
    // （tests/group_commit.rs::wait_after_close_returns_closed）。

    // SAFETY: 各只释放一次。
    unsafe {
        ebony_db_free(db, &mut err);
        ebony_error_free(&mut err);
    }
}
