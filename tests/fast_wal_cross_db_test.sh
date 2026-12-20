#!/usr/bin/env bash
# Real-client cross-database cache isolation drill (USE and handshake DB).
set -uo pipefail
STORAGE="${STORAGE:-wal-fast}"
PORT="${1:-3401}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d -t yasql-crossdb.XXXXXX)"
LOG="$(mktemp -t yasql-crossdb.XXXXXX.log)"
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

"$BIN" --host "$HOST" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >>"$LOG" 2>&1 &
SRV=$!
for _ in $(seq 1 100); do
    if mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done
kill -0 "$SRV" 2>/dev/null || { echo "server failed to start"; cat "$LOG"; exit 1; }

python3 "$ROOT/tests/cross_db_cache_interop.py" "$PORT" || exit 1
mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
wait "$SRV" 2>/dev/null
echo "== cross-db cache isolation drill passed ($STORAGE) =="
