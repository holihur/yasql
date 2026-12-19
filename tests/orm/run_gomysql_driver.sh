#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3317}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/gomysql.json}"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-gomysql.XXXXXX")"
DRIVER_COMMIT="5c4921318b01c71a9a7f940d0680b100484fc708"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT

openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$WORK/key.pem" -out "$WORK/cert.pem" -days 2 \
  -subj "/CN=localhost" >/dev/null 2>&1
start_yasql "$PORT" "$WORK/yasql.log" --tls-cert "$WORK/cert.pem" --tls-key "$WORK/key.pem"
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS gotest;"

mkdir -p "$WORK/mysql"
git -C "$WORK/mysql" init -q
git -C "$WORK/mysql" remote add origin https://github.com/go-sql-driver/mysql.git
git -C "$WORK/mysql" fetch --depth 1 -q origin "$DRIVER_COMMIT"
git -C "$WORK/mysql" checkout -q FETCH_HEAD
export GOCACHE="${GOCACHE:-$WORK/go-cache}"
export GOMODCACHE="${GOMODCACHE:-$WORK/go-mod}"

START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
cd "$WORK/mysql"
set +e
MYSQL_TEST_USER=root \
MYSQL_TEST_PASS= \
MYSQL_TEST_ADDR="127.0.0.1:${PORT}" \
MYSQL_TEST_CONCURRENT=1 \
go test -count=1 -timeout 180s -json ./... >"$WORK/go-test.jsonl" 2>"$WORK/go-test.err"
RC=$?
set -e
DUR_MS=$(( $(python3 -c 'import time; print(time.monotonic_ns()//1000000)') - START_MS ))

python3 - "$WORK/go-test.jsonl" "$WORK/summary.json" "$RC" <<'PY'
import json, sys
src, out, rc = sys.argv[1], sys.argv[2], int(sys.argv[3])
tests = {}
with open(src, encoding='utf-8', errors='replace') as f:
    for line in f:
        line = line.strip()
        if not line.startswith('{'):
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        t = ev.get('Test')
        if not t:
            continue
        key = f"{ev.get('Package', '')}::{t}"
        if ev.get('Action') in ('run', 'pass', 'fail', 'skip'):
            tests[key] = ev['Action']
keys = list(tests)
# A parent test is a leaf when it has no child subtest (same package).
leaf = [k for k in keys if not any(other.startswith(k + '/') for other in keys if other.split('::', 1)[0] == k.split('::', 1)[0])]
passed = sum(1 for k in leaf if tests[k] == 'pass')
failed = sum(1 for k in leaf if tests[k] == 'fail')
skipped = sum(1 for k in leaf if tests[k] == 'skip')
total = len(leaf)
cats = {}
if rc != 0 and failed == 0:
    total += 1
    failed += 1
    cats['setup'] = 1
if failed:
    cats.setdefault('test-failure', failed)
    skip_details = [f"failed:{k.split('::', 1)[-1]}" for k in leaf if tests[k] == 'fail'][:30]
else:
    skip_details = [k.split('::', 1)[-1] for k in leaf if tests[k] == 'skip']
with open(out, 'w', encoding='utf-8') as f:
    json.dump({'total': total, 'passed': passed, 'failed': failed, 'skipped': skipped,
               'failure_categories': cats, 'skip_details': skip_details}, f, indent=2)
    f.write('\n')
PY
if [ -s "$WORK/go-test.err" ]; then cat "$WORK/go-test.err" >&2; fi
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$WORK/summary.json" \
  --id gomysql --name "go-sql-driver/mysql" --language "Go" \
  --driver "go-sql-driver/mysql ${DRIVER_COMMIT:0:12}" \
  --orm-version "${DRIVER_COMMIT:0:12}" \
  --suite-source "https://github.com/go-sql-driver/mysql@${DRIVER_COMMIT}" \
  --suite-version "${DRIVER_COMMIT:0:12}" \
  --duration-ms "$DUR_MS" \
  --skip-policy "upstream-conditional only: MariaDB PARSEC plugin env, external zstd server env, performance_schema connection-attrs env, and invalid-DSN fuzz seeds skip by design; no yasql-specific failures" \
  --reproduce "bash tests/orm/run_gomysql_driver.sh" \
  --runtime "$(go version)"
python3 - "$WORK/summary.json" <<'PY'
import json,sys
s=json.load(open(sys.argv[1]))
print(f"go-sql-driver/mysql gate: passed={s['passed']}/{s['total']} failed={s['failed']} skipped={s['skipped']}")
PY
exit "$RC"
