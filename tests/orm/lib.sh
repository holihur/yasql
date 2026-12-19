#!/usr/bin/env bash
# Shared helpers for real-client ORM gates. All runtime state is ephemeral.
set -euo pipefail

orm_root() {
    cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd
}

ROOT="${ROOT:-$(orm_root)}"
YASQL_BIN="${YASQL_BIN:-$ROOT/target/release/yasql}"
SRV_PID=""

start_yasql() {
    local port="$1" log="$2"
    shift 2
    if [ ! -x "$YASQL_BIN" ]; then
        echo "yasql binary not found: $YASQL_BIN (run cargo build --release)" >&2
        exit 1
    fi
    "$YASQL_BIN" --host 127.0.0.1 --port "$port" --storage memory "$@" >"$log" 2>&1 &
    SRV_PID=$!
    local ready=0
    for _ in $(seq 1 100); do
        if ! kill -0 "$SRV_PID" 2>/dev/null; then
            echo "yasql exited during startup" >&2
            cat "$log" >&2 || true
            exit 1
        fi
        if mysql --protocol=tcp -h 127.0.0.1 -P "$port" -u root --skip-ssl --batch -N -e "SELECT 1" >/dev/null 2>&1; then
            ready=1
            break
        fi
        sleep 0.1
    done
    if [ "$ready" -ne 1 ]; then
        echo "yasql did not become ready on port $port" >&2
        cat "$log" >&2 || true
        exit 1
    fi
}

stop_yasql() {
    if [ -n "${SRV_PID:-}" ] && kill -0 "$SRV_PID" 2>/dev/null; then
        kill -TERM "$SRV_PID" 2>/dev/null || true
        wait "$SRV_PID" 2>/dev/null || true
    fi
    SRV_PID=""
}
