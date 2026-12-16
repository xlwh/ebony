// 功能正确性对照：同一套断言在三家**都支持**的能力上跑，逐条打印 PASS / FAIL / n/a。
//
// 约定：
//   - 只对照三家都能表达的能力；ebony 独有的命名空间、C ABI 不走这张表；
//   - bbolt 的前缀/区间删除是"用户逐 key 删除"的模拟实现，表里仍参与对照，
//     因为这正是它唯一可用的做法；
//   - 每条用例用全新目录，失败不污染下一条。
package main

import (
	"bytes"
	"crypto/sha256"
	"fmt"
	"os"
	"sync"
	"time"
)

type scenario struct {
	name string
	run  func(kind, dir string) (detail string, err error)
}

func fresh(kind, dir string) (db, error) {
	os.RemoveAll(dir)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return nil, err
	}
	return open(kind, openOpts{dir: dir, vlog: kind == "ebony-vlog"})
}

func scenarios() []scenario {
	return []scenario{
		{"ordered_iter", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			keys := []string{"b", "a", "c", "a\x00", "aa", "0z", "\xffz"}
			for i := len(keys) - 1; i >= 0; i-- {
				if err := d.Put([]byte(keys[i]), []byte("v")); err != nil {
					return "", err
				}
			}
			n, err := d.Scan(3)
			if err != nil {
				return "", err
			}
			if n != len(keys) {
				return "", fmt.Errorf("正序扫描 %d/%d", n, len(keys))
			}
			m, err := d.ReverseScan(3)
			if err != nil {
				return "", err
			}
			if m != len(keys) {
				return "", fmt.Errorf("反向扫描 %d/%d", m, len(keys))
			}
			// 字节序定位：0z < a < a\x00 < aa < b < c < \xffz
			for _, tc := range []struct{ seek, want string }{
				{"0z", "0z"}, {"a", "a"}, {"a\x00", "a\x00"}, {"ab", "b"}, {"b\x00", "c"}, {"\xff", "\xffz"},
			} {
				got, found, err := d.Seek([]byte(tc.seek))
				if err != nil || !found || string(got) != tc.want {
					return "", fmt.Errorf("seek(%q)=%q found=%v err=%v，期望 %q", tc.seek, got, found, err, tc.want)
				}
			}
			if _, found, _ := d.Seek([]byte("\xff\xff")); found {
				return "", fmt.Errorf("seek 越过最大值仍返回键")
			}
			return "7 键乱序写入后正/反向扫描与 6 个 seek 边界一致", nil
		}},

		{"overwrite_delete", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			if err := d.Put([]byte("a"), []byte("1")); err != nil {
				return "", err
			}
			if err := d.Put([]byte("a"), []byte("2")); err != nil {
				return "", err
			}
			v, found, err := d.Get([]byte("a"))
			if err != nil || !found || string(v) != "2" {
				return "", fmt.Errorf("覆盖写后读到 %q found=%v err=%v", v, found, err)
			}
			if err := d.Delete([]byte("a")); err != nil {
				return "", err
			}
			if _, found, _ := d.Get([]byte("a")); found {
				return "", fmt.Errorf("删除后仍能读到")
			}
			if err := d.Delete([]byte("a")); err != nil {
				return "", fmt.Errorf("删除不存在的键报错：%v", err)
			}
			return "覆盖写取最新值、删除后不可见、重复删除不报错", nil
		}},

		{"empty_value", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			if err := d.Put([]byte("e"), nil); err != nil {
				return "", err
			}
			v, found, err := d.Get([]byte("e"))
			if err != nil || !found || len(v) != 0 {
				return "", fmt.Errorf("空 value 读到 len=%d found=%v err=%v", len(v), found, err)
			}
			if _, found, _ := d.Get([]byte("none")); found {
				return "", fmt.Errorf("不存在的键被当成命中")
			}
			return "空 value 与键不存在可区分", nil
		}},

		{"reserved_prefix_keys", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			err = d.Put([]byte{0x00, 'm'}, []byte("v"))
			if kind == "ebony" || kind == "ebony-vlog" {
				if err == nil {
					return "", fmt.Errorf("0x00 前缀 key 被接受（引擎约定应拒绝）")
				}
				if err := d.Put([]byte{0x01, 'm'}, []byte("v")); err == nil {
					return "", fmt.Errorf("0x01 前缀 key 被接受（引擎约定应拒绝）")
				}
				return "0x00/0x01 前缀被拒（引擎保留前缀，与 bbolt/badger **不兼容**）", nil
			}
			if err != nil {
				return "", fmt.Errorf("0x00 前缀 key 被拒：%v", err)
			}
			if _, found, _ := d.Get([]byte{0x00, 'm'}); !found {
				return "", fmt.Errorf("0x00 前缀 key 写入后读不到")
			}
			return "0x00/0x01 前缀可用（ebony 会拒绝这类 key）", nil
		}},

		{"prefix_boundary", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			for _, k := range []string{"p", "p\x00", "p1", "q"} {
				if err := d.Put([]byte(k), []byte("v")); err != nil {
					return "", err
				}
			}
			n, err := d.ScanRange([]byte("p"), []byte("q"), 8)
			if err != nil {
				return "", err
			}
			if n != 3 {
				return "", fmt.Errorf("[p,q) 扫到 %d，期望 3", n)
			}
			n, err = d.ScanRange([]byte("p\x00"), []byte("q"), 8)
			if err != nil {
				return "", err
			}
			if n != 2 {
				return "", fmt.Errorf("[p\\x00,q) 扫到 %d，期望 2", n)
			}
			return "前缀边界：p / p\\x00 / p1 均入区间，q 不入", nil
		}},

		{"drop_prefix_isolated", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			for _, k := range []string{"p/a", "p/b", "q/c", "r"} {
				if err := d.Put([]byte(k), []byte("v")); err != nil {
					return "", err
				}
			}
			if err := d.DropPrefix([]byte("p/")); err != nil {
				return "", err
			}
			for _, k := range []string{"p/a", "p/b"} {
				if _, found, _ := d.Get([]byte(k)); found {
					return "", fmt.Errorf("前缀删除后 %q 仍可见", k)
				}
			}
			for _, k := range []string{"q/c", "r"} {
				if _, found, _ := d.Get([]byte(k)); !found {
					return "", fmt.Errorf("前缀删除误删 %q", k)
				}
			}
			return "前缀 p/ 下 2 键不可见，q/c 与 r 完好", nil
		}},

		{"drop_range_boundary", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			for _, k := range []string{"a", "b", "c", "d"} {
				if err := d.Put([]byte(k), []byte("v")); err != nil {
					return "", err
				}
			}
			if err := d.DropRange([]byte("b"), []byte("d")); err != nil {
				return "", err
			}
			if _, f, _ := d.Get([]byte("a")); !f {
				return "", fmt.Errorf("区间外 a 被删")
			}
			for _, k := range []string{"b", "c"} {
				if _, f, _ := d.Get([]byte(k)); f {
					return "", fmt.Errorf("区间内 %q 未删", k)
				}
			}
			if _, f, _ := d.Get([]byte("d")); !f {
				return "", fmt.Errorf("上界 d 被删（区间应为左闭右开）")
			}
			return "[b,d) 内 2 键删除，a 与 d 保留", nil
		}},

		{"ttl_expire_restart", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			// badger 的 TTL 精度是**秒**（ExpiresAt 存 unix 秒），给 120ms 会被
			// 截断成"本秒末"，因此这里用 2s，留足余量。
			if err := d.PutTTL([]byte("t"), []byte("v"), 2*time.Second); err != nil {
				if err == errNoSupport {
					d.Close()
					return "", errNoSupport
				}
				d.Close()
				return "", err
			}
			if _, found, _ := d.Get([]byte("t")); !found {
				d.Close()
				return "", fmt.Errorf("TTL 键立即读不到")
			}
			time.Sleep(2500 * time.Millisecond)
			if _, found, _ := d.Get([]byte("t")); found {
				d.Close()
				return "", fmt.Errorf("过期后仍可见")
			}
			if err := d.Close(); err != nil {
				return "", err
			}
			d, err = open(kind, openOpts{dir: dir})
			if err != nil {
				return "", err
			}
			defer d.Close()
			if _, found, _ := d.Get([]byte("t")); found {
				return "", fmt.Errorf("重启后过期键复活")
			}
			return "TTL 2s：立即可见、过期不可见、重启后不复活（badger 精度为秒）", nil
		}},

		{"seq_persist", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			var got []uint64
			for i := 0; i < 3; i++ {
				v, err := d.NextSeq("s", 1)
				if err != nil {
					d.Close()
					if err == errNoSupport {
						return "", errNoSupport
					}
					return "", err
				}
				got = append(got, v)
			}
			if err := d.Close(); err != nil {
				return "", err
			}
			d, err = open(kind, openOpts{dir: dir})
			if err != nil {
				return "", err
			}
			defer d.Close()
			after, err := d.NextSeq("s", 1)
			if err != nil {
				return "", err
			}
			if !(after > got[len(got)-1]) {
				return "", fmt.Errorf("重启前 %v，重启后 %d（必须严格递增）", got, after)
			}
			mono := got[0] < got[1] && got[1] < got[2]
			return fmt.Sprintf("前三次 %v（严格递增=%v），重启后 %d", got, mono, after), nil
		}},

		{"backup_restore_equal", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			big := bytes.Repeat([]byte("x"), 1<<20)
			var want [][32]byte
			for i := 0; i < 200; i++ {
				val := []byte(fmt.Sprintf("v-%03d", i))
				if i == 7 {
					val = big
				}
				k := []byte(fmt.Sprintf("bk%03d\x00", i))
				if err := d.Put(k, val); err != nil {
					d.Close()
					return "", err
				}
				want = append(want, sha256.Sum256(val))
			}
			bkDir := dir + "-bk"
			os.RemoveAll(bkDir)
			if err := os.MkdirAll(bkDir, 0o755); err != nil {
				d.Close()
				return "", err
			}
			bkFile := bkDir + "/bk.bin"
			if _, err := d.BackupToFile(bkFile); err != nil {
				d.Close()
				return "", err
			}
			d.Close()
			rest := dir + "-restore"
			os.RemoveAll(rest)
			if err := restoreFrom(kind, bkFile, rest); err != nil {
				return "", err
			}
			rd, err := open(kind, openOpts{dir: rest, readOnly: true})
			if err != nil {
				return "", err
			}
			defer rd.Close()
			for i := 0; i < 200; i++ {
				v, found, err := rd.Get([]byte(fmt.Sprintf("bk%03d\x00", i)))
				if err != nil || !found {
					return "", fmt.Errorf("恢复后键 %d 丢失（err=%v）", i, err)
				}
				if sha256.Sum256(v) != want[i] {
					return "", fmt.Errorf("恢复后键 %d 值不一致（1MB 大值也参与校验）", i)
				}
			}
			os.RemoveAll(bkDir)
			os.RemoveAll(rest)
			return "200 键（含 1MB value 与二进制 key）备份→恢复后逐键 sha256 一致", nil
		}},

		{"readonly_rejects_write", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			if err := d.Put([]byte("a"), []byte("v")); err != nil {
				d.Close()
				return "", err
			}
			d.Close()
			ro, err := open(kind, openOpts{dir: dir, readOnly: true})
			if err != nil {
				return "", err
			}
			defer ro.Close()
			if _, found, _ := ro.Get([]byte("a")); !found {
				return "", fmt.Errorf("只读库读不到已存在键")
			}
			if err := ro.Put([]byte("b"), []byte("v")); err == nil {
				return "", fmt.Errorf("只读库接受了写入")
			}
			if _, found, _ := ro.Get([]byte("b")); found {
				return "", fmt.Errorf("只读库写入失败但键可见")
			}
			return "只读打开可读、写入被拒且未生效", nil
		}},

		{"concurrent_read_consistency", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			const nkeys = 64
			for i := 0; i < nkeys; i++ {
				v := bytes.Repeat([]byte{byte('A' + i%26)}, 1024)
				if err := d.Put([]byte(fmt.Sprintf("c%03d", i)), v); err != nil {
					return "", err
				}
			}
			var wg sync.WaitGroup
			errs := make(chan error, 8)
			for g := 0; g < 8; g++ {
				wg.Add(1)
				go func() {
					defer wg.Done()
					for i := 0; i < 500; i++ {
						k := fmt.Sprintf("c%03d", (g*37+i)%nkeys)
						v, found, err := d.Get([]byte(k))
						if err != nil || !found {
							errs <- fmt.Errorf("读 %s 失败：%v found=%v", k, err, found)
							return
						}
						if len(v) != 1024 {
							errs <- fmt.Errorf("读 %s 长度 %d（撕裂）", k, len(v))
							return
						}
						for _, c := range v {
							if c != v[0] {
								errs <- fmt.Errorf("读 %s 出现撕裂值", k)
								return
							}
						}
					}
				}()
			}
			wg.Wait()
			close(errs)
			for err := range errs {
				return "", err
			}
			return "8 goroutine × 500 次读，值长度与内容自校验无撕裂", nil
		}},

		{"batch_last_wins", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			keys := [][]byte{[]byte("x"), []byte("y"), []byte("x")}
			if err := d.WriteBatch(keys, []byte("last"), 8); err != nil {
				return "", err
			}
			v, found, err := d.Get([]byte("x"))
			if err != nil || !found || string(v) != "last" {
				return "", fmt.Errorf("同批重复键读到 %q found=%v err=%v", v, found, err)
			}
			return "同一批内重复键以最后一条为准", nil
		}},

		{"large_value_roundtrip", func(kind, dir string) (string, error) {
			d, err := fresh(kind, dir)
			if err != nil {
				return "", err
			}
			defer d.Close()
			big := make([]byte, 4<<20)
			for i := range big {
				big[i] = byte(i * 31)
			}
			if err := d.Put([]byte("big"), big); err != nil {
				return "", err
			}
			v, found, err := d.Get([]byte("big"))
			if err != nil || !found {
				return "", fmt.Errorf("4MB 值读不到：%v", err)
			}
			if sha256.Sum256(v) != sha256.Sum256(big) {
				return "", fmt.Errorf("4MB 值内容不一致")
			}
			return "4MB value 写入后 sha256 一致", nil
		}},
	}
}

func runFunctional(kind, dir string) int {
	fmt.Printf("# functional engine=%s\n", kind)
	fmt.Println("# engine\tscenario\tstatus\tdetail")
	fails := 0
	for _, sc := range scenarios() {
		detail, err := sc.run(kind, dir)
		switch {
		case err == errNoSupport:
			fmt.Printf("%s\t%s\tn/a\t-\n", kind, sc.name)
		case err != nil:
			fails++
			fmt.Printf("%s\t%s\tFAIL\t%s\n", kind, sc.name, oneLine(err.Error()))
		default:
			fmt.Printf("%s\t%s\tPASS\t%s\n", kind, sc.name, oneLine(detail))
		}
		os.RemoveAll(dir + "-bk")
		os.RemoveAll(dir + "-restore")
	}
	fmt.Fprintf(os.Stderr, "# functional engine=%s failures=%d\n", kind, fails)
	return fails
}

func oneLine(s string) string {
	out := make([]rune, 0, len(s))
	for _, r := range s {
		if r == '\n' || r == '\t' {
			out = append(out, ' ')
			continue
		}
		out = append(out, r)
	}
	return string(out)
}