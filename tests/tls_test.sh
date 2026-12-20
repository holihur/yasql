#!/usr/bin/env bash
# TLS handshake drill: rustls TLS 1.2/1.3 serves real mysql clients while
# plaintext (--skip-ssl) connections keep working.
set -uo pipefail
PORT="${1:-3332}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
CLIENT="${MYSQL_CLIENT:-mysql}"
TMP="$(mktemp -d)"
LOG="$TMP/server.log"; CERT="$TMP/cert.pem"; KEY="$TMP/key.pem"
PASS=0; FAIL=0; SRV=""
pass() { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
fail() { FAIL=$((FAIL+1)); printf '  FAIL %s\n       %s\n' "$1" "${2:-}"; }
eq() { if [ "$2" = "$3" ]; then pass "$1"; else fail "$1" "expected [$2] got [$3]"; fi; }
cleanup() {
    [ -n "$SRV" ] && kill -9 "$SRV" 2>/dev/null
    rm -rf "$TMP"
}
trap cleanup EXIT
command -v "$CLIENT" >/dev/null 2>&1 || { echo "SKIP: no mysql client"; exit 0; }
command -v openssl >/dev/null 2>&1 || { echo "SKIP: no openssl"; exit 0; }
echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || exit 1
fi
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -keyout "$KEY" -out "$CERT" -subj "/CN=localhost" >/dev/null 2>&1 \
    || { echo "FAIL: openssl cert generation"; exit 1; }
"$BIN" --host "$HOST" --port "$PORT" --storage memory \
    --tls-cert "$CERT" --tls-key "$KEY" >>"$LOG" 2>&1 &
SRV=$!
ready=0
for _ in $(seq 1 100); do
    if "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
        ready=1; break
    fi
    sleep 0.1
done
[ "$ready" -eq 1 ] || { echo "server failed:"; cat "$LOG"; exit 1; }
plain=$("$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -N -e "SELECT 'plain-ok'" 2>&1)
eq "plaintext SELECT works" "plain-ok" "$plain"
tls=$("$CLIENT" -h "$HOST" -P "$PORT" -u root --ssl --skip-ssl-verify-server-cert \
      --batch -N -e "SELECT 'tls-ok'" 2>&1)
eq "TLS handshake + SELECT works" "tls-ok" "$tls"
cipher=$("$CLIENT" -h "$HOST" -P "$PORT" -u root --ssl --ssl-ca="$CERT" -e "STATUS" 2>&1 \
      | grep -i "SSL:" | head -1)
if echo "$cipher" | grep -q "Cipher in use is TLS"; then
    pass "TLS cipher negotiated (${cipher#*Cipher in use is })"
else
    fail "TLS cipher negotiated" "$cipher"
fi
if grep -q "tls: enabled" "$LOG"; then pass "server reports tls enabled"; else fail "server reports tls enabled" "$(cat "$LOG")"; fi
"$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
wait "$SRV" 2>/dev/null
eq "shutdown exit code" "0" "$?"
SRV=""
echo
echo "== summary: $PASS passed, $FAIL failed =="
[ "$FAIL" -eq 0 ]
