#!/usr/bin/env python3
"""Real-client checks for databases, users, GRANT/REVOKE/SHOW GRANTS and
authorization codes, including WAL crash recovery (mysql-connector +
SQLAlchemy).

Usage: tests/multidb_permissions_interop.py <port> <setup|verify>
"""
import sys

import mysql.connector
from mysql.connector import Error

PORT = int(sys.argv[1])
PHASE = sys.argv[2]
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


def connect(user="root", password="", database=None):
    kw = dict(
        host="127.0.0.1",
        port=PORT,
        user=user,
        password=password,
        autocommit=True,
        ssl_disabled=True,
    )
    if database is not None:
        kw["database"] = database
    return mysql.connector.connect(**kw)


def expect_connect_error(label, user, password, database, code):
    global checks
    checks += 1
    try:
        c = connect(user, password, database)
        c.close()
        fails.append(label)
        print(f"  FAIL {label}: connection unexpectedly succeeded")
    except Error as exc:
        if exc.errno == code:
            print(f"  ok   {label} -> {exc.errno}")
        else:
            fails.append(label)
            print(f"  FAIL {label}: expected error {code}, got {exc.errno} ({exc.msg})")


def setup():
    root = connect()
    cur = root.cursor()
    cur.execute("CREATE DATABASE appdb")
    expect_error("duplicate database 1007", cur, "CREATE DATABASE appdb", 1007)
    cur.execute("CREATE DATABASE IF NOT EXISTS appdb")
    cur.execute("CREATE DATABASE IF NOT EXISTS emptydb")
    cur.execute("CREATE TABLE appdb.t (id INT PRIMARY KEY, v VARCHAR(16))")
    cur.execute("INSERT INTO appdb.t VALUES (1, 'app')")
    cur.execute("CREATE VIEW appdb.v AS SELECT v FROM appdb.t")
    cur.execute("CREATE TABLE yasql.t (id INT PRIMARY KEY, v VARCHAR(16))")
    cur.execute("INSERT INTO yasql.t VALUES (1, 'base')")
    expect_error("qualified unknown database 1049", cur, "CREATE TABLE nodb.t (a INT)", 1049)

    cur.execute("SHOW TABLES FROM appdb")
    check("SHOW TABLES FROM column", cur.description[0][0], "Tables_in_appdb")
    check("SHOW TABLES FROM appdb rows", [r[0] for r in cur.fetchall()], ["t", "v"])
    cur.execute("SHOW FULL TABLES IN appdb")
    check("SHOW FULL TABLES IN appdb", sorted(cur.fetchall()), [("t", "BASE TABLE"), ("v", "VIEW")])
    expect_error("SHOW TABLES FROM unknown db 1049", cur, "SHOW TABLES FROM nodb", 1049)

    want_dbs = {"appdb", "emptydb", "yasql", "information_schema"}
    got_dbs = {r[0] for r in rows(cur, "SHOW DATABASES")}
    check("SHOW DATABASES root", want_dbs <= got_dbs, True)
    schemata = {r[0] for r in rows(cur, "SELECT SCHEMA_NAME FROM information_schema.schemata")}
    check("information_schema.schemata", want_dbs <= schemata, True)
    check(
        "information_schema.tables per database",
        rows(
            cur,
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            "WHERE TABLE_SCHEMA='appdb' ORDER BY TABLE_NAME",
        ),
        [("appdb", "t"), ("appdb", "v")],
    )
    check("database isolation appdb", rows(cur, "SELECT v FROM appdb.t"), [("app",)])
    check("database isolation yasql", rows(cur, "SELECT v FROM yasql.t"), [("base",)])
    app = connect(database="appdb")
    acur = app.cursor()
    check("initial database selection", rows(acur, "SELECT DATABASE()"), [("appdb",)])
    cur.execute("UPDATE appdb.t SET v='changed'")
    check("qualified DML targets appdb", rows(acur, "SELECT v FROM t"), [("changed",)])
    check("qualification isolates yasql", rows(cur, "SELECT v FROM yasql.t"), [("base",)])
    app.close()

    # Users and authentication
    cur.execute("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'")
    expect_error(
        "duplicate user 1396",
        cur,
        "CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'",
        1396,
    )
    cur.execute("CREATE USER IF NOT EXISTS 'alice'@'localhost' IDENTIFIED BY 'pw123'")
    expect_connect_error("wrong password 1045", "alice", "bad", None, 1045)
    expect_connect_error(
        "connect without database privilege 1044",
        "alice",
        "pw123",
        "appdb",
        1044,
    )
    alice = connect("alice", "pw123")
    al = alice.cursor()
    expect_error("table SELECT denied 1142", al, "SELECT * FROM appdb.t", 1142)
    expect_error("USE denied 1044", al, "USE appdb", 1044)
    expect_error("SHOW TABLES denied 1044", al, "SHOW TABLES", 1044)
    check(
        "SHOW DATABASES without grants",
        rows(al, "SHOW DATABASES"),
        [("information_schema",)],
    )

    cur.execute("GRANT SELECT ON appdb.* TO 'alice'@'localhost'")
    alice.close()
    alice = connect("alice", "pw123", "appdb")
    al = alice.cursor()
    check("granted SELECT on appdb", rows(al, "SELECT v FROM t"), [("changed",)])
    check("granted SELECT through view", rows(al, "SELECT v FROM v"), [("changed",)])
    check("SHOW TABLES filtered", rows(al, "SHOW TABLES"), [("t",), ("v",)])
    check("SHOW TABLES FROM granted db", rows(al, "SHOW TABLES FROM appdb"), [("t",), ("v",)])
    expect_error("SHOW TABLES FROM denied db 1044", al, "SHOW TABLES FROM yasql", 1044)
    check(
        "SHOW DATABASES filtered",
        rows(al, "SHOW DATABASES"),
        [("appdb",), ("information_schema",)],
    )
    expect_error("INSERT denied 1142", al, "INSERT INTO t VALUES (2,'no')", 1142)
    expect_error("CREATE TABLE denied 1142", al, "CREATE TABLE t2 (a INT)", 1142)
    grants = [r[0] for r in rows(al, "SHOW GRANTS")]
    check(
        "SHOW GRANTS own",
        any("GRANT SELECT ON `appdb`.* TO 'alice'@'localhost'" in g for g in grants),
        True,
    )

    cur.execute("GRANT ALL ON appdb.* TO 'alice'@'localhost'")
    al.execute("CREATE TABLE t2 (a INT PRIMARY KEY, b INT)")
    al.execute("INSERT INTO t2 VALUES (1, 10)")
    al.execute("UPDATE t2 SET b = 20 WHERE a = 1")
    al.execute("CREATE INDEX t2_b ON t2 (b)")
    al.execute("DROP INDEX t2_b ON t2")
    al.execute("CREATE VIEW v2 AS SELECT b FROM t2")
    al.execute("DROP VIEW v2")
    al.execute("DELETE FROM t2")
    al.execute("DROP TABLE t2")
    expect_error("CREATE USER denied 1227", al, "CREATE USER 'x' IDENTIFIED BY 'y'", 1227)
    expect_error("GRANT denied 1227", al, "GRANT SELECT ON appdb.* TO 'root'", 1227)
    expect_error("DROP USER denied 1227", al, "DROP USER 'root'", 1227)
    expect_error("CREATE DATABASE denied 1044", al, "CREATE DATABASE denied_db", 1044)
    expect_error("DROP DATABASE denied 1044", al, "DROP DATABASE yasql", 1044)

    cur.execute("REVOKE INSERT ON appdb.* FROM 'alice'@'localhost'")
    expect_error("REVOKE INSERT effective", al, "INSERT INTO t VALUES (2,'no')", 1142)
    alice.close()

    # Global grant + REVOKE
    cur.execute("CREATE USER 'bob' IDENTIFIED BY 'pw2'")
    expect_connect_error("bob wrong password 1045", "bob", "bad", None, 1045)
    bob = connect("bob", "pw2")
    bc = bob.cursor()
    check(
        "bob USAGE grant",
        rows(bc, "SHOW GRANTS"),
        [("GRANT USAGE ON *.* TO 'bob'@'%'",)],
    )
    expect_error("bob denied SELECT 1142", bc, "SELECT * FROM appdb.t", 1142)
    cur.execute("GRANT SELECT ON *.* TO 'bob'@'%'")
    check("bob global SELECT appdb", rows(bc, "SELECT v FROM appdb.t"), [("changed",)])
    check("bob global SELECT yasql", rows(bc, "SELECT v FROM yasql.t"), [("base",)])
    expect_error("bob global INSERT denied 1142", bc, "INSERT INTO appdb.t VALUES (3,'no')", 1142)
    cur.execute("REVOKE SELECT ON *.* FROM 'bob'@'%'")
    expect_error("bob SELECT after revoke 1142", bc, "SELECT v FROM appdb.t", 1142)
    check("bob SHOW DATABASES after revoke", rows(bc, "SHOW DATABASES"), [("information_schema",)])
    bob.close()

    # SHOW GRANTS for root / explicit account
    check(
        "root grants",
        any(
            "GRANT ALL PRIVILEGES ON *.* TO 'root'@'localhost' WITH GRANT OPTION" in r[0]
            for r in rows(cur, "SHOW GRANTS")
        ),
        True,
    )
    check(
        "SHOW GRANTS FOR account",
        any(
            "ON `appdb`.* TO 'alice'@'localhost'" in r[0]
            for r in rows(cur, "SHOW GRANTS FOR 'alice'@'localhost'")
        ),
        True,
    )

    cur.execute("DROP USER 'bob'@'%'")
    expect_connect_error("dropped user auth fails 1045", "bob", "pw2", None, 1045)
    expect_error("drop missing user 1396", cur, "DROP USER 'bob'@'%'", 1396)
    cur.execute("DROP USER IF EXISTS 'bob'@'%'")

    # Database drop semantics (non-empty DB removed, missing errors)
    cur.execute("CREATE DATABASE tempdb")
    cur.execute("CREATE TABLE tempdb.tmp (a INT)")
    cur.execute("INSERT INTO tempdb.tmp VALUES (1)")
    cur.execute("DROP DATABASE tempdb")
    expect_error("dropped database USE 1049", cur, "USE tempdb", 1049)
    expect_error("drop missing database 1008", cur, "DROP DATABASE tempdb", 1008)
    cur.execute("DROP DATABASE IF EXISTS tempdb")
    expect_error("dropped database table 1146", cur, "SELECT * FROM tempdb.tmp", 1146)

    # Persistent state for the WAL crash-recovery phase
    cur.execute("CREATE DATABASE persistdb")
    cur.execute("CREATE TABLE persistdb.t (id INT PRIMARY KEY, v VARCHAR(16))")
    cur.execute("INSERT INTO persistdb.t VALUES (1, 'persist')")
    cur.execute("CREATE VIEW persistdb.v AS SELECT v FROM persistdb.t")
    cur.execute("CREATE USER 'persistu'@'localhost' IDENTIFIED BY 'secret'")
    cur.execute("GRANT SELECT ON persistdb.* TO 'persistu'@'localhost'")

    # SQLAlchemy check as restricted user before restart
    from sqlalchemy import create_engine, text
    from sqlalchemy.exc import DBAPIError

    url = f"mysql+mysqlconnector://persistu:secret@127.0.0.1:{PORT}/persistdb"
    engine = create_engine(url, pool_pre_ping=True)
    with engine.connect() as conn:
        check(
            "SQLAlchemy restricted SELECT",
            conn.execute(text("SELECT v FROM t")).scalar(),
            "persist",
        )
        try:
            conn.execute(text("INSERT INTO t VALUES (2, 'no')"))
            conn.commit()
            fails.append("SQLAlchemy restricted INSERT")
            print("  FAIL SQLAlchemy restricted INSERT: succeeded")
        except DBAPIError as exc:
            code = getattr(exc.orig, "errno", None)
            check("SQLAlchemy restricted INSERT 1142", code, 1142)
    engine.dispose()

    # Clean per-session objects; keep persistdb/emptydb/persistu.
    alice.close()
    cur.execute("DROP DATABASE appdb")
    cur.execute("DROP TABLE yasql.t")
    cur.execute("DROP USER 'alice'@'localhost'")
    root.close()


def verify():
    from sqlalchemy import create_engine, text
    from sqlalchemy.exc import DBAPIError

    root = connect()
    cur = root.cursor()
    got_dbs = {r[0] for r in rows(cur, "SHOW DATABASES")}
    check(
        "databases survived restart",
        {"persistdb", "emptydb", "yasql", "information_schema"} <= got_dbs,
        True,
    )
    check(
        "schemata survived restart",
        {"persistdb", "emptydb"}
        <= {r[0] for r in rows(cur, "SELECT SCHEMA_NAME FROM information_schema.schemata")},
        True,
    )
    check(
        "persisted table/view metadata",
        rows(
            cur,
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            "WHERE TABLE_SCHEMA='persistdb' ORDER BY TABLE_NAME",
        ),
        [("persistdb", "t"), ("persistdb", "v")],
    )
    check("persisted table data", rows(cur, "SELECT v FROM persistdb.t"), [("persist",)])
    check("persisted view", rows(cur, "SELECT v FROM persistdb.v"), [("persist",)])

    expect_connect_error("persisted user wrong password 1045", "persistu", "bad", "persistdb", 1045)
    u = connect("persistu", "secret", "persistdb")
    uc = u.cursor()
    check("persisted user SELECT", rows(uc, "SELECT v FROM t"), [("persist",)])
    check(
        "persisted user SHOW DATABASES",
        rows(uc, "SHOW DATABASES"),
        [("information_schema",), ("persistdb",)],
    )
    check("persisted user SHOW TABLES", rows(uc, "SHOW TABLES"), [("t",), ("v",)])
    expect_error("persisted user INSERT denied 1142", uc, "INSERT INTO t VALUES (2,'no')", 1142)
    expect_error("persisted user USE yasql denied 1044", uc, "USE yasql", 1044)
    grants = [r[0] for r in rows(uc, "SHOW GRANTS")]
    check(
        "persisted grants",
        any("GRANT SELECT ON `persistdb`.* TO 'persistu'@'localhost'" in g for g in grants),
        True,
    )
    u.close()

    url = f"mysql+mysqlconnector://persistu:secret@127.0.0.1:{PORT}/persistdb"
    engine = create_engine(url, pool_pre_ping=True)
    with engine.connect() as conn:
        check(
            "SQLAlchemy persisted SELECT",
            conn.execute(text("SELECT v FROM t")).scalar(),
            "persist",
        )
        try:
            conn.execute(text("INSERT INTO t VALUES (3, 'no')"))
            conn.commit()
            fails.append("SQLAlchemy persisted INSERT")
            print("  FAIL SQLAlchemy persisted INSERT: succeeded")
        except DBAPIError as exc:
            check(
                "SQLAlchemy persisted INSERT 1142",
                getattr(exc.orig, "errno", None),
                1142,
            )
    engine.dispose()

    # Revoke persists and is enforced
    cur.execute("REVOKE SELECT ON persistdb.* FROM 'persistu'@'localhost'")
    expect_connect_error(
        "revoked user database connect denied 1044",
        "persistu",
        "secret",
        "persistdb",
        1044,
    )
    u = connect("persistu", "secret")
    uc = u.cursor()
    expect_error("revoke persisted user 1142", uc, "SELECT v FROM persistdb.t", 1142)
    u.close()
    cur.execute("DROP USER 'persistu'@'localhost'")
    expect_connect_error("dropped persisted user 1045", "persistu", "secret", "persistdb", 1045)

    # Dropping non-empty and empty databases after restart
    cur.execute("CREATE TABLE persistdb.t2 (a INT)")
    cur.execute("DROP DATABASE persistdb")
    expect_error("persistdb dropped", cur, "SELECT * FROM persistdb.t", 1146)
    cur.execute("DROP DATABASE emptydb")
    expect_error("emptydb dropped", cur, "USE emptydb", 1049)
    expect_error("root SHOW GRANTS", cur, "SHOW GRANTS FOR 'missing'@'localhost'", 1141)
    root.close()


def main():
    if PHASE == "setup":
        setup()
    elif PHASE == "verify":
        verify()
    else:
        raise SystemExit(f"unknown phase {PHASE!r}")
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== multi-db/permissions {PHASE}: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
