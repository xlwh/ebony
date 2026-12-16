// 备份 / 恢复的 cgo 回调（必须是独立的 `//export` 文件：
// 带 `//export` 的文件前言里不能有 C 定义）。

package ebony

/*
#include <stdint.h>
#include <stddef.h>
*/
import "C"

import (
	"io"
	"unsafe"
)

//export ebonyGoWrite
func ebonyGoWrite(ctx unsafe.Pointer, buf *C.uint8_t, n C.size_t) C.int32_t {
	v, ok := ctxValue(ctx)
	if !ok {
		return 1
	}
	w, ok := v.(io.Writer)
	if !ok {
		return 1
	}
	var b []byte
	if n > 0 {
		b = C.GoBytes(unsafe.Pointer(buf), C.int(n))
	}
	if _, err := w.Write(b); err != nil {
		return 1
	}
	return 0
}

//export ebonyGoRead
func ebonyGoRead(ctx unsafe.Pointer, buf *C.uint8_t, n C.size_t) C.int64_t {
	v, ok := ctxValue(ctx)
	if !ok {
		return -1
	}
	r, ok := v.(io.Reader)
	if !ok {
		return -1
	}
	if n == 0 {
		return 0
	}
	dst := unsafe.Slice((*byte)(unsafe.Pointer(buf)), int(n))
	k, err := r.Read(dst)
	if k > 0 {
		return C.int64_t(k)
	}
	if err == io.EOF || err == nil {
		return 0
	}
	return -1
}