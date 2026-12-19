package ebony

// 跨语言一致性测试（Go 侧执行器）。
//
// 唯一事实源是 capi/conformance/scenarios.json —— 与 Rust 侧
// ebony/tests/capi_conformance.rs **跑同一份文件、同一组断言**。
// 任何一边行为漂移都会立刻失败，这是绑定不滞后的保证。

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

type suite struct {
	Version   int        `json:"version"`
	Scenarios []scenario `json:"scenarios"`
}

type scenario struct {
	Name  string `json:"name"`
	Steps []step `json:"steps"`
}

type step struct {
	Op          string    `json:"op"`
	Key         string    `json:"key"`
	Value       *string   `json:"value"`
	ValueLen    *int      `json:"value_len"`
	ExpectFound *bool     `json:"expect_found"`
	Found       []bool    `json:"found"`
	Ops         []batchOp `json:"ops"`
	Keys        []string  `json:"keys"`
	Values      []string  `json:"values"`
	ValueLens   []int     `json:"value_lens"`
	Lo          string    `json:"lo"`
	Hi          string    `json:"hi"`
	Batch       int       `json:"batch"`
	ExpectKeys  []string  `json:"expect_keys"`
}

type batchOp struct {
	Key      string  `json:"key"`
	Value    *string `json:"value"`
	ValueLen *int    `json:"value_len"`
	Delete   bool    `json:"delete"`
}

// genValue 复现场景文件的取值约定：value 是字面串；value_len = N 表示 N 个 'v'。
func genValue(lit *string, n *int) []byte {
	if lit != nil {
		return []byte(*lit)
	}
	if n != nil {
		return repeatByte('v', *n)
	}
	return []byte{}
}

func repeatByte(b byte, n int) []byte {
	if n <= 0 {
		return []byte{}
	}
	out := make([]byte, n)
	for i := range out {
		out[i] = b
	}
	return out
}

// equalStrings 把 nil 与空切片视为相等（扫描结果为空时两者语义相同）。
func equalStrings(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func loadSuite(t *testing.T) suite {
	t.Helper()
	p := filepath.Join("..", "..", "capi", "conformance", "scenarios.json")
	raw, err := os.ReadFile(p)
	if err != nil {
		t.Fatalf("读不到 %s: %v", p, err)
	}
	var s suite
	if err := json.Unmarshal(raw, &s); err != nil {
		t.Fatalf("%s 解析失败: %v", p, err)
	}
	if s.Version != 1 {
		t.Fatalf("场景文件版本不认识: %d", s.Version)
	}
	if len(s.Scenarios) == 0 {
		t.Fatal("场景不能为空")
	}
	return s
}

func TestConformanceScenarios(t *testing.T) {
	if err := CheckABI(); err != nil {
		t.Fatal(err)
	}
	s := loadSuite(t)
	for _, sc := range s.Scenarios {
		sc := sc
		t.Run(sc.Name, func(t *testing.T) {
			runScenario(t, sc)
		})
	}
}

func runScenario(t *testing.T, sc scenario) {
	t.Helper()
	dir := t.TempDir()

	db, err := Open(dir, Options{})
	if err != nil {
		t.Fatalf("打开失败: %v", err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Fatalf("关闭失败: %v", err)
		}
	}()

	for i, st := range sc.Steps {
		ctx := fmt.Sprintf("第 %d 步 %q", i, st.Op)
		switch st.Op {
		case "put":
			want := genValue(st.Value, st.ValueLen)
			if err := db.Put([]byte(st.Key), want); err != nil {
				t.Fatalf("%s: put 失败: %v", ctx, err)
			}

		case "delete":
			if err := db.Delete([]byte(st.Key)); err != nil {
				t.Fatalf("%s: delete 失败: %v", ctx, err)
			}

		case "get":
			if st.ExpectFound == nil {
				t.Fatalf("%s: get 需要 expect_found", ctx)
			}
			got, found, err := db.Get([]byte(st.Key))
			if err != nil {
				t.Fatalf("%s: get 失败: %v", ctx, err)
			}
			if found != *st.ExpectFound {
				t.Fatalf("%s: found=%v 期望 %v", ctx, found, *st.ExpectFound)
			}
			if *st.ExpectFound {
				want := genValue(st.Value, st.ValueLen)
				if !reflect.DeepEqual(got, want) {
					t.Fatalf("%s: 值不符（got %d 字节, want %d 字节）", ctx, len(got), len(want))
				}
			} else if got != nil {
				t.Fatalf("%s: 未找到时值必须是 nil", ctx)
			}

		case "batch":
			ops := make([]Op, len(st.Ops))
			for j, o := range st.Ops {
				ops[j] = Op{
					Key:    []byte(o.Key),
					Value:  genValue(o.Value, o.ValueLen),
					Delete: o.Delete,
				}
			}
			if err := db.WriteBatch(ops); err != nil {
				t.Fatalf("%s: write_batch 失败: %v", ctx, err)
			}

		case "multiget":
			keys := make([][]byte, len(st.Keys))
			for j, k := range st.Keys {
				keys[j] = []byte(k)
			}
			got, err := db.MultiGet(keys)
			if err != nil {
				t.Fatalf("%s: multi_get 失败: %v", ctx, err)
			}
			if len(st.Found) != len(keys) {
				t.Fatalf("%s: found 长度 %d 与 keys 长度 %d 不符", ctx, len(st.Found), len(keys))
			}
			for j := range keys {
				if st.Found[j] {
					if got[j] == nil {
						t.Fatalf("%s: 第 %d 项应命中", ctx, j)
					}
					var want []byte
					if len(st.Values) > 0 {
						want = []byte(st.Values[j])
					} else if len(st.ValueLens) > 0 {
						want = repeatByte('v', st.ValueLens[j])
					} else {
						want = []byte{}
					}
					if !reflect.DeepEqual(got[j], want) {
						t.Fatalf("%s: 第 %d 项值不符（got %d 字节, want %d 字节）", ctx, j, len(got[j]), len(want))
					}
				} else if got[j] != nil {
					t.Fatalf("%s: 第 %d 项应未命中", ctx, j)
				}
			}

		case "scan":
			cur, err := db.NewCursor([]byte(st.Lo), []byte(st.Hi))
			if err != nil {
				t.Fatalf("%s: 创建游标失败: %v", ctx, err)
			}
			batch := st.Batch
			if batch < 1 {
				batch = 100
			}
			var gotKeys []string
			for {
				kvs, err := cur.NextBatch(batch)
				if err != nil {
					cur.Close()
					t.Fatalf("%s: next_batch 失败: %v", ctx, err)
				}
				if len(kvs) == 0 {
					break
				}
				if len(kvs) > batch {
					cur.Close()
					t.Fatalf("%s: 返回 %d 条，超过批大小 %d", ctx, len(kvs), batch)
				}
				for _, kv := range kvs {
					gotKeys = append(gotKeys, string(kv.Key))
				}
			}
			cur.Close()
			// 注意：不能用 reflect.DeepEqual 直接比 —— 空结果时 gotKeys 是 nil，
			// 而 JSON 里的 [] 解出来是空切片，DeepEqual(nil, []) 为 false。
			if !equalStrings(gotKeys, st.ExpectKeys) {
				t.Fatalf("%s: 扫描结果不符\ngot  = %v\nwant = %v", ctx, gotKeys, st.ExpectKeys)
			}

		case "flush":
			if err := db.Flush(); err != nil {
				t.Fatalf("%s: flush 失败: %v", ctx, err)
			}

		default:
			t.Fatalf("未知 op: %q", st.Op)
		}
	}
}

// 错误码契约：不可写路径必须归类为 CodeIO，而不是兜底的 CodeInternalPanic。
//
// 这条用例是补上的 —— 之前 Go 侧没有坏路径用例，所以"用自造常量当错误码"
// 的缺陷（DD-084）在 Go 里一直没暴露。现在四个语言绑定都钉同一条契约。
func TestBadPathReportsRealErrorCode(t *testing.T) {
	_, err := Open("/proc/definitely/not/writable/ebony", Options{})
	if err == nil {
		t.Fatal("不可写路径必须打开失败")
	}
	var ee *Error
	if !errors.As(err, &ee) {
		t.Fatalf("错误类型不符: %T", err)
	}
	if ee.Code == CodeInternalPanic {
		t.Fatalf("错误码是兜底 panic 码 %d，说明 C 侧错误码被吞掉了（DD-084）", ee.Code)
	}
	if ee.Code != CodeIO {
		t.Fatalf("不可写路径应归类为 CodeIO(%d)，实得 %d：%s", CodeIO, ee.Code, ee.Message)
	}
	if ee.Message == "" {
		t.Fatal("应有错误消息")
	}
}

// 关闭后调用必须报错（而不是静默成功或崩溃）。
func TestClosedDBReportsError(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatal(err)
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	if err := db.Close(); err != nil {
		t.Fatalf("重复关闭应当幂等，实得 %v", err)
	}
	if err := db.Put([]byte("k"), []byte("v")); err == nil {
		t.Fatal("关闭后 put 应当报错")
	}
}

// TTL 与范围删除（M1a/M1b）：绑定层的语义必须与引擎一致，而不是"调通就行"。
func TestTTLAndRangeDelete(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	// ttl=0 表示立刻过期，不是永不过期。
	if err := db.PutTTL([]byte("gone"), []byte("v"), 0); err != nil {
		t.Fatalf("PutTTL(0): %v", err)
	}
	if v, found, err := db.Get([]byte("gone")); err != nil || found || v != nil {
		t.Fatalf("ttl=0 必须立刻不可见：found=%v v=%v err=%v", found, v, err)
	}
	if err := db.PutTTL([]byte("keep"), []byte("v"), time.Hour); err != nil {
		t.Fatalf("PutTTL(1h): %v", err)
	}
	if _, found, err := db.Get([]byte("keep")); err != nil || !found {
		t.Fatalf("未到期的 TTL 项必须可读：found=%v err=%v", found, err)
	}

	// 整批同一 TTL。
	if err := db.WriteBatchTTL([]Op{
		{Key: []byte("b1"), Value: []byte("v")},
		{Key: []byte("b2"), Value: []byte("v")},
	}, time.Hour); err != nil {
		t.Fatalf("WriteBatchTTL: %v", err)
	}
	if _, found, err := db.Get([]byte("b1")); err != nil || !found {
		t.Fatalf("批量 TTL 写入应可读：found=%v err=%v", found, err)
	}

	// 范围删除真的删数据：b1/b2 消失，keep 保留。
	if _, err := db.DropRange([]byte("b"), []byte("c")); err != nil {
		t.Fatalf("DropRange: %v", err)
	}
	for _, k := range []string{"b1", "b2"} {
		if _, found, err := db.Get([]byte(k)); err != nil || found {
			t.Fatalf("DropRange 后 %s 应不存在：found=%v err=%v", k, found, err)
		}
	}
	if _, found, err := db.Get([]byte("keep")); err != nil || !found {
		t.Fatalf("DropRange 不应伤及区间外：found=%v err=%v", found, err)
	}

	// 前缀删除。
	if _, err := db.DropPrefix([]byte("ke")); err != nil {
		t.Fatalf("DropPrefix: %v", err)
	}
	if _, found, err := db.Get([]byte("keep")); err != nil || found {
		t.Fatalf("DropPrefix 后 keep 应不存在：found=%v err=%v", found, err)
	}

	// 区间写反是空操作，不能误删。
	if err := db.Put([]byte("z"), []byte("v")); err != nil {
		t.Fatal(err)
	}
	rep, err := db.DropRange([]byte("zz"), []byte("a"))
	if err != nil {
		t.Fatalf("DropRange(写反): %v", err)
	}
	if rep.FilesRemoved != 0 || rep.FilesRewritten != 0 {
		t.Fatalf("区间写反应当是空操作，实得 %+v", rep)
	}
	if _, found, err := db.Get([]byte("z")); err != nil || !found {
		t.Fatalf("区间写反不应删数据：found=%v err=%v", found, err)
	}
}

// 手动压缩 / vLog 计量重算 / Prometheus 文本（S4 新增的三个 C ABI 出口）。
func TestCompactRangeRecountAndMetrics(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	val := repeatByte('v', 512)
	for i := 0; i < 200; i++ {
		k := []byte(fmt.Sprintf("k%04d", i))
		if err := db.Put(k, val); err != nil {
			t.Fatalf("Put %s: %v", k, err)
		}
	}

	// 手动压缩只搬不删：压缩后数据必须全部可读。
	n, err := db.CompactRange([]byte("k0000"), []byte("k9999"))
	if err != nil {
		t.Fatalf("CompactRange: %v", err)
	}
	t.Logf("CompactRange 参与压缩的输入文件数 = %d", n)
	for i := 0; i < 200; i++ {
		k := []byte(fmt.Sprintf("k%04d", i))
		v, found, err := db.Get(k)
		if err != nil || !found {
			t.Fatalf("压缩后 %s 应仍可读：found=%v err=%v", k, found, err)
		}
		if !bytes.Equal(v, val) {
			t.Fatalf("压缩后 %s 的值被改了", k)
		}
	}

	// 区间写反 = 空操作，且不删数据。
	if n, err := db.CompactRange([]byte("k9999"), []byte("k0000")); err != nil || n != 0 {
		t.Fatalf("写反的区间应当是 0 个文件且无错：n=%d err=%v", n, err)
	}

	// 计量重算：活跃段不在结果里，健康库偏差为 0。
	segs, err := db.VlogRecounts()
	if err != nil {
		t.Fatalf("VlogRecounts: %v", err)
	}
	for _, s := range segs {
		if s.RecordedLive != s.ExactLive {
			t.Fatalf("段 %d 计量偏差：recorded=%d exact=%d", s.SegID, s.RecordedLive, s.ExactLive)
		}
	}

	// Prometheus 文本：必须是指标文本而不是 JSON。
	text, err := db.MetricsPrometheus()
	if err != nil {
		t.Fatalf("MetricsPrometheus: %v", err)
	}
	if !strings.Contains(text, "# TYPE ebony_puts_total counter") {
		t.Fatalf("Prometheus 文本缺少 ebony_puts_total：%.200s", text)
	}
	if strings.HasPrefix(strings.TrimSpace(text), "{") {
		t.Fatalf("Prometheus 输出不应是 JSON：%.200s", text)
	}
}

// 备份 / 恢复（M2）：目录式与流式都必须是"恢复出来逐键一致"。
func TestBackupAndRestore(t *testing.T) {
	root := t.TempDir()
	db, err := Open(filepath.Join(root, "src"), Options{})
	if err != nil {
		t.Fatal(err)
	}
	ops := make([]Op, 0, 500)
	for i := 0; i < 500; i++ {
		ops = append(ops, Op{Key: keyOf(i), Value: valueOf(i)})
	}
	if err := db.WriteBatch(ops); err != nil {
		t.Fatal(err)
	}

	// 目录式：产物本身就是一个可打开的库。
	if err := db.Backup(filepath.Join(root, "bk")); err != nil {
		t.Fatalf("Backup: %v", err)
	}
	// 流式：自校验容器。
	var container bytes.Buffer
	if err := db.BackupTo(&container); err != nil {
		t.Fatalf("BackupTo: %v", err)
	}
	if !bytes.HasPrefix(container.Bytes(), []byte("EBAK")) {
		t.Fatalf("容器 magic 必须是 EBAK，实得 % x", container.Bytes()[:4])
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}

	// 目录式备份目录直接打开。
	entries, err := os.ReadDir(filepath.Join(root, "bk"))
	if err != nil || len(entries) != 1 {
		t.Fatalf("备份目录结构异常：%v %v", entries, err)
	}
	bkDB, err := Open(filepath.Join(root, "bk", entries[0].Name()), Options{})
	if err != nil {
		t.Fatalf("打开备份目录: %v", err)
	}
	verifyAllKeys(t, bkDB)
	_ = bkDB.Close()

	// 目录式恢复 + 打开。
	dstDir := filepath.Join(root, "restored-dir")
	if err := Restore(filepath.Join(root, "bk", entries[0].Name()), dstDir); err != nil {
		t.Fatalf("Restore: %v", err)
	}
	d1, err := Open(dstDir, Options{})
	if err != nil {
		t.Fatal(err)
	}
	verifyAllKeys(t, d1)
	_ = d1.Close()

	// 流式恢复 + 打开。
	dstStream := filepath.Join(root, "restored-stream")
	if err := RestoreFrom(bytes.NewReader(container.Bytes()), dstStream); err != nil {
		t.Fatalf("RestoreFrom: %v", err)
	}
	d2, err := Open(dstStream, Options{})
	if err != nil {
		t.Fatal(err)
	}
	verifyAllKeys(t, d2)
	_ = d2.Close()

	// 截断的容器：CodeCorrupt，且目标目录不出现。
	short := container.Bytes()[:len(container.Bytes())/2]
	err = RestoreFrom(bytes.NewReader(short), filepath.Join(root, "restored-short"))
	if err == nil {
		t.Fatal("截断的备份必须恢复失败")
	}
	var ebErr *Error
	if !errors.As(err, &ebErr) || ebErr.Code != CodeCorrupt {
		t.Fatalf("应返回 CodeCorrupt，实得 %v", err)
	}
	if _, statErr := os.Stat(filepath.Join(root, "restored-short")); !os.IsNotExist(statErr) {
		t.Fatalf("恢复失败时目标目录不能出现：%v", statErr)
	}
}

func keyOf(i int) []byte {
	return []byte(fmt.Sprintf("k-%05d", i))
}

func valueOf(i int) []byte {
	b := make([]byte, 100+i%7)
	for j := range b {
		b[j] = byte(i + j)
	}
	return b
}

func verifyAllKeys(t *testing.T, db *DB) {
	t.Helper()
	for i := 0; i < 500; i++ {
		v, found, err := db.Get(keyOf(i))
		if err != nil || !found {
			t.Fatalf("恢复后缺少 k-%05d：found=%v err=%v", i, found, err)
		}
		if !bytes.Equal(v, valueOf(i)) {
			t.Fatalf("k-%05d 的值不一致", i)
		}
	}
}

// 反向游标 + seek（M3）：正向结果的逆序，seek 语义与 C ABI 一致。
func TestCursorReverseAndSeek(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	const n = 500
	for i := 0; i < n; i++ {
		if err := db.Put(keyOf(i), valueOf(i)); err != nil {
			t.Fatal(err)
		}
	}
	if err := db.Flush(); err != nil {
		t.Fatal(err)
	}

	// 反向游标的结果必须是正向结果的逆序。
	fwd, err := db.ScanAll(97)
	if err != nil {
		t.Fatal(err)
	}
	rev, err := db.NewCursorRev([]byte("k-00000"), []byte("k-99999"))
	if err != nil {
		t.Fatal(err)
	}
	var got []KV
	for {
		batch, err := rev.NextBatch(7)
		if err != nil {
			t.Fatalf("NextBatch: %v", err)
		}
		if len(batch) == 0 {
			break
		}
		got = append(got, batch...)
	}
	rev.Close()
	if len(got) != len(fwd) {
		t.Fatalf("反向条数 %d != 正向 %d", len(got), len(fwd))
	}
	for i := range got {
		if !bytes.Equal(got[i].Key, fwd[len(fwd)-1-i].Key) {
			t.Fatalf("第 %d 条反向 key 与正向逆序不一致", i)
		}
	}

	// 反向 seek：最后一个 < key。
	r2, err := db.NewCursorRev([]byte("k-00000"), []byte("k-99999"))
	if err != nil {
		t.Fatal(err)
	}
	if err := r2.Seek([]byte("k-00250")); err != nil {
		t.Fatalf("Seek: %v", err)
	}
	batch, err := r2.NextBatch(1)
	if err != nil || len(batch) != 1 {
		t.Fatalf("Seek 后 NextBatch: n=%d err=%v", len(batch), err)
	}
	if !bytes.Equal(batch[0].Key, []byte("k-00249")) {
		t.Fatalf("反向 seek 应定位到 k-00249，实得 %q", batch[0].Key)
	}
	r2.Close()

	// 正向 seek：第一个 >= key；nil 表示回到起点。
	f2, err := db.NewCursor([]byte("k-00000"), []byte("k-99999"))
	if err != nil {
		t.Fatal(err)
	}
	if err := f2.Seek([]byte("k-00100")); err != nil {
		t.Fatalf("Seek: %v", err)
	}
	batch, err = f2.NextBatch(1)
	if err != nil || len(batch) != 1 || !bytes.Equal(batch[0].Key, []byte("k-00100")) {
		t.Fatalf("正向 seek 应定位到 k-00100，实得 %+v err=%v", batch, err)
	}
	if err := f2.Seek(nil); err != nil {
		t.Fatalf("Seek(nil): %v", err)
	}
	batch, err = f2.NextBatch(1)
	if err != nil || len(batch) != 1 || !bytes.Equal(batch[0].Key, []byte("k-00000")) {
		t.Fatalf("Seek(nil) 应回到起点，实得 %+v err=%v", batch, err)
	}
	f2.Close()
}

// 自增序列 + 一层前缀命名空间（M4）：与 Rust 侧 sequence.rs / namespace.rs
// 断言同一组语义。
func TestSequenceAndNamespace(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := db.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	codeOf := func(err error) int32 {
		var ee *Error
		if errors.As(err, &ee) {
			return ee.Code
		}
		return -1
	}

	// 序列：首次从 1 开始，step 可自定义，set 后继续。
	if v, err := db.NextSequence("orders", 1); err != nil || v != 1 {
		t.Fatalf("首次 next 应为 1，实得 %d err=%v", v, err)
	}
	if v, err := db.NextSequence("orders", 1); err != nil || v != 2 {
		t.Fatalf("第二次 next 应为 2，实得 %d err=%v", v, err)
	}
	if v, err := db.GetSequence("orders"); err != nil || v != 2 {
		t.Fatalf("get 应为 2，实得 %d err=%v", v, err)
	}
	if err := db.SetSequence("orders", 100); err != nil {
		t.Fatalf("set: %v", err)
	}
	if v, err := db.NextSequence("orders", 5); err != nil || v != 105 {
		t.Fatalf("step=5 应为 105，实得 %d err=%v", v, err)
	}
	if v, err := db.NextSequence("orders", 0); err != nil || v != 105 {
		t.Fatalf("step=0 应只读（105），实得 %d err=%v", v, err)
	}
	if _, err := db.GetSequence("never-used"); err != nil {
		t.Fatalf("不存在的序列应返回 0 而不是错误：%v", err)
	}
	if _, err := db.NextSequence("", 1); codeOf(err) != CodeInvalidOptions {
		t.Fatalf("空序列名应返回 CodeInvalidOptions，实得 %v", err)
	}

	// 保留前缀：用户写 0x00/0x01 开头的 key 必须被拒（读不校验）。
	for _, k := range [][]byte{{0x00, 'x'}, {0x01, 'y'}} {
		if err := db.Put(k, []byte("v")); codeOf(err) != CodeInvalidOptions {
			t.Fatalf("保留前缀 %x 的写入应被拒，实得 %v", k, err)
		}
	}
	if err := db.Put([]byte("plain"), []byte("v")); err != nil {
		t.Fatalf("普通 key 不应受影响：%v", err)
	}

	// 命名空间：写 / 读 / 扫描 / 隔离 / 序列 / drop。
	users, err := db.Namespace("users")
	if err != nil {
		t.Fatalf("namespace: %v", err)
	}
	if ok, err := users.Exists(); err != nil || !ok {
		t.Fatalf("刚打开的命名空间应存在：ok=%v err=%v", ok, err)
	}
	if err := users.Put([]byte("k2"), []byte("v2")); err != nil {
		t.Fatalf("ns put: %v", err)
	}
	if err := users.Put([]byte("k1"), []byte("v1")); err != nil {
		t.Fatalf("ns put: %v", err)
	}
	if v, found, err := users.Get([]byte("k1")); err != nil || !found || !bytes.Equal(v, []byte("v1")) {
		t.Fatalf("ns get: v=%q found=%v err=%v", v, found, err)
	}
	// 同名 key 在不同命名空间互不干扰（含前缀歧义：ab+c vs a+bc）。
	ab, err := db.Namespace("ab")
	if err != nil {
		t.Fatal(err)
	}
	a, err := db.Namespace("a")
	if err != nil {
		t.Fatal(err)
	}
	if err := ab.Put([]byte("c"), []byte("from-ab")); err != nil {
		t.Fatal(err)
	}
	if err := a.Put([]byte("bc"), []byte("from-a")); err != nil {
		t.Fatal(err)
	}
	if v, _, err := ab.Get([]byte("c")); err != nil || !bytes.Equal(v, []byte("from-ab")) {
		t.Fatalf("ab/c 应为 from-ab，实得 %q err=%v", v, err)
	}
	if v, _, err := a.Get([]byte("bc")); err != nil || !bytes.Equal(v, []byte("from-a")) {
		t.Fatalf("a/bc 应为 from-a，实得 %q err=%v", v, err)
	}

	// flush 后仍可读（命名空间数据就是普通 key）。
	if err := db.Flush(); err != nil {
		t.Fatal(err)
	}
	rows, err := users.ScanAll(4)
	if err != nil {
		t.Fatalf("ns scan: %v", err)
	}
	if len(rows) != 2 || !bytes.Equal(rows[0].Key, []byte("k1")) ||
		!bytes.Equal(rows[1].Key, []byte("k2")) {
		t.Fatalf("ns scan 应返回剥前缀且有序的 [k1 k2]，实得 %+v", rows)
	}
	sub, err := users.ScanRange([]byte("k2"), []byte("k3"), 4)
	if err != nil || len(sub) != 1 || !bytes.Equal(sub[0].Key, []byte("k2")) {
		t.Fatalf("ns scan_range 应只返回 k2，实得 %+v err=%v", sub, err)
	}

	// 命名空间内的序列：完整名字是 "<ns>/<name>"。
	if v, err := users.NextSequence("id", 1); err != nil || v != 1 {
		t.Fatalf("ns next 应为 1，实得 %d err=%v", v, err)
	}
	if v, err := users.NextSequence("id", 1); err != nil || v != 2 {
		t.Fatalf("ns next 应为 2，实得 %d err=%v", v, err)
	}
	if v, err := db.GetSequence("users/id"); err != nil || v != 2 {
		t.Fatalf("db.GetSequence(\"users/id\") 应为 2，实得 %d err=%v", v, err)
	}

	if err := users.Delete([]byte("k1")); err != nil {
		t.Fatalf("ns delete: %v", err)
	}
	if _, found, err := users.Get([]byte("k1")); err != nil || found {
		t.Fatalf("删除后不应读到 k1：found=%v err=%v", found, err)
	}

	// drop：数据与元数据一起没，其他命名空间不受影响。
	if _, err := users.Drop(); err != nil {
		t.Fatalf("ns drop: %v", err)
	}
	if ok, err := users.Exists(); err != nil || ok {
		t.Fatalf("drop 后元数据应消失：ok=%v err=%v", ok, err)
	}
	if _, found, err := users.Get([]byte("k2")); err != nil || found {
		t.Fatalf("drop 后数据应消失：found=%v err=%v", found, err)
	}
	if ok, err := a.Exists(); err != nil || !ok {
		t.Fatalf("drop 不应波及其他命名空间：ok=%v err=%v", ok, err)
	}

	// 名字校验。
	if _, err := db.Namespace(""); codeOf(err) != CodeInvalidOptions {
		t.Fatalf("空命名空间名应返回 CodeInvalidOptions，实得 %v", err)
	}
	if _, err := db.Namespace(strings.Repeat("n", 256)); codeOf(err) != CodeInvalidOptions {
		t.Fatalf("超长命名空间名应返回 CodeInvalidOptions，实得 %v", err)
	}
}

// 变更订阅（M5）：只收订阅之后的写，批内有序，Close 后不再投递。
func TestSubscribe(t *testing.T) {
	db, err := Open(t.TempDir(), Options{})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	defer db.Close()

	// 订阅之前的写不应补发。
	if err := db.Put([]byte("before"), []byte("x")); err != nil {
		t.Fatalf("put before: %v", err)
	}

	sub, err := db.Subscribe(64, true)
	if err != nil {
		t.Fatalf("subscribe: %v", err)
	}
	events := sub.Events()

	want := []string{"k00", "k01", "k02"}
	for _, k := range want {
		if err := db.Put([]byte(k), []byte("v-"+k)); err != nil {
			t.Fatalf("put %s: %v", k, err)
		}
	}
	if err := db.Delete([]byte("k01")); err != nil {
		t.Fatalf("delete: %v", err)
	}

	got := make([]Event, 0, 4)
	deadline := time.After(5 * time.Second)
	for len(got) < 4 {
		select {
		case ev, ok := <-events:
			if !ok {
				t.Fatalf("channel 提前关闭，只收到 %d 条", len(got))
			}
			got = append(got, ev)
		case <-deadline:
			t.Fatalf("5s 内只收到 %d/4 条", len(got))
		}
	}

	for i, k := range want {
		if string(got[i].Key) != k {
			t.Fatalf("第 %d 条 key = %q，期望 %q", i, got[i].Key, k)
		}
		if got[i].Kind != ChangePut {
			t.Fatalf("%s 应是 ChangePut，实得 %v", k, got[i].Kind)
		}
		if string(got[i].Value) != "v-"+k {
			t.Fatalf("%s 的 value = %q", k, got[i].Value)
		}
	}
	if string(got[3].Key) != "k01" || got[3].Kind != ChangeDelete {
		t.Fatalf("第 4 条应是 k01 的删除，实得 key=%q kind=%v", got[3].Key, got[3].Kind)
	}
	if got[3].Value != nil {
		t.Fatalf("delete 事件的 value 必须是 nil，实得 %q", got[3].Value)
	}
	for i := 1; i < len(got); i++ {
		if got[i].Seqno <= got[i-1].Seqno {
			t.Fatalf("seqno 必须递增：%d 之后是 %d", got[i-1].Seqno, got[i].Seqno)
		}
	}
	if d := sub.Dropped(); d != 0 {
		t.Fatalf("队列足够时不应丢弃，Dropped=%d", d)
	}

	sub.Close()
	// Close 之后 channel 已关闭：range 必须立即结束。
	for range events {
	}

	// 关闭后照常可以写（订阅不该影响写路径）。
	if err := db.Put([]byte("after"), []byte("x")); err != nil {
		t.Fatalf("put after close: %v", err)
	}
	sub.Close() // 重复 Close 必须安全
}

// 内存模式（M6）：不落盘，但备份产物是真实目录、能被普通库打开。
func TestInMemoryMode(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "never-created")
	db, err := Open(dir, Options{InMemory: true})
	if err != nil {
		t.Fatalf("open in-memory: %v", err)
	}
	for i := 0; i < 200; i++ {
		if err := db.Put([]byte(fmt.Sprintf("k%03d", i)), []byte("v")); err != nil {
			t.Fatalf("put %d: %v", i, err)
		}
	}
	if err := db.Flush(); err != nil {
		t.Fatalf("flush: %v", err)
	}
	if _, err := os.Stat(dir); !os.IsNotExist(err) {
		t.Fatalf("内存模式不得创建目录 %s（stat err = %v）", dir, err)
	}
	if v, found, err := db.Get([]byte("k007")); err != nil || !found || string(v) != "v" {
		t.Fatalf("读到 %q（found=%v err=%v）", v, found, err)
	}

	backupRoot := t.TempDir()
	if err := db.Backup(backupRoot); err != nil {
		t.Fatalf("backup: %v", err)
	}
	if err := db.Close(); err != nil {
		t.Fatalf("close: %v", err)
	}

	entries, err := os.ReadDir(backupRoot)
	if err != nil || len(entries) != 1 {
		t.Fatalf("备份目录里应有 1 个产物，得到 %d（err=%v）", len(entries), err)
	}
	disk, err := Open(filepath.Join(backupRoot, entries[0].Name()), Options{})
	if err != nil {
		t.Fatalf("open backup: %v", err)
	}
	defer disk.Close()
	if v, found, err := disk.Get([]byte("k199")); err != nil || !found || string(v) != "v" {
		t.Fatalf("备份内容不一致：%q（found=%v err=%v）", v, found, err)
	}
}

// prefixUpper 的边界：末字节 0xFF 要向前借位。
func TestPrefixUpper(t *testing.T) {
	cases := []struct{ in, want []byte }{
		{[]byte{0x01, 0x01, 'a'}, []byte{0x01, 0x01, 'b'}},
		{[]byte{0x01, 0x02, 0xFF}, []byte{0x01, 0x03}},
		{[]byte{0x01, 0xFF, 0xFF}, []byte{0x02}},
		{[]byte{0xFF}, nil},
	}
	for _, c := range cases {
		if got := prefixUpper(c.in); !bytes.Equal(got, c.want) {
			t.Fatalf("prefixUpper(%x) = %x，期望 %x", c.in, got, c.want)
		}
	}
}
