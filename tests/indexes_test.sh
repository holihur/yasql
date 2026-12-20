#!/usr/bin/env bash
# Real-client gate for secondary indexes, EXPLAIN/rows_scanned and
# ONLY_FULL_GROUP_BY.
set -uo pipefail
PORT="${1:-3388}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
LOG="$(mktemp -t yasql-indexes.XXXXXX.log)"
SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -f "$LOG"
}
trap cleanup EXIT

python3 - <<'PY' >/dev/null 2>&1 || { echo "SKIP: python mysql.connector not installed"; exit 0; }
import mysql.connector
PY

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

"$BIN" --host "$HOST" --port "$PORT" --storage memory >>"$LOG" 2>&1 &
SRV=$!
ready=0
for _ in $(seq 1 100); do
    if mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 0.1
done
if [ "$ready" -ne 1 ]; then
    echo "server failed to start"
    cat "$LOG"
    exit 1
fi

python3 "$ROOT/tests/indexes_interop.py" "$PORT" || { cat "$LOG"; exit 1; }

kill -TERM "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
RC=$?
SRV=""
if [ "$RC" -ne 0 ]; then
    echo "FAIL: graceful shutdown exit code $RC"
    exit 1
fi
echo "== indexes + optimizer + ONLY_FULL_GROUP_BY gate passed =="
