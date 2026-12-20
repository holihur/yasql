#!/usr/bin/env bash
# Graceful shutdown drill.
#
# Proves that `SHUTDOWN` stops the server cleanly:
#   * the process exits with code 0 (not 143 / not killed),
#   * a checkpoint is written (wal folded into snapshot.dat),
#   * all committed rows survive the restart.
#
# Usage: tests/shutdown_test.sh [port]   (default 3331)

set -uo pipefail
STORAGE="${STORAGE:-wal}"

HOST="127.0.0.1"
PORT="${1:-3331}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
CLIENT="${MYSQL_CLIENT:-mysql}"
DATA="$(mktemp -d -t yasql-shutdown.XXXXXX)"
OUT="$(mktemp -t yasql-shutdown.XXXXXX.log)"

PASS=0
FAIL=0
pass() { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
fail() { FAIL=$((FAIL + 1)); printf '  FAIL %s\n       %s\n' "$1" "${2:-}"; }
eq() { if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected [$2] got [$3]"; fi; }

SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -rf "$DATA"
    rm -f "$OUT"
}
trap cleanup EXIT

command -v "$CLIENT" >/dev/null 2>&1 || { echo "SKIP: no mysql client"; exit 0; }

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

start() {
    "$BIN" --host "$HOST" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >>"$OUT" 2>&1 &
    SRV=$!
    for _ in $(seq 1 100); do
        if "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    echo "server did not start:"; tail -20 "$OUT"; return 1
}

M() { timeout 30 "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -N "$@"; }

echo "== start =="
start || exit 1

M -e "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(32))" >/dev/null
values=""
for i in $(seq 1 250); do values="${values}${values:+,}('row-$i')"; done
M -e "INSERT INTO t (v) VALUES $values" >/dev/null
eq "250 rows inserted" "250" "$(M -e "SELECT id FROM t" | wc -l | tr -d ' ')"

echo "== SHUTDOWN =="
out=$(M -e "SHUTDOWN" 2>&1); rc=$?
eq "SHUTDOWN acknowledged" "0" "$rc"
eq "no error text" "" "$out"

# wait for the process to exit on its own
for _ in $(seq 1 100); do
    if ! kill -0 "$SRV" 2>/dev/null; then break; fi
    sleep 0.05
done
wait "$SRV" 2>/dev/null
exit_code=$?
SRV=""
eq "process exit code is 0" "0" "$exit_code"
[ -f "$DATA/snapshot.dat" ] && pass "checkpoint written on shutdown" || fail "checkpoint written on shutdown" "snapshot.dat missing"
eq "wal truncated by checkpoint" "0" "$(stat -c%s "$DATA/wal.log" 2>/dev/null || echo missing)"

echo "== restart =="
start || exit 1
eq "rows survive graceful shutdown" "250" "$(M -e "SELECT id FROM t" | wc -l | tr -d ' ')"
eq "content intact" "row-137" "$(M -e "SELECT v FROM t WHERE id = 137")"
eq "auto-increment continued" "251" "$(M -e "INSERT INTO t (v) VALUES ('after')" >/dev/null; M -e "SELECT id FROM t ORDER BY id DESC LIMIT 1")"

echo "== second shutdown (idempotent) =="
M -e "SHUTDOWN" >/dev/null 2>&1
for _ in $(seq 1 100); do
    if ! kill -0 "$SRV" 2>/dev/null; then break; fi
    sleep 0.05
done
wait "$SRV" 2>/dev/null
eq "second shutdown also exits 0" "0" "$?"
SRV=""

echo "== SIGTERM / SIGINT =="
start || exit 1
M -e "CREATE TABLE sig (id INT PRIMARY KEY, v VARCHAR(8))" >/dev/null
M -e "INSERT INTO sig VALUES (1,'a'),(2,'b')" >/dev/null
kill -TERM "$SRV" 2>/dev/null
for _ in $(seq 1 100); do
    if ! kill -0 "$SRV" 2>/dev/null; then break; fi
    sleep 0.05
done
wait "$SRV" 2>/dev/null
term_code=$?
SRV=""
eq "SIGTERM exit code is 0" "0" "$term_code"
[ -f "$DATA/snapshot.dat" ] && pass "checkpoint written on SIGTERM" || fail "checkpoint written on SIGTERM" "snapshot.dat missing"
start || exit 1
eq "rows survive SIGTERM" "2" "$(M -e "SELECT id FROM sig" | wc -l | tr -d ' ')"

echo
echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
