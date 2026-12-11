package ebony

// 跨语言一致性测试（Go 侧执行器）。
//
// 唯一事实源是 capi/conformance/scenarios.json —— 与 Rust 侧
// ebony/tests/capi_conformance.rs **跑同一份文件、同一组断言**。
// 任何一边行为漂移都会立刻失败，这是绑定不滞后的保证。

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"testing"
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
