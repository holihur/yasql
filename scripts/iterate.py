#!/usr/bin/env python3
"""AI-native fast iteration helper for yasql.

Subcommands:
  triage                  Summarize the skip/xfail manifest into actionable groups.
  cases [runner filters]  Start an isolated memory server and run selected gms cases.
  verify [--quick]        cargo test + clippy + repository policy checks.
  gate [port]             Run the full go-mysql-server gate script.

Fast-loop defaults:
  * `cases` uses the debug binary so LTO/release builds stay at batch boundaries.
  * `cases --reuse-server` keeps one memory server across repeated targeted runs;
    `cases --stop-server` stops it.
  * `verify --changed [REF]` selects tests for workspace packages affected by changes.
  * every command prints per-phase timings; pass `--timing-json PATH` to persist them.

Examples:
  python3 scripts/iterate.py triage --top 20
  python3 scripts/iterate.py cases --file variable_queries.go --build
  python3 scripts/iterate.py cases --decl queries.go:QueryTests --reuse-server
  python3 scripts/iterate.py cases --id queries.go:QueryTests:638
  python3 scripts/iterate.py verify --changed origin/main
  python3 scripts/iterate.py verify
"""
from __future__ import annotations

import argparse
import collections
import json
import os
import re
import signal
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
DEBUG_BIN = ROOT / "target/debug/yasql"
RELEASE_BIN = ROOT / "target/release/yasql"
SERVER_STATE = ROOT / "target/.iterate-server.json"


def binary_for(profile: str) -> Path:
    return DEBUG_BIN if profile == "debug" else RELEASE_BIN


def build_command(profile: str) -> list[str]:
    cmd = ["cargo", "build", "--locked"]
    if profile == "release":
        cmd.append("--release")
    return cmd


def elapsed_since(start: float) -> float:
    return round(time.perf_counter() - start, 3)


def write_timing_json(path: str | None, data: dict) -> None:
    if not path:
        return
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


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


def read_server_state() -> dict | None:
    try:
        data = json.loads(SERVER_STATE.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if isinstance(data, dict) and data.get("pid") and data.get("port"):
        return data
    return None


def pid_matches_server(pid: int, port: int) -> bool:
    """Only signal a process that still looks like our yasql memory server."""
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return False
    args = [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]
    if not args:
        return False
    has_port = any(
        args[i] == "--port" and i + 1 < len(args) and args[i + 1] == str(port)
        for i in range(len(args))
    )
    return has_port and any(arg.endswith("/yasql") or arg == "yasql" for arg in args)


def stop_reused_server() -> int:
    state = read_server_state()
    if state:
        pid = int(state.get("pid", 0))
        port = int(state.get("port", 0))
        if pid > 0 and pid_matches_server(pid, port):
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
            deadline = time.time() + 3.0
            while time.time() < deadline:
                try:
                    os.kill(pid, 0)
                except OSError:
                    break
                time.sleep(0.05)
            else:
                try:
                    os.kill(pid, signal.SIGKILL)
                except OSError:
                    pass
            print(f"Stopped reusable server pid={pid} port={port}")
        else:
            print("Removed stale reusable server state")
    else:
        print("No reusable server state")
    try:
        SERVER_STATE.unlink()
    except OSError:
        pass
    return 0


def ensure_reused_server(binary: Path, profile: str, requested_port: int | None) -> tuple[int, Path, bool]:
    """Return (port, log, reused) for a persistent memory server."""
    try:
        mtime = binary.stat().st_mtime_ns
    except OSError:
        mtime = 0
    state = read_server_state()
    if state:
        pid = int(state.get("pid", 0))
        port = int(state.get("port", 0))
        log = Path(str(state.get("log", "")))
        same_binary = state.get("binary") == str(binary) and int(state.get("binary_mtime_ns", -1)) == mtime
        same_port = requested_port is None or requested_port == port
        if (
            same_binary
            and same_port
            and pid > 0
            and pid_matches_server(pid, port)
        ):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    return port, log, True
            except OSError:
                pass
        stop_reused_server()

    port = requested_port or free_port()
    log = ROOT / "target" / f".iterate-server-{port}.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    with open(log, "wb") as out:
        proc = subprocess.Popen(
            [str(binary), "--host", "127.0.0.1", "--port", str(port), "--storage", "memory"],
            cwd=ROOT,
            stdout=out,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    if not wait_port(port, proc, log):
        try:
            proc.kill()
            proc.wait(timeout=3)
        except Exception:
            pass
        return 0, log, False
    state = {
        "pid": proc.pid,
        "port": port,
        "binary": str(binary),
        "binary_mtime_ns": mtime,
        "profile": profile,
        "log": str(log),
        "started_at": time.time(),
    }
    SERVER_STATE.parent.mkdir(parents=True, exist_ok=True)
    SERVER_STATE.write_text(json.dumps(state, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return port, log, False


def cmd_cases(args: argparse.Namespace) -> int:
    if args.stop_server:
        return stop_reused_server()

    t0 = time.perf_counter()
    timings: dict[str, float] = {}
    profile = args.profile
    binary = binary_for(profile)

    if args.build:
        phase = time.perf_counter()
        rc = subprocess.run(build_command(profile), cwd=ROOT).returncode
        timings["build"] = elapsed_since(phase)
        if rc != 0:
            timings["total"] = elapsed_since(t0)
            write_timing_json(args.timing_json, {"profile": profile, "timings": timings, "rc": rc})
            return rc
    if not binary.exists():
        hint = "cargo build --locked" if profile == "debug" else "cargo build --release --locked"
        print(
            f"missing {binary}; run with --build or `{hint}` (profile={profile})",
            file=sys.stderr,
        )
        return 2

    srv = None
    persistent = bool(args.reuse_server)
    server_start = time.perf_counter()
    log = Path(tempfile.mkstemp(prefix="yasql-iterate-", suffix=".log")[1])
    port = args.port or free_port()
    reused = False
    try:
        if persistent:
            port, log, reused = ensure_reused_server(binary, profile, args.port)
            if port == 0:
                print("failed to start reusable yasql server", file=sys.stderr)
                if log.exists():
                    sys.stderr.write(log.read_text(encoding="utf-8", errors="replace"))
                return 2
            print(
                f"Reusing persistent yasql server port={port}"
                if reused
                else f"Started persistent yasql server port={port} (pid state: {SERVER_STATE})"
            )
        else:
            with open(log, "wb") as out:
                srv = subprocess.Popen(
                    [str(binary), "--host", "127.0.0.1", "--port", str(port), "--storage", "memory"],
                    cwd=ROOT,
                    stdout=out,
                    stderr=subprocess.STDOUT,
                )
            if not wait_port(port, srv, log):
                print("failed to start yasql server", file=sys.stderr)
                if log.exists():
                    sys.stderr.write(log.read_text(encoding="utf-8", errors="replace"))
                return 2
        timings["server_start"] = elapsed_since(server_start)

        report = Path(args.report) if args.report else Path(
            tempfile.mkstemp(prefix="yasql-iterate-", suffix=".json")[1]
        )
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
        cases_start = time.perf_counter()
        rc = subprocess.run(cmd, cwd=ROOT).returncode
        timings["cases"] = elapsed_since(cases_start)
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
        timings["total"] = elapsed_since(t0)
        print(
            "Timing: "
            + " ".join(f"{k}={v:.3f}s" for k, v in timings.items())
            + f" profile={profile}"
            + (" reused_server=1" if reused else "")
        )
        write_timing_json(
            args.timing_json,
            {
                "profile": profile,
                "binary": str(binary),
                "port": port,
                "reused_server": reused,
                "timings": timings,
                "rc": rc,
            },
        )
        return rc
    finally:
        if srv is not None:
            cleanup_start = time.perf_counter()
            srv.terminate()
            try:
                srv.wait(timeout=3)
            except subprocess.TimeoutExpired:
                srv.kill()
            timings["cleanup"] = elapsed_since(cleanup_start)
            try:
                if log.exists():
                    log.unlink()
            except OSError:
                pass


def run_step(label: str, cmd: list[str], timings: dict[str, float]) -> bool:
    print(f"== {label}: {' '.join(cmd)} ==", flush=True)
    start = time.perf_counter()
    rc = subprocess.run(cmd, cwd=ROOT).returncode
    timings[label] = elapsed_since(start)
    print(f"   {'ok' if rc == 0 else 'FAIL'} ({label}, rc={rc}, {timings[label]:.3f}s)", flush=True)
    return rc == 0


def git_changed_files(base: str | None) -> list[str] | None:
    refs = [base or "origin/main", "HEAD~1", "HEAD"]
    last_error = ""
    for ref in refs:
        res = subprocess.run(
            ["git", "diff", "--name-only", ref],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )
        if res.returncode == 0:
            files = [line.strip() for line in res.stdout.splitlines() if line.strip()]
            untracked = subprocess.run(
                ["git", "ls-files", "--others", "--exclude-standard"],
                cwd=ROOT,
                text=True,
                capture_output=True,
            )
            if untracked.returncode == 0:
                files += [line.strip() for line in untracked.stdout.splitlines() if line.strip()]
            return sorted(set(files))
        last_error = res.stderr.strip()
    print(f"failed to determine changed files: {last_error}", file=sys.stderr)
    return None


def affected_packages(changed: list[str]) -> list[str]:
    res = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT,
        text=True,
        capture_output=True,
    )
    if res.returncode != 0:
        print(res.stderr.strip(), file=sys.stderr)
        return []
    meta = json.loads(res.stdout)
    workspace_root = Path(meta["workspace_root"]).resolve()
    packages = {}
    dirs = {}
    for pkg in meta["packages"]:
        manifest = Path(pkg["manifest_path"]).resolve()
        try:
            rel = manifest.parent.relative_to(workspace_root)
        except ValueError:
            continue
        rel_s = rel.as_posix()
        packages[pkg["name"]] = pkg
        dirs[rel_s or "."] = pkg["name"]

    root_name = dirs.get(".", "yasql")
    changed_pkgs: set[str] = set()
    all_changed = False
    for rel in changed:
        if rel in ("Cargo.toml", "Cargo.lock"):
            all_changed = True
            break
        if rel.startswith("crates/"):
            parts = rel.split("/")
            if len(parts) >= 2:
                pkg = dirs.get("/".join(parts[:2]))
                if pkg:
                    changed_pkgs.add(pkg)
                    continue
        if (
            rel.startswith(("src/", "benches/"))
            or rel == "build.rs"
            or (rel.startswith("tests/") and rel.endswith(".rs"))
        ):
            changed_pkgs.add(root_name)
    if all_changed:
        changed_pkgs = set(packages)

    # Test reverse dependents so a changed core crate re-runs its consumers.
    closure = set(changed_pkgs)
    while True:
        added = False
        for name, pkg in packages.items():
            if name in closure:
                continue
            dep_names = {d.get("name") for d in pkg.get("dependencies", [])}
            if dep_names & closure:
                closure.add(name)
                added = True
        if not added:
            break
    return sorted(closure)


def cmd_verify(args: argparse.Namespace) -> int:
    t0 = time.perf_counter()
    timings: dict[str, float] = {}
    selected: list[str] | None = None
    if args.changed is not None:
        changed = git_changed_files(args.changed)
        if changed is None:
            return 2
        selected = affected_packages(changed)
        print(
            f"Changed files: {len(changed)}; affected packages: "
            + (", ".join(selected) if selected else "(none; policy only)")
        )

    steps: list[tuple[str, list[str]]] = []
    if selected is None:
        steps.append(("cargo test", ["cargo", "test", "--workspace", "-q"]))
    elif selected:
        pkg_args = [item for name in selected for item in ("-p", name)]
        steps.append(("cargo test", ["cargo", "test", "-q"] + pkg_args))
    if not args.quick:
        if selected is None:
            steps.append((
                "clippy",
                ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
            ))
        elif selected:
            pkg_args = [item for name in selected for item in ("-p", name)]
            steps.append((
                "clippy",
                ["cargo", "clippy"] + pkg_args + ["--all-targets", "--", "-D", "warnings"],
            ))
        steps.append(("repo policy", ["bash", "tests/repo_policy_check.sh"]))

    ok = True
    for label, cmd in steps:
        if not run_step(label, cmd, timings):
            ok = False
            break
    timings["total"] = elapsed_since(t0)
    print("Timing: " + " ".join(f"{k}={v:.3f}s" for k, v in timings.items()))
    write_timing_json(
        args.timing_json,
        {
            "changed": args.changed,
            "selected_packages": selected,
            "timings": timings,
            "rc": 0 if ok else 1,
        },
    )
    return 0 if ok else 1


def cmd_gate(args: argparse.Namespace) -> int:
    port = str(args.port)
    return subprocess.run(["bash", "tests/go_mysql_server_test.sh", port], cwd=ROOT).returncode


def add_timing_arg(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--timing-json",
        default=None,
        help="write per-phase timings as JSON to PATH",
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = ap.add_subparsers(dest="cmd", required=True)

    p = sp.add_parser("triage", help="summarize manifest into actionable groups")
    p.add_argument("--top", type=int, default=20)
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_triage)

    p = sp.add_parser("cases", help="run selected go-mysql-server cases on a fresh memory server")
    p.add_argument("--file", action="append")
    p.add_argument("--decl", action="append")
    p.add_argument("--id", action="append")
    p.add_argument("--kind", action="append")
    p.add_argument("--limit", type=int)
    p.add_argument("--port", type=int)
    p.add_argument("--profile", choices=("debug", "release"), default="debug")
    p.add_argument("--build", action="store_true")
    p.add_argument("--quiet", action="store_true", default=True)
    p.add_argument("--report")
    p.add_argument("--cases-json")
    p.add_argument("--inventory-json")
    p.add_argument("--top", type=int, default=15)
    p.add_argument(
        "--reuse-server",
        action="store_true",
        help="reuse a persistent memory server across invocations",
    )
    p.add_argument(
        "--stop-server",
        action="store_true",
        help="stop the persistent memory server started by --reuse-server",
    )
    add_timing_arg(p)
    p.set_defaults(func=cmd_cases)

    p = sp.add_parser("verify", help="cargo test + clippy + repo policy")
    p.add_argument("--quick", action="store_true", help="cargo test only")
    p.add_argument(
        "--changed",
        nargs="?",
        const="origin/main",
        default=None,
        metavar="REF",
        help="only test workspace packages affected by changes since REF (default: origin/main)",
    )
    add_timing_arg(p)
    p.set_defaults(func=cmd_verify)

    p = sp.add_parser("gate", help="run full go-mysql-server gate")
    p.add_argument("port", nargs="?", type=int, default=3391)
    p.set_defaults(func=cmd_gate)

    args = ap.parse_args()
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
