#!/usr/bin/env python3
"""Build a raw ORM result JSON from a tiny suite summary JSON file."""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
from orm_result import write_result  # noqa: E402


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--summary", required=True)
    ap.add_argument("--id", required=True)
    ap.add_argument("--name", required=True)
    ap.add_argument("--language", required=True)
    ap.add_argument("--driver", required=True)
    ap.add_argument("--orm-version", required=True)
    ap.add_argument("--suite-source", required=True)
    ap.add_argument("--suite-version", required=True)
    ap.add_argument("--duration-ms", type=int, required=True)
    ap.add_argument("--skip-policy", required=True)
    ap.add_argument("--reproduce", required=True)
    ap.add_argument("--runtime", default="")
    ns = ap.parse_args()
    s = json.loads(Path(ns.summary).read_text(encoding="utf-8"))
    write_result(
        out=ns.out,
        id=ns.id,
        name=ns.name,
        language=ns.language,
        driver=ns.driver,
        orm_version=ns.orm_version,
        suite_source=ns.suite_source,
        suite_version=ns.suite_version,
        total=int(s.get("total", 0)),
        passed=int(s.get("passed", 0)),
        failed=int(s.get("failed", 0)),
        skipped=int(s.get("skipped", 0)),
        duration_ms=ns.duration_ms,
        skip_policy=ns.skip_policy,
        skip_details=s.get("skip_details", []),
        failure_categories=s.get("failure_categories", {}),
        runtime=ns.runtime,
        reproduce=ns.reproduce,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
