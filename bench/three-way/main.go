// ebony(cgo) / bbolt / badger 三方统一基准。
//
// 设计原则（与 bench/go-native-vs-cgo 一致，但扩展到 badger）：
//   - 写入用各引擎的批量接口，相同批大小（默认 256）；
//   - 读取用单点 Get（bbolt/badger 没有 multi-get），另外单列一个批量读项，
//     该项对 ebony 走 MultiGet、对 bbolt/badger 是"一个事务里循环 Get"；
//   - 每个引擎、每个 value 尺寸都在**独立进程**里跑（driver 脚本负责循环），
//     保证 RSS 与页缓存影响互不污染；
//   - 每个引擎用全新目录，磁盘占用在 Close 之后测量；
//   - 默认 sync=off；另有 write_sync 项单独测持久化写。
//
// 输出：TSV，一行一个 (engine, vsize, workload)。
//
//	engine vsize workload ops ops_per_s p50_us p99_us disk_mb rss_mb cv_pct
package main

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"math"
	"math/rand"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"

	badger "github.com/dgraph-io/badger/v4"
	"github.com/dgraph-io/badger/v4/options"
	ebony "github.com/ebony/ebony/bindings/go"
	bolt "go.etcd.io/bbolt"
)

// 防止编译器把读出来的值判成死代码。
var sink uint64

func observe(b []byte) {
	sink += uint64(len(b))
	if len(b) > 0 {
		sink += uint64(b[0])
	}
}

// ---------------------------------------------------------------- 引擎抽象

type engine struct {
	name string

	open     func(syncWrites bool) error
	close    func() error
	write    func(keys [][]byte, val []byte, batch int) error
	putOne   func(k, v []byte) error
	get      func(k []byte) ([]byte, error)
	multiGet func(keys [][]byte) (int, error)
	scan     func(batch int, copyVals bool) (int, error)
	seek     func(lo []byte, n int, copyVals bool) (int, error)
}

func newEngine(kind, dir string) *engine {
	e := &engine{name: kind}
	switch kind {
	case "ebony", "ebony-vlog":
		var db *ebony.DB
		vlog := kind == "ebony-vlog"
		e.open = func(syncWrites bool) error {
			var err error
			db, err = ebony.Open(dir, ebony.Options{
				SyncWrites:       syncWrites,
				WriteBufferBytes: 64 << 20,
				VlogEnabled:      vlog,
				InlineMaxBytes:   512,
			})
			return err
		}
		e.close = func() error {
			if db == nil {
				return nil
			}
			err := db.Close()
			db = nil
			return err
		}
		e.write = func(keys [][]byte, val []byte, batch int) error {
			ops := make([]ebony.Op, 0, batch)
			for i, k := range keys {
				ops = append(ops, ebony.Op{Key: k, Value: val})
				if len(ops) == batch || i == len(keys)-1 {
					if err := db.WriteBatch(ops); err != nil {
						return err
					}
					ops = ops[:0]
				}
			}
			return nil
		}
		e.putOne = func(k, v []byte) error { return db.Put(k, v) }
		e.get = func(k []byte) ([]byte, error) {
			v, found, err := db.Get(k)
			if err != nil || !found {
				return nil, err
			}
			return v, nil
		}
		e.multiGet = func(keys [][]byte) (int, error) {
			vs, err := db.MultiGet(keys)
			if err != nil {
				return 0, err
			}
			n := 0
			for _, v := range vs {
				if v != nil {
					n++
					observe(v)
				}
			}
			return n, nil
		}
		e.scan = func(batch int, _ bool) (int, error) {
			cur, err := db.NewCursor(nil, nil)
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
		e.seek = func(lo []byte, n int, _ bool) (int, error) {
			cur, err := db.NewCursor(lo, nil)
			if err != nil {
				return 0, err
			}
			defer cur.Close()
			part, err := cur.NextBatch(n)
			if err != nil {
				return 0, err
			}
			for _, kv := range part {
				observe(kv.Value)
			}
			return len(part), nil
		}

	case "bbolt":
		var db *bolt.DB
		bucket := []byte("kv")
		e.open = func(syncWrites bool) error {
			var err error
			db, err = bolt.Open(filepath.Join(dir, "b.db"), 0600, &bolt.Options{
				NoSync:  !syncWrites,
				Timeout: 10 * time.Second,
			})
			if err != nil {
				return err
			}
			return db.Update(func(tx *bolt.Tx) error {
				_, err := tx.CreateBucketIfNotExists(bucket)
				return err
			})
		}
		e.close = func() error {
			if db == nil {
				return nil
			}
			err := db.Close()
			db = nil
			return err
		}
		e.write = func(keys [][]byte, val []byte, batch int) error {
			for i := 0; i < len(keys); i += batch {
				hi := i + batch
				if hi > len(keys) {
					hi = len(keys)
				}
				err := db.Update(func(tx *bolt.Tx) error {
					bk := tx.Bucket(bucket)
					for j := i; j < hi; j++ {
						if err := bk.Put(keys[j], val); err != nil {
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
		e.putOne = func(k, v []byte) error {
			return db.Update(func(tx *bolt.Tx) error { return tx.Bucket(bucket).Put(k, v) })
		}
		// bbolt 的 Get 返回 mmap 上的零拷贝切片，事务结束后即失效；
		// 实际用法必须拷出 tx 才能在事务外使用，这里按实际用法拷贝。
		e.get = func(k []byte) ([]byte, error) {
			var out []byte
			err := db.View(func(tx *bolt.Tx) error {
				if v := tx.Bucket(bucket).Get(k); v != nil {
					out = append([]byte(nil), v...)
				}
				return nil
			})
			if err != nil {
				return nil, err
			}
			return out, nil
		}
		e.multiGet = func(keys [][]byte) (int, error) {
			found := 0
			err := db.View(func(tx *bolt.Tx) error {
				bk := tx.Bucket(bucket)
				for _, k := range keys {
					if v := bk.Get(k); v != nil {
						found++
						cp := append([]byte(nil), v...)
						observe(cp)
					}
				}
				return nil
			})
			return found, err
		}
		e.scan = func(_ int, copyVals bool) (int, error) {
			n := 0
			err := db.View(func(tx *bolt.Tx) error {
				c := tx.Bucket(bucket).Cursor()
				for k, v := c.First(); k != nil; k, v = c.Next() {
					if copyVals {
						// 值要带出事务时必须拷贝，这是 bbolt 的常规用法。
						cp := append([]byte(nil), v...)
						observe(cp)
					} else {
						observe(v)
					}
					n++
				}
				return nil
			})
			return n, err
		}
		e.seek = func(lo []byte, want int, copyVals bool) (int, error) {
			n := 0
			err := db.View(func(tx *bolt.Tx) error {
				c := tx.Bucket(bucket).Cursor()
				for k, v := c.Seek(lo); k != nil && n < want; k, v = c.Next() {
					if copyVals {
						cp := append([]byte(nil), v...)
						observe(cp)
					} else {
						observe(v)
					}
					n++
				}
				return nil
			})
			return n, err
		}

	case "badger":
		var db *badger.DB
		e.open = func(syncWrites bool) error {
			opts := badger.DefaultOptions(dir).
				WithSyncWrites(syncWrites).
				WithValueThreshold(512).         // 对齐 ebony inline_max_bytes=512
				WithMemTableSize(64 << 20).      // 对齐 ebony write_buffer=64MB
				WithValueLogFileSize(512 << 20). // 对齐 ebony vlog_segment=512MB
				WithNumVersionsToKeep(1).
				WithCompression(options.None). // ebony 默认也不压（见报告口径）
				WithDetectConflicts(false).
				WithLogger(nil)
			var err error
			db, err = badger.Open(opts)
			return err
		}
		e.close = func() error {
			if db == nil {
				return nil
			}
			err := db.Close()
			db = nil
			return err
		}
		e.write = func(keys [][]byte, val []byte, batch int) error {
			for i := 0; i < len(keys); i += batch {
				hi := i + batch
				if hi > len(keys) {
					hi = len(keys)
				}
				err := db.Update(func(txn *badger.Txn) error {
					for j := i; j < hi; j++ {
						if err := txn.Set(keys[j], val); err != nil {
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
		e.putOne = func(k, v []byte) error {
			return db.Update(func(txn *badger.Txn) error { return txn.Set(k, v) })
		}
		e.get = func(k []byte) ([]byte, error) {
			var out []byte
			err := db.View(func(txn *badger.Txn) error {
				item, err := txn.Get(k)
				if errors.Is(err, badger.ErrKeyNotFound) {
					return nil
				}
				if err != nil {
					return err
				}
				out, err = item.ValueCopy(nil)
				return err
			})
			return out, err
		}
		e.multiGet = func(keys [][]byte) (int, error) {
			found := 0
			err := db.View(func(txn *badger.Txn) error {
				for _, k := range keys {
					item, err := txn.Get(k)
					if errors.Is(err, badger.ErrKeyNotFound) {
						continue
					}
					if err != nil {
						return err
					}
					v, err := item.ValueCopy(nil)
					if err != nil {
						return err
					}
					found++
					observe(v)
				}
				return nil
			})
			return found, err
		}
		e.scan = func(_ int, _ bool) (int, error) {
			n := 0
			err := db.View(func(txn *badger.Txn) error {
				it := txn.NewIterator(badger.DefaultIteratorOptions)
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
		e.seek = func(lo []byte, want int, _ bool) (int, error) {
			n := 0
			err := db.View(func(txn *badger.Txn) error {
				it := txn.NewIterator(badger.DefaultIteratorOptions)
				defer it.Close()
				for it.Seek(lo); it.Valid() && n < want; it.Next() {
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

	default:
		fmt.Fprintf(os.Stderr, "未知引擎 %q\n", kind)
		os.Exit(2)
	}
	return e
}

// ---------------------------------------------------------------- 测量工具

type sample struct {
	ops int
	d   time.Duration
}

func percentile(sorted []time.Duration, p int) time.Duration {
	if len(sorted) == 0 {
		return 0
	}
	i := len(sorted) * p / 100
	if i >= len(sorted) {
		i = len(sorted) - 1
	}
	return sorted[i]
}

type row struct {
	engine   string
	vsize    int
	workload string
	ops      float64
	opsPerS  float64
	p50      float64
	p99      float64
	diskMB   float64
	rssMB    float64
	cv       float64
}

func median(xs []float64) float64 {
	if len(xs) == 0 {
		return 0
	}
	s := append([]float64(nil), xs...)
	sort.Float64s(s)
	if len(s)%2 == 1 {
		return s[len(s)/2]
	}
	return (s[len(s)/2-1] + s[len(s)/2]) / 2
}

func cv(xs []float64) float64 {
	if len(xs) < 2 {
		return 0
	}
	var sum float64
	for _, x := range xs {
		sum += x
	}
	m := sum / float64(len(xs))
	var v float64
	for _, x := range xs {
		v += (x - m) * (x - m)
	}
	sd := math.Sqrt(v / float64(len(xs)))
	if m == 0 {
		return 0
	}
	return sd / m * 100
}

func dirSize(path string) float64 {
	var total int64
	filepath.Walk(path, func(_ string, info os.FileInfo, err error) error {
		if err == nil && !info.IsDir() {
			total += info.Size()
		}
		return nil
	})
	return float64(total) / (1024 * 1024)
}

func rssMB() float64 {
	b, err := os.ReadFile("/proc/self/status")
	if err != nil {
		return 0
	}
	for _, line := range strings.Split(string(b), "\n") {
		if strings.HasPrefix(line, "VmRSS:") {
			f := strings.Fields(line)
			if len(f) >= 2 {
				var kb float64
				fmt.Sscanf(f[1], "%f", &kb)
				return kb / 1024
			}
		}
	}
	return 0
}

// ---------------------------------------------------------------- 主流程

func main() {
	engineName := flag.String("engine", "ebony", "ebony | ebony-vlog | bbolt | badger")
	dir := flag.String("dir", "", "数据库目录（每次运行前会被清空）")
	n := flag.Int("n", 100000, "键数量")
	vsize := flag.Int("vsize", 100, "value 字节数")
	batch := flag.Int("batch", 256, "批大小（写/批量读）")
	reads := flag.Int("reads", 0, "点查次数（0 = n）")
	syncN := flag.Int("syncn", 1000, "write_sync 的键数（每条一次 fsync）")
	conc := flag.Int("conc", 8, "并发读 goroutine 数")
	mixedSec := flag.Int("mixedsec", 5, "mixed 负载时长（秒）")
	reps := flag.Int("reps", 2, "重复轮数（取中位数，报 CV）")
	seekNexts := flag.Int("seeknexts", 256, "seek 后连续取的键数")
	seekReads := flag.Int("seekreads", 1000, "seek 次数")
	keep := flag.Bool("keep", false, "保留数据库目录（用于检查落盘布局）")
	flag.Parse()

	if *dir == "" {
		fmt.Fprintln(os.Stderr, "-dir 必填")
		os.Exit(2)
	}
	if *reads <= 0 {
		*reads = *n
	}

	keys := make([][]byte, *n)
	for i := range keys {
		keys[i] = []byte(fmt.Sprintf("k%012d", i))
	}
	val := bytes.Repeat([]byte("v"), *vsize)
	missKeys := make([][]byte, *reads)
	for i := range missKeys {
		missKeys[i] = []byte(fmt.Sprintf("missing-%012d", i))
	}

	rng := rand.New(rand.NewSource(42))
	perm := rng.Perm(*n)
	permMiss := rng.Perm(*reads)

	fmt.Printf("# engine=%s vsize=%d n=%d batch=%d reads=%d conc=%d reps=%d mixed=%ds dir=%s\n",
		*engineName, *vsize, *n, *batch, *reads, *conc, *reps, *mixedSec, *dir)
	fmt.Println("# engine\tvsize\tworkload\tops\tops_per_s\tp50_us\tp99_us\tdisk_mb\trss_mb\tcv_pct")

	type agg struct {
		ops, opsPerS, p50, p99 []float64
	}
	results := map[string]*agg{}
	var diskLast float64
	var rssAfterWrite float64

	for rep := 0; rep < *reps; rep++ {
		os.RemoveAll(*dir)
		if err := os.MkdirAll(*dir, 0o755); err != nil {
			panic(err)
		}
		e := newEngine(*engineName, *dir)
		if err := e.open(false); err != nil {
			panic(err)
		}

		rec := func(name string, ops int, d time.Duration, p50, p99 time.Duration) {
			a := results[name]
			if a == nil {
				a = &agg{}
				results[name] = a
			}
			a.ops = append(a.ops, float64(ops))
			a.opsPerS = append(a.opsPerS, float64(ops)/d.Seconds())
			a.p50 = append(a.p50, float64(p50.Microseconds()))
			a.p99 = append(a.p99, float64(p99.Microseconds()))
		}

		// --- 顺序批量写入
		t0 := time.Now()
		if err := e.write(keys, val, *batch); err != nil {
			panic(err)
		}
		rec("write", *n, time.Since(t0), 0, 0)

		// 写入后立刻记 RSS（此时 memtable / cache 都在热态）
		runtime.GC()
		rssAfterWrite = rssMB()

		// --- 命中点查（随机顺序）
		durs := make([]time.Duration, 0, *reads)
		t1 := time.Now()
		for i := 0; i < *reads; i++ {
			op0 := time.Now()
			v, err := e.get(keys[perm[i%*n]])
			if err != nil {
				panic(err)
			}
			if v == nil {
				panic("命中读返回空")
			}
			observe(v)
			durs = append(durs, time.Since(op0))
		}
		hit := time.Since(t1)
		sort.Slice(durs, func(i, j int) bool { return durs[i] < durs[j] })
		rec("get_hit", *reads, hit, percentile(durs, 50), percentile(durs, 99))

		// --- 未命中点查（唯一的不存在键）
		durs = durs[:0]
		t2 := time.Now()
		for i := 0; i < *reads; i++ {
			op0 := time.Now()
			v, err := e.get(missKeys[permMiss[i]])
			if err != nil {
				panic(err)
			}
			if v != nil {
				panic("未命中读返回了值")
			}
			durs = append(durs, time.Since(op0))
		}
		miss := time.Since(t2)
		sort.Slice(durs, func(i, j int) bool { return durs[i] < durs[j] })
		rec("get_miss", *reads, miss, percentile(durs, 50), percentile(durs, 99))

		// --- 批量读（ebony MultiGet；另外两家一个事务里循环 Get）
		t3 := time.Now()
		found := 0
		buf := make([][]byte, 0, *batch)
		for i := 0; i < *reads; i += *batch {
			hi := i + *batch
			if hi > *reads {
				hi = *reads
			}
			buf = buf[:0]
			for j := i; j < hi; j++ {
				buf = append(buf, keys[perm[j%*n]])
			}
			c, err := e.multiGet(buf)
			if err != nil {
				panic(err)
			}
			found += c
		}
		mg := time.Since(t3)
		if found != *reads {
			panic(fmt.Sprintf("批量读少键：%d/%d", found, *reads))
		}
		rec("multiget", *reads, mg, 0, 0)

		// --- 全量顺序扫描（scan：零拷贝消费；scan_copy：值拷出事务）
		t4 := time.Now()
		scanned, err := e.scan(*batch, false)
		if err != nil {
			panic(err)
		}
		scanD := time.Since(t4)
		if scanned != *n {
			panic(fmt.Sprintf("扫描少键：%d/%d", scanned, *n))
		}
		rec("scan", scanned, scanD, 0, 0)

		t4b := time.Now()
		scanned, err = e.scan(*batch, true)
		if err != nil {
			panic(err)
		}
		scanCopyD := time.Since(t4b)
		rec("scan_copy", scanned, scanCopyD, 0, 0)

		// --- 随机 seek + 连续读
		t5 := time.Now()
		total := 0
		for i := 0; i < *seekReads; i++ {
			c, err := e.seek(keys[rng.Intn(*n)], *seekNexts, false)
			if err != nil {
				panic(err)
			}
			total += c
		}
		rec("seek"+fmt.Sprint(*seekNexts), total, time.Since(t5), 0, 0)

		t5b := time.Now()
		total = 0
		for i := 0; i < *seekReads; i++ {
			c, err := e.seek(keys[rng.Intn(*n)], *seekNexts, true)
			if err != nil {
				panic(err)
			}
			total += c
		}
		rec("seek_copy"+fmt.Sprint(*seekNexts), total, time.Since(t5b), 0, 0)

		// --- 混合负载：90% 读 / 10% 更新，固定时长
		deadline := time.Now().Add(time.Duration(*mixedSec) * time.Second)
		mixedOps := 0
		t6 := time.Now()
		for time.Now().Before(deadline) {
			if rng.Intn(10) == 0 {
				if err := e.putOne(keys[rng.Intn(*n)], val); err != nil {
					panic(err)
				}
			} else {
				v, err := e.get(keys[rng.Intn(*n)])
				if err != nil {
					panic(err)
				}
				observe(v)
			}
			mixedOps++
		}
		rec("mixed_90r10w", mixedOps, time.Since(t6), 0, 0)

		// --- 并发读（conc 个 goroutine，总共 reads 次）
		t7 := time.Now()
		ch := make(chan error, *conc)
		per := *reads / *conc
		for g := 0; g < *conc; g++ {
			go func(g int) {
				local := 0
				for i := 0; i < per; i++ {
					v, err := e.get(keys[perm[(g*per+i)%*n]])
					if err != nil {
						ch <- err
						return
					}
					local += len(v)
				}
				sink += uint64(local)
				ch <- nil
			}(g)
		}
		for g := 0; g < *conc; g++ {
			if err := <-ch; err != nil {
				panic(err)
			}
		}
		rec("get_hit_conc"+fmt.Sprint(*conc), per**conc, time.Since(t7), 0, 0)

		if err := e.close(); err != nil {
			panic(err)
		}
		diskLast = dirSize(*dir)
	}

	// --- 持久化写：独立目录、每键一次 fsync
	os.RemoveAll(*dir + "-sync")
	if err := os.MkdirAll(*dir+"-sync", 0o755); err != nil {
		panic(err)
	}
	es := newEngine(*engineName, *dir+"-sync")
	if err := es.open(true); err != nil {
		panic(err)
	}
	t8 := time.Now()
	for i := 0; i < *syncN; i++ {
		if err := es.putOne(keys[i], val); err != nil {
			panic(err)
		}
	}
	syncD := time.Since(t8)
	es.close()

	// 输出：每个 workload 取 reps 的中位数
	order := []string{"write", "write_sync", "get_hit", "get_miss", "multiget", "scan", "scan_copy",
		"seek" + fmt.Sprint(*seekNexts), "seek_copy" + fmt.Sprint(*seekNexts),
		"mixed_90r10w", "get_hit_conc" + fmt.Sprint(*conc)}
	for _, name := range order {
		if name == "write_sync" {
			fmt.Printf("%s\t%d\t%s\t%d\t%.0f\t%.1f\t%.1f\t%.1f\t%.1f\t%.1f\n",
				*engineName, *vsize, "write_sync", *syncN,
				float64(*syncN)/syncD.Seconds(),
				float64(syncD.Microseconds())/float64(*syncN), 0.0,
				dirSize(*dir+"-sync"), rssMB(), 0.0)
			continue
		}
		a := results[name]
		if a == nil {
			continue
		}
		fmt.Printf("%s\t%d\t%s\t%.0f\t%.0f\t%.1f\t%.1f\t%.1f\t%.1f\t%.1f\n",
			*engineName, *vsize, name, median(a.ops), median(a.opsPerS),
			median(a.p50), median(a.p99), diskLast, rssAfterWrite, cv(a.opsPerS))
	}

	if !*keep {
		os.RemoveAll(*dir)
		os.RemoveAll(*dir + "-sync")
	}
}
