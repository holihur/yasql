#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3314}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/laravel.json}"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-laravel.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS orm_laravel"
mkdir -p "$WORK/app"
cat > "$WORK/app/composer.json" <<'JSON'
{
  "name": "yasql/laravel-gate",
  "type": "project",
  "require": {"php": ">=8.2", "illuminate/database": "^11.0"},
  "config": {"allow-plugins": false}
}
JSON
export COMPOSER_ALLOW_SUPERUSER=1
export COMPOSER_HOME="$WORK/composer-home"
export COMPOSER_CACHE_DIR="$WORK/composer-cache"
composer --working-dir="$WORK/app" install --no-interaction --no-progress --prefer-dist >"$WORK/composer.log" 2>&1 || { cat "$WORK/composer.log"; exit 1; }
LARAVEL_VER=$(python3 - "$WORK/app/vendor/composer/installed.json" <<'PY'
import json,sys
data=json.load(open(sys.argv[1]))
packages=data.get('packages',data) if isinstance(data,dict) else data
for p in packages:
    if p.get('name')=='illuminate/database':
        print(p.get('version','unknown').lstrip('v')); break
else: print('unknown')
PY
)
export ORM_VENDOR="$WORK/app/vendor"
export ORM_PORT="$PORT"
export ORM_SUMMARY="$WORK/summary.json"
START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
set +e
php "$ROOT/tests/orm/laravel_suite.php" --summary "$ORM_SUMMARY" >"$WORK/run.log" 2>&1
RC=$?
set -e
cat "$WORK/run.log"
DUR_MS=$(( $(python3 -c 'import time; print(time.monotonic_ns()//1000000)') - START_MS ))
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$ORM_SUMMARY" \
  --id laravel --name "Laravel Eloquent" --language "PHP" \
  --driver "illuminate/database ${LARAVEL_VER} + PDO MySQL" \
  --orm-version "$LARAVEL_VER" \
  --suite-source "tests/orm/laravel_suite.php" \
  --suite-version "$(sha256sum "$ROOT/tests/orm/laravel_suite.php" | cut -c1-12)" \
  --duration-ms "$DUR_MS" \
  --skip-policy "none: all checks execute against real MySQL protocol with --storage memory" \
  --reproduce "bash tests/orm/run_laravel.sh" \
  --runtime "$(php -r 'echo "php ".PHP_VERSION;')"
exit "$RC"
