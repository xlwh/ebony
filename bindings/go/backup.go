// 备份 / 恢复（M2，DD-106）。
//
// 两种形态：
//
//	Backup(dir)      目录式：产物 dir/ebony-<seqno>/，可直接 Open
//	BackupTo(w)      流式：EBONY-BACKUP v1 容器，适合跨机传输
//	Restore(src,dst) 从目录式备份恢复
//	RestoreFrom(r,dst) 从流式备份恢复
//
// 备份 = 先 flush，再把 manifest 当前引用的全部文件打包；备份点之后没有
// 只存在于 WAL 的数据。恢复侧先校验每个文件的 crc32c，全部通过后才让目标
// 目录出现（失败只留 `.<name>.partial`）。

package ebony

/*
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include "ebony.h"

extern int32_t ebonyGoWrite(void *ctx, uint8_t *buf, size_t len);
extern int64_t ebonyGoRead(void *ctx, uint8_t *buf, size_t len);

static inline ebony_write_cb ebony_write_cb_go(void) {
	return (ebony_write_cb)ebonyGoWrite;
}
static inline ebony_read_cb ebony_read_cb_go(void) {
	return (ebony_read_cb)ebonyGoRead;
}
*/
import "C"

import (
	"io"
	"sync"
	"unsafe"
)

// backupCtx 把 C 侧回调的 `void *ctx` 映射回 Go 的 writer/reader。
//
// 不能用 `unsafe.Pointer(uintptr(handle))` 直接传 `cgo.Handle`：那是
// uintptr → Pointer 的转换，`go vet` 会报 possible misuse，且在 GC 期间
// 语义上并不安全。这里用 `C.malloc(1)` 拿到一个**真实且唯一**的 C 地址当令牌，
// Go 侧只做 Pointer → uintptr（合法方向）来查表。
var backupCtx sync.Map // uintptr -> io.Writer / io.Reader

// newCtxToken 分配一个唯一的 C 地址作为回调令牌。
func newCtxToken(v any) (unsafe.Pointer, func()) {
	tok := C.malloc(1)
	if tok == nil {
		panic("ebony: C.malloc 失败")
	}
	backupCtx.Store(uintptr(tok), v)
	return tok, func() {
		backupCtx.Delete(uintptr(tok))
		C.free(tok)
	}
}

func ctxValue(ctx unsafe.Pointer) (any, bool) {
	return backupCtx.Load(uintptr(ctx))
}

// Backup 把当前库备份到目录 dir（产物 dir/ebony-<seqno>/）。
//
// 备份全程持写锁：备份点之后没有写。只读库返回 CodeReadOnly。
func (d *DB) Backup(dir string) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	p, free := cBytesPtr([]byte(dir))
	defer free()
	return eb.take(int32(C.ebony_backup(d.ptr, p, C.size_t(len(dir)), eb.c)))
}

// BackupTo 把库写成 EBONY-BACKUP v1 容器到 w。
//
// w.Write 返回错误时备份中止并返回该错误（容器不完整，恢复侧会拒绝）。
func (d *DB) BackupTo(w io.Writer) error {
	if err := d.check(); err != nil {
		return err
	}
	eb := newErrBuf()
	defer eb.free()
	h, freeCtx := newCtxToken(w)
	defer freeCtx()
	code := C.ebony_backup_stream(d.ptr, C.ebony_write_cb_go(), h, eb.c)
	if code != 0 {
		return eb.take(int32(code))
	}
	return nil
}

// Restore 从目录式备份 src 恢复到 dst。
//
// dst 必须不存在或为空目录；非空目录返回 CodeInvalidOptions（不会被清空）。
func Restore(src, dst string) error {
	eb := newErrBuf()
	defer eb.free()
	sp, sfree := cBytesPtr([]byte(src))
	defer sfree()
	dp, dfree := cBytesPtr([]byte(dst))
	defer dfree()
	return eb.take(int32(C.ebony_restore(sp, C.size_t(len(src)), dp, C.size_t(len(dst)), eb.c)))
}

// RestoreFrom 从流式备份（EBONY-BACKUP v1）恢复到 dst。
//
// 容器里任一文件 crc32c 不匹配都返回 CodeCorrupt，且 dst 不会出现。
func RestoreFrom(r io.Reader, dst string) error {
	eb := newErrBuf()
	defer eb.free()
	h, freeCtx := newCtxToken(r)
	defer freeCtx()
	dp, dfree := cBytesPtr([]byte(dst))
	defer dfree()
	code := C.ebony_restore_stream(C.ebony_read_cb_go(), h,
		dp, C.size_t(len(dst)), eb.c)
	if code != 0 {
		return eb.take(int32(code))
	}
	return nil
}