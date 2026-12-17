#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
if [ -z "${YASQL_BIN:-}" ]; then
  cargo build -q
  export YASQL_BIN="$ROOT/target/debug/yasql"
fi
python3 tests/pg_redis_interop.py
