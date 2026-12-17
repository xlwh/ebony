#!/usr/bin/env bash
# 在远端机器上跑三方基准：ebony / bbolt / badger。
# 用法：OUT=/root/bench/results N=100000 REPS=3 ./run.sh
set -uo pipefail

BIN=${BIN:-./threeway}
# 机器相关的绝对路径统一走 $BASE，默认值保持远端机上的老位置不变。
BASE="${BASE:-/root/bench}"
DATA=${DATA:-$BASE/data}
OUT=${OUT:-$BASE/results}
GO=${GO:-/usr/local/go/bin/go}
CPU=${CPU:-0,1,3,5}
N=${N:-100000}
REPS=${REPS:-3}
BATCH=${BATCH:-256}
READS=${READS:-0}
SYNCN=${SYNCN:-1000}
CONC=${CONC:-4}

export GOMAXPROCS=4
mkdir -p "$DATA" "$OUT"
RAW="$OUT/raw.tsv"
ENVOUT="$OUT/env.txt"
: > "$RAW"

{
  date -Is
  echo "host=$(hostname) kernel=$(uname -r) nproc=$(nproc)"
  grep -m1 "model name" /proc/cpuinfo
  free -g | head -2
  cat /proc/loadavg
  echo "pin=$CPU GOMAXPROCS=4 n=$N reps=$REPS batch=$BATCH conc=$CONC"
  "$GO" version
  echo "ebony_commit=$(cd "$BASE/ebony" && git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  "$BASE/ebony/bench/three-way/threeway" -h 2>&1 | head -3
} > "$ENVOUT" 2>&1

run_one() {
  local eng="$1" size="$2" extra="$3"
  rm -rf "$DATA/db" "$DATA/db-sync"
  sync
  echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
  echo "start $eng vsize=$size $(date +%T)" >&2
  taskset -c "$CPU" nice -n -5 "$BIN" -engine "$eng" -vsize "$size" -n "$N" -reps "$REPS" \
    -batch "$BATCH" -reads "$READS" -syncn "$SYNCN" -conc "$CONC" -dir "$DATA/db" $extra >> "$RAW" 2>&1
  echo "done  $eng vsize=$size loadavg=$(cut -d' ' -f1-3 /proc/loadavg)" >&2
}

for size in 100 4096; do
  for eng in ebony bbolt badger; do
    [ -n "${ONLY_SURVEY:-}" ] || run_one "$eng" "$size" ""
  done
done

# ebony 值日志模式（4KB 值走 vLog，与 badger 的 value log 对齐）
[ -n "${ONLY_SURVEY:-}" ] || run_one ebony-vlog 4096 ""

# ---------------------------------------------------------------- M1–M6 能力
# 第二支二进制承载 M1–M6 新增能力（TTL / 自增序列 / 命名空间 / 订阅 / 备份恢复 /
# 只读 / 内存模式 / drop_prefix / drop_range / 反向扫描）；老的 12 个 workload 仍用
# threeway，保证与 12-15 报告逐格可比。产物名不能叫 `survey`（与源码目录同名）。
SURVEY=${SURVEY:-./surveybin}
SRVRAW="$OUT/survey.tsv"
FUNCRAW="$OUT/functional.tsv"
: > "$SRVRAW"
: > "$SRVRAW.err"
: > "$FUNCRAW"
: > "$FUNCRAW.err"

run_survey_one() {
  local eng="$1" size="$2"
  rm -rf "$DATA/sv" "$DATA/sv-"*
  sync
  echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
  echo "survey $eng vsize=$size $(date +%T)" >&2
  taskset -c "$CPU" nice -n -5 "$SURVEY" -engine "$eng" -vsize "$size" -n "$N" -reps "$REPS" \
    -batch "$BATCH" -dir "$DATA/sv" >> "$SRVRAW" 2>> "$SRVRAW.err"
}

for size in 100 4096; do
  for eng in ebony ebony-vlog bbolt badger; do
    run_survey_one "$eng" "$size"
  done
done

# 功能正确性：每条用例全新目录、用例内自清理（不进 drop_caches / taskset，
# 它测的是语义不是吞吐）。
for eng in ebony ebony-vlog bbolt badger; do
  echo "functional $eng $(date +%T)" >&2
  "$SURVEY" -engine "$eng" -func -dir "$DATA/fn" >> "$FUNCRAW" 2>> "$FUNCRAW.err"
done

echo "raw -> $RAW"
echo "survey -> $SRVRAW"
echo "functional -> $FUNCRAW"