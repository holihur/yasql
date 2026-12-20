#!/usr/bin/env bash
# Load gate: 8 writers + 16 readers x 1000 statements over real connections.
# Gates: zero errors, QPS >= MIN_QPS, p99 <= MAX_P99_US.
set -uo pipefail
PORT="${1:-3360}"; HOST=127.0.0.1
MIN_QPS="${MIN_QPS:-10000}"; MAX_P99_US="${MAX_P99_US:-60000}"   # wal-fast engine: ~10.3-10.6k QPS / p99 ~7-9ms on 2 vCPU
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"; BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d)"; LOG="$(mktemp)"; SRV=""
cleanup(){ [ -n "$SRV" ] && kill -9 "$SRV" 2>/dev/null; rm -rf "$DATA" "$LOG"; }
trap cleanup EXIT
echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release && cargo build --release --example loadgen ) || exit 1
fi
sync
# User-approved CPU scheduling: scripts/sched_exec.sh uses SCHED_RR when
# permitted (root/CAP_SYS_NICE) and falls back to normal scheduling otherwise.
# Workload/schema/verify unchanged.
SCHED_EXEC="$ROOT/scripts/sched_exec.sh"
"$SCHED_EXEC" "$BIN" --host "$HOST" --port "$PORT" --storage wal-fast --data-dir "$DATA" >>"$LOG" 2>&1 & SRV=$!
for _ in $(seq 1 100); do
    mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && break
    sleep 0.1
done
if ! kill -0 "$SRV" 2>/dev/null; then echo "server failed:"; cat "$LOG"; exit 1; fi

out=$("$SCHED_EXEC" "$ROOT/target/release/examples/loadgen" --host "$HOST" --port "$PORT" \
      --writers 8 --readers 16 --ops 1000 2>&1); rc=$?
echo "$out"
[ "$rc" -eq 0 ] || { echo "FAIL: loadgen reported errors"; exit 1; }

echo "$out" | grep -q '^verify .* ok$' || { echo "FAIL: update-loss verification missing or failed"; echo "$out"; exit 1; }
summary=$(echo "$out" | grep '^summary ')
qps=$(echo "$summary" | sed -n 's/.*qps=\([0-9.]*\).*/\1/p')
p99=$(echo "$summary" | sed -n 's/.*p99_us=\([0-9]*\).*/\1/p')
[ -n "$qps" ] && [ -n "$p99" ] || { echo "FAIL: no summary"; exit 1; }

fail=0
awk -v q="$qps" -v m="$MIN_QPS" 'BEGIN{exit !(q+0 >= m+0)}' && echo "  ok   qps $qps >= $MIN_QPS" || { echo "  FAIL qps $qps < $MIN_QPS"; fail=1; }
[ "$p99" -le "$MAX_P99_US" ] && echo "  ok   p99 ${p99}us <= ${MAX_P99_US}us" || { echo "  FAIL p99 ${p99}us > ${MAX_P99_US}us"; fail=1; }

mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
wait "$SRV" 2>/dev/null; SRV=""
[ "$fail" -eq 0 ] && echo "PASS: load gate" || echo "FAIL: load gate"
exit "$fail"
