// 纯 Go 引擎 vs cgo 绑定的真机对比。
//
// 为什么只比 Go：Java/Python 的同类引擎（RocksDB-JNI、py-lmdb、python-rocksdb）
// **本身也是 FFI**，那边是 "FFI vs FFI"，不是 "FFI vs 原生"。只有 Go 有真正的
// 纯 Go LSM/B+tree（pebble、bbolt），所以这里是唯一能回答"封装开销能不能被
// 引擎优势抵消"的对等战场。
//
// 公平性约定：
//   - 写入全部用各自的**批量接口**、相同批大小（256）—— 这是各引擎的推荐用法；
//   - 读取全部用**单点 Get**（pebble/bbolt 没有 multi-get），因此读路径上
//     我们的数字**包含 cgo 调用开销**，这正是要量化的东西；
//   - 全部 sync=false（不 fsync），单线程，每个引擎用全新目录；
//   - 键格式、value 内容完全一致。
package main

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	ebony "github.com/ebony/ebony/bindings/go"
	"github.com/cockroachdb/pebble"
	bolt "go.etcd.io/bbolt"
)

const batch = 256

func key(i int) []byte { return []byte(fmt.Sprintf("k%012d", i)) }

func value(n int) []byte {
	v := make([]byte, n)
	for i := range v {
		v[i] = 'v'
	}
	return v
}

type result struct {
	name      string
	writeOps  float64
	writeUsec float64
	hitOps    float64
	hitUsec   float64
	missOps   float64
	missUsec  float64
	diskMB    float64
}

func main() {
	n := flag.Int("n", 50000, "键数量")
	vsize := flag.Int("vsize", 4096, "value 字节数")
	reps := flag.Int("reps", 2, "每个引擎重复次数（取中位数）")
	only := flag.String("only", "", "只跑某个引擎（ebony/pebble/bbolt）")
	memtable := flag.Int("memtable", 256<<20, "统一 memtable 大小（对齐各引擎的内存配置）")
	useVlog := flag.Bool("vlog", false, "Ebony 启用 KV 分离（vLog）")
	flag.Parse()

	fmt.Printf("=== 纯 Go 引擎 vs cgo 绑定 ===\n")
	fmt.Printf("键数=%d value=%dB 批大小=%d sync=off 单线程 重复=%d\n\n", *n, *vsize, batch, *reps)

	var results []result
	engines := []struct {
		name string
		fn   func(int, int, int, bool) result
	}{
		{"ebony(cgo)", runEbony},
		{"pebble(纯Go)", runPebble},
		{"bbolt(纯Go)", runBbolt},
	}
	for _, e := range engines {
		if *only != "" && !strings.Contains(e.name, *only) {
			continue
		}
		r := median(*reps, func() result { return e.fn(*n, *vsize, *memtable, *useVlog) })
		r.name = e.name
		results = append(results, r)
		fmt.Printf("%-14s 写 %8.0f ops/s (%6.2f µs) | 命中读 %8.0f ops/s (%6.3f µs) | 未命中读 %8.0f ops/s | 磁盘 %6.1f MB\n",
			r.name, r.writeOps, r.writeUsec, r.hitOps, r.hitUsec, r.missOps, r.diskMB)
	}

	fmt.Printf("\n=== 相对 ebony(cgo) ===\n")
	var base result
	for _, r := range results {
		if r.name == "ebony(cgo)" {
			base = r
		}
	}
	for _, r := range results {
		if r.name == "ebony(cgo)" {
			continue
		}
		fmt.Printf("%-14s 写入 %.2f× | 命中读 %.2f× | 未命中读 %.2f× | 磁盘 %.2f×\n",
			r.name,
			r.writeOps/base.writeOps,
			r.hitOps/base.hitOps,
			r.missOps/base.missOps,
			r.diskMB/base.diskMB)
	}
}

func median(reps int, fn func() result) result {
	var rs []result
	for i := 0; i < reps; i++ {
		rs = append(rs, fn())
	}
	sort.Slice(rs, func(i, j int) bool { return rs[i].writeOps < rs[j].writeOps })
	return rs[len(rs)/2]
}

func diskMB(dir string) float64 {
	var total int64
	filepath.Walk(dir, func(_ string, info os.FileInfo, err error) error {
		if err == nil && !info.IsDir() {
			total += info.Size()
		}
		return nil
	})
	return float64(total) / (1024 * 1024)
}

// ---------------------------------------------------------------- ebony

func runEbony(n, vsize, memtable int, vlog bool) result {
	dir, _ := os.MkdirTemp("", "cmp-ebony-")
	defer os.RemoveAll(dir)

	// DD-085 修复后：WAL 上限按 write_buffer 自动推导，默认即可。
	// 写缓冲与 pebble 的 memtable 对齐，避免"内存配置不同"造成的假差距。
	db, err := ebony.Open(dir, ebony.Options{WriteBufferBytes: memtable, VlogEnabled: vlog})
	if err != nil {
		panic(err)
	}

	val := value(vsize)
	ops := make([]ebony.Op, 0, batch)
	t0 := time.Now()
	for i := 0; i < n; i++ {
		ops = append(ops, ebony.Op{Key: key(i), Value: val})
		if len(ops) == batch {
			if err := db.WriteBatch(ops); err != nil {
				panic(err)
			}
			ops = ops[:0]
		}
	}
	if len(ops) > 0 {
		if err := db.WriteBatch(ops); err != nil {
			panic(err)
		}
	}
	w := time.Since(t0)

	t1 := time.Now()
	for i := 0; i < n; i++ {
		if _, _, err := db.Get(key(i)); err != nil {
			panic(err)
		}
	}
	h := time.Since(t1)

	miss := []byte("missing-key-000000000000")
	t2 := time.Now()
	for i := 0; i < n; i++ {
		if _, _, err := db.Get(miss); err != nil {
			panic(err)
		}
	}
	m := time.Since(t2)

	// 磁盘占用必须在 **Close 之后** 测：close 会 flush 残留数据并刷盘，
	// 在 close 前测会把还在 memtable/WAL 里的数据算漏。
	if err := db.Close(); err != nil {
		panic(err)
	}
	if err := db.Close(); err != nil {
		panic(err)
	}
	return result{
		writeOps: float64(n) / w.Seconds(), writeUsec: w.Seconds() * 1e6 / float64(n),
		hitOps: float64(n) / h.Seconds(), hitUsec: h.Seconds() * 1e6 / float64(n),
		missOps: float64(n) / m.Seconds(), diskMB: diskMB(dir),
	}
}

// ---------------------------------------------------------------- pebble

func runPebble(n, vsize, memtable int, _ bool) result {
	dir, _ := os.MkdirTemp("", "cmp-pebble-")
	defer os.RemoveAll(dir)

	// **必须关掉压缩**：pebble 默认每层都用 Snappy，而 Ebony 不做压缩。
	// 不关就是"我们裸存 vs 人家压过"，磁盘与写吞吐都不可比。
	// 注意：pebble 的压缩是**分层**设置（Levels[i].Compression），不是顶层字段。
	// **memtable 必须与 Ebony 对齐**：pebble 默认只有 4MB，而 Ebony 默认 256MB。
	// 不齐就是"我们 256MB 内存 vs 人家 4MB"，写吞吐差距主要是配置差不是引擎差。
	opts := &pebble.Options{
		Cache:        pebble.NewCache(64 << 20),
		MemTableSize: uint64(memtable),
	}
	opts.EnsureDefaults()
	for i := range opts.Levels {
		opts.Levels[i].Compression = pebble.NoCompression
	}
	db, err := pebble.Open(dir, opts)
	if err != nil {
		panic(err)
	}

	val := value(vsize)
	t0 := time.Now()
	b := db.NewBatch()
	for i := 0; i < n; i++ {
		if err := b.Set(key(i), val, nil); err != nil {
			panic(err)
		}
		if b.Count() >= batch {
			if err := db.Apply(b, pebble.NoSync); err != nil {
				panic(err)
			}
			b = db.NewBatch()
		}
	}
	if b.Count() > 0 {
		if err := db.Apply(b, pebble.NoSync); err != nil {
			panic(err)
		}
	}
	w := time.Since(t0)

	t1 := time.Now()
	for i := 0; i < n; i++ {
		v, closer, err := db.Get(key(i))
		if err != nil {
			panic(err)
		}
		_ = v
		closer.Close()
	}
	h := time.Since(t1)

	miss := []byte("missing-key-000000000000")
	t2 := time.Now()
	for i := 0; i < n; i++ {
		_, closer, err := db.Get(miss)
		if err == nil {
			closer.Close()
		}
	}
	m := time.Since(t2)

	if err := db.Close(); err != nil {
		panic(err)
	}
	return result{
		writeOps: float64(n) / w.Seconds(), writeUsec: w.Seconds() * 1e6 / float64(n),
		hitOps: float64(n) / h.Seconds(), hitUsec: h.Seconds() * 1e6 / float64(n),
		missOps: float64(n) / m.Seconds(), diskMB: diskMB(dir),
	}
}

// ---------------------------------------------------------------- bbolt

func runBbolt(n, vsize, memtable int, _ bool) result {
	dir, _ := os.MkdirTemp("", "cmp-bbolt-")
	defer os.RemoveAll(dir)

	db, err := bolt.Open(filepath.Join(dir, "b.db"), 0600, &bolt.Options{NoSync: true})
	if err != nil {
		panic(err)
	}

	val := value(vsize)
	t0 := time.Now()
	for i := 0; i < n; i += batch {
		err := db.Update(func(tx *bolt.Tx) error {
			bk, err := tx.CreateBucketIfNotExists([]byte("kv"))
			if err != nil {
				return err
			}
			for j := i; j < i+batch && j < n; j++ {
				if err := bk.Put(key(j), val); err != nil {
					return err
				}
			}
			return nil
		})
		if err != nil {
			panic(err)
		}
	}
	w := time.Since(t0)

	t1 := time.Now()
	for i := 0; i < n; i += batch {
		err := db.View(func(tx *bolt.Tx) error {
			bk := tx.Bucket([]byte("kv"))
			for j := i; j < i+batch && j < n; j++ {
				if v := bk.Get(key(j)); v == nil {
					return fmt.Errorf("miss %d", j)
				}
			}
			return nil
		})
		if err != nil {
			panic(err)
		}
	}
	h := time.Since(t1)

	miss := []byte("missing-key-000000000000")
	t2 := time.Now()
	for i := 0; i < n; i += batch {
		db.View(func(tx *bolt.Tx) error {
			bk := tx.Bucket([]byte("kv"))
			for j := i; j < i+batch && j < n; j++ {
				_ = bk.Get(miss)
			}
			return nil
		})
	}
	m := time.Since(t2)

	return result{
		writeOps: float64(n) / w.Seconds(), writeUsec: w.Seconds() * 1e6 / float64(n),
		hitOps: float64(n) / h.Seconds(), hitUsec: h.Seconds() * 1e6 / float64(n),
		missOps: float64(n) / m.Seconds(), diskMB: diskMB(dir),
	}
}
