#!/usr/bin/env python3
"""Real-client (mysql-connector) checks for indexes, optimizer/EXPLAIN,
rows_scanned accounting, and ONLY_FULL_GROUP_BY.

Usage: tests/indexes_interop.py <port>
"""
import sys

import mysql.connector
from mysql.connector import Error

PORT = int(sys.argv[1])
fails = []
checks = 0


def check(label, got, want):
    global checks
    checks += 1
    if got == want:
        print(f"  ok   {label}")
    else:
        fails.append(label)
        print(f"  FAIL {label}: expected {want!r}, got {got!r}")


def rows(cur, sql):
    cur.execute(sql)
    return cur.fetchall()


def expect_error(label, cur, sql, code):
    global checks
    checks += 1
    try:
        cur.execute(sql)
        fails.append(label)
        print(f"  FAIL {label}: expected error {code} but statement succeeded")
    except Error as exc:
        if exc.errno == code:
            print(f"  ok   {label} -> {exc.errno}")
        else:
            fails.append(label)
            print(f"  FAIL {label}: expected error {code}, got {exc.errno} ({exc.msg})")


def rows_scanned(cur):
    cur.execute("SHOW STATUS LIKE 'rows_scanned'")
    return int(cur.fetchone()[1])


def main():
    cnx = mysql.connector.connect(
        host="127.0.0.1",
        port=PORT,
        user="root",
        password="",
        autocommit=True,
        ssl_disabled=True,
    )
    cur = cnx.cursor()

    cur.execute("CREATE TABLE ix (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))")
    vals = [f"({i},{i % 4},{i},'u{i}')" for i in range(1, 101)]
    cur.execute("INSERT INTO ix VALUES " + ",".join(vals))
    cur.execute("CREATE INDEX idx_a ON ix (a)")
    cur.execute("CREATE INDEX idx_ab ON ix (a, b)")
    cur.execute("CREATE UNIQUE INDEX idx_c ON ix (c)")
    cur.execute("CREATE INDEX idx_b ON ix (b)")

    # Metadata
    idx_rows = rows(cur, "SHOW INDEX FROM ix")
    check(
        "SHOW INDEX explicit BTREE",
        any(
            r[2] == "idx_a" and r[1] == 1 and r[10] == "BTREE"
            for r in idx_rows
        ),
        True,
    )
    check(
        "SHOW INDEX unique",
        any(r[2] == "idx_c" and r[1] == 0 for r in idx_rows),
        True,
    )
    check(
        "information_schema.statistics composite",
        rows(
            cur,
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE "
            "FROM information_schema.statistics WHERE TABLE_NAME='ix' "
            "AND INDEX_NAME='idx_ab' ORDER BY SEQ_IN_INDEX",
        ),
        [("idx_ab", 1, "a", "BTREE"), ("idx_ab", 1, "b", "BTREE")],
    )
    cur.execute("SHOW CREATE TABLE ix")
    create = cur.fetchone()[1]
    check("SHOW CREATE KEY", "KEY `idx_a` (`a`)" in create, True)
    check("SHOW CREATE UNIQUE KEY", "UNIQUE KEY `idx_c` (`c`)" in create, True)

    # Optimizer + EXPLAIN
    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a = 2")[0]
    check("EXPLAIN ref type", exp[3], "ref")
    check("EXPLAIN ref key", exp[5], "idx_a")
    check("EXPLAIN ref rows", exp[6], 25)
    check("EXPLAIN non-covering Extra", exp[7] or "", "")
    check(
        "ref query rows",
        rows(cur, "SELECT id FROM ix WHERE a = 2 ORDER BY id"),
        [(i,) for i in range(2, 101, 4)],
    )

    exp = rows(cur, "EXPLAIN SELECT a FROM ix WHERE a = 2")[0]
    check("EXPLAIN covering Extra", exp[7], "Using index")
    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a = 2 AND a + 0 = 2")[0]
    check("EXPLAIN ICP Extra", exp[7], "Using index condition")
    check(
        "ICP query rows",
        len(rows(cur, "SELECT id FROM ix WHERE a = 2 AND a + 0 = 2")),
        25,
    )
    exp = rows(cur, "EXPLAIN SELECT id FROM ix ORDER BY a DESC")[0]
    check("EXPLAIN index order type/key", (exp[3], exp[5]), ("index", "idx_a"))
    check(
        "EXPLAIN index order Extra",
        (exp[7] or "").startswith("Using index for order by"),
        True,
    )
    order_vals = [r[0] for r in rows(cur, "SELECT a FROM ix ORDER BY a DESC")]
    check("index order result sorted", order_vals == sorted(order_vals, reverse=True), True)

    # Join path selection and EXPLAIN visibility for joined tables
    cur.execute("CREATE TABLE ja (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO ja VALUES (1,10),(2,20)")
    cur.execute("CREATE TABLE jb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))")
    cur.execute("INSERT INTO jb VALUES (10,1,'x'),(11,2,'y'),(12,2,'z')")
    cur.execute("CREATE INDEX idx_jb_a ON jb (a_id)")
    jexp = rows(cur, "EXPLAIN SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1")
    check("EXPLAIN join row count", len(jexp), 2)
    check("EXPLAIN join base", (jexp[0][2], jexp[0][3], jexp[0][5]), ("ja", "const", "PRIMARY"))
    check("EXPLAIN join inner", (jexp[1][2], jexp[1][3], jexp[1][5]), ("jb", "ref", "idx_jb_a"))
    check(
        "join inner index result",
        rows(cur, "SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1"),
        [(1, "x")],
    )
    check(
        "join all matched rows",
        rows(cur, "SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id ORDER BY jb.id"),
        [(1, "x"), (2, "y"), (2, "z")],
    )
    cur.execute("DROP TABLE jb")
    cur.execute("DROP TABLE ja")

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40")[0]
    check("EXPLAIN composite range type", exp[3], "range")
    check("EXPLAIN composite range key", exp[5], "idx_ab")
    check("EXPLAIN composite range rows", exp[6], 5)
    check(
        "composite range result",
        rows(cur, "SELECT id FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40 ORDER BY id"),
        [(22,), (26,), (30,), (34,), (38,)],
    )

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a >= 2 AND a <= 3")[0]
    check("EXPLAIN single range type", exp[3], "range")
    check("EXPLAIN single range key", exp[5], "idx_a")
    check("EXPLAIN single range rows", exp[6], 50)
    check(
        "single range count",
        rows(cur, "SELECT COUNT(*) FROM ix WHERE a >= 2 AND a <= 3"),
        [(50,)],
    )

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE id = 42")[0]
    check("EXPLAIN const type", exp[3], "const")
    check("EXPLAIN const key", exp[5], "PRIMARY")
    check("EXPLAIN const rows", exp[6], 1)

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE c = 'u42'")[0]
    check("EXPLAIN unique index const", (exp[3], exp[5], exp[6]), ("const", "idx_c", 1))
    check("unique index lookup", rows(cur, "SELECT id FROM ix WHERE c='u42'"), [(42,)])

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a = 2 AND b = 30")[0]
    check("EXPLAIN composite equality", (exp[3], exp[5], exp[6]), ("ref", "idx_ab", 1))
    check(
        "composite equality lookup",
        rows(cur, "SELECT id FROM ix WHERE a=2 AND b=30"),
        [(30,)],
    )

    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE b + 0 = 30")[0]
    check("EXPLAIN full scan", (exp[3], exp[5], exp[6]), ("ALL", None, 100))

    # Index maintenance on UPDATE / DELETE / INSERT + uniqueness
    cur.execute("UPDATE ix SET a = 9 WHERE id = 2")
    check("update removes old index entry", rows(cur, "SELECT COUNT(*) FROM ix WHERE a=2 AND id=2"), [(0,)])
    check("update adds new index entry", rows(cur, "SELECT id FROM ix WHERE a=9"), [(2,)])
    expect_error(
        "unique index prevents duplicate update",
        cur,
        "UPDATE ix SET c='u1' WHERE id=3",
        1062,
    )
    cur.execute("UPDATE ix SET c='changed' WHERE id=3")
    check("unique index update", rows(cur, "SELECT id FROM ix WHERE c='changed'"), [(3,)])
    cur.execute("DELETE FROM ix WHERE id = 6")
    check("delete removes index entry", rows(cur, "SELECT id FROM ix WHERE a=2 AND b=6"), [])
    expect_error(
        "unique index prevents duplicate insert",
        cur,
        "INSERT INTO ix VALUES (101, 1, 1, 'u1')",
        1062,
    )

    # Index DDL errors
    expect_error("duplicate index name 1061", cur, "CREATE INDEX idx_a ON ix (b)", 1061)
    expect_error("unknown index column 1072", cur, "CREATE INDEX bad ON ix (nope)", 1072)
    expect_error("drop missing index 1091", cur, "DROP INDEX nope ON ix", 1091)
    cur.execute("CREATE TABLE dupt (x INT)")
    cur.execute("INSERT INTO dupt VALUES (1),(1)")
    expect_error("unique index over duplicates 1062", cur, "CREATE UNIQUE INDEX ux ON dupt (x)", 1062)

    # Index needed by a foreign key cannot be dropped
    cur.execute("CREATE TABLE fkp (id INT PRIMARY KEY, code INT)")
    cur.execute("INSERT INTO fkp VALUES (1, 10)")
    cur.execute("CREATE UNIQUE INDEX uq_code ON fkp (code)")
    cur.execute(
        "CREATE TABLE fkc (pid INT, CONSTRAINT fk_c FOREIGN KEY (pid) REFERENCES fkp(code))"
    )
    expect_error("drop FK-needed index 1553", cur, "DROP INDEX uq_code ON fkp", 1553)
    cur.execute("DROP TABLE fkc")
    cur.execute("DROP INDEX uq_code ON fkp")
    cur.execute("DROP TABLE fkp")

    # rows_scanned accounting: point=1, ref/range=matched rows, scan=examined
    cur.execute("CREATE TABLE rs (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))")
    rvals = [f"({i},{i % 4},{i},'r{i}')" for i in range(1, 101)]
    cur.execute("INSERT INTO rs VALUES " + ",".join(rvals))
    cur.execute("CREATE INDEX idx_rs_a ON rs (a)")
    cur.execute("CREATE INDEX idx_rs_ab ON rs (a, b)")
    cur.execute("CREATE INDEX idx_rs_b ON rs (b)")
    cur.execute("CREATE UNIQUE INDEX idx_rs_c ON rs (c)")

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE c = 'r50'")
    d = rows_scanned(cur) - before
    check("rows_scanned unique const", d, 1)

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE b = 50")
    check("rows_scanned nonunique ref", rows_scanned(cur) - before, 1)

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE a = 2")
    check("rows_scanned ref 25 rows", rows_scanned(cur) - before, 25)

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE a >= 2 AND a <= 3")
    check("rows_scanned range 50 rows", rows_scanned(cur) - before, 50)

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE b + 0 = 50")
    check("rows_scanned full scan 100 rows", rows_scanned(cur) - before, 100)

    before = rows_scanned(cur)
    rows(cur, "SELECT id FROM rs WHERE a = 2 AND b = 30")
    check("rows_scanned composite ref 1 row", rows_scanned(cur) - before, 1)

    before = rows_scanned(cur)
    got = rows(cur, "SELECT id FROM rs WHERE a = 2 AND a + 0 = 2 ORDER BY id")
    check("rows_scanned ICP index entries 25", rows_scanned(cur) - before, 25)
    check("ICP result 25 rows", len(got), 25)

    before = rows_scanned(cur)
    got = rows(cur, "SELECT id FROM rs WHERE a = 2 AND a + 0 = 3")
    check("rows_scanned ICP filtered 25", rows_scanned(cur) - before, 25)
    check("ICP filtered result empty", got, [])

    before = rows_scanned(cur)
    got = rows(cur, "SELECT id FROM rs ORDER BY a DESC")
    check("rows_scanned index order 100", rows_scanned(cur) - before, 100)
    check("index order result rows", len(got), 100)

    # ONLY_FULL_GROUP_BY
    check("default sql_mode contains ONLY_FULL_GROUP_BY", "ONLY_FULL_GROUP_BY" in rows(cur, "SELECT @@sql_mode")[0][0], True)
    expect_error(
        "non-grouped column rejected 1055",
        cur,
        "SELECT a, b, COUNT(*) FROM rs GROUP BY a",
        1055,
    )
    expect_error(
        "HAVING non-grouped column 1055",
        cur,
        "SELECT a FROM rs GROUP BY a HAVING b > 1",
        1055,
    )
    expect_error(
        "ORDER BY non-grouped column 1055",
        cur,
        "SELECT a, COUNT(*) FROM rs GROUP BY a ORDER BY b",
        1055,
    )
    check(
        "valid grouped query",
        rows(cur, "SELECT a, COUNT(*) FROM rs GROUP BY a ORDER BY a"),
        [(0, 25), (1, 25), (2, 25), (3, 25)],
    )
    check(
        "PK functional dependency",
        rows(cur, "SELECT id, a, b FROM rs GROUP BY id ORDER BY id LIMIT 1"),
        [(1, 1, 1)],
    )
    check(
        "expression from grouped column",
        rows(cur, "SELECT a + 1 AS k, COUNT(*) FROM rs GROUP BY a ORDER BY k LIMIT 1"),
        [(1, 25)],
    )
    cur.execute("SET SESSION sql_mode = ''")
    check("sql_mode cleared", rows(cur, "SELECT @@sql_mode"), [("",)])
    relax = rows(cur, "SELECT a, b, COUNT(*) FROM rs GROUP BY a ORDER BY a")
    check("relaxed grouping works when disabled", len(relax), 4)
    cur.execute("SET @@session.sql_mode = 'ONLY_FULL_GROUP_BY'")
    expect_error(
        "re-enabled ONLY_FULL_GROUP_BY",
        cur,
        "SELECT a, b, COUNT(*) FROM rs GROUP BY a",
        1055,
    )
    cur.execute("SET sql_mode = DEFAULT")
    check("SET sql_mode=DEFAULT restores strict mode", "ONLY_FULL_GROUP_BY" in rows(cur, "SELECT @@sql_mode")[0][0], True)

    # Drop indexes and verify optimizer falls back to scan
    cur.execute("DROP INDEX idx_a ON ix")
    cur.execute("DROP INDEX idx_ab ON ix")
    exp = rows(cur, "EXPLAIN SELECT * FROM ix WHERE a = 2")[0]
    check("dropped index falls back to ALL", exp[3], "ALL")

    # Prepared statement with indexed predicate
    pcur = cnx.cursor(prepared=True)
    pcur.execute("SELECT id FROM rs WHERE a = %s AND b = %s", (2, 30))
    check("prepared indexed lookup", pcur.fetchall(), [(30,)])
    pcur.close()

    cnx.close()
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== indexes/optimizer interop: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
