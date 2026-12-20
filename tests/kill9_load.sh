#!/usr/bin/env bash
# Concurrent crash drill: several writers inserting while the process is
# SIGKILLed. After restart, every id the writers saw acknowledged must exist,
# and the table must be consistent (no partial rows, no corruption).
set -uo pipefail
STORAGE="${STORAGE:-wal}"
PORT="${1:-3370}"; H=127.0.0.1
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"; BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d)"; LOG="$(mktemp)"; ACK="$(mktemp -d)"
PASS=0; FAIL=0
pass(){ PASS=$((PASS+1)); echo "  ok   $1"; }; fail(){ FAIL=$((FAIL+1)); echo "  FAIL $1  ${2:-}"; }
eq(){ [ "$2" = "$3" ] && pass "$1" || fail "$1" "expected [$2] got [$3]"; }
SRV=""
cleanup(){ [ -n "$SRV" ] && kill -9 "$SRV" 2>/dev/null; rm -rf "$DATA" "$ACK" "$LOG"; }
trap cleanup EXIT

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || exit 1
fi

start(){ "$BIN" --host "$H" --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >>"$LOG" 2>&1 & SRV=$!
  for _ in $(seq 1 100); do mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && return 0; sleep 0.1; done
  echo "server failed:"; cat "$LOG"; return 1; }

start || exit 1
mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch \
  -e "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v INT)" >/dev/null

# four writers, each records the ids it was ACKed for
for w in 0 1 2 3; do
  ( id=$((w * 100000 + 1))
    while :; do
      if timeout 10 mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch \
           -e "INSERT INTO t (id, w, v) VALUES ($id, $w, $id)" >/dev/null 2>&1; then
        echo "$id" >> "$ACK/w$w"
        id=$((id + 1))
      else
        break
      fi
    done ) &
done
sleep 1.2
kill -9 "$SRV" 2>/dev/null; wait "$SRV" 2>/dev/null; SRV=""
wait   # writers exit once connections die
acked=$(cat "$ACK"/w* 2>/dev/null | wc -l | tr -d ' ')
[ "$acked" -gt 0 ] && pass "writers were acknowledged $acked times before SIGKILL" \
  || fail "writers were acknowledged before SIGKILL" "acked=$acked"

echo "== restart after SIGKILL =="
start || exit 1
for f in "$ACK"/w*; do
  [ -f "$f" ] || continue
  missing=0
  while read -r id; do
    [ -z "$id" ] && continue
    n=$(mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch -N -e "SELECT id FROM t WHERE id = $id" | wc -l | tr -d ' ')
    [ "$n" = "1" ] || missing=$((missing+1))
  done < "$f"
  [ "$missing" -eq 0 ] && pass "all acknowledged ids present ($(basename "$f"))" \
    || fail "acknowledged ids missing ($(basename "$f"))" "$missing missing"
done

rows=$(mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch -N -e "SELECT id FROM t" | wc -l | tr -d ' ')
[ "$rows" -ge "$acked" ] && pass "table has $rows rows (>= $acked acknowledged)" \
  || fail "row count" "rows=$rows acked=$acked"
bad=$(mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch -N -e "SELECT id FROM t WHERE w IS NULL OR v IS NULL" | wc -l | tr -d ' ')
eq "no partial rows" "0" "$bad"
mysql -h "$H" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
for _ in $(seq 1 100); do kill -0 "$SRV" 2>/dev/null || break; sleep 0.05; done
wait "$SRV" 2>/dev/null; SRV=""

echo; echo "== summary: $PASS passed, $FAIL failed =="; [ "$FAIL" -eq 0 ]
