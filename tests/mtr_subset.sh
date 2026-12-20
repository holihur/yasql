#!/usr/bin/env bash
# Minimal mysql-test (mtr) style runner.
#
# Each `tests/mtr/<name>.test` is a plain SQL script; `<name>.result` is the
# exact expected client output (recorded from a passing run). The runner starts
# a fresh server, feeds every test through the real `mysql` client with
# `--force` (so errors continue, like mtr), normalises volatile bits (line
# numbers) and diffs.
#
#   tests/mtr_subset.sh 3340            # verify (CI gate)
#   MTR_MODE=record tests/mtr_subset.sh 3340
#
# A test can opt out with a first line `# SKIP: <reason>`; skipped tests are
# counted and must stay <= 20% of the suite.
#
# Note: the cases are written in mtr file form but are authored for yasql's
# supported SQL surface (see README "mysql-test 子集"), not copied from the
# upstream MySQL suite.

set -uo pipefail

PORT="${1:-${PORT:-3340}}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
SUITE="$ROOT/tests/mtr"
CLIENT="${MYSQL_CLIENT:-mysql}"
DATA="$(mktemp -d -t yasql-mtr.XXXXXX)"
LOG="$(mktemp -t yasql-mtr.XXXXXX.log)"
TMP="$(mktemp)"
MODE="${MTR_MODE:-verify}"

PASS=0
FAIL=0
SKIP=0
SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -rf "$DATA"
    rm -f "$LOG" "$TMP"
}
trap cleanup EXIT

command -v "$CLIENT" >/dev/null 2>&1 || { echo "SKIP: no mysql client"; exit 0; }

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

start() {
    "$BIN" --host "$HOST" --port "$PORT" --storage memory >>"$LOG" 2>&1 &
    SRV=$!
    for _ in $(seq 1 100); do
        if "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    echo "server failed to start:"; tail -20 "$LOG"; return 1
}

# Normalise output that legitimately varies between runs.
normalize() {
    sed -E \
        -e 's/[[:space:]]+$//' \
        -e '/^WARNING: option --ssl-verify-server-cert is disabled/d' \
        -e 's/at line [0-9]+/at line N/' \
        -e 's/MySQL server version for the right syntax to use near/MySQL server version for the right syntax to use near/' \
        "$1"
}

echo "== start =="
start || exit 1

for test in "$SUITE"/*.test; do
    name="$(basename "$test" .test)"
    result="${test%.test}.result"

    first="$(head -1 "$test")"
    case "$first" in
        "# SKIP:"*)
            reason="${first#\# SKIP: }"
            SKIP=$((SKIP + 1))
            printf '  skip %-28s %s\n' "$name" "$reason"
            continue
            ;;
    esac

    timeout 30 "$CLIENT" -h "$HOST" -P "$PORT" -u root --skip-ssl --batch --force <"$test" >"$TMP" 2>&1
    normalize "$TMP" >"$TMP.norm"

    if [ "$MODE" = "record" ]; then
        cp "$TMP.norm" "$result"
        printf '  rec  %s\n' "$name"
        PASS=$((PASS + 1))
        continue
    fi

    if [ ! -f "$result" ]; then
        FAIL=$((FAIL + 1))
        printf '  FAIL %-28s missing %s\n' "$name" "$(basename "$result")"
        continue
    fi
    if diff -u <(normalize "$result") "$TMP.norm" >"$TMP.diff" 2>&1; then
        PASS=$((PASS + 1))
        printf '  ok   %s\n' "$name"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL %s\n' "$name"
        sed 's/^/       /' "$TMP.diff" | head -12
    fi
done

total=$((PASS + FAIL + SKIP))
echo
printf '== summary: total=%d passed=%d failed=%d skipped=%d (skip %d%%) ==\n' \
    "$total" "$PASS" "$FAIL" "$SKIP" "$(( total > 0 ? SKIP * 100 / total : 0 ))"

if [ "$MODE" = "record" ]; then
    exit 0
fi

# Gate: 100% pass, skips <= 20%
if [ "$FAIL" -ne 0 ]; then
    echo "FAIL: $FAIL test(s) differ"; exit 1
fi
if [ "$total" -gt 0 ] && [ "$(( SKIP * 100 / total ))" -gt 20 ]; then
    echo "FAIL: skip ratio above 20%"; exit 1
fi
if [ "$total" -lt 30 ]; then
    echo "FAIL: suite has $total cases, expected >= 30"; exit 1
fi
echo "PASS: mtr-format suite green"

echo
echo "== official MySQL mysql-test subset =="
python3 "$ROOT/tests/mtr_official.py" "$PORT" "$ROOT/tests/official_mtr" || exit 1
