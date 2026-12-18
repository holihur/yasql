#!/usr/bin/env bash
# SQLancer (v2.0.0) MySQL-provider smoke/continuous fuzz harness.
#
# Local-only by design: it does not add a GitHub Actions job. It downloads the
# pinned SQLancer release + minimal JDBC/runtime jars into target/sqlancer
# (verified by SHA-256), starts yasql in-memory, and runs TLP_WHERE rounds.
#
# Usage:
#   tests/sqlancer_test.sh [port]
# Environment:
#   SQLANCER_ROUNDS=1      number of rounds (seeds increment per round)
#   SQLANCER_SECONDS=30    timeout per round
#   SQLANCER_THREADS=1     SQLancer threads
#   SQLANCER_DBS=1         max generated databases per thread
#   SQLANCER_ORACLE=TLP_WHERE
#   SQLANCER_SEED=1        base random seed
#   SQLANCER_CACHE=target/sqlancer
#   SQLANCER_LOG_DIR=$SQLANCER_CACHE/logs
#   YASQL_BIN=target/debug/yasql
#   YASQL_STORAGE=memory
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
PORT="${1:-3422}"
ROUNDS="${SQLANCER_ROUNDS:-1}"
SECONDS_PER_ROUND="${SQLANCER_SECONDS:-30}"
THREADS="${SQLANCER_THREADS:-1}"
DBS="${SQLANCER_DBS:-1}"
ORACLE="${SQLANCER_ORACLE:-TLP_WHERE}"
BASE_SEED="${SQLANCER_SEED:-1}"
CACHE="${SQLANCER_CACHE:-$ROOT/target/sqlancer}"
LOG_DIR="${SQLANCER_LOG_DIR:-$CACHE/logs}"
BIN="${YASQL_BIN:-$ROOT/target/debug/yasql}"
STORAGE="${YASQL_STORAGE:-memory}"

if [ ! -x "$BIN" ]; then
  ( cd "$ROOT" && cargo build )
fi
if [ ! -x "$BIN" ]; then
  echo "FAIL: yasql binary not found: $BIN" >&2
  exit 1
fi

mkdir -p "$CACHE/lib" "$LOG_DIR"
CACHE="$(cd "$CACHE" && pwd)"
LOG_DIR="$(cd "$LOG_DIR" && pwd)"
MANIFEST="$CACHE/SHA256SUMS"
if [ ! -f "$MANIFEST" ]; then
  cat > "$MANIFEST" <<'SUMS'
31467890568c020049a89010a78967d5a404fa4c7cb8822e7e808f7ea3911547  sqlancer-2.0.0.jar
729990b3f18a95606fc2573836b6958bcdb44cb52bfbd1b7aa9c339cff35a5a4  lib/checker-qual-3.5.0.jar
c6f3152b0c39c1b7ebe267e99604a750e9d5585b2f3f2e19d6fbd7ec9080d0fb  lib/gson-2.8.8.jar
deeac157c8de6822878d85d0c7bc8467a19cc8484d37788f7804f039dde280b1  lib/jcommander-1.82.jar
d670e85fa1075a80d91b8f17dbd620d76717bc20c74ab4aea8356e37a8545ffe  lib/mysql-connector-java-8.0.27.jar
8370570857da86eb4a76dd3d8505d34bac0c18186741fa83a6820a10fa441cb4  lib/postgresql-42.3.1.jar
42e98f58f53d1a49fd734c2dd193880f2dfec3436a2993a00d06b8800a22a3f2  lib/protobuf-java-3.11.4.jar
3624f8474c1af46d75f98bc097d7864a323c81b3808aa43689a6e1c601c027be  lib/slf4j-api-1.7.32.jar
d2fdd7b73ca2019a2062d145a0d86179a58f98c8c3e35ca7c735a27b3b5621c3  lib/slf4j-simple-1.7.32.jar
SUMS
fi

url_for() {
  case "$1" in
    sqlancer-2.0.0.jar)
      echo "https://github.com/sqlancer/sqlancer/releases/download/v2.0.0/sqlancer-2.0.0.jar" ;;
    lib/checker-qual-3.5.0.jar)
      echo "https://repo1.maven.org/maven2/org/checkerframework/checker-qual/3.5.0/checker-qual-3.5.0.jar" ;;
    lib/gson-2.8.8.jar)
      echo "https://repo1.maven.org/maven2/com/google/code/gson/gson/2.8.8/gson-2.8.8.jar" ;;
    lib/jcommander-1.82.jar)
      echo "https://repo1.maven.org/maven2/com/beust/jcommander/1.82/jcommander-1.82.jar" ;;
    lib/mysql-connector-java-8.0.27.jar)
      echo "https://repo1.maven.org/maven2/mysql/mysql-connector-java/8.0.27/mysql-connector-java-8.0.27.jar" ;;
    lib/postgresql-42.3.1.jar)
      echo "https://repo1.maven.org/maven2/org/postgresql/postgresql/42.3.1/postgresql-42.3.1.jar" ;;
    lib/protobuf-java-3.11.4.jar)
      echo "https://repo1.maven.org/maven2/com/google/protobuf/protobuf-java/3.11.4/protobuf-java-3.11.4.jar" ;;
    lib/slf4j-api-1.7.32.jar)
      echo "https://repo1.maven.org/maven2/org/slf4j/slf4j-api/1.7.32/slf4j-api-1.7.32.jar" ;;
    lib/slf4j-simple-1.7.32.jar)
      echo "https://repo1.maven.org/maven2/org/slf4j/slf4j-simple/1.7.32/slf4j-simple-1.7.32.jar" ;;
    *) echo "FAIL: no URL for $1" >&2; exit 1 ;;
  esac
}

download_missing() {
  local path="$1" url
  url="$(url_for "$path")"
  if [ ! -s "$CACHE/$path" ]; then
    echo "== download $path"
    curl -fsSL --retry 3 -o "$CACHE/$path.tmp" "$url"
    mv "$CACHE/$path.tmp" "$CACHE/$path"
  fi
}
while read -r hash path; do
  download_missing "$path"
done < "$MANIFEST"
( cd "$CACHE" && sha256sum -c "$MANIFEST" >/dev/null )

if command -v mise >/dev/null 2>&1; then
  # Respect project .mise.toml (java 21.0.2). Fall back only if mise config
  # is unavailable in the current environment.
  JAVA_CMD=(mise exec -- java)
  if ! "${JAVA_CMD[@]}" -version >/dev/null 2>&1; then
    echo "WARN: mise java unavailable; falling back to system java (run: mise trust .mise.toml && mise install)" >&2
    JAVA_CMD=(java)
  fi
else
  JAVA_CMD=(java)
fi

DATA="$(mktemp -d -t yasql-sqlancer-data.XXXXXX)"
SRV_LOG="$LOG_DIR/server.log"
SRV=""
cleanup() {
  if [ -n "$SRV" ] && kill -0 "$SRV" 2>/dev/null; then
    kill -TERM "$SRV" 2>/dev/null || true
    wait "$SRV" 2>/dev/null || true
  fi
  rm -rf "$DATA"
}
trap cleanup EXIT
"$BIN" --host 127.0.0.1 --port "$PORT" --storage "$STORAGE" --data-dir "$DATA" >"$SRV_LOG" 2>&1 &
SRV=$!
ready=0
for _ in $(seq 1 100); do
  if ! kill -0 "$SRV" 2>/dev/null; then
    echo "FAIL: server exited during startup (log: $SRV_LOG)" >&2
    tail -20 "$SRV_LOG" >&2
    exit 1
  fi
  if (echo > "/dev/tcp/127.0.0.1/$PORT") >/dev/null 2>&1; then ready=1; break; fi
  sleep 0.1
done
if [ "$ready" -ne 1 ]; then
  echo "FAIL: server did not listen on 127.0.0.1:$PORT" >&2
  tail -20 "$SRV_LOG" >&2
  exit 1
fi

echo "== SQLancer v2.0.0 MySQL/$ORACLE (rounds=$ROUNDS, seconds=$SECONDS_PER_ROUND, threads=$THREADS)"
overall=0
for round in $(seq 1 "$ROUNDS"); do
  seed=$((BASE_SEED + round - 1))
  LOG="$LOG_DIR/round${round}_seed${seed}.log"
  echo "== round $round seed=$seed log=$LOG"
  set +e
  ( cd "$CACHE" && "${JAVA_CMD[@]}" -jar "$CACHE/sqlancer-2.0.0.jar" \
    --host 127.0.0.1 --port "$PORT" --username root --password '' \
    --num-threads "$THREADS" --num-tries 1 --max-generated-databases "$DBS" \
    --timeout-seconds "$SECONDS_PER_ROUND" --random-seed "$seed" \
    mysql --oracle "$ORACLE" ) >"$LOG" 2>&1
  rc=$?
  set -e
  if [ "$rc" -ne 0 ]; then
    echo "FAIL: SQLancer round $round exited $rc; tail of $LOG:" >&2
    tail -80 "$LOG" >&2
    overall=1
    break
  fi
  tail -3 "$LOG"
done

if [ "$overall" -eq 0 ] && [ -s "$SRV_LOG" ] && grep -q '"level":"error","event":"query_error"' "$SRV_LOG"; then
  # SQLancer intentionally triggers SQL errors for invalid constants, so only
  # report server-side protocol/internal errors (code 1105) as hard failures.
  if grep '"event":"query_error"' "$SRV_LOG" | grep -q '"code":1105'; then
    echo "FAIL: server reported internal error 1105; see $SRV_LOG" >&2
    overall=1
  fi
fi
[ "$overall" -eq 0 ] && echo "PASS: SQLancer $ORACLE ($ROUNDS round(s))" || echo "FAIL: SQLancer"
exit "$overall"
