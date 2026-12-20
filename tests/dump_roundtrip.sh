#!/usr/bin/env bash
# mysqldump export -> import into a fresh instance -> compare (t5 contract).
set -uo pipefail
STORAGE="${STORAGE:-wal}"
A="${1:-3350}"; B="${2:-3351}"; H=127.0.0.1
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"; BIN="$ROOT/target/release/yasql"
DA="$(mktemp -d)"; DB="$(mktemp -d)"; LOG="$(mktemp)"
PASS=0; FAIL=0
pass(){ PASS=$((PASS+1)); echo "  ok   $1"; }; fail(){ FAIL=$((FAIL+1)); echo "  FAIL $1  ${2:-}"; }
eq(){ [ "$2" = "$3" ] && pass "$1" || fail "$1" "expected [$2] got [$3]"; }
SRVA=""; SRVB=""
cleanup(){ for p in "$SRVA" "$SRVB"; do [ -n "$p" ] && kill -9 "$p" 2>/dev/null; done; rm -rf "$DA" "$DB" "$LOG"; }
trap cleanup EXIT
command -v mysqldump >/dev/null || { echo "SKIP: no mysqldump"; exit 0; }
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    (cd "$ROOT" && cargo build --release) || exit 1
fi
wait_ready(){ for _ in $(seq 1 100); do mysql -h $H -P "$1" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && return 0; sleep 0.1; done; return 1; }
"$BIN" --port "$A" --storage "$STORAGE" --data-dir "$DA" >>"$LOG" 2>&1 & SRVA=$!; wait_ready "$A" || { cat "$LOG"; exit 1; }
M="mysql -h $H -P $A -u root --skip-ssl --batch"
$M -e "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16) NOT NULL, price DECIMAL(8,2), d DATE); INSERT INTO t (name, price, d) VALUES ('a',1.25,'2024-01-02'),('b',2.50,NULL);"
timeout 60 mysqldump -h $H -P "$A" -u root --skip-ssl --no-tablespaces --skip-lock-tables yasql > /tmp/yasql-dump.$$ 2>/tmp/yasql-dump.err.$$ \
  && pass "dump exit 0" || fail "dump" "$(cat /tmp/yasql-dump.err.$$)"
"$BIN" --port "$B" --storage "$STORAGE" --data-dir "$DB" >>"$LOG" 2>&1 & SRVB=$!; wait_ready "$B" || exit 1
timeout 60 mysql -h $H -P "$B" -u root --skip-ssl < /tmp/yasql-dump.$$ 2>/tmp/yasql-imp.err.$$ \
  && pass "import exit 0" || fail "import" "$(cat /tmp/yasql-imp.err.$$)"
before=$($M -N -e "SELECT id, name, price, d FROM t ORDER BY id")
after=$(mysql -h $H -P "$B" -u root --skip-ssl --batch -N -e "SELECT id, name, price, d FROM t ORDER BY id")
eq "rows identical after round-trip" "$before" "$after"
eq "row count" "2" "$(echo "$after" | wc -l | tr -d ' ')"
eq "null preserved" "2	b	2.50	NULL" "$(echo "$after" | sed -n '2p')"
rm -f /tmp/yasql-dump.$$ /tmp/yasql-dump.err.$$ /tmp/yasql-imp.err.$$
echo; echo "== summary: $PASS passed, $FAIL failed =="; [ "$FAIL" -eq 0 ]
