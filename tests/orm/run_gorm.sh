#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3311}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/gorm.json}"
GORM_COMMIT="ead4e04ba7c6a49654649131e587133b1d9f3eca"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-gorm.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS gorm"
mkdir -p "$WORK/gorm"
git -C "$WORK/gorm" init -q
git -C "$WORK/gorm" remote add origin https://github.com/go-gorm/gorm.git
git -C "$WORK/gorm" fetch --depth 1 -q origin "$GORM_COMMIT" >"$WORK/clone.log" 2>&1 || { cat "$WORK/clone.log"; exit 1; }
git -C "$WORK/gorm" checkout -q FETCH_HEAD
export GOCACHE="${GOCACHE:-$WORK/go-cache}"
export GOMODCACHE="${GOMODCACHE:-$WORK/go-mod}"
export PATH="$PATH:$(dirname "$(command -v go 2>/dev/null || echo /usr/local/go/bin/go)")"
cd "$WORK/gorm/tests"
# dependencies live only in the ephemeral work directory
if [ "${GOMODCACHE}" = "$WORK/go-mod" ]; then :; fi
go mod tidy >"$WORK/tidy.log" 2>&1 || { cat "$WORK/tidy.log"; exit 1; }
DRIVER_VER=$(awk '$1=="gorm.io/driver/mysql"{print $2; exit}' go.mod)
export GORM_DIALECT=mysql
export GORM_DSN="root:@tcp(127.0.0.1:${PORT})/gorm?charset=utf8&parseTime=True&loc=Local"
START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
set +e
go test -count=1 -timeout 15m -json ./... >"$WORK/go-test.jsonl" 2>"$WORK/go-test.err"
RC=$?
set -e
DUR_MS=$(( $(python3 -c 'import time; print(time.monotonic_ns()//1000000)') - START_MS ))
python3 - "$WORK/go-test.jsonl" "$WORK/summary.json" "$RC" <<'PY'
import json, sys
src, out, rc = sys.argv[1], sys.argv[2], int(sys.argv[3])
tests = {}
outputs = {}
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
        if t:
            a = ev.get('Action')
            if a in ('run', 'pass', 'fail', 'skip'):
                tests[t] = a
            if ev.get('Output'):
                outputs.setdefault(t, []).append(ev['Output'])
# Leaf tests only (exclude parent containers with subtests).
names = list(tests)
leaf = [n for n in names if not any(other.startswith(n + '/') for other in names)]
passed = sum(1 for n in leaf if tests[n] == 'pass')
failed = sum(1 for n in leaf if tests[n] == 'fail')
skipped = sum(1 for n in leaf if tests[n] == 'skip')
total = len(leaf)
cats = {}
skip_details = []
if rc != 0 and failed == 0:
    # Build/setup failure or a failure event before a test name existed.
    total += 1
    failed += 1
    cats['setup'] = 1
if failed:
    cats.setdefault('test-failure', failed)
    failing = [n for n in leaf if tests[n] == 'fail'][:20]
    skip_details = [f"failed:{n}" for n in failing]
    for n in failing:
        print(f"FAIL {n}", file=sys.stderr)
        tail = outputs.get(n, [])[-30:]
        if tail:
            print("".join(tail), file=sys.stderr)
else:
    skip_details = [n for n in leaf if tests[n] == 'skip']
summary = {
    'total': total,
    'passed': passed,
    'failed': failed,
    'skipped': skipped,
    'failure_categories': cats,
    'skip_details': skip_details,
}
with open(out, 'w', encoding='utf-8') as f:
    json.dump(summary, f, indent=2)
    f.write('\n')
PY
if [ -s "$WORK/go-test.err" ]; then cat "$WORK/go-test.err" >&2; fi
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$WORK/summary.json" \
  --id gorm --name GORM --language "Go" \
  --driver "gorm.io/driver/mysql ${DRIVER_VER} + go-sql-driver/mysql" \
  --orm-version "${GORM_COMMIT:0:12}" \
  --suite-source "https://github.com/go-gorm/gorm@${GORM_COMMIT}" \
  --suite-version "${GORM_COMMIT:0:12}" \
  --duration-ms "$DUR_MS" \
  --skip-policy "Upstream GORM dialect/test guards only (non-MySQL backend tests plus upstream MySQL-specific skips for unique-key matching semantics in TestManyToManyWithCustomizedForeignKeys2 and TestManyToManyPreloadWithMultiPrimaryKeys); all remaining MySQL-targeted tests execute without yasql skips." \
  --reproduce "bash tests/orm/run_gorm.sh" \
  --runtime "$(go version)"
python3 - "$WORK/summary.json" <<'PY'
import json,sys
s=json.load(open(sys.argv[1]))
print(f"GORM ORM gate: passed={s['passed']}/{s['total']} failed={s['failed']} skipped={s['skipped']}")
PY
exit "$RC"
