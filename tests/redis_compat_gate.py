#!/usr/bin/env python3
"""Live Redis 8.0 compatibility gate: command metadata coverage plus real
redis-cli/redis-benchmark clients against a fresh yasql instance."""
import os
import pathlib
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tests"))
from pg_redis_interop import Resp, mk_server  # noqa: E402
from redis_command_probe import probe_commands  # noqa: E402
from redis_differential import differential_checks  # noqa: E402
from redis_official_subset import official_subset_checks  # noqa: E402


def metadata_rows():
    path = ROOT / "tests/redis/commands_8.0.tsv"
    rows = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        name = cols[0].lower()
        rows[name] = (int(cols[1]), [f for f in cols[2].split(",") if f])
    return rows


def text(item):
    val = item[1]
    return val.decode() if isinstance(val, (bytes, bytearray)) else str(val)


def check(cond, label, detail=""):
    if not cond:
        raise AssertionError(f"{label}: {detail}")
    print(f"  ok   {label}")


def run_cli(port, *args, resp3=False):
    cmd = ["redis-cli", "-p", str(port)]
    if resp3:
        cmd.append("-3")
    cmd += ["--raw", *args]
    p = subprocess.run(cmd, text=True, capture_output=True)
    if p.returncode != 0:
        raise AssertionError(f"redis-cli {' '.join(args)} failed: {p.stderr}")
    return p.stdout.strip()


def main():
    expected = metadata_rows()
    proc, _, _, rp = mk_server("memory", None)
    try:
        r = Resp(rp)
        try:
            count_res = r.cmd("COMMAND", "COUNT")
            check(count_res == (":", str(len(expected))), "COMMAND COUNT matches Redis 8.0 metadata", count_res)
            all_res = r.cmd("COMMAND")
            entries = all_res[1]
            check(all_res[0] == "*" and len(entries) == len(expected), "COMMAND lists every Redis 8.0 command", len(entries))
            seen = {}
            for ent in entries:
                vals = ent[1]
                name = vals[0][1].decode()
                arity = int(vals[1][1])
                flags = [text(x) for x in vals[2][1]]
                seen[name] = (arity, flags)
            check(set(seen) == set(expected), "metadata command-name coverage 100%")
            bad = [n for n, (ar, fl) in expected.items() if seen.get(n) != (ar, fl)]
            check(not bad, "metadata arity/flags match registry", bad[:5])
            info = r.cmd("COMMAND", "INFO", "get")[1][0][1]
            check(text(info[0]) == "get" and info[1] == (":", "2") and text(info[2][1][0]) == "readonly", "COMMAND INFO get")
            docs = r.cmd("COMMAND", "DOCS", "client|id")
            check(docs[0] == "*" and docs[1][0][1] == b"client|id", "COMMAND DOCS subcommand")
        finally:
            r.close()

        # Every metadata command/subcommand must have an executable handler;
        # safe probe argv may legitimately return syntax/type errors, but never
        # an unimplemented/unknown-command fallback.
        tested, total, bad = probe_commands(rp)
        check(not bad, f"executable command probe ({tested}/{total} rows; dangerous/stateful rows covered by behavior suites)", bad[:5])
        r = Resp(rp)
        try:
            r.cmd("FLUSHALL")
            r.cmd("FUNCTION", "FLUSH")
            r.cmd("CONFIG", "SET", "maxmemory", "0", "maxmemory-policy", "noeviction")
        finally:
            r.close()
        official_subset_checks(rp)
        print("  ok   official Redis 8.0 client-observable test subset")
        differential_checks(rp)
        print("  ok   RESP2/RESP3 protocol/value differential vs real redis-server")

        # SHUTDOWN NOSAVE closes the standalone Redis server process cleanly.
        sproc, _, _, srp = mk_server("memory", None)
        try:
            sr = Resp(srp)
            try:
                assert sr.cmd("SHUTDOWN", "ABORT")[0] == "-"
                assert sr.cmd("SHUTDOWN", "BOGUS")[0] == "-"
                sr.send("SHUTDOWN", "NOSAVE")
            finally:
                sr.close()
            deadline = time.time() + 5
            while sproc.poll() is None and time.time() < deadline:
                time.sleep(0.05)
            check(sproc.returncode == 0, "SHUTDOWN NOSAVE terminates standalone server with exit 0", sproc.returncode)
        finally:
            if sproc.poll() is None:
                sproc.kill()
                sproc.wait(timeout=5)

        # Real official Redis CLI client (RESP2, RESP3, pipe mode).
        check(run_cli(rp, "PING") == "PONG", "redis-cli RESP2 PING")
        check(run_cli(rp, "SET", "clik", "v") == "OK", "redis-cli SET")
        check(run_cli(rp, "GET", "clik") == "v", "redis-cli GET")
        check(run_cli(rp, "HSET", "clih", "f", "1") == "1", "redis-cli HSET")
        check(run_cli(rp, "ZADD", "cliz", "1.5", "m") == "1", "redis-cli ZADD")
        check(run_cli(rp, "ZSCORE", "cliz", "m") == "1.5", "redis-cli ZSCORE")
        check(run_cli(rp, "XADD", "clix", "1-1", "f", "v") == "1-1", "redis-cli XADD")
        check(run_cli(rp, "EVAL", "return cjson.encode({1,2})", "0") == "[1,2]", "redis-cli Lua EVAL")
        check(run_cli(rp, "PING", resp3=True) == "PONG", "redis-cli RESP3 PING")
        check(run_cli(rp, "GET", "clik", resp3=True) == "v", "redis-cli RESP3 GET")
        pipe = subprocess.run(
            ["redis-cli", "-p", str(rp), "--pipe"],
            input="*3\r\n$3\r\nSET\r\n$5\r\npipek\r\n$5\r\npipev\r\n*2\r\n$3\r\nGET\r\n$5\r\npipek\r\n",
            text=True, capture_output=True,
        )
        check(pipe.returncode == 0 and "errors: 0" in pipe.stdout, "redis-cli --pipe pipeline", pipe.stderr.strip())
        check(run_cli(rp, "GET", "pipek") == "pipev", "redis-cli pipe effect visible")

        # Second official Redis client: redis-benchmark.
        bench = subprocess.run(
            ["redis-benchmark", "-h", "127.0.0.1", "-p", str(rp), "-t", "set,get", "-n", "100", "-c", "4", "-q"],
            text=True, capture_output=True,
        )
        check(bench.returncode == 0 and "ERR" not in bench.stdout and "ERR" not in bench.stderr,
              "redis-benchmark real-client workload", (bench.stdout + bench.stderr)[-300:])
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
    print("PASS: Redis 8.0 metadata coverage and real clients")


if __name__ == "__main__":
    main()
