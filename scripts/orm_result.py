#!/usr/bin/env python3
"""Write one deterministic raw ORM compatibility result JSON (input to report).

Only stdlib is used. Suites call this helper either by importing
`write_result` or via CLI from a shell wrapper.
"""
from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import platform as _platform
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def _git(*args: str) -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(ROOT), *args], text=True, stderr=subprocess.DEVNULL
        ).strip()
    except Exception:
        return ""


def yasql_version() -> str:
    env = os.environ.get("YASQL_VERSION", "").strip()
    if env:
        return env
    for candidate in (
        os.environ.get("YASQL_BIN", ""),
        str(ROOT / "target/release/yasql"),
        str(ROOT / "target/debug/yasql"),
    ):
        if candidate and Path(candidate).is_file():
            try:
                out = subprocess.check_output(
                    [candidate, "--version"], text=True, stderr=subprocess.DEVNULL
                ).strip()
                if out.startswith("yasql "):
                    return out.split(None, 1)[1]
            except Exception:
                pass
    return "unknown"


def write_result(
    *,
    out: str | Path,
    id: str,
    name: str,
    language: str,
    driver: str,
    orm_version: str,
    suite_source: str,
    suite_version: str,
    total: int,
    passed: int,
    failed: int,
    skipped: int,
    duration_ms: int,
    skip_policy: str,
    reproduce: str,
    failure_categories: dict[str, int] | None = None,
    skip_details: list[str] | None = None,
    runtime: str = "",
    protocol: str = "mysql",
    storage: str = "memory",
) -> dict:
    failure_categories = {k: int(v) for k, v in (failure_categories or {}).items() if int(v) > 0}
    skip_details = list(skip_details or [])
    if total != passed + failed + skipped:
        raise ValueError(
            f"count mismatch for {id}: total={total} passed={passed} failed={failed} skipped={skipped}"
        )
    commit = os.environ.get("YASQL_COMMIT", "").strip() or _git("rev-parse", "HEAD") or "unknown"
    dirty = bool(
        _git(
            "status", "--porcelain", "--untracked-files=no", "--", ".",
            ":(exclude)reports", ":(exclude)docs/orm_compatibility.md",
        )
    )
    result = {
        "schema": 1,
        "id": id,
        "name": name,
        "language": language,
        "driver": driver,
        "orm_version": orm_version,
        "suite_source": suite_source,
        "suite_version": suite_version,
        "protocol": protocol,
        "storage": storage,
        "total": int(total),
        "passed": int(passed),
        "failed": int(failed),
        "skipped": int(skipped),
        "failure_categories": dict(sorted(failure_categories.items())),
        "skip_policy": skip_policy,
        "skip_details": skip_details,
        "duration_ms": int(duration_ms),
        "last_run_utc": _dt.datetime.now(_dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "yasql_commit": commit,
        "yasql_dirty": dirty,
        "yasql_version": yasql_version(),
        "environment": {
            "os": _platform.system().lower() or "unknown",
            "arch": _platform.machine() or "unknown",
            "platform": os.environ.get("ORM_PLATFORM", "local"),
            "runtime": runtime or _platform.platform(),
        },
        "reproduce": reproduce,
    }
    p = Path(out)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps(result, indent=2, ensure_ascii=False, sort_keys=True) + "\n", encoding="utf-8")
    return result


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--id", required=True)
    ap.add_argument("--name", required=True)
    ap.add_argument("--language", required=True)
    ap.add_argument("--driver", required=True)
    ap.add_argument("--orm-version", required=True)
    ap.add_argument("--suite-source", required=True)
    ap.add_argument("--suite-version", required=True)
    ap.add_argument("--total", type=int, required=True)
    ap.add_argument("--passed", type=int, required=True)
    ap.add_argument("--failed", type=int, required=True)
    ap.add_argument("--skipped", type=int, default=0)
    ap.add_argument("--duration-ms", type=int, required=True)
    ap.add_argument("--skip-policy", required=True)
    ap.add_argument("--reproduce", required=True)
    ap.add_argument("--failure-categories", default="{}")
    ap.add_argument("--skip-details", default="[]")
    ap.add_argument("--runtime", default="")
    ap.add_argument("--protocol", default="mysql")
    ap.add_argument("--storage", default="memory")
    ns = ap.parse_args()
    cats = json.loads(ns.failure_categories)
    details = json.loads(ns.skip_details)
    write_result(
        out=ns.out,
        id=ns.id,
        name=ns.name,
        language=ns.language,
        driver=ns.driver,
        orm_version=ns.orm_version,
        suite_source=ns.suite_source,
        suite_version=ns.suite_version,
        total=ns.total,
        passed=ns.passed,
        failed=ns.failed,
        skipped=ns.skipped,
        duration_ms=ns.duration_ms,
        skip_policy=ns.skip_policy,
        reproduce=ns.reproduce,
        failure_categories=cats,
        skip_details=details,
        runtime=ns.runtime,
        protocol=ns.protocol,
        storage=ns.storage,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
