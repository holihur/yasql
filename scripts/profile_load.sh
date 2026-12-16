#!/usr/bin/env bash
# Reproducible mixed-load profiling for the 8w16r x 1000 gate.
#
# Usage: scripts/profile_load.sh [port] [runs]
# Env:   STORAGE=wal-fast WRITERS=8 READERS=16 OPS=1000
#
# For each run a fresh --data-dir server is started, loadgen is timed with
# /usr/bin/time, the server's /proc CPU time and context switches are sampled
# around the run, and SHOW STATUS LIKE 'wal_%' is captured before SHUTDOWN.
# A host fdatasync microbenchmark is printed once at the end.
set -uo pipefail
PORT="${1:-3375}"
RUNS="${2:-3}"
STORAGE="${STORAGE:-wal-fast}"
WRITERS="${WRITERS:-8}"
READERS="${READERS:-16}"
OPS="${OPS:-1000}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
LG="$ROOT/target/release/examples/loadgen"
[ -x "$BIN" ] || { echo "missing $BIN (run cargo build --release --example loadgen)"; exit 1; }
[ -x "$LG" ] || { echo "missing $LG (run cargo build --release --example loadgen)"; exit 1; }
command -v mysql >/dev/null 2>&1 || { echo "missing mysql client"; exit 1; }
command -v /usr/bin/time >/dev/null 2>&1 || { echo "missing /usr/bin/time"; exit 1; }

SRV=""; DATA=""; LOG=""; OUT=""; TMOUT=""
cleanup(){
    [ -n "$SRV" ] && kill -9 "$SRV" 2>/dev/null || true
    [ -n "$DATA" ] && rm -rf "$DATA"
    [ -n "$LOG" ] && rm -f "$LOG"
    [ -n "$OUT" ] && rm -f "$OUT"
    [ -n "$TMOUT" ] && rm -f "$TMOUT"
}
trap cleanup EXIT

cpu_pair(){ awk '{print $14, $15}' "/proc/$1/stat"; }
ctxt_pair(){
    awk '/^voluntary_ctxt_switches|^nonvoluntary_ctxt_switches/{
        v[$1]+=$2
    } END {printf "%d %d", v["voluntary_ctxt_switches:"], v["nonvoluntary_ctxt_switches:"]}' /proc/$1/task/*/status
}

for run in $(seq 1 "$RUNS"); do
    DATA=$(mktemp -d -t yasql-prof.XXXXXX)
    LOG=$(mktemp -t yasql-prof.XXXXXX.log)
    OUT=$(mktemp -t yasql-prof.XXXXXX.out)
    TMOUT=$(mktemp -t yasql-prof.XXXXXX.time)
    "$BIN" --host "$HOST" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >"$LOG" 2>&1 &
    SRV=$!
    ready=0
    for _ in $(seq 1 100); do
        if mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then ready=1; break; fi
        sleep 0.05
    done
    if [ "$ready" -ne 1 ]; then echo "server failed to start"; cat "$LOG"; exit 1; fi
    read -r u0 s0 <<<"$(cpu_pair "$SRV")"
    read -r v0 nv0 <<<"$(ctxt_pair "$SRV")"
    /usr/bin/time -f 'CLIENT real=%e user=%U sys=%S cpu=%P' \
        "$LG" --host "$HOST" --port "$PORT" --writers "$WRITERS" --readers "$READERS" --ops "$OPS" \
        >"$OUT" 2>"$TMOUT"
    lg_rc=$?
    read -r u1 s1 <<<"$(cpu_pair "$SRV")"
    read -r v1 nv1 <<<"$(ctxt_pair "$SRV")"
    echo "=== PROFILE $run/$RUNS storage=$STORAGE port=$PORT ==="
    grep -E '^(loadgen|summary|verify)' "$OUT" || true
    cat "$TMOUT"
    wall=$(awk -F'real=' '{split($2,a," "); print a[1]}' "$TMOUT")
    clk=$(getconf CLK_TCK)
    awk -v u0="$u0" -v s0="$s0" -v u1="$u1" -v s1="$s1" -v clk="$clk" -v w="$wall" \
        -v v0="$v0" -v v1="$v1" -v nv0="$nv0" -v nv1="$nv1" \
        'BEGIN{user=(u1-u0)/clk; sys=(s1-s0)/clk; total=user+sys; printf "SERVER wall=%.3fs user=%.3fs sys=%.3fs total=%.3fs cpu1=%.1f%% cpu2=%.1f%% ctxt_vol=%d ctxt_nonvol=%d\n", w, user, sys, total, total/w*100, total/w/2*100, v1-v0, nv1-nv0}'
    mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHOW STATUS LIKE 'wal_%'" || true
    mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
    wait "$SRV" 2>/dev/null || true
    SRV=""
    rm -rf "$DATA" "$LOG" "$OUT" "$TMOUT"; DATA=""; LOG=""; OUT=""; TMOUT=""
    if [ "$lg_rc" -ne 0 ]; then echo "loadgen failed rc=$lg_rc"; exit "$lg_rc"; fi
done

python3 - <<'PY'
import os, statistics, tempfile, time
fd, path = tempfile.mkstemp()
try:
    buf = b'x' * 512
    vals = []
    for _ in range(200):
        os.lseek(fd, 0, os.SEEK_SET)
        os.write(fd, buf)
        t0 = time.perf_counter()
        os.fdatasync(fd)
        vals.append((time.perf_counter() - t0) * 1000.0)
    vals.sort()
    print(f"FDATASYNC n=200 mean={statistics.mean(vals):.3f}ms p50={vals[100]:.3f}ms p95={vals[190]:.3f}ms max={vals[-1]:.3f}ms")
finally:
    os.close(fd); os.unlink(path)
PY
