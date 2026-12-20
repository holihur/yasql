#!/usr/bin/env bash
# Daemon mode + systemd user unit install/uninstall lifecycle regression.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${YASQL_BIN:-$ROOT/target/release/yasql}"
case "$BIN" in
    /*) ;;
    *) BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")" ;;
esac
SERVICE="$ROOT/scripts/yasql-service.sh"
WORK="$(mktemp -d -t yasql-daemon.XXXXXX)"
PID=""
cleanup() {
    if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
        kill -TERM "$PID" 2>/dev/null || true
        for _ in $(seq 1 50); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
        kill -9 "$PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

FAIL=0
PASS=0
pass() { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
fail() { printf '  FAIL %s: %s\n' "$1" "${2:-}"; FAIL=$((FAIL + 1)); }
assert_eq() { if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected [$2] got [$3]"; fi; }

[ -x "$BIN" ] || { echo "SKIP: missing executable $BIN"; exit 0; }
PORT="$(python3 - <<'PY'
import socket
s=socket.socket(); s.bind(('127.0.0.1',0)); print(s.getsockname()[1]); s.close()
PY
)"
PIDFILE="$WORK/yasql.pid"
LOGFILE="$WORK/yasql.log"

echo "== daemon detach / pid file / graceful stop =="
out=$("$BIN" --daemon --host 127.0.0.1 --port "$PORT" --storage memory --pid-file "$PIDFILE" --log-file "$LOGFILE" 2>&1)
rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q 'started in background'; then
    pass "daemon parent returned after startup"
else
    fail "daemon parent returned after startup" "rc=$rc out=$out"
fi
if [ -s "$PIDFILE" ]; then
    PID="$(tr -d '[:space:]' < "$PIDFILE")"
    if [ -n "$PID" ] && [ -d "/proc/$PID" ]; then
        pass "daemon pid file + live background process ($PID)"
    else
        fail "daemon pid file + live background process" "pid=$PID"
    fi
else
    fail "daemon pid file + live background process" "missing $PIDFILE"
fi
if [ -n "$PID" ]; then
    if command -v mysql >/dev/null 2>&1; then
        got="$(mysql -h 127.0.0.1 -P "$PORT" -u root --skip-ssl --batch -N -e 'SELECT 1' 2>/dev/null)"
        assert_eq "daemon accepts MySQL client connection" "1" "$got"
    else
        echo "  note mysql client unavailable; skipping daemon query check"
    fi
    # A second daemon on the same pid file must refuse to start.
    if "$BIN" --daemon --host 127.0.0.1 --port "$PORT" --storage memory --pid-file "$PIDFILE" >/dev/null 2>&1; then
        fail "duplicate daemon rejected" "second launch succeeded"
    else
        pass "duplicate daemon rejected"
    fi
    kill -TERM "$PID" 2>/dev/null || true
    stopped=0
    for _ in $(seq 1 100); do
        if ! kill -0 "$PID" 2>/dev/null; then stopped=1; break; fi
        sleep 0.1
    done
    assert_eq "daemon stopped on SIGTERM" "1" "$stopped"
    if [ ! -e "$PIDFILE" ]; then pass "pid file removed on graceful shutdown"; else fail "pid file removed on graceful shutdown" "$PIDFILE still exists"; fi
    PID=""
fi

echo "== systemd unit install / uninstall =="
UNITDIR="$WORK/units"
DATADIR="$WORK/service-data"
if "$SERVICE" install --scope user --unit-dir "$UNITDIR" --bin "$BIN" --data-dir "$DATADIR" --port 3399 --redis-port 6399 --no-start >"$WORK/install.out" 2>&1; then
    pass "service script install --no-start"
else
    fail "service script install --no-start" "$(cat "$WORK/install.out")"
fi
UNIT="$UNITDIR/yasql.service"
if [ -f "$UNIT" ]; then pass "unit file written"; else fail "unit file written" "missing $UNIT"; fi
if grep -q '^Type=simple$' "$UNIT" && grep -q '^Restart=on-failure$' "$UNIT" && grep -q '^WantedBy=default.target$' "$UNIT"; then
    pass "unit content basic fields"
else
    fail "unit content basic fields" "$(cat "$UNIT" 2>/dev/null)"
fi
if grep -qF "ExecStart=\"$BIN\"" "$UNIT" && grep -qF '"--storage" "wal"' "$UNIT" && grep -qF '"--data-dir" "'"$DATADIR"'"' "$UNIT" && grep -qF '"--redis-port" "6399"' "$UNIT"; then
    pass "ExecStart arguments generated"
else
    fail "ExecStart arguments generated" "$(grep '^ExecStart=' "$UNIT" 2>/dev/null)"
fi
if "$SERVICE" uninstall --scope user --unit-dir "$UNITDIR" --name yasql --no-start >"$WORK/uninstall.out" 2>&1 && [ ! -e "$UNIT" ]; then
    pass "service script uninstall removes unit"
else
    fail "service script uninstall removes unit" "$(cat "$WORK/uninstall.out")"
fi
if "$SERVICE" install --scope user --unit-dir "$UNITDIR" --bin "$BIN" --data-dir "$DATADIR" --dry-run 2>/dev/null | grep -q '^ExecStart='; then
    pass "dry-run prints unit"
else
    fail "dry-run prints unit" "missing ExecStart"
fi

echo
echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
