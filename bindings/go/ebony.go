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
	"bytes"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"time"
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
	CodeLocked         = 12
	// CodeFormatUnsupported：磁盘格式版本高于当前绑定链接的引擎（不可重试，需升级引擎）。
	CodeFormatUnsupported = 13
)

// Error 是 C ABI 错误码的 Go 表示。
type Error struct {
	Code    int32
	Message string
}

func (e *Error) Error() string {
	return fmt.Sprintf("ebony: code=%d %s", e.Code, e.Message)
}

// Retryable 表示该错误可以重试（写入被水位拒绝、目录被占用）。
func (e *Error) Retryable() bool {
	return e.Code == CodeStalled || e.Code == CodeLocked
}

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
//
// 只有"零值就是库默认"的字段用普通类型；**0 本身有语义**的字段用指针
// （nil = 用库默认），避免"想设 0 结果被当成未设置"。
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

	// ReadOnly 只读打开（DD-093）：持 LOCK 共享锁，可与其它读者共存、与写者互斥。
	//
	// 只读库会**在内存里重放 WAL**（能读到已 ack 未 flush 的数据），但绝不写盘、
	// 不截断、不回收；写与维护操作一律返回 CodeReadOnly。
	ReadOnly bool

	// InMemory 打开纯内存库（M6）：不落盘、不抢 LOCK、进程退出即消失。
	//
	// dir 只当作内部文件名前缀，不会被创建；重复打开同一 dir 得到两个独立空库。
	// 要留档请用 BackupToDir（备份产物是真实文件，普通磁盘库能直接打开）。
	InMemory bool

	// OpenTimeout 是抢目录锁的最长等待时间。
	//
	// **0 表示立即失败**（与 bbolt 的 Timeout=0 表示永久等待相反）：
	// 默认配置下静默卡住比立刻报错难排查得多。超时返回 CodeLocked（可重试）。
	OpenTimeout time.Duration

	// CreateIfMissing 目录里没有库时是否创建；nil 用库默认值（true）。
	CreateIfMissing *bool
	// ErrorIfExists 目录里已有库时是否报错；false 为库默认值。
	ErrorIfExists bool

	// VlogGcThreshold 是单段垃圾率阈值（0 用库默认值 0.20）。
	VlogGcThreshold float64
	// VlogGcMinBytes 是触发 GC 的全局垃圾量底线（0 用库默认值 512MB）。
	VlogGcMinBytes int64
	// VlogSegmentBytes 是 vLog 单段大小（0 用库默认值 512MB）。
	VlogSegmentBytes int64

	// BlockCacheBytes 是 data block 缓存预算：nil 用库默认值（2GB），
	// 指向 0 表示**关闭**块缓存。
	BlockCacheBytes *int
	// TableCacheFiles 是 table cache 的 fd 上限（0 用库默认值 1024）。
	TableCacheFiles int
	// IORateLimitBytes 是后台 IO 带宽上限（字节/秒）：nil 用库默认值（256MB/s），
	// 指向 0 表示不限速。
	IORateLimitBytes *int64
	// ResidentMaxLevel 是该层及更浅层的 reader 常驻不淘汰；nil 用库默认值（2）。
	ResidentMaxLevel *int
	// VlogVerifyEntries 是"已验证 entry 集合"的容量；0 用库默认值（关闭）。
	//
	// 开启后一条 vLog entry 只在首次读时校验 CRC：换来约 1.2× 的 4KB 读提升，
	// 代价是首次读之后的位翻转不会被发现。是否值得由调用方决定。
	VlogVerifyEntries int
	// LevelCompression 是每层 zstd 级别（下标 = 层号，0 = 不压缩）；空用库默认。
	LevelCompression []int32

	// DropRangeMaxBytes 是 DropRange/DropPrefix 单次重写的字节上限：
	// 0 用库默认值（8GB），负数表示不限制。超限返回 CodeStalled。
	DropRangeMaxBytes int64
}

// DB 是一个打开的数据库句柄。可被多个 goroutine 并发使用。
type DB struct {
	ptr *C.ebony_db_t
}

// Open 打开（或创建）dir 下的数据库。等价于 OpenWithOptions。
func Open(dir string, opts Options) (*DB, error) {
	return OpenWithOptions(dir, opts)
}

// OpenWithOptions 用完整 Options 打开数据库（推荐入口）。
//
// 失败时按 C 侧写回的错误码抛出（DD-084）：抢锁超时为 CodeLocked（可重试，
// 见 Error.Retryable），只读打开不存在的库、create_if_missing=false 时为 CodeIO。
func OpenWithOptions(dir string, opts Options) (*DB, error) {
	if err := CheckABI(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()

	o := C.ebony_options_new()
	if o == nil {
		return nil, errors.New("ebony: 分配 Options 句柄失败")
	}
	// Options 在 open 时被拷贝，因此句柄无论如何都要归还。
	defer C.ebony_options_free(o)

	setU64 := func(field C.int32_t, v C.uint64_t) error {
		return eb.take(int32(C.ebony_options_set_u64(o, field, v, eb.c)))
	}
	setI32 := func(field C.int32_t, v C.int32_t) error {
		return eb.take(int32(C.ebony_options_set_i32(o, field, v, eb.c)))
	}
	boolU64 := func(b bool) C.uint64_t {
		if b {
			return 1
		}
		return 0
	}

	if err := setU64(C.EBONY_OPT_SYNC_WRITES, boolU64(opts.SyncWrites)); err != nil {
		return nil, err
	}
	if err := setU64(C.EBONY_OPT_VLOG_ENABLED, boolU64(opts.VlogEnabled)); err != nil {
		return nil, err
	}
	if err := setU64(C.EBONY_OPT_READ_ONLY, boolU64(opts.ReadOnly)); err != nil {
		return nil, err
	}
	if err := setU64(C.EBONY_OPT_IN_MEMORY, boolU64(opts.InMemory)); err != nil {
		return nil, err
	}
	if opts.WriteBufferBytes > 0 {
		if err := setU64(C.EBONY_OPT_WRITE_BUFFER_BYTES, C.uint64_t(opts.WriteBufferBytes)); err != nil {
			return nil, err
		}
	}
	if opts.InlineMaxBytes > 0 {
		if err := setU64(C.EBONY_OPT_INLINE_MAX_BYTES, C.uint64_t(opts.InlineMaxBytes)); err != nil {
			return nil, err
		}
	}
	if opts.OpenTimeout > 0 {
		ms := opts.OpenTimeout.Milliseconds()
		if ms < 1 {
			ms = 1 // 亚毫秒的超时按 1ms 处理；0 已被"立即失败"占用
		}
		if err := setU64(C.EBONY_OPT_LOCK_TIMEOUT_MS, C.uint64_t(ms)); err != nil {
			return nil, err
		}
	}
	if opts.CreateIfMissing != nil {
		if err := setU64(C.EBONY_OPT_CREATE_IF_MISSING, boolU64(*opts.CreateIfMissing)); err != nil {
			return nil, err
		}
	}
	if opts.ErrorIfExists {
		if err := setU64(C.EBONY_OPT_ERROR_IF_EXISTS, 1); err != nil {
			return nil, err
		}
	}
	if opts.VlogGcThreshold > 0 {
		code := C.ebony_options_set_f64(o, C.EBONY_OPT_VLOG_GC_THRESHOLD,
			C.double(opts.VlogGcThreshold), eb.c)
		if err := eb.take(int32(code)); err != nil {
			return nil, err
		}
	}
	if opts.VlogGcMinBytes > 0 {
		if err := setU64(C.EBONY_OPT_VLOG_GC_MIN_BYTES, C.uint64_t(opts.VlogGcMinBytes)); err != nil {
			return nil, err
		}
	}
	if opts.VlogSegmentBytes > 0 {
		if err := setU64(C.EBONY_OPT_VLOG_SEGMENT_BYTES, C.uint64_t(opts.VlogSegmentBytes)); err != nil {
			return nil, err
		}
	}
	if opts.BlockCacheBytes != nil {
		if err := setU64(C.EBONY_OPT_BLOCK_CACHE_BYTES, C.uint64_t(*opts.BlockCacheBytes)); err != nil {
			return nil, err
		}
	}
	if opts.TableCacheFiles > 0 {
		if err := setU64(C.EBONY_OPT_TABLE_CACHE_OPEN_FILES, C.uint64_t(opts.TableCacheFiles)); err != nil {
			return nil, err
		}
	}
	if opts.IORateLimitBytes != nil {
		if err := setU64(C.EBONY_OPT_IO_RATE_LIMIT_BYTES_PER_SEC, C.uint64_t(*opts.IORateLimitBytes)); err != nil {
			return nil, err
		}
	}
	if opts.ResidentMaxLevel != nil {
		if err := setI32(C.EBONY_OPT_RESIDENT_MAX_LEVEL, C.int32_t(*opts.ResidentMaxLevel)); err != nil {
			return nil, err
		}
	}
	if opts.VlogVerifyEntries > 0 {
		if err := setU64(C.EBONY_OPT_VLOG_VERIFY_ENTRIES, C.uint64_t(opts.VlogVerifyEntries)); err != nil {
			return nil, err
		}
	}
	for level, zstd := range opts.LevelCompression {
		code := C.ebony_options_set_level_compression(o, C.size_t(level), C.int32_t(zstd), eb.c)
		if err := eb.take(int32(code)); err != nil {
			return nil, err
		}
	}
	if opts.DropRangeMaxBytes < 0 {
		if err := setU64(C.EBONY_OPT_DROP_RANGE_MAX_BYTES, 0); err != nil {
			return nil, err
		}
	} else if opts.DropRangeMaxBytes > 0 {
		if err := setU64(C.EBONY_OPT_DROP_RANGE_MAX_BYTES,
			C.uint64_t(opts.DropRangeMaxBytes)); err != nil {
			return nil, err
		}
	}

	cDir := []byte(dir)
	var dirPtr *C.uint8_t
	if len(cDir) > 0 {
		dirPtr = (*C.uint8_t)(unsafe.Pointer(&cDir[0]))
	}
	p := C.ebony_db_open_with_options_at(o, dirPtr, C.size_t(len(cDir)), eb.c)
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

// PutTTL 写入单个键值并设置相对 TTL（DD-095）。
//
// ttl <= 0 表示"立刻过期"（写入成功但立刻不可见），**不是**"永不过期"；
// 永不过期请用 Put。
func (d *DB) PutTTL(key, value []byte, ttl time.Duration) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key) + len(value))
	defer putArena(ar)
	kp, kl := ar.put(key)
	vp, vl := ar.put(value)
	code := C.ebony_put_ttl(d.ptr, kp, kl, vp, vl, C.uint64_t(ttlMillis(ttl)), eb.c)
	return eb.take(int32(code))
}

// ttlMillis 把 Duration 折成毫秒；负值一律归 0（立刻过期），避免溢出成巨大 TTL。
func ttlMillis(ttl time.Duration) uint64 {
	if ttl <= 0 {
		return 0
	}
	return uint64(ttl / time.Millisecond)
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
	return d.writeBatch(ops, 0, false)
}

// WriteBatchTTL 同 WriteBatch，但整批 put 共用同一个 TTL（DD-095）。
// 批内的 Delete 操作不受 TTL 影响。
func (d *DB) WriteBatchTTL(ops []Op, ttl time.Duration) error {
	return d.writeBatch(ops, ttlMillis(ttl), true)
}

func (d *DB) writeBatch(ops []Op, ttlMs uint64, withTTL bool) error {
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
	var code C.int32_t
	if withTTL {
		code = C.ebony_write_batch_ttl(d.ptr, &raw[0], C.size_t(len(raw)), C.uint64_t(ttlMs), eb.c)
	} else {
		code = C.ebony_write_batch(d.ptr, &raw[0], C.size_t(len(raw)), eb.c)
	}
	return eb.take(int32(code))
}

// ---------------------------------------------------------------- 读

// getOuts 是 ebony_get 的三个出参，**必须放 C 内存**：
// `val` 是 C 要写的指针字段，放 Go 堆会绕过 GC 写屏障。
type getOuts struct {
	val     *C.uint8_t
	len     C.size_t
	found   C.int32_t
	expires C.uint64_t // ebony_get_with_expiry 的过期时刻（0 = 无 TTL）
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

// GetWithExpiry 读取单个键，并同时返回过期时刻（DD-122）。
//
// expiresAt 是绝对 unix 毫秒，与 PutTTL / WriteBatchTTL 的口径一致；
// **0 表示该 key 没有 TTL**（永不过期）。found=false 时 expiresAt 恒为 0。
//
// 已过期的 key 与不存在等价（found=false），不需要调用方自行比较时间。
func (d *DB) GetWithExpiry(key []byte) (value []byte, expiresAt uint64, found bool, err error) {
	if err := d.check(); err != nil {
		return nil, 0, false, err
	}
	outs := newGetOuts()
	defer getOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key))
	defer putArena(ar)
	kp, kl := ar.put(key)
	code := C.ebony_get_with_expiry(d.ptr, kp, kl, &outs.val, &outs.len, &outs.found,
		&outs.expires, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, 0, false, err
	}
	if outs.found == 0 {
		return nil, 0, false, nil
	}
	v := C.GoBytes(unsafe.Pointer(outs.val), C.int(outs.len))
	C.ebony_bytes_free(outs.val, outs.len)
	return v, uint64(outs.expires), true, nil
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
	// keyOnly 游标不读 value 体，只能用 NextBatchV2 取数。
	keyOnly bool
}

// NewCursorRev 创建**反向**游标：结果按键降序，区间仍是 [lo, hi)。
//
// 反向游标的 NextBatch 返回的批次内部也是降序（与正向相反），调用方按批消费即可。
func (d *DB) NewCursorRev(lo, hi []byte) (*Cursor, error) {
	return d.newCursor(lo, hi, true, false)
}

// NewCursor 创建 [lo, hi) 区间的游标。lo/hi 传 nil 表示该端不设界。
func (d *DB) NewCursor(lo, hi []byte) (*Cursor, error) {
	return d.newCursor(lo, hi, false, false)
}

// NewCursorKeyOnly 创建 **key-only** 游标：只产出键，不读 value 体。
//
// 适用于"只扫键"的热路径（索引遍历、计数、取上下界）。TTL 行的过期判定仍然
// 生效。key-only 游标只能用 NextBatchV2（v2 帧带过期时刻）；调用 NextBatch
// 会返回错误。
func (d *DB) NewCursorKeyOnly(lo, hi []byte) (*Cursor, error) {
	return d.newCursor(lo, hi, false, true)
}

// NewCursorRevKeyOnly 是 key-only 的反向版本：键降序、不读 value 体。
func (d *DB) NewCursorRevKeyOnly(lo, hi []byte) (*Cursor, error) {
	return d.newCursor(lo, hi, true, true)
}

func (d *DB) newCursor(lo, hi []byte, reverse, keyOnly bool) (*Cursor, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	var rev, ko C.int32_t
	if reverse {
		rev = 1
	}
	if keyOnly {
		ko = 1
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(lo) + len(hi))
	defer putArena(ar)
	lp, ll := ar.put(lo)
	hp, hl := ar.put(hi)
	p := C.ebony_cursor_new_v3(d.ptr, lp, ll, hp, hl, rev, ko, eb.c)
	if p == nil {
		// 同 Open：按 C 侧写回的码抛出，不要用兜底码掩盖真实原因。
		if err := eb.takeStored(); err != nil {
			return nil, err
		}
		return nil, &Error{Code: CodeInternalPanic, Message: "创建游标失败但没有错误码（C 侧未写 err）"}
	}
	return &Cursor{ptr: p, keyOnly: keyOnly}, nil
}

// Seek 重新定位游标（M3）。
//
// 正向：下一次 NextBatch 从第一个 >= key 的键开始；
// 反向：从最后一个 < key 的键开始。key 传 nil/空表示回到起点。
// 位置不会逃出创建游标时的区间。
func (c *Cursor) Seek(key []byte) error {
	if c.ptr == nil {
		return errors.New("ebony: 游标已关闭")
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key))
	defer putArena(ar)
	kp, kl := ar.put(key)
	code := C.ebony_cursor_seek(c.ptr, kp, kl, eb.c)
	return eb.take(int32(code))
}

// KV 是游标返回的一个键值对。
type KV struct {
	Key   []byte
	Value []byte
}

// cursorOuts 是 ebony_cursor_next_buf 的出参，**必须放 C 内存**（含指针字段）。
type cursorOuts struct {
	buf *C.uint8_t
	len C.size_t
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
//
// 每批只有**一次**跨语言拷贝：返回的 Key/Value 都是同一段批次缓冲的切片，
// 不做逐行分配（100B 值下这是扫描吞吐的主要来源）。因此这些切片是**只读**的，
// 且只要还持有其中任意一项，整批缓冲就不会被回收。
//
// Rust 侧的批次缓冲由游标自己复用（下次调用即失效），所以这里拷到 Go 堆一次。
func (c *Cursor) NextBatch(n int) ([]KV, error) {
	if c.ptr == nil {
		return nil, errors.New("ebony: 游标已关闭")
	}
	if c.keyOnly {
		return nil, errors.New("ebony: key-only 游标必须用 NextBatchV2 取数（v1 帧没有过期时刻）")
	}
	if n < 1 {
		n = 1
	}
	// 出参放 C 内存：`&buf` 是"Go 指针的指针"，C 写入绕过写屏障。
	outs := newCursorOuts()
	defer cursorOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_cursor_next_buf(c.ptr, C.size_t(n), &outs.buf, &outs.len, &outs.cnt, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, err
	}
	if outs.cnt == 0 || outs.buf == nil {
		return nil, nil
	}
	// 布局（小端）：[u32 n_rows] + 每行 [u32 klen][u32 vlen][key][value]
	// 把 C 缓冲整段拷进 Go 一次，随后按偏移切片（`outs.buf` 归游标所有，不 free）。
	raw := C.GoBytes(unsafe.Pointer(outs.buf), C.int(outs.len))

	count := int(binary.LittleEndian.Uint32(raw[0:4]))
	out := make([]KV, count)
	off := 4
	for i := 0; i < count; i++ {
		klen := int(binary.LittleEndian.Uint32(raw[off : off+4]))
		vlen := int(binary.LittleEndian.Uint32(raw[off+4 : off+8]))
		off += 8
		out[i] = KV{Key: raw[off : off+klen], Value: raw[off+klen : off+klen+vlen]}
		off += klen + vlen
	}
	return out, nil
}

// KVRow 是 v2 批次的一行：键 + 值 + 过期时刻。
type KVRow struct {
	Key   []byte
	Value []byte
	// ExpiresAt 是绝对 unix 毫秒；**0 表示无 TTL**（DD-122）。
	// key-only 游标下 Value 恒为空，但 ExpiresAt 仍然有效。
	ExpiresAt uint64
}

// NextBatchV2 取下一批（最多 n 条），**带过期时刻**（DD-122）。
//
// 这是 key-only 游标唯一的取数接口；普通游标也可以用（v2 帧每行多 8 字节）。
// 返回值语义与内存策略同 NextBatch：整批缓冲只拷贝一次，返回切片只读。
func (c *Cursor) NextBatchV2(n int) ([]KVRow, error) {
	if c.ptr == nil {
		return nil, errors.New("ebony: 游标已关闭")
	}
	if n < 1 {
		n = 1
	}
	outs := newCursorOuts()
	defer cursorOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_cursor_next_buf_v2(c.ptr, C.size_t(n), &outs.buf, &outs.len, &outs.cnt, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, err
	}
	if outs.cnt == 0 || outs.buf == nil {
		return nil, nil
	}
	// 布局（小端）：[u32 n_rows] + 每行 [u32 klen][u32 vlen][u64 expires_at][key][value]
	raw := C.GoBytes(unsafe.Pointer(outs.buf), C.int(outs.len))

	count := int(binary.LittleEndian.Uint32(raw[0:4]))
	out := make([]KVRow, count)
	off := 4
	for i := 0; i < count; i++ {
		klen := int(binary.LittleEndian.Uint32(raw[off : off+4]))
		vlen := int(binary.LittleEndian.Uint32(raw[off+4 : off+8]))
		exp := binary.LittleEndian.Uint64(raw[off+8 : off+16])
		off += 16
		out[i] = KVRow{
			Key:       raw[off : off+klen],
			Value:     raw[off+klen : off+klen+vlen],
			ExpiresAt: exp,
		}
		off += klen + vlen
	}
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

// ---------------------------------------------------------------- 统计/校验/GC

// takeJSON 把 C 侧 JSON 输出拷成 Go 字符串并归还 C 内存。
func takeJSON(p *C.uint8_t, n C.size_t) ([]byte, error) {
	defer C.ebony_bytes_free(p, n)
	if p == nil || n == 0 {
		return []byte("{}"), nil
	}
	return C.GoBytes(unsafe.Pointer(p), C.int(n)), nil
}

// decodeJSONMap 解码成 map（数字保留为 json.Number，避免大整数丢精度）。
//
// 返回 map 而不是结构体：这些 JSON 的契约是**字段只增不改**，用 map 才能让
// 老绑定在新库上照常工作（新字段被忽略而不是解码失败）。
func decodeJSONMap(raw []byte) (map[string]any, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var m map[string]any
	if err := dec.Decode(&m); err != nil {
		return nil, fmt.Errorf("ebony: 解析 JSON 失败: %w", err)
	}
	return m, nil
}

// Stats 返回库级统计快照（每层文件/字节、SST/内存、vLog、缓存命中率与全部计数器）。
func (d *DB) Stats() (map[string]any, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_stats(d.ptr, &p, &n, eb.c))); err != nil {
		return nil, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return nil, err
	}
	return decodeJSONMap(raw)
}

// Verify 只读一致性校验：map["ok"] 为 true 表示全部检查项通过。
//
// 不修任何文件；失败项的明细在 map["checks"] 里（每项含 name/ok/detail）。
func (d *DB) Verify() (map[string]any, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_verify(d.ptr, &p, &n, eb.c))); err != nil {
		return nil, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return nil, err
	}
	return decodeJSONMap(raw)
}

// VlogGC 手动跑一轮 vLog GC（只读库返回 CodeReadOnly）。
func (d *DB) VlogGC() (map[string]any, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_vlog_gc(d.ptr, &p, &n, eb.c))); err != nil {
		return nil, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return nil, err
	}
	return decodeJSONMap(raw)
}

// CompactRange 强制压缩 [lo, hi)：区间涉及的文件逐层下压一级，返回参与压缩的
// 输入文件数。
//
// 语义与 DropRange 相反 —— 它**只搬数据不删数据**，也不改变可见性；用途是把
// 区间数据压到深层、顺手丢掉过期版本与墓碑。不受 stall 水位影响，但仍受限速。
// 区间写反（lo >= hi）返回 0 且无错误。
func (d *DB) CompactRange(lo, hi []byte) (uint64, error) {
	if err := d.check(); err != nil {
		return 0, err
	}
	eb := newErrBuf()
	defer eb.free()
	lp, lfree := cBytesPtr(lo)
	defer lfree()
	hp, hfree := cBytesPtr(hi)
	defer hfree()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_compact_range(d.ptr, lp, C.size_t(len(lo)), hp,
		C.size_t(len(hi)), &p, &n, eb.c))); err != nil {
		return 0, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return 0, err
	}
	m, err := decodeJSONMap(raw)
	if err != nil {
		return 0, err
	}
	v, ok := m["input_files"].(json.Number)
	if !ok {
		return 0, nil
	}
	got, err := v.Int64()
	if err != nil || got < 0 {
		return 0, nil
	}
	return uint64(got), nil
}

// VlogRecount 是 VlogRecounts 的单段结果。
type VlogRecount struct {
	SegID        uint32
	RecordedLive uint64 // 增量计量的记录值
	ExactLive    uint64 // 逐条扫描 + 引用判定的权威值
}

// VlogRecounts 逐段重算 vLog 存活字节，返回每段的记录值与权威值。
//
// 用于核对增量计量：健康库两列应相等（偏差会累加到
// ebony_vlog_live_error_bytes）。崩溃恢复后计量被标记不可信时，本调用会以
// 权威值修正记录值。活跃段不出现在结果里（它不是 GC 候选）。
func (d *DB) VlogRecounts() ([]VlogRecount, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_recount_vlog(d.ptr, &p, &n, eb.c))); err != nil {
		return nil, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return nil, err
	}
	m, err := decodeJSONMap(raw)
	if err != nil {
		return nil, err
	}
	list, ok := m["segments"].([]any)
	if !ok {
		return nil, nil
	}
	out := make([]VlogRecount, 0, len(list))
	for _, item := range list {
		seg, ok := item.(map[string]any)
		if !ok {
			continue
		}
		num := func(k string) uint64 {
			v, ok := seg[k].(json.Number)
			if !ok {
				return 0
			}
			x, err := v.Int64()
			if err != nil || x < 0 {
				return 0
			}
			return uint64(x)
		}
		out = append(out, VlogRecount{
			SegID:        uint32(num("seg_id")),
			RecordedLive: num("recorded_live"),
			ExactLive:    num("exact_live"),
		})
	}
	return out, nil
}

// MetricsPrometheus 以 Prometheus 文本曝光格式返回全部计数器。
//
// 与 Rust 侧 db.metrics().render_prometheus() 逐字相同（Stats 里的 "metrics"
// 段就是解析这份文本生成的）。可直接写入 textfile collector 的 .prom 文件。
func (d *DB) MetricsPrometheus() (string, error) {
	if err := d.check(); err != nil {
		return "", err
	}
	eb := newErrBuf()
	defer eb.free()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_metrics_prometheus(d.ptr, &p, &n, eb.c))); err != nil {
		return "", err
	}
	defer C.ebony_bytes_free(p, n)
	if p == nil || n == 0 {
		return "", nil
	}
	return string(C.GoBytes(unsafe.Pointer(p), C.int(n))), nil
}

// ---------------------------------------------------------------- 范围删除

// DropReport 是 DropRange / DropPrefix 的返回统计（DD-096）。
type DropReport struct {
	FilesRemoved           uint64
	FilesRewritten         uint64
	BytesRewritten         uint64
	MemtableEntriesDropped uint64
}

func parseDropReport(raw []byte) (DropReport, error) {
	m, err := decodeJSONMap(raw)
	if err != nil {
		return DropReport{}, err
	}
	num := func(k string) uint64 {
		v, ok := m[k].(json.Number)
		if !ok {
			return 0
		}
		n, err := v.Int64()
		if err != nil || n < 0 {
			return 0
		}
		return uint64(n)
	}
	return DropReport{
		FilesRemoved:           num("files_removed"),
		FilesRewritten:         num("files_rewritten"),
		BytesRewritten:         num("bytes_rewritten"),
		MemtableEntriesDropped: num("memtable_entries_dropped"),
	}, nil
}

// DropRange 物理删除 [lo, hi) 内的所有键（所有版本，含墓碑）。
//
// 与 CompactRange 的区别：它**真的删数据**。单次调用会重写整个相交 SST，
// 涉及字节超过 Options.DropRangeMaxBytes 时返回 CodeStalled（可重试/分批）。
func (d *DB) DropRange(lo, hi []byte) (DropReport, error) {
	if err := d.check(); err != nil {
		return DropReport{}, err
	}
	eb := newErrBuf()
	defer eb.free()
	lp, lfree := cBytesPtr(lo)
	defer lfree()
	hp, hfree := cBytesPtr(hi)
	defer hfree()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_drop_range(d.ptr, lp, C.size_t(len(lo)), hp,
		C.size_t(len(hi)), &p, &n, eb.c))); err != nil {
		return DropReport{}, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return DropReport{}, err
	}
	return parseDropReport(raw)
}

// DropPrefix 删除某前缀下的所有键（空前缀 = 清空整库）。
func (d *DB) DropPrefix(prefix []byte) (DropReport, error) {
	if err := d.check(); err != nil {
		return DropReport{}, err
	}
	eb := newErrBuf()
	defer eb.free()
	pp, pfree := cBytesPtr(prefix)
	defer pfree()
	var p *C.uint8_t
	var n C.size_t
	if err := eb.take(int32(C.ebony_drop_prefix(d.ptr, pp, C.size_t(len(prefix)),
		&p, &n, eb.c))); err != nil {
		return DropReport{}, err
	}
	raw, err := takeJSON(p, n)
	if err != nil {
		return DropReport{}, err
	}
	return parseDropReport(raw)
}

func cBytesPtr(b []byte) (*C.uint8_t, func()) {
	if len(b) == 0 {
		return nil, func() {}
	}
	p := C.CBytes(b)
	return (*C.uint8_t)(p), func() { C.free(p) }
}

// ---------------------------------------------------------------- 序列（M4）

// NextSequence 把序列 name 推进 step 并返回新值（首次从 1 开始）。
//
// 序列就是保留前缀下的普通 key ⇒ WAL / flush / 压缩 / 备份语义与普通写一致，
// 不需要额外的文件格式。step = 0 表示只读不写。空名字返回 CodeInvalidOptions。
func (d *DB) NextSequence(name string, step uint64) (uint64, error) {
	if err := d.check(); err != nil {
		return 0, err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(name))
	defer nfree()
	var out C.uint64_t
	code := C.ebony_sequence_next(d.ptr, np, C.size_t(len(name)), C.uint64_t(step), &out, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return 0, err
	}
	return uint64(out), nil
}

// SetSequence 把序列设为 value（迁移 / 回滚用）。
func (d *DB) SetSequence(name string, value uint64) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(name))
	defer nfree()
	code := C.ebony_sequence_set(d.ptr, np, C.size_t(len(name)), C.uint64_t(value), eb.c)
	return eb.take(int32(code))
}

// GetSequence 读序列当前值（不存在时为 0）。
func (d *DB) GetSequence(name string) (uint64, error) {
	if err := d.check(); err != nil {
		return 0, err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(name))
	defer nfree()
	var out C.uint64_t
	code := C.ebony_sequence_get(d.ptr, np, C.size_t(len(name)), &out, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return 0, err
	}
	return uint64(out), nil
}

// ---------------------------------------------------------------- 命名空间（M4）

// nsMetaPrefix 是命名空间元数据 key 的固定前缀（DD-109，布局由 C ABI 声明）。
var nsMetaPrefix = []byte("\x00ebony/ns/")

// Namespace 是一层前缀命名空间（DD-109）。**只有一层**：`a/b` 是名字里带
// 斜杠，不是嵌套命名空间。
//
// 生命周期绑定在 DB 上：不要在 DB.Close() 之后使用。
type Namespace struct {
	db     *DB
	name   string
	prefix []byte
}

// Namespace 打开（不存在则创建）命名空间。
//
// 名字为空或超过 255 字节返回 CodeInvalidOptions。
func (d *DB) Namespace(name string) (*Namespace, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(name))
	defer nfree()
	var p *C.uint8_t
	var n C.size_t
	code := C.ebony_namespace_open(d.ptr, np, C.size_t(len(name)), &p, &n, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, err
	}
	if p == nil {
		return nil, &Error{Code: CodeInternalPanic, Message: "打开命名空间失败但没有返回前缀"}
	}
	prefix := C.GoBytes(unsafe.Pointer(p), C.int(n))
	C.ebony_bytes_free(p, n)
	return &Namespace{db: d, name: name, prefix: prefix}, nil
}

// Name 返回命名空间名。
func (n *Namespace) Name() string { return n.name }

// Prefix 返回数据 key 前缀（`[0x01][len][name]`，副本）。
func (n *Namespace) Prefix() []byte {
	return append([]byte(nil), n.prefix...)
}

func (n *Namespace) encode(key []byte) []byte {
	k := make([]byte, 0, len(n.prefix)+len(key))
	k = append(k, n.prefix...)
	return append(k, key...)
}

// Put 在命名空间内写入（key 只需给用户 key，不需要自己拼前缀）。
func (n *Namespace) Put(key, value []byte) error {
	if err := n.db.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(n.name))
	defer nfree()
	kp, kfree := cBytesPtr(key)
	defer kfree()
	vp, vfree := cBytesPtr(value)
	defer vfree()
	code := C.ebony_namespace_put(n.db.ptr, np, C.size_t(len(n.name)), kp, C.size_t(len(key)),
		vp, C.size_t(len(value)), eb.c)
	return eb.take(int32(code))
}

// Delete 在命名空间内删除一个键（不存在也成功）。
func (n *Namespace) Delete(key []byte) error {
	if err := n.db.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(n.name))
	defer nfree()
	kp, kfree := cBytesPtr(key)
	defer kfree()
	code := C.ebony_namespace_delete(n.db.ptr, np, C.size_t(len(n.name)), kp,
		C.size_t(len(key)), eb.c)
	return eb.take(int32(code))
}

// Get 在命名空间内点查。found=false 表示不存在。
func (n *Namespace) Get(key []byte) ([]byte, bool, error) {
	return n.db.Get(n.encode(key))
}

// Exists 表示命名空间元数据是否还在（Drop 之后为 false）。
func (n *Namespace) Exists() (bool, error) {
	meta := make([]byte, 0, len(nsMetaPrefix)+len(n.name))
	meta = append(meta, nsMetaPrefix...)
	meta = append(meta, n.name...)
	_, found, err := n.db.Get(meta)
	return found, err
}

// ScanAll 扫全命名空间（返回的 key 已剥掉前缀，按字节序）。
func (n *Namespace) ScanAll(batch int) ([]KV, error) {
	return n.scan(n.prefix, prefixUpper(n.prefix), batch)
}

// ScanRange 扫 `[lo, hi)` 子区间；边界是**用户 key**，不含命名空间前缀。
func (n *Namespace) ScanRange(lo, hi []byte, batch int) ([]KV, error) {
	return n.scan(n.encode(lo), n.encode(hi), batch)
}

func (n *Namespace) scan(lo, hi []byte, batch int) ([]KV, error) {
	cur, err := n.db.NewCursor(lo, hi)
	if err != nil {
		return nil, err
	}
	defer cur.Close()
	strip := len(n.prefix)
	var out []KV
	for {
		part, err := cur.NextBatch(batch)
		if err != nil {
			return nil, err
		}
		if len(part) == 0 {
			return out, nil
		}
		for _, kv := range part {
			out = append(out, KV{Key: kv.Key[strip:], Value: kv.Value})
		}
	}
}

// NextSequence 是命名空间内的自增序列（序列名自动带上 `<ns>/` 前缀，
// 与 Rust 侧 Namespace::next_sequence 保持一致）。
func (n *Namespace) NextSequence(name string, step uint64) (uint64, error) {
	return n.db.NextSequence(n.name+"/"+name, step)
}

// Drop 物理删除整个命名空间（数据 + 元数据），不可回滚。
func (n *Namespace) Drop() (DropReport, error) {
	if err := n.db.check(); err != nil {
		return DropReport{}, err
	}
	eb := newErrBuf()
	defer eb.free()
	np, nfree := cBytesPtr([]byte(n.name))
	defer nfree()
	var p *C.uint8_t
	var cnt C.size_t
	code := C.ebony_namespace_drop(n.db.ptr, np, C.size_t(len(n.name)), &p, &cnt, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return DropReport{}, err
	}
	raw, err := takeJSON(p, cnt)
	if err != nil {
		return DropReport{}, err
	}
	return parseDropReport(raw)
}

// prefixUpper 返回前缀的排他上界（末字节 +1；末字节全为 0xFF 时向前借位）。
func prefixUpper(prefix []byte) []byte {
	p := append([]byte(nil), prefix...)
	for len(p) > 0 {
		last := p[len(p)-1]
		if last != 0xFF {
			p[len(p)-1] = last + 1
			return p
		}
		p = p[:len(p)-1]
	}
	return nil
}

// ---------------------------------------------------------------- 快照

// Snapshot 是"当前视图"快照。**不是**时间点读（那需要格式级改动）。
//
// 语义：
//   - 快照之后**一旦 Flush**，后续写入与快照完全隔离；
//   - 未 Flush 时同一 memtable 上的新写入可能对快照可见，但已存在的键绝不丢。
//
// 生命周期：Snapshot（及其游标）都必须先于 DB.Close() 释放。
type Snapshot struct {
	ptr *C.ebony_snapshot_t
}

// NewSnapshot 冻结当前视图。批量遍历/一致性读请用它，避免扫描期间 flush 换文件。
func (d *DB) NewSnapshot() (*Snapshot, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	eb := newErrBuf()
	defer eb.free()
	p := C.ebony_snapshot_new(d.ptr, eb.c)
	if p == nil {
		if err := eb.takeStored(); err != nil {
			return nil, err
		}
		return nil, &Error{Code: CodeInternalPanic, Message: "创建快照失败但没有错误码（C 侧未写 err）"}
	}
	return &Snapshot{ptr: p}, nil
}

// Get 在快照上点查。found=false 表示不存在。
func (s *Snapshot) Get(key []byte) (value []byte, found bool, err error) {
	if s.ptr == nil {
		return nil, false, errors.New("ebony: 快照已释放")
	}
	outs := newGetOuts()
	defer getOutsPool.Put(outs)

	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(key))
	defer putArena(ar)
	kp, kl := ar.put(key)
	code := C.ebony_snapshot_get(s.ptr, kp, kl, &outs.val, &outs.len, eb.c)
	if err := eb.take(int32(code)); err != nil {
		return nil, false, err
	}
	// 契约：不存在时 out_value 为 NULL（空 value 仍是非 NULL 指针 + len 0）。
	if outs.val == nil {
		return nil, false, nil
	}
	v := C.GoBytes(unsafe.Pointer(outs.val), C.int(outs.len))
	C.ebony_bytes_free(outs.val, outs.len)
	return v, true, nil
}

// MultiGet 在快照上批量点查（返回值与 keys 一一对应，nil 表示不存在）。
func (s *Snapshot) MultiGet(keys [][]byte) ([][]byte, error) {
	if s.ptr == nil {
		return nil, errors.New("ebony: 快照已释放")
	}
	if len(keys) == 0 {
		return nil, nil
	}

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

	outMem := C.calloc(1, C.size_t(len(keys))*C.size_t(unsafe.Sizeof(C.ebony_kv_t{})))
	if outMem == nil {
		return nil, errors.New("ebony: 分配批量读取结果内存失败")
	}
	defer C.free(outMem)
	out := unsafe.Slice((*C.ebony_kv_t)(outMem), len(keys))

	eb := newErrBuf()
	defer eb.free()
	code := C.ebony_snapshot_multi_get(s.ptr, &slices[0], C.size_t(len(slices)), &out[0], eb.c)
	if err := eb.take(int32(code)); err != nil {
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

// NewCursor 在快照上创建 [lo, hi) 游标（lo/hi 传 nil 表示该端不设界）。
func (s *Snapshot) NewCursor(lo, hi []byte) (*Cursor, error) {
	return s.newCursor(lo, hi, false, false)
}

// NewCursorRev 在快照上创建**反向**游标（键降序，区间仍是 [lo, hi)）。
func (s *Snapshot) NewCursorRev(lo, hi []byte) (*Cursor, error) {
	return s.newCursor(lo, hi, true, false)
}

// NewCursorKeyOnly 在快照上创建 key-only 游标（不读 value 体，配 NextBatchV2）。
func (s *Snapshot) NewCursorKeyOnly(lo, hi []byte) (*Cursor, error) {
	return s.newCursor(lo, hi, false, true)
}

// NewCursorRevKeyOnly 在快照上创建反向 key-only 游标。
func (s *Snapshot) NewCursorRevKeyOnly(lo, hi []byte) (*Cursor, error) {
	return s.newCursor(lo, hi, true, true)
}

func (s *Snapshot) newCursor(lo, hi []byte, reverse, keyOnly bool) (*Cursor, error) {
	if s.ptr == nil {
		return nil, errors.New("ebony: 快照已释放")
	}
	var rev, ko C.int32_t
	if reverse {
		rev = 1
	}
	if keyOnly {
		ko = 1
	}
	eb := newErrBuf()
	defer eb.free()
	ar := getArena(len(lo) + len(hi))
	defer putArena(ar)
	lp, ll := ar.put(lo)
	hp, hl := ar.put(hi)
	p := C.ebony_snapshot_cursor_new_v2(s.ptr, lp, ll, hp, hl, rev, ko, eb.c)
	if p == nil {
		if err := eb.takeStored(); err != nil {
			return nil, err
		}
		return nil, &Error{Code: CodeInternalPanic, Message: "创建快照游标失败但没有错误码（C 侧未写 err）"}
	}
	return &Cursor{ptr: p, keyOnly: keyOnly}, nil
}

// Close 释放快照。可重复调用；必须先于 DB.Close()。
func (s *Snapshot) Close() {
	if s.ptr != nil {
		C.ebony_snapshot_free(s.ptr)
		s.ptr = nil
	}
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
