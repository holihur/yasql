#!/usr/bin/env bash
# Build an instrumented yasql binary, run Rust tests plus all real-client /
# protocol / recovery gates, then merge their LLVM profiles into lcov.info.
# Must be invoked in an environment where cargo-llvm-cov and llvm-tools exist.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Use cargo-llvm-cov's dedicated target directory (same as `cargo llvm-cov`)
# so objects and profiles are not mixed with ordinary cached build artifacts.
rm -rf target/llvm-cov-target
source <(cargo llvm-cov show-env --sh)
# show-env writes the metadata target dir back; re-apply the isolated dirs
# after sourcing so build, profiles, and `report` all use the same tree.
export CARGO_TARGET_DIR="$ROOT/target/llvm-cov-target"
export CARGO_BUILD_BUILD_DIR="$ROOT/target/llvm-cov-target"
export CARGO_LLVM_COV_TARGET_DIR="$ROOT/target/llvm-cov-target"
export CARGO_LLVM_COV_BUILD_DIR="$ROOT/target/llvm-cov-target"
export LLVM_PROFILE_FILE="$ROOT/target/llvm-cov-target/yasql-%p-%2m.profraw"

echo "== coverage: Rust workspace tests =="
cargo test --workspace --no-run --message-format=json > target/coverage-test-artifacts.jsonl
cargo test --workspace

echo "== coverage: instrumented yasql binary =="
cargo build --locked --bin yasql --message-format=json > target/coverage-bin-artifacts.jsonl
BUILT_BIN="$(python3 -c '
import json
for line in open("target/coverage-bin-artifacts.jsonl", encoding="utf-8"):
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if (msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "yasql"
            and msg.get("executable")):
        print(msg["executable"])
        break
')"
if [ -z "$BUILT_BIN" ] || [ ! -x "$BUILT_BIN" ]; then
    echo "failed to locate instrumented yasql binary" >&2
    exit 1
fi
echo "instrumented binary: $BUILT_BIN"
mkdir -p target/release
cp "$BUILT_BIN" target/release/yasql
export YASQL_BIN="$BUILT_BIN"
export YASQL_SKIP_BUILD=1
export ORM_PLATFORM="${ORM_PLATFORM:-github-actions}"

run_gate() {
    echo "== coverage gate: $* =="
    "$@"
}

run_gate tests/go_mysql_server_test.sh 3391
run_gate tests/pg_redis_test.sh
run_gate tests/interop.sh 3306
run_gate tests/tls_test.sh 3332
run_gate tests/charset_test.sh 3411
run_gate tests/daemon_service_test.sh
run_gate tests/mtr_subset.sh 3340

echo "== coverage gate: driver_interop + sqlalchemy_interop =="
DRV_DATA="$(mktemp -d -t yasql-cov-driver.XXXXXX)"
DRV_LOG="$(mktemp -t yasql-cov-driver.XXXXXX.log)"
./target/release/yasql --port 3360 --storage wal --data-dir "$DRV_DATA" >"$DRV_LOG" 2>&1 &
DRV_PID=$!
cleanup_driver() {
    if [ -n "${DRV_PID:-}" ] && kill -0 "$DRV_PID" 2>/dev/null; then
        kill -TERM "$DRV_PID" 2>/dev/null || true
        wait "$DRV_PID" 2>/dev/null || true
    fi
    rm -rf "$DRV_DATA" "$DRV_LOG"
}
trap cleanup_driver EXIT
ready=0
for _ in $(seq 1 100); do
    if mysql -h 127.0.0.1 -P 3360 -u root -e "SELECT 1" >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 0.1
done
if [ "$ready" -ne 1 ]; then
    echo "coverage driver server failed to start:" >&2
    cat "$DRV_LOG" >&2
    exit 1
fi
python3 tests/driver_interop.py 3360
python3 tests/sqlalchemy_interop.py 3360
mysql -h 127.0.0.1 -P 3360 -u root -e "SHUTDOWN" >/dev/null 2>&1 || true
wait "$DRV_PID" 2>/dev/null || true
DRV_PID=""
rm -rf "$DRV_DATA" "$DRV_LOG"
trap - EXIT

run_gate tests/recovery_drill.sh 3307
run_gate tests/kill9_load.sh 3370
run_gate tests/log_rotation_test.sh 3393
run_gate tests/shutdown_test.sh 3331
run_gate tests/dump_roundtrip.sh 3350 3351
run_gate tests/schema_objects_test.sh 3385
run_gate tests/joins_subquery_test.sh 3386
run_gate tests/foreign_keys_test.sh 3387
run_gate tests/indexes_test.sh 3388
run_gate tests/multidb_permissions_test.sh 3389
run_gate tests/isolation_locks_test.sh 3390

echo "== coverage gate: fast-wal suite =="
STORAGE=wal-fast tests/schema_objects_test.sh 3394
STORAGE=wal-fast tests/recovery_drill.sh 3395
STORAGE=wal-fast tests/kill9_load.sh 3396
STORAGE=wal-fast tests/isolation_locks_test.sh 3397
STORAGE=wal-fast tests/foreign_keys_test.sh 3398
STORAGE=wal-fast tests/multidb_permissions_test.sh 3399
STORAGE=wal-fast tests/shutdown_test.sh 3400
STORAGE=wal-fast tests/fast_wal_cross_db_test.sh 3401
STORAGE=wal tests/fast_wal_cross_db_test.sh 3402
tests/fast_wal_parallel_ack_test.sh 3403

echo "== coverage note: system redis is 8.0.5; skipping redis_differential against 8.0.0 reference =="
run_gate tests/redis_asynq_test.sh

# Weekly external ORM suites are also included when running on main (or when
# explicitly requested locally). Put tool/module caches in a writable shared
# directory so ORM harnesses do not try to delete read-only Go module caches
# during their per-suite cleanup.
if { [ "${GITHUB_EVENT_NAME:-}" = "push" ] && [ "${GITHUB_REF:-}" = "refs/heads/main" ]; } || [ "${COVERAGE_RUN_ORM:-0}" = "1" ]; then
    ORM_TMP="${RUNNER_TEMP:-/tmp}/yasql-coverage-orm"
    rm -rf "$ORM_TMP" 2>/dev/null || true
    mkdir -p "$ORM_TMP"
    export GOCACHE="${GOCACHE:-$ORM_TMP/go-cache}"
    export GOMODCACHE="${GOMODCACHE:-$ORM_TMP/go-mod}"
    export npm_config_cache="${npm_config_cache:-$ORM_TMP/npm-cache}"
    export PIP_CACHE_DIR="${PIP_CACHE_DIR:-$ORM_TMP/pip-cache}"
    export COMPOSER_CACHE_DIR="${COMPOSER_CACHE_DIR:-$ORM_TMP/composer-cache}"
    export COMPOSER_HOME="${COMPOSER_HOME:-$ORM_TMP/composer-home}"
    for suite in run_gorm run_xorm run_gomysql_driver run_sqlalchemy run_prisma run_hibernate run_laravel; do
        echo "== coverage gate: ORM $suite =="
        if ! "tests/orm/${suite}.sh"; then
            echo "WARNING: optional ORM coverage gate ${suite} failed; continuing for this run" >&2
        fi
    done
    chmod -R u+w "$ORM_TMP" 2>/dev/null || true
    rm -rf "$ORM_TMP" 2>/dev/null || true
fi

echo "== coverage: exporting LCOV report =="
python3 - "$YASQL_BIN" > target/coverage-objects.txt <<'PYOBJ'
import json
import os
import sys

built = os.path.realpath(sys.argv[1])
paths = set()
for fn in ("target/coverage-test-artifacts.jsonl", "target/coverage-bin-artifacts.jsonl"):
    with open(fn, encoding="utf-8") as f:
        for line in f:
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("reason") != "compiler-artifact":
                continue
            exe = msg.get("executable")
            if not exe:
                continue
            kind = msg.get("target", {}).get("kind") or []
            if "custom-build" in kind:
                continue
            if os.path.realpath(exe) == built:
                continue
            paths.add(exe)
for path in sorted(paths):
    print(path)
PYOBJ
OBJ_ARGS=()
while IFS= read -r obj; do
    if [ -n "$obj" ] && [ -x "$obj" ]; then
        OBJ_ARGS+=(--object "$obj")
    fi
done < target/coverage-objects.txt
echo "passing ${#OBJ_ARGS[@]} object args to llvm-cov report"
cargo llvm-cov report --lcov --output-path lcov.info "${OBJ_ARGS[@]}"
test -s lcov.info
wc -l lcov.info
