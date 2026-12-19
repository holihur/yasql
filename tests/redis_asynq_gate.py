#!/usr/bin/env python3
"""Run the pinned asynq v0.25.1 Go test suite as an external real-client gate.

asynq uses go-redis/v9 (RESP3 capable) and exercises Lua queue scripts,
ZSET/HASH/LIST/string ordering, transactions, blocking pops, Pub/Sub-style
cancelation channels and expiry. The upstream repository is cloned into a
temporary directory only; nothing is vendored into yasql.
"""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tests"))
from pg_redis_interop import mk_server  # noqa: E402

ASYNQ_TAG = "v0.25.1"
ASYNQ_COMMIT = "489e21920b92ae6acfc19c54de91166e56817620"
ASYNQ_REPO = "https://github.com/hibiken/asynq.git"


def run_go_tests(cwd, rp, timeout_s, label):
    cmd = [
        "go", "test", "-count=1", "-json",
        "-timeout", f"{timeout_s - 10}s",
        "-redis_addr", f"127.0.0.1:{rp}", ".",
    ]
    proc = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, timeout=timeout_s)
    passed, failed, skipped = set(), set(), set()
    tail = []
    for line in proc.stdout.splitlines():
        tail.append(line)
        if len(tail) > 120:
            tail.pop(0)
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        name = ev.get("Test")
        if not name:
            continue
        if ev.get("Action") == "pass":
            passed.add(name)
        elif ev.get("Action") == "fail":
            failed.add(name)
        elif ev.get("Action") == "skip":
            skipped.add(name)
    if proc.returncode != 0 or failed:
        sys.stderr.write(f"FAIL: {label} (rc={proc.returncode}, passed={len(passed)}, failed={len(failed)})\n")
        sys.stderr.write("\n".join(tail[-80:]) + "\n")
        if proc.stderr.strip():
            sys.stderr.write(proc.stderr[-2000:] + "\n")
        raise AssertionError(f"{label} failed")
    total = len(passed | failed | skipped)
    rate = 100.0 if total == 0 or not failed else 100.0 * len(passed) / total
    print(f"  ok   {label}: {len(passed)}/{total} tests passed ({rate:.1f}%), {len(failed)} failed, {len(skipped)} skipped")


def main():
    if shutil.which("go") is None or shutil.which("git") is None:
        raise SystemExit("go and git are required for tests/redis_asynq_test.sh")
    bin_path = os.environ.get("YASQL_BIN") or str(ROOT / "target/debug/yasql")
    if not os.path.exists(bin_path):
        raise SystemExit(f"missing binary {bin_path}; run cargo build first")
    tmp = pathlib.Path(tempfile.mkdtemp(prefix="yasql-asynq-"))
    proc = None
    try:
        clone = tmp / "asynq"
        offline_src = os.environ.get("ASYNQ_SRC")
        if offline_src:
            src = pathlib.Path(offline_src)
            if not (src / "go.mod").is_file():
                raise SystemExit(f"ASYNQ_SRC does not contain go.mod: {src}")
            shutil.copytree(src, clone)
            print(f"  note using pre-fetched asynq {ASYNQ_TAG} source from {src}")
        else:
            subprocess.run(
                ["git", "-c", "advice.detachedHead=false", "clone", "--quiet", "--depth", "1", "--branch", ASYNQ_TAG, ASYNQ_REPO, str(clone)],
                check=True, timeout=120,
            )
            head = subprocess.run(["git", "-C", str(clone), "rev-parse", "HEAD"], check=True, text=True, capture_output=True).stdout.strip()
            if head != ASYNQ_COMMIT:
                raise AssertionError(f"asynq {ASYNQ_TAG} commit mismatch: {head} != {ASYNQ_COMMIT}")
        proc, _mp, _pgp, rp = mk_server("memory", None)
        run_go_tests(clone, rp, 280, "asynq root package")
        rate_dir = clone / "x" / "rate"
        if rate_dir.is_dir():
            run_go_tests(rate_dir, rp, 80, "asynq x/rate package")
        print("PASS: asynq v0.25.1 external Go client suite")
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
