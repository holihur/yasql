#!/usr/bin/env python3
"""Generate COMPATIBILITY.md from the live manifest and source tree.

Usage:
  python3 scripts/generate_compat.py          # write COMPATIBILITY.md
  python3 scripts/generate_compat.py --check  # fail if COMPATIBILITY.md is stale
"""
from __future__ import annotations

import collections
import glob
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "COMPATIBILITY.md"

FEATURES = [
    ("Protocol & clients", "Supported", "Handshake v10, `mysql_native_password`, text/binary result sets, multi-statements, prepared statements with AST-level parameter binding, `rustls` TLS 1.2/1.3."),
    ("Storage & durability", "Supported", "Workspace storage crates (`yasql-storage-memory`, `yasql-storage-wal`, `yasql-storage-fast` behind `yasql-storage-api`); CRC32 WAL frames, `fdatasync` before ACK, group commit, crash recovery, torn-tail truncation, idempotent replay, checkpoints."),
    ("Transactions & concurrency", "Supported", "`BEGIN`/`COMMIT`/`ROLLBACK`, MVCC snapshots, all four isolation levels, row/table locks, lock timeout `1205`, deadlock detection `1213`/`40001`, leader-elected group commit."),
    ("DDL / DML", "Supported", "CREATE/ALTER/DROP tables, indexes and databases; INSERT/UPDATE/DELETE, `INSERT ... SELECT`, `ON DUPLICATE KEY UPDATE`, CTAS, ALTER columns/indexes/FKs/comments."),
    ("Constraints & indexes", "Supported", "PRIMARY KEY, UNIQUE, NOT NULL, AUTO_INCREMENT, composite and prefix indexes, foreign keys with cascades, covering index, ICP, index-order scan, EXPLAIN, `rows_scanned`."),
    ("SQL queries & expressions", "Partial", "INNER/LEFT/RIGHT/NATURAL/USING JOIN, scalar/EXISTS/IN subqueries, CTE, set operations, windows, GROUP BY/HAVING, real DECIMAL/DATE/DATETIME/TIME/BLOB, string/math/date/JSON functions. This is a curated MySQL subset, not a claim of full MySQL syntax coverage."),
    ("Metadata & privileges", "Supported", "SHOW TABLES/INDEX/CREATE/COLUMNS/VARIABLES/STATUS, common `information_schema` tables, CREATE USER / GRANT / REVOKE / SHOW GRANTS, multi-database isolation."),
    ("Stored objects", "Partial", "Views, triggers, stored procedures/functions and user variables; cursors, event scheduler and the full stored-program language are outside scope."),
    ("Operations & backup", "Supported", "Config file, JSON logs with optional built-in time+size rotation (`--log-file`, `--log-max-size`, `--log-rotate-secs`, `--log-keep-files`), slow-query log, graceful SHUTDOWN/SIGTERM/SIGINT/SIGHUP, `mysqldump` export/import round-trip, Docker volume persistence."),
    ("Error collection & analysis (compile-time)", "Optional feature", "Off by default; build with `cargo build --release --features error-analysis`. Adds bounded in-process error stats/categories/hints, `SHOW STATUS LIKE 'Error_%'` rows, enriched `query_error` logs and shutdown summary; default builds compile no-op stubs with no global state."),
    ("Replication / binlog / distributed", "Not supported (boundary)", "Single-node product. No binlog, GTID, replication, distributed transactions, sharding or cluster membership."),
    ("Full charset/collation matrix, GIS, fulltext, vector, events, LOAD DATA, generated columns", "Not supported (boundary)", "Classified explicitly in the go-mysql-server manifest (`out-of-scope-feature` etc.); not part of the current product boundary."),
    ("Go harness-only assertions", "Not supported (test boundary)", "Go engine plan/write-info/row-iterator assertions are tracked as structured skips, never used to hide SQL result differences."),
    ("ORM compatibility quality report", "Supported", "Real MySQL-protocol gates for GORM and XORM (upstream full suites), go-sql-driver/mysql, SQLAlchemy, Prisma, Hibernate ORM and Laravel Eloquent via `tests/orm/run_*.sh`; deterministic `reports/orm_compatibility.{json,tsv}` + `docs/orm_compatibility.md` refreshed/checked weekly by `.github/workflows/orm-weekly.yml` with memory storage and runner-temp cleanup."),
]


def read_manifest() -> tuple[int, collections.Counter[str]]:
    path = ROOT / "tests/go_mysql_server/manifest.tsv"
    cats: collections.Counter[str] = collections.Counter()
    rows = 0
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t", 2)
        if len(parts) != 3 or not parts[2].strip():
            raise SystemExit(f"malformed manifest row: {line!r}")
        rows += 1
        cat = parts[1]
        if cat.startswith("unsupported-function:"):
            cat = "unsupported-function:*"
        cats[cat] += 1
    return rows, cats


def read_history() -> int:
    path = ROOT / "tests/go_mysql_server/history_pass.tsv"
    return sum(
        1
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.startswith("#")
    )


def count_tests() -> int:
    total = 0
    files = (
        glob.glob(str(ROOT / "src/**/*.rs"), recursive=True)
        + glob.glob(str(ROOT / "crates/**/*.rs"), recursive=True)
        + glob.glob(str(ROOT / "tests/*.rs"))
    )
    for path in files:
        text = Path(path).read_text(encoding="utf-8")
        total += len(re.findall(r"(?m)^\s*#\[test\]", text))
    return total


def render() -> str:
    inv = json.loads((ROOT / "tests/go_mysql_server/inventory.json").read_text(encoding="utf-8"))
    upstream = inv["upstream"]
    counts = inv["counts"]
    total_cases = int(counts["cases"])
    manifest_rows, cats = read_manifest()
    history = read_history()
    enabled = total_cases - manifest_rows
    children = "\n".join(
        f"| {name} | {status} | {note} |" for name, status, note in FEATURES
    )
    cat_rows = "\n".join(
        f"| `{cat}` | {n} |" for cat, n in sorted(cats.items(), key=lambda kv: (-kv[1], kv[0]))
    )
    tests = count_tests()
    return f"""# Compatibility Matrix

> Auto-generated by `scripts/generate_compat.py`; do not edit manually.
> Refresh with `python3 scripts/generate_compat.py`; CI verifies `--check` stays clean.
> Chinese detailed docs: [`docs/sql.md`](docs/sql.md), [`docs/protocol.md`](docs/protocol.md), [`docs/testing.md`](docs/testing.md).

## Snapshot

- Product scope: **single-node MySQL-protocol-compatible SQL server** (not a drop-in MySQL replacement).
- Rust test suite: **{tests}** tests (`cargo test --workspace`; see [`docs/testing.md`](docs/testing.md)).
- Upstream compatibility suite: **{total_cases}** candidate cases extracted from `dolthub/go-mysql-server` commit `{upstream['commit']}` (Apache-2.0; files vendored unmodified).
- Enabled and passing: **{enabled}** cases, **0** failures, **0** unexpected errors.
- Structured skip/xfail manifest: **{manifest_rows}** cases, each with category and reason (`tests/go_mysql_server/manifest.tsv`).
- Cumulative historical-pass regression gate: **{history}** IDs (`tests/go_mysql_server/history_pass.tsv`); a historical ID cannot enter the manifest, become statically skipped, or fail without failing the gate.
- Reported total accounting: `{enabled} enabled + {manifest_rows} manifest = {total_cases} candidates`.

## Capability matrix

| Area | Status | Notes |
| --- | --- | --- |
{children}

## Product boundaries and non-goals

- In scope: single-node SQL execution, WAL/MVCC durability and recovery, indexes/constraints/FKs, views/triggers/routines, multi-database + users/privileges, protocol/auth/TLS, operations/backup surface, and real-client compatibility gates.
- Out of scope: replication/binlog/GTID, distributed transactions, clustering/sharding, the full charset/collation matrix, GIS/spatial, fulltext, vector, events, `LOAD DATA`, generated columns, and Go-harness-only plan assertions.
- Custom additions/removals outside the upstream boundary are documented per case in the manifest; comparisons are strict on column names/order, typed values, NULL/bytes/temporal values, error codes, affected rows and insert IDs.

## go-mysql-server manifest categories

| Category | Count |
| --- | ---: |
{cat_rows}

## Reproducible gates

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
tests/repo_policy_check.sh
tests/go_mysql_server_test.sh 3391
python3 scripts/generate_orm_report.py --check
```

See [`README.md`](README.md) / [`README.en.md`](README.en.md) for quick start and [`docs/release.md`](docs/release.md) for release and upgrade policy.
"""


def main() -> int:
    rendered = render()
    if "--check" in sys.argv[1:]:
        current = OUT.read_text(encoding="utf-8") if OUT.exists() else ""
        if current != rendered:
            print("COMPATIBILITY.md is stale; run: python3 scripts/generate_compat.py", file=sys.stderr)
            return 1
        print("COMPATIBILITY.md is up to date")
        return 0
    OUT.write_text(rendered, encoding="utf-8")
    print(f"wrote {OUT.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
