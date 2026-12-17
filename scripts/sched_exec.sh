#!/usr/bin/env bash
# Execute a command under SCHED_RR when permitted, otherwise run normally.
# YASQL_FORCE_NO_SCHED=1 forces the fallback path (used by regression tests).
set -euo pipefail
if [ "${YASQL_FORCE_NO_SCHED:-0}" != "1" ] \
    && command -v chrt >/dev/null 2>&1 \
    && chrt -r 1 true >/dev/null 2>&1; then
    exec chrt -r 1 "$@"
fi
exec "$@"
