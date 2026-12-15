#!/usr/bin/env python3
"""SQLAlchemy interop check for yasql (MySQL dialect via mysql-connector).

Usage: tests/sqlalchemy_interop.py [port]
Exits non-zero on the first failed expectation.
"""
import sys
from decimal import Decimal

import sqlalchemy as sa
from sqlalchemy import text

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 3306
URL = f"mysql+mysqlconnector://root:@127.0.0.1:{PORT}/yasql"
fails = []


def check(label, got, want):
    if got == want:
        print(f"  ok   {label}: {got!r}")
    else:
        fails.append(label)
        print(f"  FAIL {label}: expected {want!r}, got {got!r}")


engine = sa.create_engine(URL)

with engine.connect() as c:
    check("text select", c.execute(text("SELECT 1")).scalar(), 1)
    check("server version", c.execute(text("SELECT VERSION()")).scalar(), "8.0.0-yasql")

md = sa.MetaData()
t = sa.Table(
    "sa_t",
    md,
    sa.Column("id", sa.Integer, primary_key=True, autoincrement=True),
    sa.Column("name", sa.String(16), nullable=False),
    sa.Column("price", sa.Numeric(8, 2)),
)
md.drop_all(engine)
md.create_all(engine)
print("  ok   create_all")

with engine.begin() as conn:
    conn.execute(
        t.insert(),
        [{"name": "a", "price": "1.25"}, {"name": "b", "price": "2.50"}],
    )
with engine.connect() as c:
    rows = c.execute(sa.select(t).order_by(t.c.id)).fetchall()
check("select rows", rows, [(1, "a", Decimal("1.25")), (2, "b", Decimal("2.50"))])

# transaction rollback through SQLAlchemy
try:
    with engine.begin() as conn:
        conn.execute(t.insert(), {"name": "rollback-me", "price": "0.01"})
        raise RuntimeError("boom")
except RuntimeError:
    pass
with engine.connect() as c:
    check(
        "rollback dropped the row",
        c.execute(text("SELECT id FROM sa_t WHERE name = 'rollback-me'")).fetchall(),
        [],
    )

# server-side error surfaces as a DBAPI error
try:
    with engine.connect() as c:
        c.execute(text("SELECT * FROM nope"))
    check("missing table raises", False, True)
except sa.exc.ProgrammingError as e:
    check("missing table sqlstate", e.orig.args[0] if e.orig.args else None, 1146)

# reflection
insp = sa.inspect(engine)
tables = insp.get_table_names()
check("table names", "sa_t" in tables, True)
cols = insp.get_columns("sa_t")
check("reflected column names", [c["name"] for c in cols], ["id", "name", "price"])
check("reflected pk", insp.get_pk_constraint("sa_t")["constrained_columns"], ["id"])
check("reflected numeric", str(cols[2]["type"]), "DECIMAL(8, 2)")

md.drop_all(engine)
with engine.connect() as c:
    check(
        "drop_all removed the table",
        c.execute(text("SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_NAME = 'sa_t'")).fetchall(),
        [],
    )

if fails:
    print(f"\n{len(fails)} failure(s)")
    sys.exit(1)
print("\nall sqlalchemy checks passed")
