#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3312}"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-sqlalchemy.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
python3 "$ROOT/tests/orm/sqlalchemy_suite.py" --port "$PORT" --report "${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/sqlalchemy.json}"
