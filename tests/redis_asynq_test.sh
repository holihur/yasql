#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
if [ -z "${YASQL_BIN:-}" ]; then
  cargo build -q
  export YASQL_BIN="$ROOT/target/debug/yasql"
fi
echo "== asynq v0.25.1 external Go client suite =="
python3 tests/redis_asynq_gate.py
echo "PASS: tests/redis_asynq_test.sh"
