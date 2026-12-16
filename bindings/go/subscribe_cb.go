// 变更订阅的 cgo 回调（必须是独立的 `//export` 文件：
// 带 `//export` 的文件前言里不能有 C 定义）。

package ebony

/*
#include <stdint.h>
#include <stddef.h>
#include "ebony.h"
*/
import "C"

import "unsafe"

//export ebonyGoChangeCb
func ebonyGoChangeCb(ctx unsafe.Pointer, ops *C.ebony_op_t, n C.size_t, seqno C.uint64_t) {
	v, ok := ctxValue(ctx)
	if !ok {
		return
	}
	s, ok := v.(*Subscription)
	if !ok || s == nil {
		return
	}
	s.deliver(ops, int(n), uint64(seqno))
}