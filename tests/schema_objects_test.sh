#!/usr/bin/env bash
# Views / triggers / stored routines interop and WAL crash-recovery drill.
# Starts a WAL server, runs real-client checks, kills the server with SIGKILL
# (no checkpoint/snapshot), restarts on the same data dir and verifies that
# views, triggers and routines were recovered from the WAL.
set -uo pipefail
STORAGE="${STORAGE:-wal}"
PORT="${1:-3385}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d -t yasql-objects.XXXXXX)"
LOG="$(mktemp -t yasql-objects.XXXXXX.log)"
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
        if python3 - "$PORT" <<'PY' 2>/dev/null
import sys, mysql.connector
mysql.connector.connect(host="127.0.0.1", port=int(sys.argv[1]), user="root", password="", ssl_disabled=True).close()
PY
        then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

echo "== setup (WAL) =="
start || { echo "server failed to start"; cat "$LOG"; exit 1; }
python3 "$ROOT/tests/objects_interop.py" "$PORT" setup || exit 1

# simulate crash: kill -9 leaves only the WAL, no snapshot/checkpoint
kill -9 "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
SRV=""

echo "== restart from WAL replay =="
start || { echo "server failed to restart"; cat "$LOG"; exit 1; }
python3 "$ROOT/tests/objects_interop.py" "$PORT" verify || exit 1

kill -TERM "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
RC=$?
SRV=""
if [ "$RC" -ne 0 ]; then
    echo "FAIL: graceful shutdown exit code $RC"
    cat "$LOG"
    exit 1
fi
echo "== schema objects + WAL restart drill passed =="
