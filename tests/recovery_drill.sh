#!/usr/bin/env bash
# Crash-recovery drill for the WAL storage engine.
#
# Proves the durability contract of `--storage wal`:
#   1. rows acknowledged before `kill -9` survive the restart,
#   2. a torn / garbage tail in wal.log is detected and truncated,
#   3. the recovered engine keeps its schema, data and auto-increment counter.
#
# Usage: tests/recovery_drill.sh [port]     (default 3307)
# Exits non-zero on the first failed expectation.

set -uo pipefail
STORAGE="${STORAGE:-wal}"

HOST="127.0.0.1"
PORT="${1:-${PORT:-3307}}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
CLIENT="${MYSQL_CLIENT:-mysql}"
LOG="$(mktemp -t yasql-drill.XXXXXX.log)"
DATA="$(mktemp -d -t yasql-data.XXXXXX)"

PASS=0
FAIL=0
pass() { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
fail() { FAIL=$((FAIL + 1)); printf '  FAIL %s\n       %s\n' "$1" "${2:-}"; }

eq() { if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected [$2] got [$3]"; fi; }

M() { timeout 30 "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -N "$@"; }

SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -rf "$DATA"
    rm -f "$LOG"
}
trap cleanup EXIT

command -v "$CLIENT" >/dev/null 2>&1 || { echo "SKIP: no mysql client"; exit 0; }

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

wait_ready() {
    for _ in $(seq 1 100); do
        if M -e "SELECT 1" >/dev/null 2>&1; then return 0; fi
        if ! kill -0 "$SRV" 2>/dev/null; then
            echo "server exited during startup:"; tail -20 "$LOG"; return 1
        fi
        sleep 0.1
    done
    echo "server did not become ready:"; tail -20 "$LOG"; return 1
}

start_server() {
    "$BIN" --host "$HOST" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >>"$LOG" 2>&1 &
    SRV=$!
    wait_ready
}

kill_hard() {
    kill -9 "$SRV" 2>/dev/null
    wait "$SRV" 2>/dev/null
    SRV=""
}

row_count() { M -e "SELECT id FROM t" | wc -l | tr -d ' '; }

echo "== round 1: data must survive kill -9 =="
[ -d "$DATA" ] || mkdir -p "$DATA"
start_server || exit 1

M -e "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(64), score DOUBLE)" >/dev/null || fail "create table" "DDL failed"
values=""
for i in $(seq 1 200); do
    values="${values}${values:+,}('row-$i', $i.5)"
done
M -e "INSERT INTO t (name, score) VALUES $values" >/dev/null || fail "insert 200 rows" "insert failed"
eq "200 rows visible before crash" "200" "$(row_count)"
eq "auto-increment reached 200" "200" "$(M -e "SELECT id FROM t ORDER BY id DESC LIMIT 1")"

kill_hard
start_server || exit 1

eq "200 rows after kill -9 + restart" "200" "$(row_count)"
eq "first id preserved" "1" "$(M -e "SELECT id FROM t ORDER BY id LIMIT 1")"
eq "last id preserved" "200" "$(M -e "SELECT id FROM t ORDER BY id DESC LIMIT 1")"
eq "row content preserved" "row-137" "$(M -e "SELECT name FROM t WHERE id = 137")"
eq "schema preserved" "t" "$(M -e "SHOW TABLES" | head -1)"
eq "auto-increment counter preserved" "201" "$(M -e "INSERT INTO t (name) VALUES ('after-crash')" >/dev/null; M -e "SELECT id FROM t ORDER BY id DESC LIMIT 1")"

echo "== round 2: torn tail must be truncated =="
kill_hard
# simulate a crash in the middle of a write: a garbage suffix and a cut record
printf '\x00\x01\x02garbage-beyond-the-last-commit' >>"$DATA/wal.log"
head -c 17 /dev/urandom >>"$DATA/wal.log"
before_bytes=$(stat -c%s "$DATA/wal.log")
start_server || exit 1
after_bytes=$(stat -c%s "$DATA/wal.log")

eq "201 rows survive a torn tail" "201" "$(row_count)"
if [ "$after_bytes" -lt "$before_bytes" ]; then
    pass "torn tail truncated ($before_bytes -> $after_bytes bytes)"
else
    fail "torn tail truncation" "log did not shrink: $before_bytes -> $after_bytes"
fi

echo "== round 3: further commits survive another crash =="
values=""
for i in $(seq 1 50); do
    values="${values}${values:+,}('more-$i', $i.25)"
done
M -e "INSERT INTO t (name, score) VALUES $values" >/dev/null || fail "insert 50 more" "insert failed"
kill_hard
start_server || exit 1
eq "251 rows after second crash" "251" "$(row_count)"
eq "newest row visible" "more-50" "$(M -e "SELECT name FROM t WHERE id = 251")"
# graceful SIGTERM handling (checkpoint on shutdown) lands with t5-ops
kill_hard

echo
echo "== files in data dir =="
ls -l "$DATA" | sed 's/^/  /'
echo
echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
