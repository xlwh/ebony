// 变更订阅（M5，DD-110）。
//
// 语义与 C ABI 一致：只收**订阅之后**发生的写；put / delete / WriteBatch /
// PutTTL / WriteBatchTTL，以及序列自增与命名空间写入都会产生事件。
// drop_range / drop_prefix / compaction / TTL 过期**不产生**事件。
//
// 投递模型：
//
//	C 侧队列（容量 = Subscribe 的 buffer 参数，满了丢最旧并计入 Dropped()）
//	        │  引擎投递线程（每次回调一批）
//	        ▼
//	Go 的 Events() channel（缓冲 = buffer）
//
// 回调把事件送进 channel 时**会阻塞**（不丢）—— 这是有意的：慢消费者让 C 侧
// 队列堆积并按既定策略丢弃，Dropped() 才有意义。write 路径不受影响，因为投递
// 在写锁之外。Close() 会先关 quit 再停投递线程，因此阻塞中的回调一定能退出。

package ebony

/*
#include <stdint.h>
#include <stddef.h>
#include "ebony.h"

// 不带 const：//export 生成的定义是 ebony_op_t*，声明必须同型，靠下面的 cast 适配。
extern void ebonyGoChangeCb(void *ctx, ebony_op_t *ops, size_t n, uint64_t seqno);

static inline ebony_change_cb ebony_change_cb_go(void) {
	return (ebony_change_cb)ebonyGoChangeCb;
}
*/
import "C"

import (
	"sync"
	"unsafe"
)

// ChangeKind 是一条变更的类型。
type ChangeKind uint8

const (
	// ChangePut 是写入（含 TTL 写入）。
	ChangePut ChangeKind = iota
	// ChangeDelete 是删除；此时 Event.Value 恒为 nil。
	ChangeDelete
)

// Event 是一条变更。Key/Value 是 Go 自己持有的副本，回调返回后依然有效。
type Event struct {
	Key   []byte
	Value []byte
	Kind  ChangeKind
	// Seqno 是本进程内的投递批次号（同一批事件的 Seqno 相同）。
	//
	// **它不是落盘 seqno**：从 1 开始、重启归零。只能用来判断"是否同一批"，
	// 不能跨进程比较，也不能据此判断数据的新旧。
	Seqno uint64
}

// Subscription 是一个变更订阅句柄。用 DB.Subscribe 创建，用完必须 Close。
type Subscription struct {
	mu    sync.Mutex
	ptr   *C.ebony_subscription_t
	token unsafe.Pointer
	free  func()
	ch    chan Event
	quit  chan struct{}
	once  sync.Once
}

// Subscribe 订阅变更。
//
//	includeValues  事件里是否带 value（delete 恒不带）
//	buffer         队列容量（批次数）；<= 0 按 1 处理
//
// 返回的 Subscription 必须先起消费者再写数据，或给足 channel 缓冲 ——
// 本实现的 Events() channel 容量也是 buffer，回调单向阻塞，不会丢事件，
// 但消费过慢会让 C 侧队列溢出（见 Dropped）。
//
// 回调线程不是 goroutine 的调度点：不要在事件处理里假设自己在某个 goroutine 上。
func (d *DB) Subscribe(buffer int, includeValues bool) (*Subscription, error) {
	return d.SubscribePrefix(nil, buffer, includeValues)
}

// SubscribePrefix 订阅**某个键前缀**下的变更（DD-124）。prefix 为 nil/空
// 等价于 Subscribe（不过滤）。
//
// 过滤在引擎内完成：不匹配的批次**根本不入队**，因此 Dropped 仍然表示
// "与你相关的写丢了"。若在 Go 侧过滤，未命中的条目已经占过队列槽位，
// Dropped 会把不相干的写也算进去。
func (d *DB) SubscribePrefix(prefix []byte, buffer int, includeValues bool) (*Subscription, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	if buffer <= 0 {
		buffer = 1
	}
	eb := newErrBuf()
	defer eb.free()

	s := &Subscription{
		ch:   make(chan Event, buffer),
		quit: make(chan struct{}),
	}
	// 用 C.malloc 的真地址当令牌（与备份回调同一套做法，见 backup.go）。
	s.token, s.free = newCtxToken(s)

	var inc C.int32_t
	if includeValues {
		inc = 1
	}
	pp, pfree := cBytesPtr(prefix)
	defer pfree()
	p := C.ebony_subscribe_v2(d.ptr, pp, C.size_t(len(prefix)), inc, C.size_t(buffer),
		C.ebony_change_cb_go(), s.token, eb.c)
	if p == nil {
		s.free()
		return nil, eb.takeStored()
	}
	s.ptr = p
	return s, nil
}

// Events 返回事件 channel。Close 之后该 channel 会被关闭，
// 因此可以 `for ev := range sub.Events()` 消费到结束。
func (s *Subscription) Events() <-chan Event { return s.ch }

// Dropped 返回因队列满被丢弃的**批次数**（不是条目数）。Close 之后恒为 0。
func (s *Subscription) Dropped() uint64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ptr == nil {
		return 0
	}
	return uint64(C.ebony_subscription_dropped(s.ptr))
}

// Close 停止订阅并关闭 Events channel。
//
// 返回后**不会再有**事件投递，也不会再有任何回调。可重复调用。
// 在 DB.Close 之前调用；订阅里的回调会访问数据库句柄，顺序反了就是 use-after-free。
func (s *Subscription) Close() {
	s.once.Do(func() {
		// 先让阻塞在 channel 上的回调退出，再停投递线程（否则 join 会等它）。
		close(s.quit)
		s.mu.Lock()
		p := s.ptr
		s.ptr = nil
		s.mu.Unlock()
		if p != nil {
			C.ebony_subscription_free(p)
		}
		s.free()
		close(s.ch)
	})
}

// deliver 由 C 投递线程调用：把一批变更翻译成 Event 送进 channel。
func (s *Subscription) deliver(ops *C.ebony_op_t, n int, seqno uint64) {
	if n <= 0 || ops == nil {
		return
	}
	batch := unsafe.Slice(ops, n)
	for i := 0; i < n; i++ {
		op := &batch[i]
		ev := Event{Kind: ChangePut, Seqno: seqno}
		if op.key != nil && op.key_len > 0 {
			ev.Key = C.GoBytes(unsafe.Pointer(op.key), C.int(op.key_len))
		}
		if op.is_delete != 0 {
			ev.Kind = ChangeDelete
		} else if op.value != nil && op.value_len > 0 {
			ev.Value = C.GoBytes(unsafe.Pointer(op.value), C.int(op.value_len))
		}
		select {
		case s.ch <- ev:
		case <-s.quit:
			return
		}
	}
}