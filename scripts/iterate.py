#!/usr/bin/env python3
"""AI-native fast iteration helper for yasql.

Subcommands:
  triage                  Summarize the skip/xfail manifest into actionable groups.
  cases [runner filters]  Start an isolated memory server and run selected gms cases.
  verify [--quick]        cargo test + clippy + repository policy checks.
  gate [port]             Run the full go-mysql-server gate script.

Examples:
  python3 scripts/iterate.py triage --top 20
  python3 scripts/iterate.py cases --file variable_queries.go
  python3 scripts/iterate.py cases --decl queries.go:QueryTests --build
  python3 scripts/iterate.py cases --id queries.go:QueryTests:638
  python3 scripts/iterate.py verify
"""
from __future__ import annotations

import argparse
import collections
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUNNER = ROOT / "tests/go_mysql_server/runner.py"
MANIFEST = ROOT / "tests/go_mysql_server/manifest.tsv"
HISTORY = ROOT / "tests/go_mysql_server/history_pass.tsv"
BIN = ROOT / "target/release/yasql"


def normalize_reason(reason: str) -> str:
    text = reason.split("| Query=", 1)[0].strip()
    text = re.sub(r"row\[\d+\]\[\d+\]", "row[*][*]", text)
    text = re.sub(r"expected .*?, got ", "expected X, got ", text)
    text = re.sub(r"\b\d+(?:\.\d+)?\b", "N", text)
    return text[:140]


def read_manifest() -> list[tuple[str, str, str]]:
    rows = []
    if not MANIFEST.exists():
        return rows
    for line in MANIFEST.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t", 2)
        if len(parts) == 3:
            rows.append((parts[0], parts[1], parts[2]))
    return rows


def cmd_triage(args: argparse.Namespace) -> int:
    rows = read_manifest()
    cats: collections.Counter[str] = collections.Counter()
    groups: collections.Counter[tuple[str, str]] = collections.Counter()
    for _cid, cat, reason in rows:
        cats[cat] += 1
        groups[(cat, normalize_reason(reason))] += 1
    history = 0
    if HISTORY.exists():
        history = sum(
            1 for line in HISTORY.read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.startswith("#")
        )
    inv = json.loads((ROOT / "tests/go_mysql_server/inventory.json").read_text(encoding="utf-8"))
    total = int(inv["counts"]["cases"])
    enabled = total - len(rows)
    data = {
        "total_cases": total,
        "enabled": enabled,
        "manifest": len(rows),
        "history_pass": history,
        "categories": dict(cats.most_common()),
        "top_failure_groups": [
            {"category": cat, "pattern": pat, "count": n}
            for (cat, pat), n in groups.most_common(args.top)
        ],
    }
    if args.json:
        print(json.dumps(data, ensure_ascii=False, indent=2))
        return 0
    print(
        f"total={total} enabled={enabled} manifest={len(rows)} history_pass={history}"
    )
    print("\nCategories:")
    for cat, n in cats.most_common(args.top):
        print(f"  {n:5d}  {cat}")
    print("\nTop actionable failure groups:")
    for (cat, pat), n in groups.most_common(args.top):
        print(f"  {n:5d}  [{cat}] {pat}")
    print(
        "\nNext loop: pick one group, run `python3 scripts/iterate.py cases --file <file> "
        "--decl <Declaration>` or `--id <id>`, add engine/wire regression, then run "
        "`python3 scripts/iterate.py verify`."
    )
    return 0


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_port(port: int, proc: subprocess.Popen, log: Path, timeout: float = 15.0) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            sys.stderr.write(log.read_text(encoding="utf-8", errors="replace"))
            return False
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def cmd_cases(args: argparse.Namespace) -> int:
    if args.build:
        rc = subprocess.run(["cargo", "build", "--release", "--locked"], cwd=ROOT).returncode
        if rc != 0:
            return rc
    if not BIN.exists():
        print(f"missing {BIN}; run with --build or `cargo build --release`", file=sys.stderr)
        return 2
    port = args.port or free_port()
    log = Path(tempfile.mkstemp(prefix="yasql-iterate-", suffix=".log")[1])
    report = Path(args.report) if args.report else Path(
        tempfile.mkstemp(prefix="yasql-iterate-", suffix=".json")[1]
    )
    srv = None
    try:
        with open(log, "wb") as out:
            srv = subprocess.Popen(
                [str(BIN), "--host", "127.0.0.1", "--port", str(port), "--storage", "memory"],
                cwd=ROOT,
                stdout=out,
                stderr=subprocess.STDOUT,
            )
        if not wait_port(port, srv, log):
            print("failed to start yasql server", file=sys.stderr)
            if log.exists():
                sys.stderr.write(log.read_text(encoding="utf-8", errors="replace"))
            return 2
        cmd = [
            sys.executable,
            "-u",
            str(RUNNER),
            str(port),
            "--mode",
            "baseline",
            "--report",
            str(report),
        ]
        if args.quiet:
            cmd.append("--quiet")
        if args.cases_json:
            cmd += ["--cases-json", args.cases_json]
            if args.inventory_json:
                cmd += ["--inventory-json", args.inventory_json]
        for f in args.file or []:
            cmd += ["--file", f]
        for d in args.decl or []:
            cmd += ["--decl", d]
        for i in args.id or []:
            cmd += ["--id", i]
        if args.kind:
            cmd += ["--kind", args.kind]
        if args.limit is not None:
            cmd += ["--limit", str(args.limit)]
        rc = subprocess.run(cmd, cwd=ROOT).returncode
        if report.exists() and report.stat().st_size:
            data = json.loads(report.read_text(encoding="utf-8"))
            print(f"\nReport: {report}")
            stats = data.get("stats", {})
            print(
                "Summary: "
                + " ".join(f"{k}={v}" for k, v in sorted(stats.items()))
            )
            for item in data.get("nonpass", [])[: args.top]:
                if item.get("status") != "pass":
                    print(
                        f"  {item.get('status')} {item['id']} "
                        f"[{item.get('category')}] {str(item.get('reason', ''))[:180]}"
                    )
        return rc
    finally:
        if srv is not None:
            srv.terminate()
            try:
                srv.wait(timeout=3)
            except subprocess.TimeoutExpired:
                srv.kill()
        try:
            if log.exists():
                log.unlink()
        except OSError:
            pass


def run_step(label: str, cmd: list[str]) -> bool:
    print(f"== {label}: {' '.join(cmd)} ==", flush=True)
    rc = subprocess.run(cmd, cwd=ROOT).returncode
    print(f"   {'ok' if rc == 0 else 'FAIL'} ({label}, rc={rc})", flush=True)
    return rc == 0


def cmd_verify(args: argparse.Namespace) -> int:
    steps: list[tuple[str, list[str]]] = [
        ("cargo test", ["cargo", "test", "--workspace", "-q"]),
    ]
    if not args.quick:
        steps += [
            ("clippy", ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"]),
            ("repo policy", ["bash", "tests/repo_policy_check.sh"]),
        ]
    ok = True
    for label, cmd in steps:
        if not run_step(label, cmd):
            ok = False
            break
    return 0 if ok else 1


def cmd_gate(args: argparse.Namespace) -> int:
    port = str(args.port)
    return subprocess.run(["bash", "tests/go_mysql_server_test.sh", port], cwd=ROOT).returncode


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = ap.add_subparsers(dest="cmd", required=True)

    p = sp.add_parser("triage", help="summarize manifest into actionable groups")
    p.add_argument("--top", type=int, default=20)
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_triage)

    p = sp.add_parser("cases", help="run selected go-mysql-server cases on a fresh server")
    p.add_argument("--file", action="append")
    p.add_argument("--decl", action="append")
    p.add_argument("--id", action="append")
    p.add_argument("--kind", action="append")
    p.add_argument("--limit", type=int)
    p.add_argument("--port", type=int)
    p.add_argument("--build", action="store_true")
    p.add_argument("--quiet", action="store_true", default=True)
    p.add_argument("--report")
    p.add_argument("--cases-json")
    p.add_argument("--inventory-json")
    p.add_argument("--top", type=int, default=15)
    p.set_defaults(func=cmd_cases)

    p = sp.add_parser("verify", help="cargo test + clippy + repo policy")
    p.add_argument("--quick", action="store_true", help="cargo test only")
    p.set_defaults(func=cmd_verify)

    p = sp.add_parser("gate", help="run full go-mysql-server gate")
    p.add_argument("port", nargs="?", type=int, default=3391)
    p.set_defaults(func=cmd_gate)

    args = ap.parse_args()
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
