#!/usr/bin/env bash
# Isolation levels, row locks, deadlock detection and WAL restart drill.
set -uo pipefail
STORAGE="${STORAGE:-wal}"
PORT="${1:-3390}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d -t yasql-iso.XXXXXX)"
LOG="$(mktemp -t yasql-iso.XXXXXX.log)"
SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -rf "$DATA" "$LOG"
}
trap cleanup EXIT

python3 - <<'PY' >/dev/null 2>&1 || { echo "SKIP: python mysql.connector not installed"; exit 0; }
import mysql.connector
PY

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

start() {
    "$BIN" --host "$HOST" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >>"$LOG" 2>&1 &
    SRV=$!
    for _ in $(seq 1 100); do
        if mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

echo "== isolation/locks/concurrency (WAL) =="
start || { echo "server failed to start"; cat "$LOG"; exit 1; }
python3 "$ROOT/tests/isolation_locks_interop.py" "$PORT" full || exit 1

kill -9 "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
SRV=""

echo "== restart from WAL replay =="
start || { echo "server failed to restart"; cat "$LOG"; exit 1; }
python3 "$ROOT/tests/isolation_locks_interop.py" "$PORT" verify_iso || exit 1

kill -TERM "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
RC=$?
SRV=""
if [ "$RC" -ne 0 ]; then
    echo "FAIL: graceful shutdown exit code $RC"
    cat "$LOG"
    exit 1
fi
echo "== isolation/locks/deadlock + WAL restart drill passed =="
