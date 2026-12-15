#!/usr/bin/env python3
"""Real-client (mysql-connector) check for views, triggers and stored routines.

Usage: tests/objects_interop.py <port> <setup|verify>

`setup` creates objects and checks all semantics. `verify` runs after a server
restart on the same WAL data directory and checks persistence/recovery, then
cleans the objects up. Exits non-zero if any expectation fails.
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


def setup(cur):
    cur.execute("CREATE TABLE obj_t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16) NOT NULL, x INT)")
    cur.execute("INSERT INTO obj_t (name, x) VALUES ('a', 1), ('b', 2)")

    # Views
    cur.execute("CREATE VIEW obj_v AS SELECT id, x * 2 AS doubled FROM obj_t")
    check("view select", rows(cur, "SELECT id, doubled FROM obj_v ORDER BY id"), [(1, 2), (2, 4)])
    cur.execute("CREATE OR REPLACE VIEW obj_v (uid, dv) AS SELECT id, x * 10 FROM obj_t")
    check("or replace + column aliases", rows(cur, "SELECT uid, dv FROM obj_v ORDER BY uid"), [(1, 10), (2, 20)])
    cur.execute("CREATE VIEW obj_v2 AS SELECT uid, dv + 5 AS dz FROM obj_v")
    check("nested view", rows(cur, "SELECT uid, dz FROM obj_v2 ORDER BY uid"), [(1, 15), (2, 25)])
    create_view = rows(cur, "SHOW CREATE VIEW obj_v")
    check(
        "show create view",
        "obj_v" in create_view[0][1] and "SELECT" in create_view[0][1],
        True,
    )
    cur.execute("SHOW FULL TABLES LIKE 'obj_%'")
    tables = {r[0]: r[1] for r in cur.fetchall()}
    check("show full tables base table", tables.get("obj_t"), "BASE TABLE")
    check("show full tables view", tables.get("obj_v"), "VIEW")
    check(
        "information_schema.views",
        rows(cur, "SELECT TABLE_NAME FROM information_schema.views WHERE TABLE_NAME = 'obj_v2'"),
        [("obj_v2",)],
    )

    # User variables
    cur.execute("SET @a = 5")
    cur.execute("SET @b := @a * 2")
    check("user variables", rows(cur, "SELECT @a, @b, @missing"), [(5, 10, None)])

    # Triggers: multiple BEFORE/AFTER, OLD/NEW, compound body
    cur.execute("CREATE TABLE obj_audit (ev VARCHAR(8), tid INT, oldx INT, newx INT)")
    cur.execute(
        """CREATE TRIGGER obj_bi BEFORE INSERT ON obj_t FOR EACH ROW
        BEGIN
          SET NEW.x = COALESCE(NEW.x, 0) + 1;
        END"""
    )
    cur.execute(
        "CREATE TRIGGER obj_bi2 BEFORE INSERT ON obj_t FOR EACH ROW SET NEW.x = NEW.x + 100"
    )
    cur.execute(
        "CREATE TRIGGER obj_ai AFTER INSERT ON obj_t FOR EACH ROW "
        "INSERT INTO obj_audit VALUES ('ins', NEW.id, NULL, NEW.x)"
    )
    cur.execute(
        "CREATE TRIGGER obj_au AFTER UPDATE ON obj_t FOR EACH ROW "
        "INSERT INTO obj_audit VALUES ('upd', OLD.id, OLD.x, NEW.x)"
    )
    cur.execute(
        "CREATE TRIGGER obj_ad AFTER DELETE ON obj_t FOR EACH ROW "
        "INSERT INTO obj_audit VALUES ('del', OLD.id, OLD.x, NULL)"
    )
    cur.execute("INSERT INTO obj_t (name, x) VALUES ('c', 5)")
    check("before triggers order", rows(cur, "SELECT id, x FROM obj_t WHERE name = 'c'"), [(3, 106)])
    check(
        "after insert trigger",
        rows(cur, "SELECT ev, tid, oldx, newx FROM obj_audit ORDER BY tid"),
        [("ins", 3, None, 106)],
    )
    cur.execute("UPDATE obj_t SET x = 20 WHERE name = 'c'")
    check("after update trigger", rows(cur, "SELECT oldx, newx FROM obj_audit WHERE ev = 'upd'"), [(106, 20)])
    cur.execute("DELETE FROM obj_t WHERE name = 'c'")
    check("after delete trigger", rows(cur, "SELECT ev, tid, oldx FROM obj_audit WHERE ev = 'del'"), [("del", 3, 20)])

    # Stored procedures / functions
    cur.execute(
        """CREATE PROCEDURE obj_p(IN a INT, INOUT b INT, OUT c INT)
        BEGIN
          DECLARE i INT DEFAULT 0;
          SET c = 0;
          lbl: WHILE i < a DO
            SET i = i + 1;
            IF i = 2 THEN ITERATE lbl; END IF;
            SET c = c + i;
          END WHILE;
          SET b = b + c;
        END"""
    )
    cur.execute("SET @b = 10")
    cur.execute("CALL obj_p(4, @b, @c)")
    check("procedure IN/OUT/INOUT", rows(cur, "SELECT @b, @c"), [(18, 8)])

    cur.execute(
        """CREATE PROCEDURE obj_into(IN pid INT, OUT val INT)
        BEGIN
          DECLARE v INT DEFAULT 0;
          SELECT x INTO v FROM obj_t WHERE id = pid;
          SET val = v + 1;
        END"""
    )
    cur.execute("SET @x = 0")
    cur.execute("CALL obj_into(1, @x)")
    check("select into local", rows(cur, "SELECT @x"), [(2,)])

    cur.execute(
        """CREATE FUNCTION obj_fact(n INT) RETURNS INT
        BEGIN
          IF n <= 1 THEN RETURN 1; END IF;
          RETURN n * obj_fact(n - 1);
        END"""
    )
    check("recursive function", rows(cur, "SELECT obj_fact(5)"), [(120,)])

    cur.execute(
        """CREATE FUNCTION obj_cnt() RETURNS INT
        BEGIN
          DECLARE n INT DEFAULT 0;
          SELECT COUNT(*) INTO n FROM obj_t;
          RETURN n;
        END"""
    )
    check("function with table query", rows(cur, "SELECT obj_cnt()"), [(2,)])

    # Metadata + errors
    trig = rows(
        cur,
        "SELECT TRIGGER_NAME FROM information_schema.triggers "
        "WHERE EVENT_OBJECT_TABLE = 'obj_t' ORDER BY ACTION_ORDER",
    )
    check("information_schema.triggers", [r[0] for r in trig], ["obj_bi", "obj_bi2", "obj_ai", "obj_au", "obj_ad"])
    routines = rows(
        cur,
        "SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.routines "
        "WHERE ROUTINE_NAME LIKE 'obj_%' ORDER BY ROUTINE_NAME",
    )
    check(
        "information_schema.routines",
        routines,
        [
            ("obj_cnt", "FUNCTION"),
            ("obj_fact", "FUNCTION"),
            ("obj_into", "PROCEDURE"),
            ("obj_p", "PROCEDURE"),
        ],
    )
    expect_error("duplicate view", cur, "CREATE VIEW obj_v AS SELECT 1", 1050)
    expect_error("missing view", cur, "DROP VIEW obj_missing", 1051)
    expect_error("duplicate trigger", cur, "CREATE TRIGGER obj_bi AFTER INSERT ON obj_t FOR EACH ROW SET NEW.x = 1", 1359)
    expect_error("missing trigger", cur, "DROP TRIGGER obj_missing", 1360)
    expect_error("set new in after trigger", cur, "CREATE TRIGGER obj_bad AFTER INSERT ON obj_t FOR EACH ROW SET NEW.x = 1", 1362)
    expect_error("old in insert trigger", cur, "CREATE TRIGGER obj_bad2 BEFORE INSERT ON obj_t FOR EACH ROW SET NEW.x = OLD.x", 1363)
    expect_error("duplicate procedure", cur, "CREATE PROCEDURE obj_p() BEGIN END", 1304)
    expect_error("missing procedure", cur, "DROP PROCEDURE obj_missing", 1305)
    expect_error("unknown function", cur, "SELECT no_such_fn(1)", 1305)
    expect_error("out argument not variable", cur, "CALL obj_p(1, 2, 3)", 1414)
    expect_error("wrong argument count", cur, "CALL obj_p(1)", 1318)


def verify(cur):
    # Views survived the crash/replay
    check("view persisted", rows(cur, "SELECT uid, dv FROM obj_v ORDER BY uid"), [(1, 10), (2, 20)])
    check("nested view persisted", rows(cur, "SELECT uid, dz FROM obj_v2 ORDER BY uid"), [(1, 15), (2, 25)])
    check("show create view persisted", "SELECT" in rows(cur, "SHOW CREATE VIEW obj_v")[0][1], True)
    check("user vars session scoped", rows(cur, "SELECT @a IS NULL"), [(1,)])

    # Triggers still fire on recovered table
    cur.execute("INSERT INTO obj_t (name, x) VALUES ('d', 5)")
    check("trigger before insert after restart", rows(cur, "SELECT id, x FROM obj_t WHERE name = 'd'"), [(4, 106)])
    check(
        "trigger after insert after restart",
        rows(cur, "SELECT ev, tid, oldx, newx FROM obj_audit WHERE tid = 4"),
        [("ins", 4, None, 106)],
    )
    cur.execute("UPDATE obj_t SET x = 20 WHERE name = 'd'")
    check(
        "trigger after update after restart",
        rows(cur, "SELECT oldx, newx FROM obj_audit WHERE ev = 'upd' AND tid = 4"),
        [(106, 20)],
    )
    cur.execute("DELETE FROM obj_t WHERE name = 'd'")
    check(
        "trigger after delete after restart",
        rows(cur, "SELECT ev, oldx FROM obj_audit WHERE ev = 'del' AND tid = 4"),
        [("del", 20)],
    )

    # Procedures/functions survived
    cur.execute("SET @b = 1")
    cur.execute("SET @c = 0")
    cur.execute("CALL obj_p(4, @b, @c)")
    check("procedure persisted", rows(cur, "SELECT @b, @c"), [(9, 8)])
    cur.execute("SET @x = 0")
    cur.execute("CALL obj_into(1, @x)")
    check("select into procedure persisted", rows(cur, "SELECT @x"), [(2,)])
    check("function persisted", rows(cur, "SELECT obj_fact(5), obj_cnt()"), [(120, 2)])

    check(
        "triggers persisted",
        rows(cur, "SELECT COUNT(*) FROM information_schema.triggers WHERE EVENT_OBJECT_TABLE = 'obj_t'"),
        [(5,)],
    )
    check(
        "routines persisted",
        rows(cur, "SELECT COUNT(*) FROM information_schema.routines WHERE ROUTINE_NAME LIKE 'obj_%'"),
        [(4,)],
    )
    check(
        "views persisted metadata",
        rows(cur, "SELECT COUNT(*) FROM information_schema.views WHERE TABLE_NAME LIKE 'obj_v%'"),
        [(2,)],
    )

    for sql in [
        "DROP TRIGGER obj_bi",
        "DROP TRIGGER obj_bi2",
        "DROP TRIGGER obj_ai",
        "DROP TRIGGER obj_au",
        "DROP TRIGGER obj_ad",
        "DROP PROCEDURE obj_p",
        "DROP PROCEDURE obj_into",
        "DROP FUNCTION obj_fact",
        "DROP FUNCTION obj_cnt",
        "DROP VIEW obj_v2",
        "DROP VIEW obj_v",
        "DROP TABLE obj_audit",
        "DROP TABLE obj_t",
    ]:
        cur.execute(sql)
    expect_error("view dropped", cur, "SELECT * FROM obj_v", 1146)


def main():
    cnx = mysql.connector.connect(
        host="127.0.0.1",
        port=PORT,
        user="root",
        password="",
        autocommit=True,
        ssl_disabled=True,
    )
    try:
        cur = cnx.cursor()
        if PHASE == "setup":
            setup(cur)
        elif PHASE == "verify":
            verify(cur)
        else:
            raise SystemExit(f"unknown phase {PHASE!r}")
    finally:
        cnx.close()
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== schema objects {PHASE}: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
