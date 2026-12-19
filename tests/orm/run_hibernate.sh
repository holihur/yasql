#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$ROOT/tests/orm/lib.sh"
PORT="${ORM_PORT:-3315}"
OUT="${ORM_REPORT_OUT:-$ROOT/reports/orm_runs/hibernate.json}"
WORK="$(mktemp -d "${RUNNER_TEMP:-/tmp}/orm-hibernate.XXXXXX")"
cleanup() { stop_yasql; rm -rf "$WORK"; }
trap cleanup EXIT
start_yasql "$PORT" "$WORK/yasql.log"
mysql --protocol=tcp -h127.0.0.1 -P"$PORT" -uroot --skip-ssl --batch -e "CREATE DATABASE IF NOT EXISTS orm_hibernate"
cp -R "$ROOT/tests/orm/hibernate" "$WORK/hibernate"
export MAVEN_OPTS="-Duser.home=$WORK/home -Djava.io.tmpdir=$WORK/tmp"
mkdir -p "$WORK/home" "$WORK/tmp"
START_MS=$(python3 -c 'import time; print(time.monotonic_ns()//1000000)')
set +e
mvn -q -f "$WORK/hibernate/pom.xml" -Dmaven.repo.local="$WORK/m2" \
  compile exec:java -Dexec.mainClass=OrmHibernateSuite \
  -Dexec.args="--port $PORT --summary $WORK/summary.json" >"$WORK/run.log" 2>&1
RC=$?
set -e
cat "$WORK/run.log"
DUR_MS=$(( $(python3 -c 'import time; print(time.monotonic_ns()//1000000)') - START_MS ))
python3 "$ROOT/scripts/orm_emit_summary.py" \
  --out "$OUT" --summary "$WORK/summary.json" \
  --id hibernate --name "Hibernate ORM" --language "Java" \
  --driver "Hibernate ORM 6.6.59.Final + mysql-connector-j 9.2.0" \
  --orm-version "6.6.59.Final" \
  --suite-source "tests/orm/hibernate (pom.xml + OrmHibernateSuite.java)" \
  --suite-version "$(sha256sum "$ROOT/tests/orm/hibernate/src/main/java/OrmHibernateSuite.java" | cut -c1-12)" \
  --duration-ms "$DUR_MS" \
  --skip-policy "none: all checks execute against real MySQL protocol with --storage memory" \
  --reproduce "bash tests/orm/run_hibernate.sh" \
  --runtime "openjdk $(java -version 2>&1 | head -1)"
exit "$RC"
