#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
if [ -z "${YASQL_BIN:-}" ]; then
  cargo build -q
  export YASQL_BIN="$ROOT/target/debug/yasql"
fi
echo "== Redis 8.0 compatibility gate =="
if cargo tree -p yasql-protocol-redis --edges normal -q | grep -Eq 'yasql-storage-(memory|wal|fast)'; then
  echo "FAIL: Redis protocol crate depends on a concrete storage engine" >&2
  exit 1
fi
echo "  ok   Redis protocol/IR stay behind yasql-storage-api"
python3 tests/redis_compat_gate.py
python3 tests/pg_redis_interop.py
bash tests/redis_asynq_test.sh
echo "PASS: tests/redis_compat_test.sh"
