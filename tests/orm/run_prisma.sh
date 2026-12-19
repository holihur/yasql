#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3313}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/prisma.json}"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-prisma.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS orm_prisma"
mkdir -p "$WORK/app/prisma"
cp "$ROOT/tests/orm/prisma/schema.prisma" "$WORK/app/prisma/schema.prisma"
cat > "$WORK/app/package.json" <<'JSON'
{"name":"yasql-prisma-gate","private":true,"dependencies":{"@prisma/client":"6.19.3"},"devDependencies":{"prisma":"6.19.3"}}
JSON
export npm_config_cache="$WORK/npm-cache"
npm --prefix "$WORK/app" install --no-audit --no-fund --loglevel=error >"$WORK/npm.log" 2>&1 || { cat "$WORK/npm.log"; exit 1; }
export DATABASE_URL="mysql://root@127.0.0.1:${PORT}/orm_prisma"
export PRISMA_BIN="$WORK/app/node_modules/.bin/prisma"
export PRISMA_SCHEMA="$WORK/app/prisma/schema.prisma"
export NODE_PATH="$WORK/app/node_modules"
"$PRISMA_BIN" generate --schema "$PRISMA_SCHEMA" >"$WORK/generate.log" 2>&1 || { cat "$WORK/generate.log"; exit 1; }
START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
set +e
node "$ROOT/tests/orm/prisma_suite.cjs" --summary "$WORK/summary.json" >"$WORK/run.log" 2>&1
RC=$?
set -e
cat "$WORK/run.log"
DUR_MS=$(( $(python3 -c 'import time; print(time.monotonic_ns()//1000000)') - START_MS ))
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$WORK/summary.json" \
  --id prisma --name Prisma --language "Node.js/TypeScript" \
  --driver "Prisma CLI 6.19.3 + @prisma/client 6.19.3 + MySQL query engine" \
  --orm-version "6.19.3" \
  --suite-source "tests/orm/prisma/schema.prisma + tests/orm/prisma_suite.cjs" \
  --suite-version "$(sha256sum "$ROOT/tests/orm/prisma_suite.cjs" | cut -c1-12)" \
  --duration-ms "$DUR_MS" \
  --skip-policy "none: all checks execute against real MySQL protocol with --storage memory" \
  --reproduce "bash tests/orm/run_prisma.sh" \
  --runtime "node $(node -v)"
exit "$RC"
