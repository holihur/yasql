#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
PORT="${1:-3411}"
BIN="${YASQL_BIN:-$ROOT/target/release/yasql}"
if [ ! -x "$BIN" ]; then cargo build --release -q; fi
DATA="$(mktemp -d)"
SRV=""
cleanup(){ [ -n "$SRV" ] && kill "$SRV" 2>/dev/null || true; wait "$SRV" 2>/dev/null || true; rm -rf "$DATA"; }
trap cleanup EXIT
start(){
  "$BIN" --host 127.0.0.1 --port "$PORT" --storage wal-fast --data-dir "$DATA" >/tmp/yasql-charset-test.log 2>&1 &
  SRV=$!
  for _ in $(seq 1 100); do
    if mysql -h 127.0.0.1 -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then return 0; fi
    sleep 0.1
  done
  echo "server did not start"; cat /tmp/yasql-charset-test.log; return 1
}
stop(){ kill "$SRV" 2>/dev/null || true; wait "$SRV" 2>/dev/null || true; SRV=""; }
stop_hard(){ kill -9 "$SRV" 2>/dev/null || true; wait "$SRV" 2>/dev/null || true; SRV=""; }
start
YASQL_CHARSET_PORT="$PORT" python3 tests/charset_interop.py full
stop_hard
start
YASQL_CHARSET_PORT="$PORT" python3 tests/charset_interop.py verify
stop
echo "PASS: charset real-client interoperability"
