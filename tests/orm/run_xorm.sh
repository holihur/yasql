#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3316}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/xorm.json}"
XORM_COMMIT="f39e5d9bfdb70c435f8649555f224c0fa4f51e54"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-xorm.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
# xorm's TestMain connects to the system `mysql` database to CREATE DATABASE xorm_test.
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS mysql; CREATE DATABASE IF NOT EXISTS xorm_test;"
mkdir -p "$WORK/xorm"
git -C "$WORK/xorm" init -q
git -C "$WORK/xorm" remote add origin https://github.com/go-xorm/xorm.git
git -C "$WORK/xorm" fetch --depth 1 -q origin "$XORM_COMMIT" >"$WORK/clone.log" 2>&1 || { cat "$WORK/clone.log"; exit 1; }
git -C "$WORK/xorm" checkout -q FETCH_HEAD
export GOCACHE="${GOCACHE:-$WORK/go-cache}"
export GOMODCACHE="${GOMODCACHE:-$WORK/go-mod}"
DRIVER_VER=$(awk '$1=="github.com/go-sql-driver/mysql"{print $2; exit}' "$WORK/xorm/go.mod")
START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
cd "$WORK/xorm"
set +e
go test -count=1 -vet=off -timeout 240s -json -db=mysql -conn_str="root:@tcp(127.0.0.1:${PORT})/xorm_test" -show_sql=false >"$WORK/go-test.jsonl" 2>"$WORK/go-test.err"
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
        if t and ev.get('Action') in ('run', 'pass', 'fail', 'skip'):
            tests[t] = ev['Action']
names = list(tests)
leaf = [n for n in names if not any(other.startswith(n + '/') for other in names)]
passed = sum(1 for n in leaf if tests[n] == 'pass')
failed = sum(1 for n in leaf if tests[n] == 'fail')
skipped = sum(1 for n in leaf if tests[n] == 'skip')
total = len(leaf)
cats = {}
skip_details = []
if rc != 0 and failed == 0:
    total += 1
    failed += 1
    cats['setup'] = 1
if failed:
    cats.setdefault('test-failure', failed)
    skip_details = [f"failed:{n}" for n in leaf if tests[n] == 'fail'][:20]
else:
    skip_details = [n for n in leaf if tests[n] == 'skip']
with open(out, 'w', encoding='utf-8') as f:
    json.dump({'total': total, 'passed': passed, 'failed': failed, 'skipped': skipped,
               'failure_categories': cats, 'skip_details': skip_details}, f, indent=2)
    f.write('\n')
PY
if [ -s "$WORK/go-test.err" ]; then cat "$WORK/go-test.err" >&2; fi
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$WORK/summary.json" \
  --id xorm --name XORM --language "Go" \
  --driver "github.com/go-xorm/xorm + go-sql-driver/mysql ${DRIVER_VER}" \
  --orm-version "${XORM_COMMIT:0:12}" \
  --suite-source "https://github.com/go-xorm/xorm@${XORM_COMMIT}" \
  --suite-version "${XORM_COMMIT:0:12}" \
  --duration-ms "$DUR_MS" \
  --skip-policy "none: upstream xorm tests run with -db=mysql (Go vet disabled only because legacy upstream test code fails modern vet)" \
  --reproduce "bash tests/orm/run_xorm.sh" \
  --runtime "$(go version)"
python3 - "$WORK/summary.json" <<'PY'
import json,sys
s=json.load(open(sys.argv[1]))
print(f"XORM ORM gate: passed={s['passed']}/{s['total']} failed={s['failed']} skipped={s['skipped']}")
PY
exit "$RC"
