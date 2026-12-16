#!/usr/bin/env bash
# Built-in JSON log rotation verification (time-based + size-based + retention).
# Usage: tests/log_rotation_test.sh [port]
set -uo pipefail
PORT="${1:-3393}"
HOST=127.0.0.1
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
[ -x "$BIN" ] || (cd "$ROOT" && cargo build --release --locked)
TMP="$(mktemp -d)"
SRV=""
PASS=0
FAIL=0
pass(){ PASS=$((PASS+1)); echo "  ok   $1"; }
fail(){ FAIL=$((FAIL+1)); echo "  FAIL $1 ${2:-}"; }
cleanup(){
  if [ -n "$SRV" ]; then kill "$SRV" 2>/dev/null || true; wait "$SRV" 2>/dev/null || true; fi
  rm -rf "$TMP"
}
trap cleanup EXIT
wait_ready(){
  for _ in $(seq 1 100); do
    timeout 5 mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}
stop_srv(){
  if [ -n "$SRV" ]; then
    timeout 5 mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
    wait "$SRV" 2>/dev/null || true
    SRV=""
    sleep 0.3
  fi
}
trigger_error(){
  timeout 10 mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT * FROM missing_log_$1" >/dev/null 2>&1 || true
  sleep 0.05
}

echo "== built-in log rotation: size + time =="

# 1) Size-based rotation with retention (keep 2 rotated files).
D1="$TMP/size"
mkdir -p "$D1"
"$BIN" --host "$HOST" --port "$PORT" --storage memory \
  --log-file "$D1/error.log" --log-max-size 900 --log-rotate-secs 0 --log-keep-files 2 \
  >"$D1/console.out" 2>"$D1/console.err" &
SRV=$!
if ! wait_ready; then
  fail "server starts (size rotation)" "$(cat "$D1/console.err" 2>/dev/null)"
else
  pass "server starts (size rotation)"
  for i in $(seq 1 10); do trigger_error "size_$i"; done
  stop_srv
  archives=$(find "$D1" -maxdepth 1 -type f -name 'error-*.log' | wc -l | tr -d ' ')
  [ "$archives" -eq 2 ] && pass "size rotation creates and retains 2 rotated files" \
    || fail "size retention" "expected 2 archives, got $archives: $(ls "$D1")"
  active="$D1/error.log"
  [ -s "$active" ] && pass "active size-rotated log exists and is non-empty" \
    || fail "active log missing/empty"
  grep -q '"event":"query_error"' "$active" && pass "active log contains JSON query_error" \
    || fail "active log JSON missing"
  first_archive=$(find "$D1" -maxdepth 1 -type f -name 'error-*.log' | sort | head -1)
  grep -q '"event":"query_error"' "$first_archive" && pass "rotated log contains JSON query_error" \
    || fail "rotated log JSON missing"
  grep -q '"code":1146' "$first_archive" && pass "rotated log preserves error fields" \
    || fail "rotated log error fields missing"
  bytes=$(wc -c < "$active" | tr -d ' ')
  [ "$bytes" -le 1200 ] && pass "size rotation bounds active file ($bytes bytes)" \
    || fail "active log exceeded size bound" "got $bytes bytes"
fi

# 2) Time-based rotation (size disabled, interval 1s) and legacy hashes.
D2="$TMP/time"
mkdir -p "$D2"
"$BIN" --host "$HOST" --port "$PORT" --storage memory \
  --log-file "$D2/time.log" --log-max-size 0 --log-rotate-secs 1 --log-keep-files 3 \
  >"$D2/console.out" 2>"$D2/console.err" &
SRV=$!
if ! wait_ready; then
  fail "server starts (time rotation)" "$(cat "$D2/console.err" 2>/dev/null)"
else
  pass "server starts (time rotation)"
  trigger_error "time_a"
  sleep 1.2
  trigger_error "time_b"
  stop_srv
  tarchives=$(find "$D2" -maxdepth 1 -type f -name 'time-*.log' | wc -l | tr -d ' ')
  [ "$tarchives" -ge 1 ] && pass "time rotation names rotated file with timestamp ($tarchives)" \
    || fail "time rotation did not create rotated file" "$(ls "$D2")"
  tfirst=$(find "$D2" -maxdepth 1 -type f -name 'time-*.log' | sort | head -1)
  grep -q '"event":"query_error"' "$tfirst" && pass "time-rotated file contains JSON query_error" \
    || fail "time-rotated JSON missing"
  grep -q '"event":"query_error"' "$D2/time.log" && pass "new active file contains post-rotation JSON" \
    || fail "post-rotation active log JSON missing"
  [ "$(basename "$tfirst")" != "time.log" ] && grep -Eq '^time-[0-9]{8}-[0-9]{6}-[0-9]{3}\.log$' "$(dirname "$tfirst")/$(basename "$tfirst")" 2>/dev/null \
    || true
  if echo "$(basename "$tfirst")" | grep -Eq '^time-[0-9]{8}-[0-9]{6}-[0-9]{3}\.log$'; then
    pass "rotated filename follows time-size format"
  else
    fail "rotated filename format" "got $(basename "$tfirst")"
  fi
fi

echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
