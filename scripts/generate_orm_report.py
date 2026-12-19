#!/usr/bin/env python3
"""Aggregate raw ORM run JSON into canonical JSON/TSV/Markdown reports.

Usage:
  python3 scripts/generate_orm_report.py           # write reports/docs
  python3 scripts/generate_orm_report.py --check   # deterministic drift/empty gate
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RAW_DIR = ROOT / "reports" / "orm_runs"
OUT_JSON = ROOT / "reports" / "orm_compatibility.json"
OUT_TSV = ROOT / "reports" / "orm_compatibility.tsv"
OUT_MD = ROOT / "docs" / "orm_compatibility.md"

ORDER = ["gorm", "xorm", "gomysql", "sqlalchemy", "prisma", "hibernate", "laravel"]
META = {
    "gorm": {
        "name": "GORM",
        "language": "Go",
        "suite": "upstream go-gorm/gorm `go test -count=1 ./...`",
        "reproduce": "bash tests/orm/run_gorm.sh",
    },
    "xorm": {
        "name": "XORM",
        "language": "Go",
        "suite": "upstream go-xorm/xorm `go test -db=mysql ...`",
        "reproduce": "bash tests/orm/run_xorm.sh",
    },
    "gomysql": {
        "name": "go-sql-driver/mysql",
        "language": "Go",
        "suite": "upstream go-sql-driver/mysql `go test -count=1 ./...`",
        "reproduce": "bash tests/orm/run_gomysql_driver.sh",
    },
    "sqlalchemy": {
        "name": "SQLAlchemy",
        "language": "Python",
        "suite": "repository real-client SQLAlchemy suite",
        "reproduce": "bash tests/orm/run_sqlalchemy.sh",
    },
    "prisma": {
        "name": "Prisma",
        "language": "Node.js / TypeScript",
        "suite": "repository real-client Prisma suite",
        "reproduce": "bash tests/orm/run_prisma.sh",
    },
    "hibernate": {
        "name": "Hibernate ORM",
        "language": "Java",
        "suite": "repository real-client Hibernate suite",
        "reproduce": "bash tests/orm/run_hibernate.sh",
    },
    "laravel": {
        "name": "Laravel Eloquent",
        "language": "PHP",
        "suite": "repository real-client Laravel Eloquent suite",
        "reproduce": "bash tests/orm/run_laravel.sh",
    },
}
REQUIRED_FIELDS = [
    "schema", "id", "name", "language", "driver", "orm_version", "suite_source",
    "suite_version", "protocol", "storage", "total", "passed", "failed", "skipped",
    "failure_categories", "skip_policy", "skip_details", "duration_ms",
    "last_run_utc", "yasql_commit", "yasql_dirty", "yasql_version", "environment",
    "reproduce",
]


def load_results() -> list[dict]:
    results = []
    for oid in ORDER:
        path = RAW_DIR / f"{oid}.json"
        if not path.exists():
            raise SystemExit(f"missing raw ORM result: {path.relative_to(ROOT)}")
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except Exception as exc:
            raise SystemExit(f"invalid JSON in {path.relative_to(ROOT)}: {exc}") from exc
        for field in REQUIRED_FIELDS:
            if field not in data:
                raise SystemExit(f"{path.relative_to(ROOT)} missing field '{field}'")
        if data["schema"] != 1 or data["id"] != oid:
            raise SystemExit(f"{path.relative_to(ROOT)} has wrong schema/id")
        for key in ("total", "passed", "failed", "skipped", "duration_ms"):
            if not isinstance(data[key], int) or data[key] < 0:
                raise SystemExit(f"{path.relative_to(ROOT)} invalid {key}")
        if data["total"] != data["passed"] + data["failed"] + data["skipped"]:
            raise SystemExit(f"{path.relative_to(ROOT)} counts do not add up")
        if data["protocol"] != "mysql" or data["storage"] != "memory":
            raise SystemExit(f"{path.relative_to(ROOT)} must run over mysql protocol with memory storage")
        results.append(data)
    return results


def aggregate(results: list[dict]) -> dict:
    items = []
    for r in results:
        item = dict(r)
        item["suite_description"] = META[r["id"]]["suite"]
        items.append(item)
    totals = {
        "orm_count": len(items),
        "total": sum(r["total"] for r in items),
        "passed": sum(r["passed"] for r in items),
        "failed": sum(r["failed"] for r in items),
        "skipped": sum(r["skipped"] for r in items),
        "duration_ms": sum(r["duration_ms"] for r in items),
    }
    totals["status"] = "pass" if totals["failed"] == 0 else "fail"
    return {"schema": 1, "summary": totals, "orms": items}


def render_json(agg: dict) -> str:
    return json.dumps(agg, indent=2, ensure_ascii=False, sort_keys=True) + "\n"


TSV_COLS = [
    "orm", "name", "language", "orm_version", "driver", "protocol", "storage",
    "total", "passed", "failed", "skipped", "duration_ms",
    "failure_categories", "skip_policy", "last_run_utc", "yasql_commit",
    "suite_source", "reproduce",
]


def render_tsv(agg: dict) -> str:
    def clean(v: object) -> str:
        s = v if isinstance(v, str) else json.dumps(v, ensure_ascii=False, sort_keys=True) if isinstance(v, (dict, list)) else str(v)
        return s.replace("\t", " ").replace("\n", " ").replace("\r", " ")

    lines = ["\t".join(TSV_COLS)]
    for r in agg["orms"]:
        row = {
            "orm": r["id"],
            "name": r["name"],
            "language": r["language"],
            "orm_version": r["orm_version"],
            "driver": r["driver"],
            "protocol": r["protocol"],
            "storage": r["storage"],
            "total": r["total"],
            "passed": r["passed"],
            "failed": r["failed"],
            "skipped": r["skipped"],
            "duration_ms": r["duration_ms"],
            "failure_categories": r["failure_categories"],
            "skip_policy": r["skip_policy"],
            "last_run_utc": r["last_run_utc"],
            "yasql_commit": r["yasql_commit"] + ("-dirty" if r["yasql_dirty"] else ""),
            "suite_source": r["suite_source"],
            "reproduce": r["reproduce"],
        }
        lines.append("\t".join(clean(row[c]) for c in TSV_COLS))
    return "\n".join(lines) + "\n"


def render_md(agg: dict) -> str:
    s = agg["summary"]
    lines = [
        "# ORM Compatibility Quality Report",
        "",
        "> Auto-generated by `scripts/generate_orm_report.py`; do not edit manually.",
        "> Refresh with `python3 scripts/generate_orm_report.py`; CI verifies `--check`.",
        "> Raw inputs: `reports/orm_runs/*.json`; machine-readable outputs: `reports/orm_compatibility.json` / `.tsv`.",
        "",
        "## Summary",
        "",
        f"- Overall status: **{s['status'].upper()}**",
        f"- ORM gates: **{s['orm_count']}**",
        f"- Real-client cases: **{s['total']}** (passed **{s['passed']}**, failed **{s['failed']}**, skipped **{s['skipped']}**)",
        f"- Total gate duration: **{s['duration_ms']} ms**",
        "- Runtime: yasql MySQL protocol, `--storage memory` (runner-local temporary process; no persisted data).",
        "",
        "| ORM | Language | Language/ORM version | Driver | Total | Pass | Fail | Skip | Duration ms | Last run (UTC) | yasql commit |",
        "| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | --- | --- |",
    ]
    for r in agg["orms"]:
        commit = r["yasql_commit"] + ("-dirty" if r["yasql_dirty"] else "")
        lines.append(
            f"| {r['name']} | {r['language']} | {r['orm_version']} | {r['driver']} | "
            f"{r['total']} | {r['passed']} | {r['failed']} | {r['skipped']} | "
            f"{r['duration_ms']} | {r['last_run_utc']} | `{commit}` |"
        )
    lines += [
        "",
        "## Gate details",
        "",
    ]
    for r in agg["orms"]:
        env = r["environment"]
        commit = r["yasql_commit"] + ("-dirty" if r["yasql_dirty"] else "")
        cats = ", ".join(f"{k}={v}" for k, v in r["failure_categories"].items()) or "none"
        lines += [
            f"### {r['name']} ({r['language']})",
            "",
            f"- Gate ID: `{r['id']}`",
            f"- Suite: {r['suite_description']}",
            f"- Suite source/version: `{r['suite_source']}` @ `{r['suite_version']}`",
            f"- ORM version: `{r['orm_version']}`",
            f"- Driver: `{r['driver']}`",
            f"- Counts: **{r['passed']}/{r['total']} passed**, {r['failed']} failed, {r['skipped']} skipped",
            f"- Failure categories: {cats}",
            f"- Skip policy: {r['skip_policy']}",
            f"- Skip details: {', '.join(r['skip_details']) if r['skip_details'] else 'none'}",
            f"- Environment: `{env.get('os')}/{env.get('arch')}`, platform=`{env.get('platform')}`, runtime=`{env.get('runtime')}`",
            f"- yasql: `{commit}` (version `{r['yasql_version']}`)",
            f"- Reproduce: `{r['reproduce']}`",
            "",
        ]
    lines += [
        "## CI policy",
        "",
        "- `.github/workflows/orm-weekly.yml` runs all gates weekly (Sunday 03:00 UTC) and on `workflow_dispatch`.",
        "- Upstream ORM suites, toolchains, dependencies, Go/Node/Maven/Composer caches and yasql logs live only under `RUNNER_TEMP` and are removed on exit.",
        "- yasql runs as `--storage memory`; no database files or vendored ORM sources are written to the repository.",
        "- Any non-zero failure fails the workflow. Do not weaken assertions, hide MySQL failures, or add enabled cases to skip lists.",
        "",
        "## Reproduce locally",
        "",
        "```bash",
        "cargo build --release",
        "bash tests/orm/run_gorm.sh",
        "bash tests/orm/run_xorm.sh",
        "bash tests/orm/run_gomysql_driver.sh",
        "bash tests/orm/run_sqlalchemy.sh",
        "bash tests/orm/run_prisma.sh",
        "bash tests/orm/run_hibernate.sh",
        "bash tests/orm/run_laravel.sh",
        "python3 scripts/generate_orm_report.py --check",
        "```",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    check = "--check" in sys.argv[1:]
    require_pass = "--allow-fail" not in sys.argv[1:]
    results = load_results()
    agg = aggregate(results)
    outputs = {
        OUT_JSON: render_json(agg),
        OUT_TSV: render_tsv(agg),
        OUT_MD: render_md(agg),
    }
    if check:
        for path, expected in outputs.items():
            current = path.read_text(encoding="utf-8") if path.exists() else ""
            if current != expected:
                print(f"{path.relative_to(ROOT)} is stale; run: python3 scripts/generate_orm_report.py", file=sys.stderr)
                return 1
        if require_pass and agg["summary"]["failed"] != 0:
            print(f"ORM compatibility report has {agg['summary']['failed']} failed cases", file=sys.stderr)
            return 1
        print(
            f"ORM report up to date: {agg['summary']['orm_count']} ORMs, "
            f"{agg['summary']['passed']}/{agg['summary']['total']} passed, "
            f"{agg['summary']['failed']} failed, {agg['summary']['skipped']} skipped"
        )
        return 0
    for path, text in outputs.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        print(f"wrote {path.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
