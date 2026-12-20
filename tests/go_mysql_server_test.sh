#!/usr/bin/env bash
# Real MySQL-protocol gate for the vendored go-mysql-server enginetest/queries
# subset. Enabled cases are every inventory case not listed in manifest.tsv
# (manifest entries are explicit skip/xfail with category + reason).
set -uo pipefail
PORT="${1:-3391}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${YASQL_BIN:-$ROOT/target/release/yasql}"
LOG="$(mktemp -t yasql-gms.XXXXXX.log)"
SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -TERM "$SRV" 2>/dev/null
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
"$BIN" --host "$HOST" --port "$PORT" --storage memory >"$LOG" 2>&1 &
SRV=$!
ready=0
for _ in $(seq 1 100); do
    if python3 - "$PORT" <<'PY' >/dev/null 2>&1
import sys, mysql.connector
mysql.connector.connect(host='127.0.0.1', port=int(sys.argv[1]), user='root', password='', connection_timeout=2, ssl_disabled=True).close()
PY
    then ready=1; break; fi
    sleep 0.1
done
if [ "$ready" -ne 1 ]; then echo "server failed to start"; cat "$LOG"; exit 1; fi
python3 "$ROOT/tests/go_mysql_server/runner.py" "$PORT" --mode gate --manifest "$ROOT/tests/go_mysql_server/manifest.tsv"
RC=$?
if [ "$RC" -ne 0 ]; then cat "$LOG"; exit "$RC"; fi
kill -TERM "$SRV" 2>/dev/null
wait "$SRV"
SRV=""
echo "== go-mysql-server gate passed =="
