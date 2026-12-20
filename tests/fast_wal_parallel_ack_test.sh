#!/usr/bin/env bash
# Real-client regression: parallel ACK workers (batch barrier, per-connection
# FIFO), incremental apply+ACK, literal SELECT/zero-copy visitor, CPU affinity
# defaults/opt-out, and scheduler/taskset fallback paths.
set -uo pipefail
PORT="${1:-3403}"
HOST="127.0.0.1"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/yasql"
DATA="$(mktemp -d -t yasql-p-ack.XXXXXX)"
LOG="$(mktemp -t yasql-p-ack.XXXXXX.log)"
SRV=""
cleanup() {
    if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
        kill -9 "$SRV" 2>/dev/null
        wait "$SRV" 2>/dev/null
    fi
    rm -rf "$DATA" "$LOG"
}
trap cleanup EXIT

python3 - <<'PY' >/dev/null 2>&1 || { echo "SKIP: python mysql.connector not installed"; exit 0; }
import mysql.connector
PY

echo "== build =="
if [ "${YASQL_SKIP_BUILD:-0}" != "1" ]; then
    ( cd "$ROOT" && cargo build --release ) || { echo "build failed"; exit 1; }
fi

wait_ready() {
    for _ in $(seq 1 100); do
        mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SELECT 1" >/dev/null 2>&1 && return 0
        if ! kill -0 "$SRV" 2>/dev/null; then
            echo "server exited:"; tail -20 "$LOG"; return 1
        fi
        sleep 0.1
    done
    echo "server did not become ready:"; tail -20 "$LOG"; return 1
}
stop_server() {
    mysql -h "$HOST" -P "$PORT" -u root --skip-ssl --batch -e "SHUTDOWN" >/dev/null 2>&1 || true
    for _ in $(seq 1 100); do kill -0 "$SRV" 2>/dev/null || break; sleep 0.05; done
    wait "$SRV" 2>/dev/null || true
    SRV=""
}

echo "== parallel ACK real-client workload (wal-fast, ACK_WORKERS=2) =="
YASQL_ACK_WORKERS=2 "$BIN" --host "$HOST" --port "$PORT" --storage wal-fast --data-dir "$DATA" >>"$LOG" 2>&1 &
SRV=$!
wait_ready || exit 1

# Verify default CPU affinity: applier CPU0, ack workers CPU1 (when CPUs 0/1 allowed).
if command -v taskset >/dev/null 2>&1 && taskset -c 0 true 2>/dev/null && taskset -c 1 true 2>/dev/null; then
    find_tid() {
        local want="$1" d comm
        for d in /proc/"$SRV"/task/*; do
            comm=$(cat "$d/comm" 2>/dev/null || true)
            case "$comm" in
                "$want"|"$want"*) echo "${d##*/}"; return 0;;
            esac
        done
        return 1
    }
    applier_tid=$(find_tid yasql-fast-wal || true)
    ack_tid=$(find_tid yasql-fast-ack || true)
    if [ -n "$applier_tid" ] && [ -n "$ack_tid" ]; then
        aff_applier=$(taskset -pc "$applier_tid" 2>/dev/null | sed 's/.*: //')
        aff_ack=$(taskset -pc "$ack_tid" 2>/dev/null | sed 's/.*: //')
        [ "$aff_applier" = "0" ] && echo "  ok   applier pinned CPU0" || { echo "  FAIL applier affinity [$aff_applier]"; exit 1; }
        [ "$aff_ack" = "1" ] && echo "  ok   ack worker pinned CPU1" || { echo "  FAIL ack affinity [$aff_ack]"; exit 1; }
    else
        echo "  skip affinity check (threads not discovered)"
    fi
else
    echo "  skip affinity check (taskset/CPUs 0,1 unavailable)"
fi

python3 "$ROOT/tests/fast_wal_parallel_ack_interop.py" "$PORT" || exit 1
stop_server

echo "== affinity opt-out + taskset missing fallback =="
rm -rf "$DATA"; DATA="$(mktemp -d -t yasql-p-ack.XXXXXX)"
YASQL_AFFINITY=0 PATH=/nonexistent "$BIN" --host "$HOST" --port "$PORT" --storage wal-fast --data-dir "$DATA" >>"$LOG" 2>&1 &
SRV=$!
wait_ready || exit 1
if command -v taskset >/dev/null 2>&1 && taskset -c 0 true 2>/dev/null; then
    for d in /proc/"$SRV"/task/*; do
        if [ "$(cat "$d/comm" 2>/dev/null)" = "yasql-fast-wal" ]; then
            aff=$(taskset -pc "${d##*/}" 2>/dev/null | sed 's/.*: //')
            if [ "$aff" = "0" ]; then echo "  FAIL affinity opt-out still pinned to 0"; exit 1; fi
            echo "  ok   affinity opt-out respected (affinity $aff)"
            break
        fi
    done
fi
python3 "$ROOT/tests/fast_wal_parallel_ack_interop.py" "$PORT" || exit 1
stop_server

echo "== reactor handoff disconnect cleanup =="
rm -rf "$DATA"; DATA="$(mktemp -d -t yasql-p-ack.XXXXXX)"
YASQL_WRITER_REACTOR=1 "$BIN" --host "$HOST" --port "$PORT" --storage wal-fast --data-dir "$DATA" >>"$LOG" 2>&1 &
SRV=$!
wait_ready || exit 1
python3 "$ROOT/tests/reactor_cleanup_interop.py" "$PORT" || exit 1
stop_server

echo "== scheduler wrapper fallback =="
YASQL_FORCE_NO_SCHED=1 "$ROOT/scripts/sched_exec.sh" /bin/sh -c 'exit 0' || { echo "  FAIL forced fallback"; exit 1; }
FAKEBIN="$(mktemp -d)"
ln -s "$(command -v bash)" "$FAKEBIN/bash"
PATH="$FAKEBIN" "$ROOT/scripts/sched_exec.sh" /bin/sh -c 'exit 0' || { echo "  FAIL missing-chrt fallback"; exit 1; }
rm -rf "$FAKEBIN"
echo "  ok   SCHED_RR fallback paths"

echo "== fast-wal parallel ACK / affinity / fallback drill passed =="
