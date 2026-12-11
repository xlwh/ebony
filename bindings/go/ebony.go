// Package ebony 是 Ebony 嵌入式 KV 引擎的 Go 绑定（cgo over C ABI）。
//
// # 批量优先
//
// FFI 调用开销典型 50–200ns/次。点查命中约 9.7µs 时这点开销无所谓，但**负查询
// 只有 0.7µs**，逐条调用会占 15–30%。因此本包的主路径是批量接口：
//
//	WriteBatch([]Op{...})      而不是 for { Put(...) }
//	MultiGet(keys)             而不是 for { Get(...) }
//	Cursor.NextBatch(n)        而不是全量 Scan()
//
// # 内存
//
// 返回值（[]byte）都是 Go 自己持有的副本，C 侧内存已在函数返回前释放。
// 调用方不需要也不能手动 free 任何东西。
//
// # 并发
//
// *DB 可被多个 goroutine 同时使用（内部读并发 + 单写者串行）。
// *Cursor 不是并发安全的，且必须在 DB.Close() 之前 Close()。
package ebony

/*
#cgo CFLAGS: -I${SRCDIR}/../../capi
#cgo darwin LDFLAGS: -L${SRCDIR}/../../target/release -lebony -Wl,-rpath,${SRCDIR}/../../target/release
#cgo linux LDFLAGS: -L${SRCDIR}/../../target/release -lebony -Wl,-rpath,${SRCDIR}/../../target/release

#include <stdlib.h>
#include <string.h>
#include "ebony.h"
*/
import "C"

import (
	"errors"
	"fmt"
	"sync"
	"unsafe"
)

// ABI 版本：绑定与库必须一致。
const ABIVersion = 1

// 错误码（与 capi/ebony.h 的 enum 一一对应）。
const (
	CodeOK             = 0
	CodeIO             = 1
	CodeManifest       = 2
	CodeWal            = 3
	CodeSst            = 4
	CodeVlog           = 5
	CodeCompaction     = 6
	CodeCorrupt        = 7
	CodeInvalidOptions = 8
	CodeReadOnly       = 9
	CodeStalled        = 10
	CodeInternalPanic  = 11
)

// Error 是 C ABI 错误码的 Go 表示。
type Error struct {
	Code    int32
	Message string
}

func (e *Error) Error() string {
	return fmt.Sprintf("ebony: code=%d %s", e.Code, e.Message)
}

// Retryable 表示该错误可以重试（目前只有写入被水位拒绝）。
func (e *Error) Retryable() bool { return e.Code == CodeStalled }

// Version 返回引擎语义版本。
func Version() string {
	return C.GoString(C.ebony_version())
}

// CheckABI 校验库的 ABI 版本是否与本绑定一致。
func CheckABI() error {
	if got := uint32(C.ebony_abi_version()); got != ABIVersion {
		return fmt.Errorf("ebony: ABI 版本不匹配：库=%d 绑定=%d", got, ABIVersion)
	}
	return nil
}

// ---------------------------------------------------------------- 错误处理

// errBuf 是一次调用用的错误出参，用完必须 free。
//
// **必须分配在 C 内存里。**
//
// `ebony_error_t` 含 `message` 指针字段，C 侧会写它。若把这个结构体放在 Go 堆上
// （`&errBuf{}` 逃逸到堆），就是 cgo 明令禁止的 "Go pointer to Go pointer"：
// C 直接写入 Go 堆对象会**绕过 GC 写屏障**，指针可能被漏标或留下悬垂值。
// macOS 上曾侥幸通过，Linux + Go 1.22 的 GC 时序下直接
// `fatal error: found bad pointer in Go heap`（远程验证抓到）。
type errBuf struct {
	c *C.ebony_error_t
	// 已归还到池里？防止重复 Put —— 同一个 C 内存块若被两个调用方同时拿到，
	// C 写入会互相覆盖，表现为随机的 GC "zombie" 崩溃。
	returned bool
}

// 复用 C 内存块：每次调用都 calloc/free 太贵（Get 路径实测占相当比例）。
var errBufPool = sync.Pool{New: func() any {
	return &errBuf{c: (*C.ebony_error_t)(
		C.calloc(1, C.size_t(unsafe.Sizeof(C.ebony_error_t{}))))}
}}

func newErrBuf() *errBuf {
	b := errBufPool.Get().(*errBuf)
	b.returned = false
	return b
}

// take 在 code != 0 时构造 Go 错误并释放 C 侧消息。
func (b *errBuf) take(code int32) error {
	if code == 0 {
		return nil
	}
	msg := ""
	if b.c.message != nil {
		msg = C.GoString(b.c.message)
	}
	C.ebony_error_free(b.c)
	return &Error{Code: code, Message: msg}
}

// takeStored 按 **C 侧写回的** 错误码构造 Go 错误（0 表示成功）。
//
// 为什么不能用自造的常量：ebony_db_open / ebony_cursor_new 失败时返回 NULL，
// 真实原因只在 err 结构体里。若拿一个"兜底码"去抛，调用方看到的是
// CodeInternalPanic，真实原因（例如 CodeIO）被掩盖 —— 见 DD-084。
func (b *errBuf) takeStored() error {
	return b.take(int32(b.c.code))
}

// free 归还 C 侧消息与结构体本身（幂等）。每个 newErrBuf 都要配 `defer eb.free()`。
func (b *errBuf) free() {
	if b.c == nil || b.returned {
		return
	}
	b.returned = true
	C.ebony_error_free(b.c)
	// 清零后再放回：留着陈旧的 message 指针会被下一次调用重复归还。
	//
	// **必须用 memset，不能写 `*b.c = C.ebony_error_t{}`**：
	// 那是"把含指针字段的 Go 结构体赋值到 C 内存"，编译器会插入写屏障，
	// 而写屏障会拿目标地址去 Go 堆里 findObject —— C 地址不在堆里，
	// 运行时直接 `fatal error: found bad pointer in Go heap`。
	C.memset(unsafe.Pointer(b.c), 0, C.size_t(unsafe.Sizeof(C.ebony_error_t{})))
	errBufPool.Put(b)
}

// ---------------------------------------------------------------- 打开/关闭

// Options 是打开参数。零值可用。
type Options struct {
	// SyncWrites 为 true 时每次写都 fsync（掉电不丢已 ack 数据，但慢得多）。
	SyncWrites bool
	// WriteBufferBytes 是 memtable 大小；0 表示用库的默认值。
	WriteBufferBytes int
	// VlogEnabled 启用 KV 分离（大 value 进 vLog 段，memtable/SST 只存引用）。
	//
	// **默认关闭**。打开后大 value 的读走 mmap，点查明显更快（见 DD-087）。
	VlogEnabled bool
	// InlineMaxBytes 是内联阈值（超过则走 vLog）；0 用库默认值（512）。
	InlineMaxBytes int
}

// DB 是一个打开的数据库句柄。可被多个 goroutine 并发使用。
type DB struct {
	ptr *C.ebony_db_t
}

// Open 打开（或创建）dir 下的数据库。
func Open(dir string, opts Options) (*DB, error) {
	if err := CheckABI(); err != nil {
		return nil, err
	}
	cDir := []byte(dir)
	sync := C.int32_t(0)
	if opts.SyncWrites {
		sync = 1
	}
	buf := C.size_t(opts.WriteBufferBytes)

	eb := newErrBuf()
	defer eb.free()
	var dirPtr *C.uint8_t
	if len(cDir) > 0 {
		dirPtr = (*C.uint8_t)(unsafe.Pointer(&cDir[0]))
	}
	vlog := C.int32_t(0)
	if opts.VlogEnabled {
		vlog = 1
	}
	p := C.ebony_db_open_v2(dirPtr, C.size_t(len(cDir)), sync, buf, vlog,
		C.size_t(opts.InlineMaxBytes), eb.c)
	if p == nil {
		// 失败：真实原因只在 err 里，必须按 C 侧写回的码抛出（DD-084）。
		if err := eb.takeStored(); err != nil {
			return nil, err
		}
		return nil, &Error{Code: CodeInternalPanic, Message: "打开失败但没有错误码（C 侧未写 err）"}
	}
	return &DB{ptr: p}, nil
}

// Close 关闭数据库。可重复调用。
func (d *DB) Close() error {
	if d.ptr == nil {
		return nil
	}
	eb := newErrBuf()
	defer eb.free()
	C.ebony_db_free(d.ptr, eb.c)
	d.ptr = nil
	return eb.take(int32(eb.c.code))
}

func (d *DB) check() error {
	if d.ptr == nil {
		return errors.New("ebony: 数据库已关闭")
	}
	return nil
}

// ---------------------------------------------------------------- 写

// Op 是一次写操作。Delete 为 true 时忽略 Value。
type Op struct {
	Key    []byte
	Value  []byte
	Delete bool
}

// Put 写入单个键值（便利接口；批量请用 WriteBatch）。
func (d *DB) Put(key, value []byte) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key) + len(value))
	defer putArena(ar)
	kp, kl := ar.put(key)
	vp, vl := ar.put(value)
	code := C.ebony_put(d.ptr, kp, kl, vp, vl, eb.c)
	return eb.take(int32(code))
}

// Delete 删除单个键。
func (d *DB) Delete(key []byte) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key))
	defer putArena(ar)
	kp, kl := ar.put(key)
	code := C.ebony_delete(d.ptr, kp, kl, eb.c)
	return eb.take(int32(code))
}

// WriteBatch 一次写入多条（推荐的写入入口）。
//
// 整个批次在引擎侧是**一次** WAL 追加，但不保证原子可见性（读者可能看到
// 批次的一部分）—— 这与设计文档 12 篇 §2.1 的口径一致。
func (d *DB) WriteBatch(ops []Op) error {
	if err := d.check(); err != nil {
		return err
	}
	if len(ops) == 0 {
		return nil
	}

	// 关键：这个结构体数组**必须分配在 C 内存**里。
	//
	// cgo 的指针规则：传给 C 的 Go 指针，其指向的内存**不能含有 Go 指针**。
	// []C.ebony_op_t 的字段是指向 Go 字节切片的指针 ⇒ 放在 Go 堆上会被运行时
	// 直接 panic（"argument of cgo function has Go pointer to unpinned Go pointer"）。
	// 放到 C.malloc 的内存里就没有这个限制；同时用 runtime.KeepAlive 保证
	// 底层字节在调用期间不被 GC 回收。
	// **必须用 calloc**：`is_delete` 在下面的非删除分支里不会被赋值，
	// 用 malloc 的话它是堆里的垃圾值，非零就会被引擎当成删除 ——
	// 表现为"批量写只落了一半键"（远程 Linux 实测 k2/k4/k5 全被当成删除，
	// 扫描只剩 k1/k3）。macOS 上 malloc 恰好返回零页才没暴露。
	size := C.size_t(len(ops)) * C.size_t(unsafe.Sizeof(C.ebony_op_t{}))
	mem := C.calloc(1, size)
	if mem == nil {
		return errors.New("ebony: 分配批处理内存失败")
	}
	defer C.free(mem)

	raw := unsafe.Slice((*C.ebony_op_t)(mem), len(ops))

	total := 0
	for _, op := range ops {
		total += len(op.Key)
		if !op.Delete {
			total += len(op.Value)
		}
	}
	ar := getArena(total)
	defer putArena(ar)

	for i, op := range ops {
		raw[i].key, raw[i].key_len = ar.put(op.Key)
		// **必须显式赋值**：这是 DD-089 的根因 —— 当年用 malloc 时这一位是
		// 堆里的垃圾值，非零就被引擎当成删除，导致批量写只落一半键。
		// 现在数组是 calloc 的，这里再写一次是双保险，防止将来被改回 malloc。
		raw[i].is_delete = 0
		if op.Delete {
			raw[i].is_delete = 1
			raw[i].value = nil
			raw[i].value_len = 0
		} else {
			raw[i].value, raw[i].value_len = ar.put(op.Value)
		}
	}

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_write_batch(d.ptr, &raw[0], C.size_t(len(raw)), eb.c)
	return eb.take(int32(code))
}

// ---------------------------------------------------------------- 读

// getOuts 是 ebony_get 的三个出参，**必须放 C 内存**：
// `val` 是 C 要写的指针字段，放 Go 堆会绕过 GC 写屏障。
type getOuts struct {
	val   *C.uint8_t
	len   C.size_t
	found C.int32_t
}

var getOutsPool = sync.Pool{New: func() any {
	return (*getOuts)(C.calloc(1, C.size_t(unsafe.Sizeof(getOuts{}))))
}}

func newGetOuts() *getOuts {
	o := getOutsPool.Get().(*getOuts)
	// memset 而不是 `*o = getOuts{}` —— 理由见 errBuf.free。
	C.memset(unsafe.Pointer(o), 0, C.size_t(unsafe.Sizeof(getOuts{})))
	return o
}

// Get 读取单个键。found=false 表示不存在。
func (d *DB) Get(key []byte) (value []byte, found bool, err error) {
	if err := d.check(); err != nil {
		return nil, false, err
	}
	// 出参指针**必须放在 C 内存**：`&outVal` 是"Go 指针的指针"，
	// C 写入会绕过 GC 写屏障（远程 Linux + Go 1.22 上实测出问题）。
	outs := newGetOuts()
	defer getOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key))
	defer putArena(ar)
	kp, kl := ar.put(key)
	code := C.ebony_get(d.ptr, kp, kl, &outs.val, &outs.len, &outs.found, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, false, err
	}
	if outs.found == 0 {
		return nil, false, nil
	}
	v := C.GoBytes(unsafe.Pointer(outs.val), C.int(outs.len))
	C.ebony_bytes_free(outs.val, outs.len)
	return v, true, nil
}

// MultiGet 一次读取多个键（推荐的读取入口）。
//
// 返回的切片与 keys 一一对应；对应位置为 nil 表示该键不存在。
func (d *DB) MultiGet(keys [][]byte) ([][]byte, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	if len(keys) == 0 {
		return nil, nil
	}

	// 同 WriteBatch：slices 的字段是指向 Go 字节的指针 ⇒ 必须放 C 内存。
	size := C.size_t(len(keys)) * C.size_t(unsafe.Sizeof(C.ebony_slice_t{}))
	mem := C.malloc(size)
	if mem == nil {
		return nil, errors.New("ebony: 分配批量读取内存失败")
	}
	defer C.free(mem)

	slices := unsafe.Slice((*C.ebony_slice_t)(mem), len(keys))

	total := 0
	for _, k := range keys {
		total += len(k)
	}
	ar := getArena(total)
	defer putArena(ar)
	for i, k := range keys {
		slices[i].ptr, slices[i].len = ar.put(k)
	}
	// out 也**必须放 C 内存**：`ebony_kv_t` 含指针字段，C 侧会写它们。
	// 放在 Go 堆上就是 "Go pointer to Go pointer"，且 C 写入会绕过 GC 写屏障 ——
	// 远程验证在 Linux + Go 1.22 上直接 `fatal error: found pointer to free object`。
	outSize := C.size_t(len(keys)) * C.size_t(unsafe.Sizeof(C.ebony_kv_t{}))
	outMem := C.calloc(1, outSize)
	if outMem == nil {
		return nil, errors.New("ebony: 分配批量读取结果内存失败")
	}
	defer C.free(outMem)
	out := unsafe.Slice((*C.ebony_kv_t)(outMem), len(keys))

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_multi_get(d.ptr, &slices[0], C.size_t(len(slices)), &out[0], eb.c)
	if err := eb.take(int32(code)); err != nil {
		// 出错时可能有部分 value 已分配，逐个归还避免泄漏。
		freeKVValues(out)
		return nil, err
	}

	res := make([][]byte, len(keys))
	for i, kv := range out {
		if kv.value == nil {
			res[i] = nil
			continue
		}
		res[i] = C.GoBytes(unsafe.Pointer(kv.value), C.int(kv.value_len))
		C.ebony_bytes_free(kv.value, kv.value_len)
	}
	return res, nil
}

// ---------------------------------------------------------------- 游标

// Cursor 是流式扫描游标。**非并发安全**，且必须在 DB.Close() 之前 Close()。
type Cursor struct {
	ptr *C.ebony_cursor_t
}

// NewCursor 创建 [lo, hi) 区间的游标。lo/hi 传 nil 表示该端不设界。
func (d *DB) NewCursor(lo, hi []byte) (*Cursor, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(lo) + len(hi))
	defer putArena(ar)
	lp, ll := ar.put(lo)
	hp, hl := ar.put(hi)
	p := C.ebony_cursor_new(d.ptr, lp, ll, hp, hl, eb.c)
	if p == nil {
		// 同 Open：按 C 侧写回的码抛出，不要用兜底码掩盖真实原因。
		if err := eb.takeStored(); err != nil {
			return nil, err
		}
		return nil, &Error{Code: CodeInternalPanic, Message: "创建游标失败但没有错误码（C 侧未写 err）"}
	}
	return &Cursor{ptr: p}, nil
}

// KV 是游标返回的一个键值对。
type KV struct {
	Key   []byte
	Value []byte
}

// cursorOuts 是 ebony_cursor_next_n 的出参，**必须放 C 内存**（`kvs` 是指针字段）。
type cursorOuts struct {
	kvs *C.ebony_kv_t
	cnt C.size_t
}

var cursorOutsPool = sync.Pool{New: func() any {
	return (*cursorOuts)(C.calloc(1, C.size_t(unsafe.Sizeof(cursorOuts{}))))
}}

func newCursorOuts() *cursorOuts {
	o := cursorOutsPool.Get().(*cursorOuts)
	// memset 而不是 `*o = cursorOuts{}` —— 理由见 errBuf.free。
	C.memset(unsafe.Pointer(o), 0, C.size_t(unsafe.Sizeof(cursorOuts{})))
	return o
}

// NextBatch 取下一批（最多 n 条）。返回空切片表示已扫完。
//
// 峰值内存与 n 成正比，与区间大小无关 —— 这是游标相对全量 Scan 的核心价值。
func (c *Cursor) NextBatch(n int) ([]KV, error) {
	if c.ptr == nil {
		return nil, errors.New("ebony: 游标已关闭")
	}
	if n < 1 {
		n = 1
	}
	// 出参放 C 内存：`&kvs` 是"Go 指针的指针"，C 写入绕过写屏障。
	outs := newCursorOuts()
	defer cursorOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_cursor_next_n(c.ptr, C.size_t(n), &outs.kvs, &outs.cnt, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, err
	}
	kvs, cnt := outs.kvs, outs.cnt
	if cnt == 0 {
		return nil, nil
	}

	// 把 C 数组转成 Go 切片，逐项拷贝后整体归还。
	cSlice := unsafe.Slice(kvs, int(cnt))
	out := make([]KV, int(cnt))
	for i, kv := range cSlice {
		out[i] = KV{
			Key:   C.GoBytes(unsafe.Pointer(kv.key), C.int(kv.key_len)),
			Value: C.GoBytes(unsafe.Pointer(kv.value), C.int(kv.value_len)),
		}
	}
	C.ebony_kv_array_free(kvs, cnt)
	return out, nil
}

// Done 表示游标已扫完（不消耗数据）。
func (c *Cursor) Done() bool {
	if c.ptr == nil {
		return true
	}
	return C.ebony_cursor_is_done(c.ptr) != 0
}

// Close 释放游标。可重复调用。
func (c *Cursor) Close() {
	if c.ptr != nil {
		C.ebony_cursor_free(c.ptr)
		c.ptr = nil
	}
}

// ScanAll 是便利接口：内部用游标分批拉完。
//
// 大范围扫描请直接用 Cursor，避免一次性把全部数据放进内存。
func (d *DB) ScanAll(batch int) ([]KV, error) {
	cur, err := d.NewCursor(nil, nil)
	if err != nil {
		return nil, err
	}
	defer cur.Close()

	var out []KV
	for {
		part, err := cur.NextBatch(batch)
		if err != nil {
			return nil, err
		}
		if len(part) == 0 {
			return out, nil
		}
		out = append(out, part...)
	}
}

// ---------------------------------------------------------------- 维护

// Flush 把当前 memtable 落成 L0 SST。
func (d *DB) Flush() error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_flush(d.ptr, eb.c)
	return eb.take(int32(code))
}

// ---------------------------------------------------------------- 工具

// bytesPtr 返回切片的底层指针；空切片返回 nil（C 侧按 len==0 处理）。
// cArena 是一块**可复用**的 C 缓冲区，用来把入参字节拷给 C。
//
// # 为什么不能直接传 `&b[0]`
//
// cgo 文档说传 Go 指针给 C 是允许的（只要指向的内存不含 Go 指针），`[]byte`
// 确实不含指针。但实测在 Linux + Go 1.22 上，**把 Go 指针写进 C 内存的指针字段**
// （`slices[i].ptr = &b[0]`）会触发写屏障，运行时的 `wbBufFlush1` 拿 C 地址去
// Go 堆里 `findObject`，间歇性 `fatal error: found bad pointer in Go heap`
// （单轮通过、`-count=3` 必炸）。为正确性，入参一律拷进 C 内存。
//
// 为了不为此付每次 malloc 的代价，缓冲区用 `sync.Pool` 复用。
type cArena struct {
	mem unsafe.Pointer
	cap int
	off int
}

var arenaPool = sync.Pool{}

// getArena 取一块至少 need 字节的 C 缓冲区。
func getArena(need int) *cArena {
	if need < 256 {
		need = 256
	}
	var a *cArena
	if v := arenaPool.Get(); v != nil {
		a = v.(*cArena)
		if a.cap < need {
			C.free(a.mem)
			a.mem, a.cap = C.malloc(C.size_t(need)), need
		}
	} else {
		a = &cArena{mem: C.malloc(C.size_t(need)), cap: need}
	}
	a.off = 0
	return a
}

func putArena(a *cArena) { arenaPool.Put(a) }

// put 把 b 拷进 arena，返回 C 侧指针与长度。空切片返回 nil。
func (a *cArena) put(b []byte) (*C.uint8_t, C.size_t) {
	if len(b) == 0 {
		return nil, 0
	}
	dst := unsafe.Add(a.mem, uintptr(a.off))
	C.memcpy(dst, unsafe.Pointer(&b[0]), C.size_t(len(b)))
	a.off += len(b)
	return (*C.uint8_t)(dst), C.size_t(len(b))
}

// freeKVValues 在错误路径上归还可能已分配的 value。
func freeKVValues(out []C.ebony_kv_t) {
	for _, kv := range out {
		if kv.value != nil {
			C.ebony_bytes_free(kv.value, kv.value_len)
		}
	}
}
