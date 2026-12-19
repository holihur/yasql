#!/usr/bin/env python3
"""Real MySQL-protocol SQLAlchemy compatibility suite for yasql."""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import platform
import sys
import time
from decimal import Decimal
from pathlib import Path

import mysql.connector
import sqlalchemy as sa
from sqlalchemy import (
    Boolean, Column, DateTime, ForeignKey, Index, Integer, LargeBinary,
    MetaData, Numeric, String, Table, UniqueConstraint, text,
)
from sqlalchemy.exc import IntegrityError, OperationalError, ProgrammingError

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from orm_result import write_result  # noqa: E402

DB = "orm_sqlalchemy"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=int(os.environ.get("ORM_PORT", "3312")))
    ap.add_argument("--report", default=str(ROOT / "reports/orm_runs/sqlalchemy.json"))
    ns = ap.parse_args()
    started = time.monotonic_ns()
    total = passed = failed = 0
    cats: dict[str, int] = {}

    def check(label: str, category: str, fn):
        nonlocal total, passed, failed
        total += 1
        try:
            fn()
            passed += 1
            print(f"  ok   {label}")
        except Exception as exc:  # noqa: BLE001
            failed += 1
            cats[category] = cats.get(category, 0) + 1
            print(f"  FAIL {label}: {type(exc).__name__}: {exc}")

    boot = mysql.connector.connect(
        host="127.0.0.1", port=ns.port, user="root", password="", autocommit=True
    )
    boot.cursor().execute(f"CREATE DATABASE IF NOT EXISTS {DB}")
    boot.close()

    url = f"mysql+mysqlconnector://root:@127.0.0.1:{ns.port}/{DB}?charset=utf8mb4"
    engine = sa.create_engine(url, pool_pre_ping=True)

    with engine.connect() as c:
        check("connection select belongs to sqlalchemy", "connection",
              lambda: _eq(c.execute(text("SELECT 42")).scalar(), 42))
        check("health check", "connection",
              lambda: _eq(c.execute(text("SELECT 1")).scalar(), 1))

    md = MetaData()
    parent = Table(
        "sa_parent", md,
        Column("id", Integer, primary_key=True, autoincrement=True),
        Column("code", String(16), nullable=False, unique=True),
        Column("name", String(64), nullable=True),
        Column("amount", Numeric(10, 2), nullable=True),
        Column("active", Boolean, nullable=False, default=True),
        Column("created_at", DateTime, nullable=True),
        Column("payload", LargeBinary, nullable=True),
    )
    child = Table(
        "sa_child", md,
        Column("id", Integer, primary_key=True, autoincrement=True),
        Column("parent_id", Integer, ForeignKey("sa_parent.id", ondelete="CASCADE"), nullable=False),
        Column("note", String(100), nullable=True),
        UniqueConstraint("parent_id", "note", name="uq_sa_child_parent_note"),
        Index("ix_sa_child_note", "note"),
    )

    engine.dispose()
    engine = sa.create_engine(url, pool_pre_ping=True)
    with engine.begin() as c:
        md.drop_all(c)
    engine.dispose()
    # drop_all on a fresh DB executes DROP TABLE IF EXISTS; keep using engine.

    def t_create_all():
        md.create_all(engine)
        insp = sa.inspect(engine)
        assert "sa_parent" in insp.get_table_names()
        assert "sa_child" in insp.get_table_names()
    check("DDL create_all + table reflection", "ddl", t_create_all)

    def t_columns():
        insp = sa.inspect(engine)
        cols = insp.get_columns("sa_parent")
        assert [c["name"] for c in cols] == [
            "id", "code", "name", "amount", "active", "created_at", "payload"
        ]
        byname = {c["name"]: c for c in cols}
        assert byname["id"]["autoincrement"] is True
        assert byname["code"]["nullable"] is False
        assert byname["name"]["nullable"] is True
        assert str(byname["amount"]["type"]) == "DECIMAL(10, 2)"
    check("column reflection metadata", "reflection", t_columns)

    def t_pk_fk_idx():
        insp = sa.inspect(engine)
        assert insp.get_pk_constraint("sa_parent")["constrained_columns"] == ["id"]
        fks = insp.get_foreign_keys("sa_child")
        assert len(fks) >= 1
        assert fks[0]["referred_table"] == "sa_parent"
        assert fks[0]["constrained_columns"] == ["parent_id"]
        assert fks[0]["referred_columns"] == ["id"]
        idx_names = {i["name"] for i in insp.get_indexes("sa_child")}
        assert "ix_sa_child_note" in idx_names
        uqs = insp.get_unique_constraints("sa_parent")
        assert any(u["column_names"] == ["code"] for u in uqs)
    check("PK/FK/index/unique reflection", "reflection", t_pk_fk_idx)

    now = dt.datetime(2026, 1, 2, 3, 4, 5)
    blob = bytes(range(256))

    def t_insert_types():
        with engine.begin() as c:
            c.execute(parent.insert(), [
                {"code": "p1", "name": "alpha", "amount": Decimal("12.34"), "active": True, "created_at": now, "payload": blob},
                {"code": "p2", "name": None, "amount": None, "active": False, "created_at": None, "payload": None},
            ])
            c.execute(child.insert(), [
                {"parent_id": 1, "note": "n1"},
                {"parent_id": 1, "note": "n2"},
                {"parent_id": 2, "note": None},
            ])
        with engine.connect() as c:
            assert c.execute(text("SELECT COUNT(*) FROM sa_parent")).scalar() == 2
            assert c.execute(text("SELECT COUNT(*) FROM sa_child")).scalar() == 3
    check("INSERT executemany / DECIMAL / NULL / bool / datetime / BLOB", "dml", t_insert_types)

    def t_select_types():
        with engine.connect() as c:
            rows = c.execute(sa.select(parent).order_by(parent.c.id)).fetchall()
            assert len(rows) == 2
            r0, r1 = rows
            assert (r0.id, r0.code, r0.name, r0.amount, bool(r0.active), r0.created_at, bytes(r0.payload)) == (
                1, "p1", "alpha", Decimal("12.34"), True, now, blob
            )
            assert r1.name is None and r1.amount is None and r1.created_at is None and r1.payload is None
    check("SELECT typed row values and NULL", "query", t_select_types)

    def t_update_delete():
        with engine.begin() as c:
            r = c.execute(parent.update().where(parent.c.code == "p2").values(name="beta", amount="20.50"))
            assert r.rowcount == 1
            r = c.execute(child.delete().where(child.c.note == "n2"))
            assert r.rowcount == 1
        with engine.connect() as c:
            assert c.execute(text("SELECT name FROM sa_parent WHERE code='p2'")).scalar() == "beta"
            assert c.execute(text("SELECT COUNT(*) FROM sa_child")).scalar() == 2
    check("UPDATE/DELETE rowcount and ordering", "dml", t_update_delete)

    def t_rollback():
        with engine.connect() as c:
            trans = c.begin()
            c.execute(parent.insert(), {"code": "rollback", "active": False})
            trans.rollback()
        with engine.connect() as c:
            assert c.execute(text("SELECT COUNT(*) FROM sa_parent WHERE code='rollback'")).scalar() == 0
    check("transaction rollback through DBAPI", "transaction", t_rollback)

    def t_savepoint():
        with engine.connect() as c:
            outer = c.begin()
            c.execute(parent.insert(), {"code": "sp_outer", "active": True})
            nested = c.begin_nested()
            c.execute(parent.insert(), {"code": "sp_inner", "active": True})
            nested.rollback()
            c.execute(parent.insert(), {"code": "sp_after", "active": True})
            outer.commit()
        with engine.connect() as c:
            codes = [r[0] for r in c.execute(text(
                "SELECT code FROM sa_parent WHERE code LIKE 'sp_%' ORDER BY code"
            ))]
            assert codes == ["sp_after", "sp_outer"], codes
    check("nested transaction SAVEPOINT rollback", "transaction", t_savepoint)

    def t_fk_error():
        with engine.connect() as c:
            trans = c.begin()
            try:
                c.execute(child.insert(), {"parent_id": 99999, "note": "orphan"})
                raise AssertionError("FK insert unexpectedly succeeded")
            except IntegrityError as exc:
                orig = getattr(exc, "orig", None)
                assert getattr(orig, "errno", None) == 1452, repr(exc)
                trans.rollback()
    check("foreign key violation maps to 1452", "constraints", t_fk_error)

    def t_unique_error():
        with engine.connect() as c:
            trans = c.begin()
            try:
                c.execute(parent.insert(), {"code": "p1", "active": True})
                raise AssertionError("unique insert unexpectedly succeeded")
            except IntegrityError as exc:
                assert getattr(getattr(exc, "orig", None), "errno", None) == 1062, repr(exc)
                trans.rollback()
    check("unique violation maps to 1062", "constraints", t_unique_error)

    def t_on_dup():
        from sqlalchemy.dialects.mysql import insert as mysql_insert
        stmt = mysql_insert(parent).values(code="p1", name="upsert", active=True)
        stmt = stmt.on_duplicate_key_update(name=stmt.inserted.name)
        with engine.begin() as c:
            c.execute(stmt)
        with engine.connect() as c:
            assert c.execute(text("SELECT name FROM sa_parent WHERE code='p1'")).scalar() == "upsert"
    check("MySQL ON DUPLICATE KEY UPDATE", "dml", t_on_dup)

    def t_errors():
        with engine.connect() as c:
            try:
                c.execute(text("SELECT * FROM missing_table_xyz"))
                raise AssertionError("missing table succeeded")
            except ProgrammingError as exc:
                assert getattr(getattr(exc, "orig", None), "errno", None) == 1146, repr(exc)
            assert c.execute(text("SELECT 7")).scalar() == 7
            try:
                c.execute(text("SELECT nope FROM sa_parent"))
                raise AssertionError("missing column succeeded")
            except sa.exc.DBAPIError as exc:
                assert getattr(getattr(exc, "orig", None), "errno", None) == 1054, repr(exc)
            assert c.execute(text("SELECT 8")).scalar() == 8
    check("server errors surface with MySQL errno and connection recovers", "errors", t_errors)

    def t_join_query():
        with engine.connect() as c:
            rows = c.execute(sa.select(parent.c.code, child.c.note).select_from(
                parent.join(child, parent.c.id == child.c.parent_id)
            ).order_by(parent.c.code, child.c.note)).fetchall()
            assert rows == [("p1", "n1"), ("p2", None)] or rows == [("p1", "n1"), ("p2", None)], rows
    check("JOIN + ORDER BY through SQLAlchemy expression language", "query", t_join_query)

    def t_drop_all():
        md.drop_all(engine)
        insp = sa.inspect(engine)
        assert "sa_parent" not in insp.get_table_names()
    check("DDL drop_all cleanup", "ddl", t_drop_all)

    engine.dispose()
    duration_ms = int((time.monotonic_ns() - started) // 1_000_000)
    suite_hash = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()[:12]
    write_result(
        out=ns.report,
        id="sqlalchemy",
        name="SQLAlchemy",
        language="Python",
        driver=f"SQLAlchemy {sa.__version__} + mysql-connector-python {mysql.connector.__version__}",
        orm_version=sa.__version__,
        suite_source="tests/orm/sqlalchemy_suite.py",
        suite_version=suite_hash,
        total=total,
        passed=passed,
        failed=failed,
        skipped=0,
        duration_ms=duration_ms,
        skip_policy="none: all checks execute against real MySQL protocol with --storage memory",
        skip_details=[],
        failure_categories=cats,
        runtime=f"python{platform.python_version()} on {platform.system().lower()}/{platform.machine()}",
        reproduce="bash tests/orm/run_sqlalchemy.sh",
    )
    print(f"SQLAlchemy ORM gate: passed={passed}/{total} failed={failed}")
    return 0 if failed == 0 else 1


def _eq(a, b):
    if a != b:
        raise AssertionError(f"expected {b!r}, got {a!r}")


if __name__ == "__main__":
    raise SystemExit(main())
