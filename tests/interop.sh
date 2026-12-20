#!/usr/bin/env bash
# Real-client interop check for yasql using the MariaDB/MySQL command line client.
# Usage: tests/interop.sh [port]   (default 3306, override with PORT=...)
#
# Requires: mysql (or mariadb) client, cargo. Starts its own yasql instance,
# runs a matrix of statements, and asserts both successful output and error
# codes. Exits non-zero on the first failed expectation.

set -uo pipefail

HOST="127.0.0.1"
PORT="${1:-${PORT:-3306}}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${YASQL_BIN:-$ROOT/target/release/yasql}"
LOG="$(mktemp -t yasql-interop.XXXXXX.log)"

CLIENT="${MYSQL_CLIENT:-mysql}"
M() { timeout 20 "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch "$@"; }

PASS=0
FAIL=0
pass() { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
fail() { FAIL=$((FAIL + 1)); printf '  FAIL %s\n       %s\n' "$1" "${2:-}"; }

# assert_eq <label> <expected> <actual>
assert_eq() {
    if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected: [$2] actual: [$3]"; fi
}

# assert_contains <label> <needle> <haystack>
assert_contains() {
    case "$3" in
        *"$2"*) pass "$1" ;;
        *) fail "$1" "missing [$2] in: [$3]" ;;
    esac
}

assert_exit_code() {
    if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected exit $2, got $3"; fi
}

cleanup() {
    if [ -n "${SERVER_PID:-}" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill "$SERVER_PID" 2>/dev/null
        wait "$SERVER_PID" 2>/dev/null
    fi
    rm -f "$LOG"
}
trap cleanup EXIT

command -v "$CLIENT" >/dev/null 2>&1 || { echo "SKIP: no mysql client found"; exit 0; }

echo "== building =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

echo "== starting yasql on $HOST:$PORT =="
"$BIN" --host "$HOST" --port "$PORT" >"$LOG" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 50); do
    if M -e "SELECT 1" >/dev/null 2>&1; then break; fi
    sleep 0.1
done
if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "server failed to start:"; cat "$LOG"; exit 1
fi

echo "== handshake / basic DML (success criterion 2) =="
out=$(M -e "CREATE TABLE t(id INT, name VARCHAR(32)); INSERT INTO t VALUES (1,'a'),(2,'b'); SELECT * FROM t ORDER BY id;")
assert_eq "create+insert+select" "id	name
1	a
2	b" "$out"

out=$(M -e "SELECT id FROM t WHERE name = 'b'")
assert_eq "where filter" "id
2" "$out"

out=$(M -e "UPDATE t SET name = 'bb' WHERE id = 2; SELECT name FROM t WHERE id = 2")
assert_eq "update" "name
bb" "$out"

out=$(M -e "INSERT INTO t VALUES (3,'c'); DELETE FROM t WHERE id = 3; SELECT id FROM t ORDER BY id")
assert_eq "delete" "id
1
2" "$out"

echo "== DDL surface =="
out=$(M -e "CREATE TABLE IF NOT EXISTS auto_inc (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, v VARCHAR(8) NOT NULL); INSERT INTO auto_inc (v) VALUES ('x'),('y'); SELECT id, v FROM auto_inc ORDER BY id")
assert_eq "auto increment column" "id	v
1	x
2	y" "$out"

out=$(M -e "SHOW TABLES")
assert_contains "show tables lists t" "t" "$out"
assert_contains "show tables column name" "Tables_in_yasql" "$out"

out=$(M -e "DESCRIBE t")
assert_contains "describe header" "Field	Type	Null	Key	Default	Extra" "$out"
assert_contains "describe rows" "name	varchar(32)" "$out"

out=$(M -e "SHOW CREATE TABLE t")
assert_contains "show create table" "CREATE TABLE \`t\`" "$out"

out=$(M -e "CREATE DATABASE IF NOT EXISTS shop; USE shop; SELECT DATABASE()")
assert_eq "use database" "DATABASE()
shop" "$out"

echo "== SELECT expressions =="
out=$(M -e "SELECT 1+2 AS three, VERSION() LIKE '8.0%' AS is_v8")
assert_eq "expression select" "three	is_v8
3	1" "$out"

out=$(M -e "SELECT @@version_comment LIMIT 1")
assert_contains "system variable" "yasql" "$out"

out=$(M -e "SELECT id FROM t WHERE id BETWEEN 1 AND 2 AND name IS NOT NULL ORDER BY id DESC LIMIT 1")
assert_eq "between/order/limit" "id
2" "$out"

echo "== error codes and session survival (success criterion 3) =="
err_out=$(M -e "SELECT * FROM missing" 2>&1); code=$?
assert_eq "missing table exit code" 1 "$code"
assert_contains "missing table is 1146" "ERROR 1146 (42S02)" "$err_out"

err_out=$(M -e "SELECT nope FROM t" 2>&1)
assert_contains "unknown column is 1054" "ERROR 1054 (42S22)" "$err_out"

err_out=$(M -e "SELEC 1" 2>&1)
assert_contains "bad syntax is 1064" "ERROR 1064 (42000)" "$err_out"

out=$(printf 'SELECT * FROM missing;\nSELECT nope FROM t;\nSELECT id FROM t ORDER BY id;\n' | timeout 20 "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch --force 2>&1)
assert_contains "session survives 1146" "ERROR 1146" "$out"
assert_contains "session survives 1054" "ERROR 1054" "$out"
assert_contains "session still answers afterwards" "1
2" "$out"

echo "== concurrency (success criterion 5) =="
M -e "CREATE TABLE conc (id INT PRIMARY KEY AUTO_INCREMENT, owner VARCHAR(16))" >/dev/null
conc_pids=()
for i in 1 2 3 4; do
    ( for j in 1 2 3 4 5; do M -e "INSERT INTO conc (owner) VALUES ('c$i')" >/dev/null; done ) &
    conc_pids+=($!)
done
for pid in "${conc_pids[@]}"; do wait "$pid"; done
out=$(M -e "SELECT owner FROM conc ORDER BY id" | tail -n +2 | sort | uniq -c | awk '{print $1" "$2}' | tr '\n' ' ')
assert_eq "20 concurrent inserts from 4 clients" "5 c1 5 c2 5 c3 5 c4 " "$out"

echo "== scalar/aggregate compatibility =="
out=$(M -N -e "SELECT CRC32('123456789'), BIN(10), TO_DAYS('2024-04-15'), MD5('abc'), SHA2('abc', 256), REGEXP_LIKE('abc','a'), JSON_UNQUOTE(JSON_SEARCH('[\"abc\"]','one','abc'))")
expected=$(printf '3421780262\t1010\t739356\t900150983cd24fb0d6963f7d28e17f72\tba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\t1\t$[0]')
assert_eq "scalar/aggregate compatibility functions" "$expected" "$out"

out=$(M -N -e "SELECT LENGTH(COMPRESS(REPEAT('a',1000))), UNCOMPRESSED_LENGTH(COMPRESS(REPEAT('a',1000))), UNCOMPRESS(COMPRESS('thisisastring'))")
assert_eq "compress/uncompress" "$(printf '21\t1000\tthisisastring')" "$out"

M -e "CREATE TABLE fn_agg (i INT); INSERT INTO fn_agg VALUES (1),(2),(3);" >/dev/null
out=$(M -N -e "SELECT i, SUM(i) FROM fn_agg GROUP BY i ORDER BY SUM(i) DESC")
assert_eq "aggregate ORDER BY" "$(printf '3\t3\n2\t2\n1\t1')" "$out"
M -e "DROP TABLE fn_agg" >/dev/null

echo "== prepared / binary protocol (success criterion 4) =="
if python3 -c "import mysql.connector" >/dev/null 2>&1; then
    if python3 "$ROOT/tests/driver_interop.py" "$PORT" >/tmp/yasql-driver.out 2>&1; then
        pass "mysql-connector-python text + prepared statements"
        sed 's/^/       /' /tmp/yasql-driver.out
    else
        fail "mysql-connector-python interop" "$(tail -5 /tmp/yasql-driver.out)"
    fi
else
    echo "  note mysql-connector-python not installed; binary protocol covered by cargo test"
fi

echo
echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
