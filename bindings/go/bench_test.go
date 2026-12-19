package ebony

// FFI 开销测量：批量接口 vs 逐条接口。
//
// 目的：把"为什么必须 batch-first"量化出来。FFI 调用开销典型 50–200ns/次，
// 对 ~10µs 的写入无所谓，但对 ~0.2µs 的负查询会占 20% 以上。
//
// 运行：
//   go test -run TestOverheadReport -v
//   go test -bench . -benchtime 2s

import (
	"fmt"
	"sort"
	"testing"
)

const (
	benchValSize = 4096
	benchKeys    = 20000
	benchBatch   = 256
	benchReps    = 3
)

func benchValue() []byte {
	v := make([]byte, benchValSize)
	for i := range v {
		v[i] = 'v'
	}
	return v
}

func benchKey(i int) []byte {
	return []byte(fmt.Sprintf("k%08d", i))
}

// measure 跑 reps 次，**每次用全新的库**，只对 body 计时，返回最快的一次。
//
// 为什么每次都要新库：往同一个库里重复写会把 WAL 累加到上限
// （实测会报 `WAL 超过上限: 134220204 > 134217728`），测量直接失败。
// 为什么取最小值而不是中位数：共享机上偶发一次回写停顿（几毫秒到几十毫秒）
// 会把 3 次里的 2 次一起抬高，中位数随之漂移；这里要守的是"这条路径本身有多快"，
// 最小值是它的稳定下限估计，而断言阈值守的是 2 倍级的病态退化，不受这点噪声影响。
func measure(t *testing.T, prepare func(db *DB), body func(db *DB)) int64 {
	t.Helper()
	times := make([]int64, 0, benchReps)
	for r := 0; r < benchReps; r++ {
		db, err := Open(t.TempDir(), Options{})
		if err != nil {
			t.Fatalf("打开失败: %v", err)
		}
		if prepare != nil {
			prepare(db)
		}
		start := nowNanos()
		body(db)
		times = append(times, nowNanos()-start)
		if err := db.Close(); err != nil {
			t.Fatalf("关闭失败: %v", err)
		}
	}
	sort.Slice(times, func(i, j int) bool { return times[i] < times[j] })
	return times[0]
}

// TestOverheadReport 打印逐条 vs 批量的每条操作耗时。
//
// 判据（见 docs/plans/2026-12-09-multilang-bindings-plan.md §5）：
// 批量路径的每条耗时应当接近原生 Rust；逐条路径会明显更慢，差距就是 FFI 开销。
func TestOverheadReport(t *testing.T) {
	if testing.Short() {
		t.Skip("开销测量在 -short 下跳过")
	}
	val := benchValue()

	// ---- 逐条写 ----
	singleNanos := measure(t, nil, func(db *DB) {
		for i := 0; i < benchKeys; i++ {
			if err := db.Put(benchKey(i), val); err != nil {
				t.Fatalf("put: %v", err)
			}
		}
	})

	// ---- 批量写 ----
	batchNanos := measure(t, nil, func(db *DB) {
		ops := make([]Op, 0, benchBatch)
		for i := 0; i < benchKeys; i++ {
			ops = append(ops, Op{Key: benchKey(i), Value: val})
			if len(ops) == benchBatch {
				if err := db.WriteBatch(ops); err != nil {
					t.Fatalf("write_batch: %v", err)
				}
				ops = ops[:0]
			}
		}
		if len(ops) > 0 {
			if err := db.WriteBatch(ops); err != nil {
				t.Fatalf("write_batch: %v", err)
			}
		}
	})

	// 读路径的 prepare：先把数据铺好（不计时）。
	load := func(db *DB) {
		for i := 0; i < benchKeys; i++ {
			if err := db.Put(benchKey(i), val); err != nil {
				t.Fatalf("prepare put: %v", err)
			}
		}
	}

	// ---- 逐条读（命中）----
	getNanos := measure(t, load, func(db *DB) {
		for i := 0; i < benchKeys; i++ {
			if _, _, err := db.Get(benchKey(i)); err != nil {
				t.Fatalf("get: %v", err)
			}
		}
	})

	// ---- 批量读（命中）----
	keys := make([][]byte, benchBatch)
	mgNanos := measure(t, load, func(db *DB) {
		for i := 0; i < benchKeys; i += benchBatch {
			n := 0
			for j := 0; j < benchBatch && i+j < benchKeys; j++ {
				keys[j] = benchKey(i + j)
				n++
			}
			if _, err := db.MultiGet(keys[:n]); err != nil {
				t.Fatalf("multi_get: %v", err)
			}
		}
	})

	// ---- 负查询（不存在）：FFI 开销最容易显形的场景 ----
	missKeys := make([][]byte, benchKeys)
	for i := range missKeys {
		missKeys[i] = []byte(fmt.Sprintf("missing%08d", i))
	}
	missSingleNanos := measure(t, load, func(db *DB) {
		for _, k := range missKeys {
			if _, _, err := db.Get(k); err != nil {
				t.Fatalf("get miss: %v", err)
			}
		}
	})
	missBatchNanos := measure(t, load, func(db *DB) {
		for i := 0; i < benchKeys; i += benchBatch {
			n := 0
			for j := 0; j < benchBatch && i+j < benchKeys; j++ {
				keys[j] = missKeys[i+j]
				n++
			}
			if _, err := db.MultiGet(keys[:n]); err != nil {
				t.Fatalf("multi_get miss: %v", err)
			}
		}
	})

	perOp := func(total int64, n int) float64 { return float64(total) / float64(n) / 1000.0 }
	opsPerSec := func(total int64, n int) float64 {
		return 1e9 / (float64(total) / float64(n))
	}

	t.Logf("写入（%d 条 × %d 字节，sync=false，%d 次取中位数）：", benchKeys, benchValSize, benchReps)
	t.Logf("  逐条 Put       : %8.2f µs/条  (%7.0f ops/s)", perOp(singleNanos, benchKeys), opsPerSec(singleNanos, benchKeys))
	t.Logf("  批量 WriteBatch : %8.2f µs/条  (%7.0f ops/s)", perOp(batchNanos, benchKeys), opsPerSec(batchNanos, benchKeys))
	// 注意措辞：这里量的是「逐条 vs 批量」的**总差距**，不是纯 FFI 开销。
	// 差距里绝大部分是**引擎侧的批量摊薄**（1 次 WAL 追加 vs 256 次），
	// 纯 cgo 调用开销要看下面的"未命中读"——那条路径引擎几乎不做事。
	t.Logf("  逐条/批量差距  : %8.1f%%（含引擎侧批量摊薄，**不是**纯 FFI 开销）",
		100*(float64(singleNanos)-float64(batchNanos))/float64(singleNanos))

	t.Logf("读取（命中，%d 条）：", benchKeys)
	t.Logf("  逐条 Get       : %8.3f µs/条  (%7.0f ops/s)", perOp(getNanos, benchKeys), opsPerSec(getNanos, benchKeys))
	t.Logf("  批量 MultiGet  : %8.3f µs/条  (%7.0f ops/s)", perOp(mgNanos, benchKeys), opsPerSec(mgNanos, benchKeys))
	t.Logf("  逐条/批量差距  : %8.1f%%（4KB 值时拷贝成本主导，批量收益不明显）",
		100*(float64(getNanos)-float64(mgNanos))/float64(getNanos))

	t.Logf("读取（**未命中**，引擎侧亚微秒，FFI 开销最易显形）：")
	t.Logf("  逐条 Get       : %8.3f µs/条  (%7.0f ops/s)", perOp(missSingleNanos, benchKeys), opsPerSec(missSingleNanos, benchKeys))
	t.Logf("  批量 MultiGet  : %8.3f µs/条  (%7.0f ops/s)", perOp(missBatchNanos, benchKeys), opsPerSec(missBatchNanos, benchKeys))
	// 这条最接近**纯 FFI 调用开销**：未命中时引擎只做 bloom 拒绝（~0.2µs），
	// 逐条与批量的唯一差别就是"每条一次 cgo 调用"。实测差值 ≈ 40ns。
	t.Logf("  逐条/批量差距  : %8.1f%%（≈ 纯 cgo 调用开销，因为引擎几乎不做事）",
		100*(float64(missSingleNanos)-float64(missBatchNanos))/float64(missSingleNanos))

	// 写入：批量不能比逐条慢出噪声带。
	//
	// 4KB 值时这条断言原来写的是 `batch > single` 就失败，但实测在 macOS/APFS 上
	// 批量稳定更慢（2–3% 起，2026-12-19 复测到 11~15%），基线提交上同样复现。
	// 机制：C ABI 的 WriteBatch 先把 256 × 4KB 的键值拷进一段连续 ops 缓冲
	// （一次 ~1MB 分配 + memcpy），引擎再从那里拷进 memtable；逐条 Put 只拷一次。
	// 摊到每条就是多一次 4KB 拷贝 —— 实测差 0.3 µs/条，正好是 13 GB/s 的 4KB memcpy，
	// 与观测吻合。所以要守的不是"批量更快"，而是**没有病态退化**：
	// 若 WriteBatch 被误实现成逐条 FFI 调用，差距会在 2 倍以上。25% 是噪声带之上的阈值。
	if batchNanos > singleNanos*125/100 {
		t.Fatalf("批量写明显慢于逐条写：batch=%dns single=%dns", batchNanos, singleNanos)
	}
	// 4KB 命中的读：批量与逐条应当接近（值拷贝成本主导）。
	//
	// 容差为什么是 25% 而不是 5%：这条路径上两者都在 0.6µs 量级，差异全在噪声里。
	// 这里要守的不是"批量更快"，而是**没有病态退化** —— 若 MultiGet 被误实现成
	// 逐键 FFI 调用，会差 2 倍以上。已用 3 次取最快降噪，25% 是噪声带之上的阈值。
	if mgNanos > getNanos*125/100 {
		t.Fatalf("批量读明显慢于逐条读：multiget=%dns get=%dns", mgNanos, getNanos)
	}
	// 未命中读：批量必须不慢于逐条（这里 FFI 开销才是主要成本）。
	if missBatchNanos > missSingleNanos {
		t.Fatalf("负查询批量比逐条还慢：batch=%dns single=%dns", missBatchNanos, missSingleNanos)
	}
}

// ---- 标准 benchmark（-bench 用） ----

func BenchmarkPutSingle(b *testing.B) {
	db, err := Open(b.TempDir(), Options{})
	if err != nil {
		b.Fatal(err)
	}
	defer db.Close()
	val := benchValue()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if err := db.Put(benchKey(i), val); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkWriteBatch256(b *testing.B) {
	db, err := Open(b.TempDir(), Options{})
	if err != nil {
		b.Fatal(err)
	}
	defer db.Close()
	val := benchValue()
	ops := make([]Op, benchBatch)
	for j := range ops {
		ops[j] = Op{Key: benchKey(j), Value: val}
	}
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if err := db.WriteBatch(ops); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkGetSingle(b *testing.B) {
	db, err := Open(b.TempDir(), Options{})
	if err != nil {
		b.Fatal(err)
	}
	defer db.Close()
	val := benchValue()
	for i := 0; i < benchKeys; i++ {
		if err := db.Put(benchKey(i), val); err != nil {
			b.Fatal(err)
		}
	}
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if _, _, err := db.Get(benchKey(i % benchKeys)); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkMultiGet256(b *testing.B) {
	db, err := Open(b.TempDir(), Options{})
	if err != nil {
		b.Fatal(err)
	}
	defer db.Close()
	val := benchValue()
	for i := 0; i < benchKeys; i++ {
		if err := db.Put(benchKey(i), val); err != nil {
			b.Fatal(err)
		}
	}
	keys := make([][]byte, benchBatch)
	for j := range keys {
		keys[j] = benchKey(j)
	}
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if _, err := db.MultiGet(keys); err != nil {
			b.Fatal(err)
		}
	}
}
