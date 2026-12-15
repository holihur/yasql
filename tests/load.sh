#!/usr/bin/env bash
# Load gate: 8 writers + 16 readers x 1000 statements over real connections.
# Gates: zero errors, QPS >= MIN_QPS, p99 <= MAX_P99_US.
set -uo pipefail
PORT="${1:-3360}"; HOST=127.0.0.1
MIN_QPS="${MIN_QPS:-2000}"; MAX_P99_US="${MAX_P99_US:-60000}"   # measured: ~2800 QPS / p99 ~28ms on 2 vCPU / 2.25ms fsync
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"; BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d)"; LOG="$(mktemp)"; SRV=""
cleanup(){ [ -n "$SRV" ] && kill -9 "$SRV" 2>/dev/null; rm -rf "$DATA" "$LOG"; }
trap cleanup EXIT
echo "== build =="
( cd "$ROOT" && cargo build --release && cargo build --release --example loadgen ) || exit 1
"$BIN" --host "$HOST" --port "$PORT" --storage wal --data-dir "$DATA" >>"$LOG" 2>&1 & SRV=$!
for _ in $(seq 1 100); do
    mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && break
    sleep 0.1
done
if ! kill -0 "$SRV" 2>/dev/null; then echo "server failed:"; cat "$LOG"; exit 1; fi

out=$("$ROOT/target/release/examples/loadgen" --host "$HOST" --port "$PORT" \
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
