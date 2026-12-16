// survey 是 M1~M6 新增能力的性能测量（与 threeway 同机、同口径、同 TSV 字段）。
//
//	engine vsize workload ops ops_per_s p50_us p99_us disk_mb rss_mb cv_pct
//
// 不支持某能力的引擎打 `n/a`（不做模拟，唯一例外是 bbolt 的前缀/区间删除，
// 按"用户逐 key 删除"模拟，报告里标注）。
//
// 校验结果（TTL 是否全部过期、恢复后键数是否一致等）单独打到 stderr/`#` 行，
// 不计入吞吐表。
package main

import (
	"bytes"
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
)

var sink uint64

func observe(b []byte) {
	sink += uint64(len(b))
	if len(b) > 0 {
		sink += uint64(b[0])
	}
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
	if m == 0 {
		return 0
	}
	return math.Sqrt(v/float64(len(xs))) / m * 100
}

func dirSize(path string) float64 {
	var total int64
	filepath.Walk(path, func(_ string, info os.FileInfo, err error) error {
		if err == nil && info != nil && !info.IsDir() {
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

type agg struct {
	ops, opsPerS, p50, p99 []float64
}

type collector struct {
	m map[string]*agg
}

func (c *collector) rec(name string, ops int, d time.Duration, p50, p99 time.Duration) {
	a := c.m[name]
	if a == nil {
		a = &agg{}
		c.m[name] = a
	}
	a.ops = append(a.ops, float64(ops))
	a.opsPerS = append(a.opsPerS, float64(ops)/d.Seconds())
	a.p50 = append(a.p50, float64(p50.Microseconds()))
	a.p99 = append(a.p99, float64(p99.Microseconds()))
}

func main() {
	kind := flag.String("engine", "ebony", "ebony | ebony-vlog | bbolt | badger")
	dir := flag.String("dir", "", "数据库目录（每轮清空）")
	n := flag.Int("n", 100000, "主键数量（新能力 workload 用 n/10）")
	vsize := flag.Int("vsize", 100, "value 字节数")
	batch := flag.Int("batch", 256, "批大小")
	reps := flag.Int("reps", 3, "重复轮数（取中位数）")
	funcMode := flag.Bool("func", false, "只跑功能正确性用例（每条用例用全新目录）")
	flag.Parse()

	if *dir == "" {
		fmt.Fprintln(os.Stderr, "-dir 必填")
		os.Exit(2)
	}

	if *funcMode {
		if fails := runFunctional(*kind, *dir); fails > 0 {
			os.Exit(1)
		}
		return
	}

	keys := make([][]byte, *n)
	for i := range keys {
		keys[i] = []byte(fmt.Sprintf("k%012d", i))
	}
	val := bytes.Repeat([]byte("v"), *vsize)
	m := *n / 10
	if m < 1000 {
		m = 1000
	}
	ttlKeys := make([][]byte, m)
	subKeys := make([][]byte, m)
	nsKeys := make([][]byte, m)
	for i := 0; i < m; i++ {
		ttlKeys[i] = []byte(fmt.Sprintf("t%09d", i))
		subKeys[i] = []byte(fmt.Sprintf("s%09d", i))
		nsKeys[i] = []byte(fmt.Sprintf("n%09d", i))
	}

	fmt.Printf("# survey engine=%s vsize=%d n=%d extra=%d batch=%d reps=%d dir=%s\n",
		*kind, *vsize, *n, m, *batch, *reps, *dir)
	fmt.Println("# engine\tvsize\tworkload\tops\tops_per_s\tp50_us\tp99_us\tdisk_mb\trss_mb\tcv_pct")

	c := &collector{m: map[string]*agg{}}
	unsupported := map[string]bool{}
	var diskLast, rssAfterWrite float64
	backupMBs, restoreMBs := []float64{}, []float64{}
	// 阶段计时：某些引擎的维护类操作（如 badger 的 DropPrefix 重写）会长时间
	// 静默，没有这个戳就分不清"卡住"和"慢"。只走 stderr 的 # 行。
	start := time.Now()
	stage := func(name string) {
		fmt.Fprintf(os.Stderr, "# stage %-18s at=%s\n",
			name, time.Since(start).Round(time.Millisecond))
	}

	for rep := 0; rep < *reps; rep++ {
		os.RemoveAll(*dir)
		os.RemoveAll(*dir + "-mem")
		os.RemoveAll(*dir + "-ro")
		if err := os.MkdirAll(*dir, 0o755); err != nil {
			panic(err)
		}
		d, err := open(*kind, openOpts{dir: *dir, vlog: *kind == "ebony-vlog"})
		if err != nil {
			panic(err)
		}
		skip := func(name string, err error) bool {
			if err == errNoSupport {
				unsupported[name] = true
				return true
			}
			if err != nil {
				panic(fmt.Sprintf("%s: %v", name, err))
			}
			return false
		}

		// --- 基线数据集
		t0 := time.Now()
		if err := d.WriteBatch(keys, val, *batch); err != nil {
			panic(err)
		}
		c.rec("write", *n, time.Since(t0), 0, 0)
		runtime.GC()
		rssAfterWrite = rssMB()
		stage("write")

		// --- 反向全量扫描（M3）
		t := time.Now()
		cnt, err := d.ReverseScan(*batch)
		if !skip("reverse_scan", err) {
			if cnt != *n {
				panic(fmt.Sprintf("反向扫描少键：%d/%d", cnt, *n))
			}
			c.rec("reverse_scan", cnt, time.Since(t), 0, 0)
		}
		stage("reverse_scan")

		// --- TTL 写入 / 命中读 / 过期判定（M1b）
		t = time.Now()
		ok := true
		for _, k := range ttlKeys {
			if err := d.PutTTL(k, val, time.Hour); err != nil {
				ok = false
				skip("ttl_put", err)
				break
			}
		}
		if ok {
			c.rec("ttl_put", m, time.Since(t), 0, 0)
			t = time.Now()
			hit := 0
			for _, k := range ttlKeys {
				if v, found, err := d.Get(k); err != nil || !found {
					panic(fmt.Sprintf("TTL 键读不到：%v found=%v", err, found))
				} else {
					observe(v)
					hit++
				}
			}
			c.rec("ttl_get", hit, time.Since(t), 0, 0)

			t = time.Now()
			for i, k := range ttlKeys {
				if err := d.PutTTL(k, val, 50*time.Millisecond); err != nil {
					panic(err)
				}
				if i%1000 == 0 {
					time.Sleep(10 * time.Millisecond) // 别让"写入耗时"自己把前面的键过期掉
				}
			}
			if err := d.Put([]byte("ttl-anchor"), val); err != nil {
				panic(err)
			}
			time.Sleep(300 * time.Millisecond)
			alive := 0
			for _, k := range ttlKeys {
				if _, found, err := d.Get(k); err != nil {
					panic(err)
				} else if found {
					alive++
				}
			}
			c.rec("ttl_expire_check", m, time.Since(t), 0, 0)
			fmt.Fprintf(os.Stderr, "# check engine=%s workload=ttl_expire alive=%d/%d (want 0)\n",
				*kind, alive, m)
		}
		stage("ttl")

		// --- 自增序列（M4）
		t = time.Now()
		var last uint64
		seqOK := true
		first := true
		for i := 0; i < m; i++ {
			v, err := d.NextSeq("bench", 1)
			if err != nil {
				seqOK = false
				skip("seq_next", err)
				break
			}
			// 首值不比对：badger 从 0 起、ebony/bbolt 从 1 起，这是约定差异
			// （在功能用例 seq_persist 里显式记录），这里只校验后续逐步 +1。
			if !first && v != last+1 {
				fmt.Fprintf(os.Stderr, "# check engine=%s workload=seq_next nonunit_step_at=%d prev=%d now=%d\n",
					*kind, i, last, v)
			}
			first = false
			last = v
		}
		if seqOK {
			c.rec("seq_next", m, time.Since(t), 0, 0)
		}
		stage("seq_next")

		// --- 命名空间（M4）
		t = time.Now()
		nsOK := true
		for _, k := range nsKeys {
			if err := d.NsPut("bench", k, val); err != nil {
				nsOK = false
				skip("ns_put", err)
				break
			}
		}
		if nsOK {
			c.rec("ns_put", m, time.Since(t), 0, 0)
			t = time.Now()
			cnt, err = d.NsScan("bench", *batch)
			if !skip("ns_scan", err) {
				if cnt != m {
					panic(fmt.Sprintf("命名空间扫描少键：%d/%d", cnt, m))
				}
				c.rec("ns_scan", cnt, time.Since(t), 0, 0)
			}
		}
		stage("ns")

		// --- 订阅开销（M5）：挂一个订阅者再写一遍
		t = time.Now()
		sub, err := d.Subscribe(4096)
		if !skip("subscribe_write", err) {
			if err := d.WriteBatch(subKeys, val, *batch); err != nil {
				panic(err)
			}
			wd := time.Since(t)
			delivered, dropped := sub.stop()
			c.rec("subscribe_write", m, wd, 0, 0)
			fmt.Fprintf(os.Stderr, "# check engine=%s workload=subscribe_write delivered=%d dropped=%d\n",
				*kind, delivered, dropped)
		}
		stage("subscribe")

		// --- 在线备份（M2）：备份前先数一遍键数，恢复后必须一致
		live, err := d.Scan(*batch)
		if err != nil {
			panic(err)
		}
		bkDir := *dir + "-bk"
		os.RemoveAll(bkDir)
		if err := os.MkdirAll(bkDir, 0o755); err != nil {
			panic(err)
		}
		bkFile := filepath.Join(bkDir, "bk.bin")
		t = time.Now()
		size, err := d.BackupToFile(bkFile)
		if err != nil {
			panic(err)
		}
		bd := time.Since(t)
		c.rec("backup", int(size), bd, 0, 0)
		backupMBs = append(backupMBs, float64(size)/(1024*1024)/bd.Seconds())

		restDir := *dir + "-restore"
		os.RemoveAll(restDir)
		t = time.Now()
		if err := restoreFrom(*kind, bkFile, restDir); err != nil {
			panic(err)
		}
		rd := time.Since(t)
		c.rec("restore", int(size), rd, 0, 0)
		restoreMBs = append(restoreMBs, float64(size)/(1024*1024)/rd.Seconds())

		ro, err := open(*kind, openOpts{dir: restDir, readOnly: true})
		if err != nil {
			panic(err)
		}
		restored, err := ro.Scan(*batch)
		if err != nil {
			panic(err)
		}
		ro.Close()
		fmt.Fprintf(os.Stderr, "# check engine=%s workload=restore live=%d restored=%d\n",
			*kind, live, restored)
		if restored != live {
			panic(fmt.Sprintf("恢复后键数不一致：live=%d restored=%d", live, restored))
		}
		stage("backup+restore")

		if err := d.Close(); err != nil {
			panic(err)
		}
		diskLast = dirSize(*dir)
		stage("close")

		// --- 只读打开（M0）：只能读，写必须被拒
		ro, err = open(*kind, openOpts{dir: *dir, readOnly: true})
		if err != nil {
			panic(err)
		}
		reads := m * 10
		rng := rand.New(rand.NewSource(7))
		perm := rng.Perm(*n / 2)
		durs := make([]time.Duration, 0, reads)
		t = time.Now()
		for i := 0; i < reads; i++ {
			op0 := time.Now()
			v, found, err := ro.Get(keys[perm[i%len(perm)]])
			if err != nil || !found {
				panic(fmt.Sprintf("只读库读不到：%v found=%v", err, found))
			}
			observe(v)
			durs = append(durs, time.Since(op0))
		}
		hit := time.Since(t)
		sort.Slice(durs, func(i, j int) bool { return durs[i] < durs[j] })
		c.rec("readonly_get", reads, hit, pct(durs, 50), pct(durs, 99))
		werr := ro.Put([]byte("readonly-probe"), val)
		fmt.Fprintf(os.Stderr, "# check engine=%s workload=readonly_write err=%v\n", *kind, werr)
		if werr == nil {
			panic("只读库接受了写入")
		}
		ro.Close()
		stage("readonly")

		// --- 内存模式（M6）：不落盘、不建目录
		memDir := *dir + "-mem"
		md, err := open(*kind, openOpts{dir: memDir, inMemory: true})
		if err != nil {
			for _, name := range []string{"mem_write", "mem_get", "mem_scan"} {
				skip(name, err)
			}
		} else {
			t = time.Now()
			if err := md.WriteBatch(keys, val, *batch); err != nil {
				panic(err)
			}
			c.rec("mem_write", *n, time.Since(t), 0, 0)
			t = time.Now()
			nfound := 0
			for i := 0; i < m*10; i++ {
				if v, found, err := md.Get(keys[perm[i%len(perm)]]); err == nil && found {
					observe(v)
					nfound++
				}
			}
			c.rec("mem_get", nfound, time.Since(t), 0, 0)
			t = time.Now()
			cnt, err := md.Scan(*batch)
			if err != nil {
				panic(err)
			}
			c.rec("mem_scan", cnt, time.Since(t), 0, 0)
			md.Close()
			if _, err := os.Stat(memDir); err == nil {
				fmt.Fprintf(os.Stderr, "# check engine=%s workload=mem_mode dir_created=yes\n", *kind)
			} else {
				fmt.Fprintf(os.Stderr, "# check engine=%s workload=mem_mode dir_created=no\n", *kind)
			}
		}
		stage("mem")

		// --- 前缀删除 / 区间删除（M1a）：放最后，会真删数据
		//
		// 目标按 n 推导（要求 n 是 10000 的倍数且 n ≥ 20000）：
		//   * 前缀取最后一个完整的万位块 `k<block:08d>`（n=100000 时即 "k00000009"）；
		//   * 区间取 [40%, 50%)，左闭右开。
		// 两者在数据空间上不重叠，删除量可精确断言，避免"什么都没删到也算通过"。
		if *n%10000 != 0 || *n < 20000 {
			panic(fmt.Sprintf("survey 要求 -n 为 ≥20000 的 10000 倍数，当前 %d", *n))
		}
		d, err = open(*kind, openOpts{dir: *dir, vlog: *kind == "ebony-vlog"})
		if err != nil {
			panic(err)
		}
		before, err := d.Scan(*batch)
		if err != nil {
			panic(err)
		}
		pfx := fmt.Sprintf("k%08d", *n/10000-1)
		lo, hi := keys[*n*4/10], keys[*n*5/10]
		wantPfx, wantRange := int64(10000), int64(*n/10)
		wantDeleted := int64(0)
		t = time.Now()
		if err := d.DropPrefix([]byte(pfx)); err != nil {
			skip("drop_prefix", err)
		} else {
			c.rec("drop_prefix", 10000, time.Since(t), 0, 0)
			wantDeleted += wantPfx
		}
		t = time.Now()
		if err := d.DropRange(lo, hi); err != nil {
			skip("drop_range", err)
		} else {
			c.rec("drop_range", *n/10, time.Since(t), 0, 0)
			wantDeleted += wantRange
		}
		after, err := d.Scan(*batch)
		if err != nil {
			panic(err)
		}
		deleted := int64(before) - int64(after)
		fmt.Fprintf(os.Stderr,
			"# check engine=%s workload=drop before=%d deleted=%d want=%d after=%d pfx=%s range=[%s,%s)\n",
			*kind, before, deleted, wantDeleted, after, pfx, lo, hi)
		if deleted != wantDeleted {
			panic(fmt.Sprintf("删除量不符：deleted=%d want=%d", deleted, wantDeleted))
		}
		if err := d.Close(); err != nil {
			panic(err)
		}
		stage("drop")
		os.RemoveAll(*dir + "-bk")
		os.RemoveAll(*dir + "-restore")
		os.RemoveAll(*dir + "-mem")
	}

	order := []string{"write", "reverse_scan", "ttl_put", "ttl_get", "ttl_expire_check",
		"seq_next", "ns_put", "ns_scan", "subscribe_write", "backup", "restore",
		"readonly_get", "mem_write", "mem_get", "mem_scan", "drop_prefix", "drop_range"}
	for _, name := range order {
		a := c.m[name]
		if a == nil {
			if unsupported[name] {
				fmt.Printf("%s\t%d\t%s\tn/a\tn/a\tn/a\tn/a\t%.1f\t%.1f\tn/a\n",
					*kind, *vsize, name, diskLast, rssAfterWrite)
			}
			continue
		}
		fmt.Printf("%s\t%d\t%s\t%.0f\t%.0f\t%.1f\t%.1f\t%.1f\t%.1f\t%.1f\n",
			*kind, *vsize, name, median(a.ops), median(a.opsPerS),
			median(a.p50), median(a.p99), diskLast, rssAfterWrite, cv(a.opsPerS))
	}
	fmt.Fprintf(os.Stderr, "# summary engine=%s backup_MBps=%.0f restore_MBps=%.0f\n",
		*kind, median(backupMBs), median(restoreMBs))
}

func pct(sorted []time.Duration, p int) time.Duration {
	if len(sorted) == 0 {
		return 0
	}
	i := len(sorted) * p / 100
	if i >= len(sorted) {
		i = len(sorted) - 1
	}
	return sorted[i]
}