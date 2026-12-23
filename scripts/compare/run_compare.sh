#!/usr/bin/env bash
# Ebony ↔ RocksDB+BlobDB 的 KPI 对比驱动（在 Linux 机器上跑）。
#
# 对齐原则（11 篇 §9 + KPI 报告 §3.2 的映射表）：
#   1. **参数逐项配平**（阈值/段大小/块大小/写缓冲/bloom/压缩/同步写）
#   2. **并发口径一致**（db_bench `--threads=T` 时每线程执行 num/reads 次，
#      ebony 侧 `dbcmp --threads $THREADS` 与之一致；默认 1 保持历史单线程口径）
#   3. **同样的 workload 语义**（fillseq/fillrandom/readrandom/readmissing/seekrandom）
#   4. **同样的 IO 计量**（都读 /proc/<pid>/io 的 write_bytes/read_bytes）
#   5. **可重复的测量**（绑核 + 多次重复取中位数，报变异系数 CV）—— M0
#
# 用法：
#   NUM=200000 VSIZE=4096 TASKSET_CPU=60 REPEAT=3 ./run_compare.sh
#
# 输出：$OUT/raw.tsv（每个 (engine,bench) 一行，已取中位数）+ $OUT/env.txt
set -uo pipefail

BASE="${BASE:-/root/bench}"
EBN="$BASE/ebony/target/release/dbcmp"
DBB="$BASE/rocksdb-8.11.4/db_bench"
NUM=${NUM:-200000}
VSIZE=${VSIZE:-4096}
READS=${READS:-20000}
SEEK=${SEEK:-256}
SEEK_READS=${SEEK_READS:-1000}
OUT=${OUT:-$BASE/results}
THREADS=${THREADS:-1}
# 绑核：远程机 load 常年 20+，不绑核时延迟分位数会混入调度抖动。
TASKSET_CPU=${TASKSET_CPU:-}
# 重复次数：同一 workload 跑 k 次取中位数，并报 CV（要求 <5%）。
REPEAT=${REPEAT:-1}
# 并发写分片数（P2，仅 ebony 侧有）：2 的幂且 ≤16，默认 1 = 关闭快路径。
# 仅在 THREADS>1 且写负载时体现差异，需在报告里注明该口径。
WRITE_MEMTABLES=${WRITE_MEMTABLES:-1}

# ---- 配平参数（两侧同一个数）----
MIN_BLOB=512
# BLOB_FILE / TARGET_FILE 允许环境变量覆盖：跨段去重口径要用小段（如 4 MB）
# 让同一批值落在多个段里，其他口径保持默认 256 MB / 16 MB。
BLOB_FILE=${BLOB_FILE:-$((256*1024*1024))}
BLOCK=16384
TARGET_FILE=${TARGET_FILE:-$((16*1024*1024))}
WRITE_BUF=$((64*1024*1024))
BLOOM=10
# 值内容口径（P0，见 docs/plans/2026-12-19-vlog-compression-plan.md §0）：
# 压缩类 KPI 只有在两侧数据可压缩性一致时才可比。`mixed` 逐字节复刻 db_bench 的
# 生成器；`z` 仅为对齐历史数据，不可用于压缩比结论。
VPAT=${VPAT:-mixed}
# 压缩口径（两侧同一个 codec）：0/none = 不压；1/zstd = SST/blob 块压缩。
# 注意 ebony 的 `level_compression` 只作用于 SST 块，vLog 不压（见
# docs/plans/2026-12-19-vlog-compression-plan.md），所以该口径下空间放大基本不受压缩影响。
COMP=${COMP:-0}
RCOMP=${RCOMP:-none}
# vLog 逐条压缩（P2，仅 ebony 侧有）：默认跟随 $COMP，让「压缩」口径两侧都压。
# rocksdb 侧由 blob_compression_type 覆盖，无需额外开关。
VCOMP=${VCOMP:-$COMP}
VCOMP_LEVEL=${VCOMP_LEVEL:-1}
VCOMP_MIN_LEN=${VCOMP_MIN_LEN:-1024}
# vLog 整值去重（内容感知编码，可跨段，仅 ebony 侧有）：0 = 关，1 = 开。
# rocksdb/BlobDB 无对应能力，所以开它时 SA（空间放大）与灌入吞吐都不再是"同能力对比"，
# 必须在 env.txt 里留痕，报告里也要写成"ebony 独有优化"口径。
VDEDUP=${VDEDUP:-0}
VDEDUP_MIN_LEN=${VDEDUP_MIN_LEN:-1024}
# vLog CDC 分块去重（仅 ebony 侧有）：搭配 `VPAT=shared`（前缀不同、主体相同）使用。
VCDC=${VCDC:-0}
VCDC_MIN_LEN=${VCDC_MIN_LEN:-1024}
VCDC_CHUNK=${VCDC_CHUNK:-2048}
# 冷数据写优化（仅 ebony 侧有）：GC 搬迁冷段时压缩 / 仅冷段 CDC / CDC 块压缩。
VCOLD=${VCOLD:-0}
VCDC_COLD_ONLY=${VCDC_COLD_ONLY:-0}
VCDC_COMPRESS=${VCDC_COMPRESS:-0}
# vLog delta 前缀增量编码（仅 ebony 侧有，P2-②）：0 = 关，1 = 开。
VDELTA=${VDELTA:-0}
VDELTA_MIN_LEN=${VDELTA_MIN_LEN:-256}

EBN_COMMON=(--num "$NUM" --value_size "$VSIZE" --inline_max "$MIN_BLOB"
  --threads "$THREADS" --write_memtables "$WRITE_MEMTABLES"
  --block_size "$BLOCK" --target_file_size "$TARGET_FILE" --write_buffer "$WRITE_BUF"
  --bloom_bits "$BLOOM" --vlog_segment "$BLOB_FILE" --gc_threshold 0.2
  --compression "$COMP" --value_pattern "$VPAT"
  --vlog_compression "$VCOMP" --vlog_compression_level "$VCOMP_LEVEL"
  --vlog_compression_min_len "$VCOMP_MIN_LEN"
  --vlog_dedup "$VDEDUP" --vlog_dedup_min_len "$VDEDUP_MIN_LEN"
  --vlog_cdc "$VCDC" --vlog_cdc_min_len "$VCDC_MIN_LEN" --vlog_cdc_chunk "$VCDC_CHUNK"
  --vlog_cold_compression "$VCOLD" --vlog_cdc_cold_only "$VCDC_COLD_ONLY"
  --vlog_cdc_compress "$VCDC_COMPRESS"
  --vlog_delta "$VDELTA" --vlog_delta_min_len "$VDELTA_MIN_LEN")
DBB_COMMON=(--num="$NUM" --value_size="$VSIZE" --enable_blob_files=1
  --min_blob_size="$MIN_BLOB" --blob_file_size="$BLOB_FILE"
  --compression_type="$RCOMP" --blob_compression_type="$RCOMP"
  --block_size="$BLOCK" --target_file_size_base="$TARGET_FILE"
  --write_buffer_size="$WRITE_BUF" --bloom_bits="$BLOOM"
  --threads="$THREADS" --sync=0 --disable_wal=0)

mkdir -p "$OUT"
RAW="$OUT/raw.tsv"
# 历史结果先留档再清空：直接 `: >` 会静默抹掉上一轮的 KPI 数据。
# 备份名沿用 .tsv 扩展名，后续解析逻辑（只读 $RAW）不受影响。
if [ -s "$RAW" ]; then
  cp "$RAW" "${RAW%.*}.$(date +%Y%m%d-%H%M%S).tsv"
fi
: > "$RAW"

# 环境快照：任何数字脱离 loadavg 都没有可比性
{
  echo "date=$(date -Is)"
  echo "host=$(hostname)"
  echo "nproc=$(nproc)"
  echo "loadavg=$(cat /proc/loadavg)"
  echo "num=$NUM vsize=$VSIZE reads=$READS seek=$SEEK seek_reads=$SEEK_READS"
  echo "taskset_cpu=${TASKSET_CPU:-none} repeat=$REPEAT threads=$THREADS write_memtables=$WRITE_MEMTABLES（仅 ebony 侧）"
  echo "value_pattern=$VPAT（rocksdb 侧为 db_bench 内置生成器，两者可压缩性一致）"
  # 口径自证：dbcmp 启动时会打印该口径下值的实测 zstd -1 压缩比，落进 env.txt，
  # 免得以后又出现"两侧数据不同却直接比压缩口径指标"。
  probe=$(mktemp -d)
  vratio=$("$EBN" --db "$probe/db" --benchmarks fillseq --num 1 --value_size "$VSIZE" \
    --value_pattern "$VPAT" 2>&1 | sed -n 's/.*value_zstd_ratio \([0-9.]*\).*/\1/p')
  rm -rf -- "$probe"
  echo "value_zstd_ratio=${vratio:-unknown}（dbcmp 侧实测，zstd -1）"
  echo "match: min_blob=$MIN_BLOB blob_file=$BLOB_FILE block=$BLOCK target=$TARGET_FILE wbuf=$WRITE_BUF bloom=$BLOOM compression=ebony:$COMP/rocks:$RCOMP sync=off"
  echo "vlog_compression=ebony:$VCOMP@L$VCOMP_LEVEL/min$VCOMP_MIN_LEN（rocksdb 侧由 blob_compression_type 覆盖）"
  echo "vlog_dedup=ebony:$VDEDUP/min$VDEDUP_MIN_LEN（ebony 独有的整值去重，可跨段，rocksdb 无对应能力）"
  echo "vlog_cdc=ebony:$VCDC/min$VCDC_MIN_LEN/chunk$VCDC_CHUNK（ebony 独有的 CDC 分块去重，rocksdb 无对应能力）"
  echo "vlog_cold=ebony:comp=$VCOLD/cdc_cold_only=$VCDC_COLD_ONLY/cdc_compress=$VCDC_COMPRESS（ebony 独有的冷段写优化）"
  echo "vlog_delta=ebony:$VDELTA/min$VDELTA_MIN_LEN（ebony 独有的前缀增量编码，rocksdb 无对应能力）"
  echo "ebony=$(sha256sum "$EBN" 2>/dev/null | cut -d' ' -f1)"
  echo "rocksdb_db_bench=$(sha256sum "$DBB" 2>/dev/null | cut -d' ' -f1)"
} > "$OUT/env.txt"

pin() { if [ -n "$TASKSET_CPU" ]; then taskset -c "$TASKSET_CPU" "$@"; else "$@"; fi }

meter() {  # meter <outfile> <cmd...>
  local out=$1; shift
  # **必须直接后台一个简单命令**：若先包一层函数（`pin "$@" &`），bash 会把函数
  # 跑在 subshell 里、真实进程成了孙进程，`$!` 指向 subshell ⇒ `/proc/$pid/io`
  # 恒为 0（实测 write=0，WA 算不出来）。这是 M0 抓到的测量 bug。
  if [ -n "$TASKSET_CPU" ]; then
    nice -n -20 taskset -c "$TASKSET_CPU" "$@" &
  else
    nice -n -20 "$@" &
  fi
  local pid=$!
  local w=0 r=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ -r "/proc/$pid/io" ]; then
      w=$(awk '/^write_bytes:/{print $2}' "/proc/$pid/io" 2>/dev/null || echo "$w")
      r=$(awk '/^read_bytes:/{print $2}' "/proc/$pid/io" 2>/dev/null || echo "$r")
    fi
    sleep 0.2
  done
  wait "$pid"; local rc=$?
  printf 'write_bytes\t%s\tread_bytes\t%s\trc\t%s\n' "$w" "$r" "$rc" > "$out"
  return $rc
}

median() { sort -n | awk '{a[NR]=$1} END{ if(NR==0){print 0} else if(NR%2){print a[(NR+1)/2]} else {printf "%.3f\n",(a[NR/2]+a[NR/2+1])/2} }'; }
cv() { sort -n | awk '{a[NR]=$1; s+=$1} END{ if(NR<2){print 0; exit} m=s/NR; for(i=1;i<=NR;i++){d=a[i]-m; v+=d*d} sd=sqrt(v/NR); printf "%.2f\n", (m==0?0:sd/m*100) }'; }

drop_cache() {
  if [ "${DROP_CACHE:-1}" != "1" ]; then return; fi
  sync
  if [ -w /proc/sys/vm/drop_caches ]; then echo 3 > /proc/sys/vm/drop_caches
  else echo "  [warn] 无法丢页缓存（容器限制），本次读数为热缓存"; fi
}

# 跑 k 次取中位数。$1=engine $2=bench $3=dbdir $4=fresh $5..=extra
measure() {
  local engine=$1 bench=$2 dbdir=$3 fresh=$4; shift 4
  local opsf p50f p99f wf dbf i
  opsf=$(mktemp); p50f=$(mktemp); p99f=$(mktemp); wf=$(mktemp); dbf=$(mktemp)
  # 热身轮（不计入统计）：第一次跑会带上"首次打开库/页缓存未热"的额外开销，
  # 直接计入会显著抬高 CV（实测 RocksDB 读测试 CV 达 26~31%）。
  if [ "${WARMUP:-1}" = "1" ]; then
    local wlog="$OUT/$engine-$bench-warmup.log"
    [ "$fresh" = "1" ] && rm -rf "$dbdir"
    if [ "$engine" = "ebony" ]; then
      if [ -n "$TASKSET_CPU" ]; then nice -n -20 taskset -c "$TASKSET_CPU" "$EBN" --db "$dbdir" --benchmarks "$bench" "${EBN_COMMON[@]}" "$@" > "$wlog" 2>&1
      else nice -n -20 "$EBN" --db "$dbdir" --benchmarks "$bench" "${EBN_COMMON[@]}" "$@" > "$wlog" 2>&1; fi
    else
      if [ -n "$TASKSET_CPU" ]; then nice -n -20 taskset -c "$TASKSET_CPU" "$DBB" --benchmarks="$bench" --db="$dbdir" "${DBB_COMMON[@]}" --histogram=1 "$@" > "$wlog" 2>&1
      else nice -n -20 "$DBB" --benchmarks="$bench" --db="$dbdir" "${DBB_COMMON[@]}" --histogram=1 "$@" > "$wlog" 2>&1; fi
    fi
  fi
  for i in $(seq 1 "$REPEAT"); do
    local log="$OUT/$engine-$bench-$i.log" iof="$OUT/$engine-$bench-$i.io"
    [ "$fresh" = "1" ] && rm -rf "$dbdir"
    # 每轮都丢页缓存，保证 REPEAT 各轮口径一致（否则只有第 1 轮是冷读）
    drop_cache
    if [ "$engine" = "ebony" ]; then
      meter "$iof" "$EBN" --db "$dbdir" --benchmarks "$bench" "${EBN_COMMON[@]}" "$@" > "$log" 2>&1
      local line; line=$(grep '^BENCH' "$log" | tail -1)
      printf '%s\n' "$line" | awk -F'\t' '{for(j=1;j<NF;j++) if($j=="ops_per_s") print $(j+1)}' >> "$opsf"
      printf '%s\n' "$line" | awk -F'\t' '{for(j=1;j<NF;j++) if($j=="p50_us") print $(j+1)}' >> "$p50f"
      printf '%s\n' "$line" | awk -F'\t' '{for(j=1;j<NF;j++) if($j=="p99_us") print $(j+1)}' >> "$p99f"
    else
      meter "$iof" "$DBB" --benchmarks="$bench" --db="$dbdir" "${DBB_COMMON[@]}" --histogram=1 "$@" > "$log" 2>&1
      # 只认"汇总行"（形如 `fillseq : ... ops/sec ... operations;`）：
      # 直接 grep `ops/sec` 会误匹配 `Read rate: 0 ops/second`（实测踩过）。
      grep 'operations;' "$log" | grep -oE '[0-9]+ ops/sec' | tail -1 | awk '{print $1}' >> "$opsf"
      grep -oE 'P50: [0-9.]+' "$log" | tail -1 | awk '{print $2}' >> "$p50f"
      grep -oE 'P99: [0-9.]+' "$log" | tail -1 | awk '{print $2}' >> "$p99f"
    fi
    awk -F'\t' '$1=="write_bytes"{print $2}' "$iof" >> "$wf"
    local db=0; [ -d "$dbdir" ] && db=$(du -sb "$dbdir" | awk '{print $1}'); echo "$db" >> "$dbf"
  done
  local ops p50 p99 w db opscv
  ops=$(median < "$opsf"); p50=$(median < "$p50f"); p99=$(median < "$p99f")
  w=$(median < "$wf"); db=$(median < "$dbf"); opscv=$(cv < "$opsf")
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$engine" "$bench" "$ops" "$p50" "$p99" "$w" 0 "$db" >> "$RAW"
  printf '  %-8s %-12s %10s ops/s  p50=%-9s p99=%-9s write=%-12s db=%-12s CV=%s%%\n' \
    "$engine" "$bench" "$ops" "$p50" "$p99" "$w" "$db" "$opscv"
  rm -f "$opsf" "$p50f" "$p99f" "$wf" "$dbf"
}

echo "=== 配置：num=$NUM value=$VSIZE reads=$READS seek=$SEEK seek_reads=$SEEK_READS threads=$THREADS write_memtables=$WRITE_MEMTABLES repeat=$REPEAT taskset=${TASKSET_CPU:-none} drop_cache=${DROP_CACHE:-1} value_pattern=$VPAT comp=ebony:$COMP/rocks:$RCOMP vlog_comp=ebony:$VCOMP@L$VCOMP_LEVEL vlog_dedup=$VDEDUP vlog_cdc=$VCDC vlog_cold=$VCOLD/$VCDC_COLD_ONLY/$VCDC_COMPRESS vlog_delta=$VDELTA ==="
echo "=== 配平：min_blob=$MIN_BLOB blob_file=$BLOB_FILE block=$BLOCK target=$TARGET_FILE wbuf=$WRITE_BUF bloom=$BLOOM 压缩=ebony:$COMP/rocks:$RCOMP sync=off vlog_comp=ebony:$VCOMP@L$VCOMP_LEVEL ==="
echo "=== 环境：$(cat /proc/loadavg) ==="

echo; echo "--- W1 写吞吐 ---"
measure ebony   fillseq    "$BASE/data/ebn" 1
measure rocksdb fillseq    "$BASE/data/rocks" 1
measure ebony   fillrandom "$BASE/data/ebn" 1
measure rocksdb fillrandom "$BASE/data/rocks" 1

echo; echo "--- W2 点查 ---"
measure ebony   readrandom  "$BASE/data/ebn" 0 --use_existing_db 1 --reads "$READS"
measure rocksdb readrandom  "$BASE/data/rocks" 0 --use_existing_db=1 --reads="$READS"
measure ebony   readmissing "$BASE/data/ebn" 0 --use_existing_db 1 --reads "$READS"
measure rocksdb readmissing "$BASE/data/rocks" 0 --use_existing_db=1 --reads="$READS"

echo; echo "--- W3 范围扫描 ---"
measure ebony   seekrandom "$BASE/data/ebn" 0 --use_existing_db 1 --reads "$SEEK_READS" --seek_nexts "$SEEK"
measure rocksdb seekrandom "$BASE/data/rocks" 0 --use_existing_db=1 --reads="$SEEK_READS" --seek_nexts="$SEEK"

echo; echo "=== KPI 汇总（ours / rocks；W1/W3 越大越好，W2/WA/SA 越小越好）==="
awk -F'\t' '
  { k=$1":"$2; ops[k]=$3; w[k]=$6; db[k]=$8; p99[k]=$5 }
  END {
    seq=(ops["ebony:fillseq"]+0)/(ops["rocksdb:fillseq"]+1e-9)
    rnd=(ops["ebony:fillrandom"]+0)/(ops["rocksdb:fillrandom"]+1e-9)
    printf "W1 灌入吞吐   : %.3fx   (fillseq %.3fx, fillrandom %.3fx)\n", sqrt(seq*rnd), seq, rnd
    printf "W2 点查 P99   : %.3fx   (miss p99: ebony=%s rocks=%s us)\n", (p99["ebony:readmissing"]+0)/(p99["rocksdb:readmissing"]+1e-9), p99["ebony:readmissing"], p99["rocksdb:readmissing"]
    printf "W3 范围扫描   : %.3fx   (ops/s: ebony=%s rocks=%s)\n", (ops["ebony:seekrandom"]+0)/(ops["rocksdb:seekrandom"]+1e-9), ops["ebony:seekrandom"], ops["rocksdb:seekrandom"]
    printf "WA (写放大)   : %.3fx   (fillseq write_bytes: ebony=%s rocks=%s)\n", (w["ebony:fillseq"]+0)/(w["rocksdb:fillseq"]+1e-9), w["ebony:fillseq"], w["rocksdb:fillseq"]
    printf "SA (空间放大) : %.3fx   (du: ebony=%s rocks=%s)\n", (db["ebony:fillseq"]+0)/(db["rocksdb:fillseq"]+1e-9), db["ebony:fillseq"], db["rocksdb:fillseq"]
    printf "命中点查 P99  : %.3fx   (ebony=%s rocks=%s us；越小越好)\n", (p99["ebony:readrandom"]+0)/(p99["rocksdb:readrandom"]+1e-9), p99["ebony:readrandom"], p99["rocksdb:readrandom"]
  }' "$RAW"
echo; echo "原始数据：$RAW    环境快照：$OUT/env.txt"
