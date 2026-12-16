// survey 的引擎抽象：只覆盖 M1~M6 新增能力在三家之间**可比**的部分。
//
// 原则：
//   - 不支持的能力返回 errNoSupport（调用方打印 n/a），不做"假装支持"的模拟；
//   - 唯一例外是 bbolt 的前缀/区间删除：它没有这个 API，按"用户自己逐 key 删除"
//     的写法模拟，并在报告里明确标注这是模拟口径。
package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
	"time"

	badger "github.com/dgraph-io/badger/v4"
	"github.com/dgraph-io/badger/v4/options"
	"github.com/dgraph-io/badger/v4/pb"
	ebony "github.com/ebony/ebony/bindings/go"
	bolt "go.etcd.io/bbolt"
)

var errNoSupport = errors.New("n/a")

// subHandle 是"已订阅"句柄：stop 返回投递/丢弃计数。
type subHandle struct {
	stop func() (delivered, dropped uint64)
}

// openOpts 是打开参数。能力差异全部体现在这里，workload 不再区分引擎。
type openOpts struct {
	dir        string
	syncWrites bool
	vlog       bool
	inMemory   bool
	readOnly   bool
}

type db interface {
	Name() string
	Close() error

	Put(k, v []byte) error
	PutTTL(k, v []byte, ttl time.Duration) error
	Delete(k []byte) error
	Get(k []byte) ([]byte, bool, error)
	WriteBatch(keys [][]byte, v []byte, batch int) error
	Scan(batch int) (int, error)
	ScanRange(lo, hi []byte, batch int) (int, error)
	ReverseScan(batch int) (int, error)
	Seek(k []byte) ([]byte, bool, error)

	DropPrefix(p []byte) error
	DropRange(lo, hi []byte) error
	NextSeq(name string, step uint64) (uint64, error)
	NsPut(ns string, k, v []byte) error
	NsScan(ns string, batch int) (int, error)

	BackupToFile(path string) (int64, error)
	Subscribe(buffer int) (*subHandle, error)
}

func open(kind string, o openOpts) (db, error) {
	switch kind {
	case "ebony", "ebony-vlog":
		return openEbony(o)
	case "bbolt":
		return openBolt(o)
	case "badger":
		return openBadger(o)
	}
	return nil, fmt.Errorf("未知引擎 %q", kind)
}

// restoreFrom 把 srcFile（各引擎自己的在线备份产物）恢复成 dstDir 下的可读库。
//
// bbolt 的一致性备份就是单个 .db 文件，恢复 = 拷回去；badger 用 Load；ebony 用
// RestoreFrom（EBONY-BACKUP v1 容器，逐文件 crc32c 校验）。
func restoreFrom(kind, srcFile, dstDir string) error {
	if err := os.MkdirAll(dstDir, 0o755); err != nil {
		return err
	}
	switch kind {
	case "ebony", "ebony-vlog":
		f, err := os.Open(srcFile)
		if err != nil {
			return err
		}
		defer f.Close()
		return ebony.RestoreFrom(f, dstDir)
	case "bbolt":
		in, err := os.ReadFile(srcFile)
		if err != nil {
			return err
		}
		return os.WriteFile(filepath.Join(dstDir, "b.db"), in, 0o600)
	case "badger":
		f, err := os.Open(srcFile)
		if err != nil {
			return err
		}
		defer f.Close()
		d, err := badger.Open(badgerOpts(dstDir, openOpts{}))
		if err != nil {
			return err
		}
		defer d.Close()
		return d.Load(f, 64)
	}
	return fmt.Errorf("未知引擎 %q", kind)
}

// ---------------------------------------------------------------- ebony

type ebonyDB struct {
	d    *ebony.DB
	name string
}

func openEbony(o openOpts) (db, error) {
	name := "ebony"
	vlog := o.vlog
	if o.inMemory {
		name = "ebony-mem"
	}
	if o.readOnly {
		name += "-ro"
	}
	d, err := ebony.Open(o.dir, ebony.Options{
		SyncWrites:       o.syncWrites,
		WriteBufferBytes: 64 << 20,
		VlogEnabled:      vlog,
		InlineMaxBytes:   512,
		InMemory:         o.inMemory,
		ReadOnly:         o.readOnly,
	})
	if err != nil {
		return nil, err
	}
	return &ebonyDB{d: d, name: name}, nil
}

func (e *ebonyDB) Name() string { return e.name }
func (e *ebonyDB) Close() error { return e.d.Close() }

func (e *ebonyDB) Put(k, v []byte) error { return e.d.Put(k, v) }

func (e *ebonyDB) Delete(k []byte) error { return e.d.Delete(k) }

func (e *ebonyDB) ScanRange(lo, hi []byte, batch int) (int, error) {
	return e.scan(lo, hi, false, batch)
}

// Seek 返回第一个 >= k 的键（M3 的游标 Seek 语义）。
func (e *ebonyDB) Seek(k []byte) ([]byte, bool, error) {
	cur, err := e.d.NewCursor(nil, nil)
	if err != nil {
		return nil, false, err
	}
	defer cur.Close()
	if err := cur.Seek(k); err != nil {
		return nil, false, err
	}
	part, err := cur.NextBatch(1)
	if err != nil || len(part) == 0 {
		return nil, false, err
	}
	return part[0].Key, true, nil
}

func (e *ebonyDB) PutTTL(k, v []byte, ttl time.Duration) error {
	return e.d.PutTTL(k, v, ttl)
}

func (e *ebonyDB) Get(k []byte) ([]byte, bool, error) { return e.d.Get(k) }

func (e *ebonyDB) WriteBatch(keys [][]byte, v []byte, batch int) error {
	ops := make([]ebony.Op, 0, batch)
	for i, k := range keys {
		ops = append(ops, ebony.Op{Key: k, Value: v})
		if len(ops) == batch || i == len(keys)-1 {
			if err := e.d.WriteBatch(ops); err != nil {
				return err
			}
			ops = ops[:0]
		}
	}
	return nil
}

func (e *ebonyDB) Scan(batch int) (int, error) { return e.scan(nil, nil, false, batch) }

func (e *ebonyDB) ReverseScan(batch int) (int, error) {
	cur, err := e.d.NewCursorRev(nil, nil)
	if err != nil {
		return 0, err
	}
	defer cur.Close()
	n := 0
	for {
		part, err := cur.NextBatch(batch)
		if err != nil {
			return n, err
		}
		if len(part) == 0 {
			return n, nil
		}
		for _, kv := range part {
			observe(kv.Value)
		}
		n += len(part)
	}
}

func (e *ebonyDB) scan(lo, hi []byte, rev bool, batch int) (int, error) {
	var (
		cur *ebony.Cursor
		err error
	)
	if rev {
		cur, err = e.d.NewCursorRev(lo, hi)
	} else {
		cur, err = e.d.NewCursor(lo, hi)
	}
	if err != nil {
		return 0, err
	}
	defer cur.Close()
	n := 0
	for {
		part, err := cur.NextBatch(batch)
		if err != nil {
			return n, err
		}
		if len(part) == 0 {
			return n, nil
		}
		for _, kv := range part {
			observe(kv.Value)
		}
		n += len(part)
	}
}

// retryDrop 在 CodeStalled / CodeLocked 上重试。
//
// DropPrefix/DropRange 的重写受 IO 带宽限制（IORateLimitBytes 默认 256MB/s），
// 拿不到令牌就返回"已删部分已提交，请重试"的可重试错误 —— 这是引擎契约的一部分，
// 不是失败。4KB 值下 drop 要重写 40MB，刚写完 400MB 时后台压缩正占着带宽，
// 不重试就会把一次合法的降级当成错误。
func retryDrop(op func() (ebony.DropReport, error)) error {
	deadline := time.Now().Add(2 * time.Minute)
	for {
		_, err := op()
		if err == nil {
			return nil
		}
		var e *ebony.Error
		if !errors.As(err, &e) || !e.Retryable() || time.Now().After(deadline) {
			return err
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func (e *ebonyDB) DropPrefix(p []byte) error {
	return retryDrop(func() (ebony.DropReport, error) { return e.d.DropPrefix(p) })
}

func (e *ebonyDB) DropRange(lo, hi []byte) error {
	return retryDrop(func() (ebony.DropReport, error) { return e.d.DropRange(lo, hi) })
}

func (e *ebonyDB) NextSeq(name string, step uint64) (uint64, error) {
	return e.d.NextSequence(name, step)
}

func (e *ebonyDB) NsPut(ns string, k, v []byte) error {
	n, err := e.d.Namespace(ns)
	if err != nil {
		return err
	}
	return n.Put(k, v)
}

func (e *ebonyDB) NsScan(ns string, batch int) (int, error) {
	n, err := e.d.Namespace(ns)
	if err != nil {
		return 0, err
	}
	kvs, err := n.ScanAll(batch)
	if err != nil {
		return 0, err
	}
	for _, kv := range kvs {
		observe(kv.Value)
	}
	return len(kvs), nil
}

func (e *ebonyDB) BackupToFile(path string) (int64, error) {
	f, err := os.Create(path)
	if err != nil {
		return 0, err
	}
	defer f.Close()
	if err := e.d.BackupTo(f); err != nil {
		return 0, err
	}
	return f.Seek(0, io.SeekEnd)
}

func (e *ebonyDB) Subscribe(buffer int) (*subHandle, error) {
	sub, err := e.d.Subscribe(buffer, false)
	if err != nil {
		return nil, err
	}
	var delivered atomic.Uint64
	done := make(chan struct{})
	go func() {
		defer close(done)
		for range sub.Events() {
			delivered.Add(1)
		}
	}()
	return &subHandle{stop: func() (uint64, uint64) {
		sub.Close()
		<-done
		return delivered.Load(), sub.Dropped()
	}}, nil
}

// ---------------------------------------------------------------- bbolt

type boltDB struct {
	d      *bolt.DB
	bucket []byte
	name   string
}

func openBolt(o openOpts) (db, error) {
	// bbolt 没有内存模式（只有 mmap 文件 + NoSync），不能拿临时文件冒充：
	// "不落盘"这条语义测不出来，按 n/a 处理。
	if o.inMemory {
		return nil, errNoSupport
	}
	path := filepath.Join(o.dir, "b.db")
	d, err := bolt.Open(path, 0o600, &bolt.Options{
		NoSync:   !o.syncWrites,
		ReadOnly: o.readOnly,
		Timeout:  10 * time.Second,
	})
	if err != nil {
		return nil, err
	}
	b := &boltDB{d: d, bucket: []byte("kv"), name: "bbolt"}
	if !o.readOnly {
		if err := d.Update(func(tx *bolt.Tx) error {
			_, err := tx.CreateBucketIfNotExists(b.bucket)
			return err
		}); err != nil {
			d.Close()
			return nil, err
		}
	}
	name := "bbolt"
	if o.readOnly {
		name += "-ro"
		b.name = name
	}
	return b, nil
}

func (b *boltDB) Name() string { return b.name }
func (b *boltDB) Close() error { return b.d.Close() }

func (b *boltDB) Put(k, v []byte) error {
	return b.d.Update(func(tx *bolt.Tx) error { return tx.Bucket(b.bucket).Put(k, v) })
}

func (b *boltDB) PutTTL(k, v []byte, _ time.Duration) error { return errNoSupport }

func (b *boltDB) Delete(k []byte) error {
	return b.d.Update(func(tx *bolt.Tx) error { return tx.Bucket(b.bucket).Delete(k) })
}

func (b *boltDB) Get(k []byte) ([]byte, bool, error) {
	var out []byte
	var found bool
	err := b.d.View(func(tx *bolt.Tx) error {
		if v := tx.Bucket(b.bucket).Get(k); v != nil {
			found = true
			out = append([]byte{}, v...)
		}
		return nil
	})
	return out, found, err
}

func (b *boltDB) ScanRange(lo, hi []byte, _ int) (int, error) {
	n := 0
	err := b.d.View(func(tx *bolt.Tx) error {
		c := tx.Bucket(b.bucket).Cursor()
		for k, v := c.Seek(lo); k != nil && (hi == nil || string(k) < string(hi)); k, v = c.Next() {
			observe(append([]byte{}, v...))
			n++
		}
		return nil
	})
	return n, err
}

func (b *boltDB) Seek(k []byte) ([]byte, bool, error) {
	var out []byte
	err := b.d.View(func(tx *bolt.Tx) error {
		if key, _ := tx.Bucket(b.bucket).Cursor().Seek(k); key != nil {
			out = append([]byte{}, key...)
		}
		return nil
	})
	return out, out != nil, err
}

func (b *boltDB) WriteBatch(keys [][]byte, v []byte, batch int) error {
	for i := 0; i < len(keys); i += batch {
		hi := i + batch
		if hi > len(keys) {
			hi = len(keys)
		}
		err := b.d.Update(func(tx *bolt.Tx) error {
			bk := tx.Bucket(b.bucket)
			for j := i; j < hi; j++ {
				if err := bk.Put(keys[j], v); err != nil {
					return err
				}
			}
			return nil
		})
		if err != nil {
			return err
		}
	}
	return nil
}

func (b *boltDB) Scan(int) (int, error) {
	n := 0
	err := b.d.View(func(tx *bolt.Tx) error {
		c := tx.Bucket(b.bucket).Cursor()
		for k, v := c.First(); k != nil; k, v = c.Next() {
			cp := append([]byte(nil), v...)
			observe(cp)
			n++
		}
		return nil
	})
	return n, err
}

func (b *boltDB) ReverseScan(int) (int, error) {
	n := 0
	err := b.d.View(func(tx *bolt.Tx) error {
		c := tx.Bucket(b.bucket).Cursor()
		for k, v := c.Last(); k != nil; k, v = c.Prev() {
			cp := append([]byte(nil), v...)
			observe(cp)
			n++
		}
		return nil
	})
	return n, err
}

// DropPrefix 是**模拟口径**：bbolt 没有前缀删除，用户只能在一个写事务里逐 key 删。
func (b *boltDB) DropPrefix(p []byte) error {
	return b.d.Update(func(tx *bolt.Tx) error {
		c := tx.Bucket(b.bucket).Cursor()
		for k, _ := c.Seek(p); k != nil && hasPrefix(k, p); k, _ = c.Next() {
			if err := c.Delete(); err != nil {
				return err
			}
		}
		return nil
	})
}

// DropRange 同 DropPrefix，也是模拟口径。
func (b *boltDB) DropRange(lo, hi []byte) error {
	return b.d.Update(func(tx *bolt.Tx) error {
		c := tx.Bucket(b.bucket).Cursor()
		for k, _ := c.Seek(lo); k != nil && (hi == nil || string(k) < string(hi)); k, _ = c.Next() {
			if err := c.Delete(); err != nil {
				return err
			}
		}
		return nil
	})
}

func (b *boltDB) NextSeq(name string, step uint64) (uint64, error) {
	if step != 1 {
		return 0, errNoSupport
	}
	var out uint64
	err := b.d.Update(func(tx *bolt.Tx) error {
		v, err := tx.Bucket(b.bucket).NextSequence()
		out = v
		return err
	})
	return out, err
}

func (b *boltDB) NsPut(ns string, k, v []byte) error {
	return b.d.Update(func(tx *bolt.Tx) error {
		bk, err := tx.CreateBucketIfNotExists([]byte(ns))
		if err != nil {
			return err
		}
		return bk.Put(k, v)
	})
}

func (b *boltDB) NsScan(ns string, _ int) (int, error) {
	n := 0
	err := b.d.View(func(tx *bolt.Tx) error {
		bk := tx.Bucket([]byte(ns))
		if bk == nil {
			return nil
		}
		return bk.ForEach(func(k, v []byte) error {
			cp := append([]byte(nil), v...)
			observe(cp)
			n++
			return nil
		})
	})
	return n, err
}

// BackupToFile 用 Tx.CopyFile —— bbolt 官方的一致性在线备份方式。
func (b *boltDB) BackupToFile(path string) (int64, error) {
	os.Remove(path)
	err := b.d.View(func(tx *bolt.Tx) error { return tx.CopyFile(path, 0o600) })
	if err != nil {
		return 0, err
	}
	fi, err := os.Stat(path)
	if err != nil {
		return 0, err
	}
	return fi.Size(), nil
}

func (b *boltDB) Subscribe(int) (*subHandle, error) { return nil, errNoSupport }

// ---------------------------------------------------------------- badger

type badgerDB struct {
	d    *badger.DB
	seqs map[string]*badger.Sequence
	mu   sync.Mutex
	name string
}

func badgerOpts(dir string, o openOpts) badger.Options {
	opts := badger.DefaultOptions(dir).
		WithSyncWrites(o.syncWrites).
		WithValueThreshold(512).
		WithMemTableSize(64 << 20).
		WithValueLogFileSize(512 << 20).
		WithNumVersionsToKeep(1).
		WithCompression(options.None).
		WithDetectConflicts(false).
		WithLogger(nil).
		WithInMemory(o.inMemory).
		WithReadOnly(o.readOnly)
	if o.inMemory {
		// badger 的 disk-less 模式要求 Dir / ValueDir 必须为空，否则 Open 直接报错。
		opts.Dir = ""
		opts.ValueDir = ""
		// 内存模式没有 vLog，"大值走 vLog"这条路不存在：值只要超过 ValueThreshold
		// 就直接 panic（`Value with size 4096 exceeded 512 limit`）。把阈值抬到 1MB，
		// 让 4KB 用例能跑；这是 badger 的形态约束，不是我们的调参。
		opts.ValueThreshold = 1 << 20
	}
	return opts
}

func openBadger(o openOpts) (db, error) {
	d, err := badger.Open(badgerOpts(o.dir, o))
	if err != nil {
		return nil, err
	}
	name := "badger"
	if o.inMemory {
		name = "badger-mem"
	}
	if o.readOnly {
		name += "-ro"
	}
	return &badgerDB{d: d, seqs: map[string]*badger.Sequence{}, name: name}, nil
}

func (b *badgerDB) Name() string { return b.name }

func (b *badgerDB) Close() error {
	b.mu.Lock()
	for k, s := range b.seqs {
		s.Release()
		delete(b.seqs, k)
	}
	b.mu.Unlock()
	return b.d.Close()
}

func (b *badgerDB) Put(k, v []byte) error {
	return b.d.Update(func(txn *badger.Txn) error { return txn.Set(k, v) })
}

func (b *badgerDB) PutTTL(k, v []byte, ttl time.Duration) error {
	return b.d.Update(func(txn *badger.Txn) error {
		return txn.SetEntry(badger.NewEntry(k, v).WithTTL(ttl))
	})
}

func (b *badgerDB) Delete(k []byte) error {
	return b.d.Update(func(txn *badger.Txn) error { return txn.Delete(k) })
}

func (b *badgerDB) ScanRange(lo, hi []byte, _ int) (int, error) {
	n := 0
	err := b.d.View(func(txn *badger.Txn) error {
		it := txn.NewIterator(badger.DefaultIteratorOptions)
		defer it.Close()
		for it.Seek(lo); it.Valid(); it.Next() {
			if hi != nil && string(it.Item().Key()) >= string(hi) {
				break
			}
			v, err := it.Item().ValueCopy(nil)
			if err != nil {
				return err
			}
			observe(v)
			n++
		}
		return nil
	})
	return n, err
}

func (b *badgerDB) Seek(k []byte) ([]byte, bool, error) {
	var out []byte
	err := b.d.View(func(txn *badger.Txn) error {
		it := txn.NewIterator(badger.DefaultIteratorOptions)
		defer it.Close()
		it.Seek(k)
		if it.Valid() {
			out = append([]byte{}, it.Item().Key()...)
		}
		return nil
	})
	return out, out != nil, err
}

func (b *badgerDB) Get(k []byte) ([]byte, bool, error) {
	var out []byte
	var found bool
	err := b.d.View(func(txn *badger.Txn) error {
		item, err := txn.Get(k)
		if errors.Is(err, badger.ErrKeyNotFound) {
			return nil
		}
		if err != nil {
			return err
		}
		found = true
		out, err = item.ValueCopy(nil)
		return err
	})
	return out, found, err
}

func (b *badgerDB) WriteBatch(keys [][]byte, v []byte, batch int) error {
	for i := 0; i < len(keys); i += batch {
		hi := i + batch
		if hi > len(keys) {
			hi = len(keys)
		}
		err := b.d.Update(func(txn *badger.Txn) error {
			for j := i; j < hi; j++ {
				if err := txn.Set(keys[j], v); err != nil {
					return err
				}
			}
			return nil
		})
		if err != nil {
			return err
		}
	}
	return nil
}

func (b *badgerDB) iter(opts badger.IteratorOptions) (int, error) {
	n := 0
	err := b.d.View(func(txn *badger.Txn) error {
		it := txn.NewIterator(opts)
		defer it.Close()
		for it.Rewind(); it.Valid(); it.Next() {
			v, err := it.Item().ValueCopy(nil)
			if err != nil {
				return err
			}
			observe(v)
			n++
		}
		return nil
	})
	return n, err
}

func (b *badgerDB) Scan(int) (int, error) { return b.iter(badger.DefaultIteratorOptions) }

func (b *badgerDB) ReverseScan(int) (int, error) {
	o := badger.DefaultIteratorOptions
	o.Reverse = true
	return b.iter(o)
}

func (b *badgerDB) DropPrefix(p []byte) error { return b.d.DropPrefix(p) }

func (b *badgerDB) DropRange(lo, hi []byte) error { return errNoSupport }

func (b *badgerDB) NextSeq(name string, step uint64) (uint64, error) {
	if step != 1 {
		return 0, errNoSupport
	}
	b.mu.Lock()
	s := b.seqs[name]
	if s == nil {
		var err error
		s, err = b.d.GetSequence([]byte(name), 1)
		if err != nil {
			b.mu.Unlock()
			return 0, err
		}
		b.seqs[name] = s
	}
	b.mu.Unlock()
	return s.Next()
}

func (b *badgerDB) NsPut(ns string, k, v []byte) error {
	key := nsKey(ns, k)
	return b.d.Update(func(txn *badger.Txn) error { return txn.Set(key, v) })
}

func (b *badgerDB) NsScan(ns string, _ int) (int, error) {
	p := []byte(ns + "\x00")
	n := 0
	err := b.d.View(func(txn *badger.Txn) error {
		it := txn.NewIterator(badger.DefaultIteratorOptions)
		defer it.Close()
		for it.Seek(p); it.ValidForPrefix(p); it.Next() {
			v, err := it.Item().ValueCopy(nil)
			if err != nil {
				return err
			}
			observe(v)
			n++
		}
		return nil
	})
	return n, err
}

func (b *badgerDB) BackupToFile(path string) (int64, error) {
	os.Remove(path)
	f, err := os.Create(path)
	if err != nil {
		return 0, err
	}
	defer f.Close()
	if _, err := b.d.Backup(f, 0); err != nil {
		return 0, err
	}
	return f.Seek(0, io.SeekEnd)
}

func (b *badgerDB) Subscribe(buffer int) (*subHandle, error) {
	var delivered atomic.Uint64
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	first := make(chan struct{})
	var once sync.Once
	// **badger 的 DB.Subscribe 是阻塞调用**（内部 for/select 直到 ctx 结束），
	// 直接在当前 goroutine 调会永久卡住，因此必须放到独立 goroutine 里。
	go func() {
		defer close(done)
		_ = b.d.Subscribe(ctx, func(kvList *badger.KVList) error {
			once.Do(func() { close(first) })
			delivered.Add(uint64(len(kvList.Kv)))
			return nil
		}, []pb.Match{{Prefix: []byte{}}})
	}()
	// 用探测写确认"订阅已注册"：newSubscriber 在 Subscribe 内部同步完成，但
	// goroutine 什么时候跑到那一步不确定；注册前的写不会被发布（sendUpdates
	// 在 noOfSubscribers()==0 时直接丢弃），因此要**反复**探测，直到第一次投递。
	probe := []byte("!sub-probe")
	deadline := time.Now().Add(5 * time.Second)
	for ready := false; !ready; {
		if err := b.d.Update(func(txn *badger.Txn) error { return txn.Set(probe, []byte("1")) }); err != nil {
			cancel()
			return nil, err
		}
		select {
		case <-first:
			ready = true
		case <-time.After(25 * time.Millisecond):
		}
		if !ready && time.Now().After(deadline) {
			cancel()
			return nil, fmt.Errorf("badger Subscribe 5s 内未投递任何写")
		}
	}
	if err := b.d.Update(func(txn *badger.Txn) error { return txn.Delete(probe) }); err != nil {
		cancel()
		return nil, err
	}
	// 探测写的投递已发生，从 0 重新计数（探测 delete 的投递可能还在路上，±1 波动不影响判读）。
	delivered.Store(0)
	return &subHandle{stop: func() (uint64, uint64) {
		cancel()
		<-done
		return delivered.Load(), 0
	}}, nil
}

func nsKey(ns string, k []byte) []byte {
	out := make([]byte, 0, len(ns)+1+len(k))
	out = append(out, ns...)
	out = append(out, 0)
	return append(out, k...)
}

func hasPrefix(k, p []byte) bool {
	return len(k) >= len(p) && string(k[:len(p)]) == string(p)
}