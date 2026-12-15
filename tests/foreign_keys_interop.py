#!/usr/bin/env python3
"""Real-client (mysql-connector) checks for foreign keys: DDL, cascade
actions, error codes, metadata, and WAL crash recovery.

Usage: tests/foreign_keys_interop.py <port> <setup|verify>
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
    # Basic ON DELETE/UPDATE CASCADE
    cur.execute("CREATE TABLE fkp (id INT PRIMARY KEY, code INT UNIQUE)")
    cur.execute(
        "CREATE TABLE fkc (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_persist FOREIGN KEY (pid) REFERENCES fkp(id) "
        "ON DELETE CASCADE ON UPDATE CASCADE)"
    )
    cur.execute("INSERT INTO fkp VALUES (1,10),(2,20)")
    cur.execute("INSERT INTO fkc VALUES (10,1),(11,2)")
    check("nullable FK allowed", rows(cur, "SELECT COUNT(*) FROM fkc"), [(2,)])
    expect_error("child insert orphan 1452", cur, "INSERT INTO fkc VALUES (12,99)", 1452)
    cur.execute("DELETE FROM fkp WHERE id = 1")
    check("on delete cascade", rows(cur, "SELECT id FROM fkc ORDER BY id"), [(11,)])
    cur.execute("UPDATE fkp SET id = 20 WHERE id = 2")
    check("on update cascade", rows(cur, "SELECT pid FROM fkc WHERE id = 11"), [(20,)])
    cur.execute("DROP TABLE fkc")
    cur.execute("DROP TABLE fkp")

    # ON DELETE/UPDATE SET NULL
    cur.execute("CREATE TABLE fp2 (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE fc2 (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_setnull FOREIGN KEY (pid) REFERENCES fp2(id) "
        "ON DELETE SET NULL ON UPDATE SET NULL)"
    )
    cur.execute("INSERT INTO fp2 VALUES (1),(2)")
    cur.execute("INSERT INTO fc2 VALUES (1,1),(2,2)")
    cur.execute("DELETE FROM fp2 WHERE id = 1")
    cur.execute("UPDATE fp2 SET id = 30 WHERE id = 2")
    check("set null delete/update", rows(cur, "SELECT pid FROM fc2 ORDER BY id"), [(None,), (None,)])

    # RESTRICT / NO ACTION 1451
    cur.execute("CREATE TABLE fp3 (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE fc3 (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_restrict FOREIGN KEY (pid) REFERENCES fp3(id) "
        "ON DELETE RESTRICT ON UPDATE NO ACTION)"
    )
    cur.execute("INSERT INTO fp3 VALUES (1)")
    cur.execute("INSERT INTO fc3 VALUES (1,1)")
    expect_error("on delete restrict 1451", cur, "DELETE FROM fp3 WHERE id=1", 1451)
    expect_error("on update no action 1451", cur, "UPDATE fp3 SET id=2 WHERE id=1", 1451)
    cur.execute("DELETE FROM fc3 WHERE id = 1")
    cur.execute("DELETE FROM fp3 WHERE id = 1")

    # Composite primary key parent + composite FK cascade
    cur.execute("CREATE TABLE cp (a INT, b INT, PRIMARY KEY (a,b))")
    cur.execute(
        "CREATE TABLE cc (id INT PRIMARY KEY, ca INT, cb INT, "
        "CONSTRAINT fk_comp FOREIGN KEY (ca,cb) REFERENCES cp(a,b) ON DELETE CASCADE)"
    )
    cur.execute("INSERT INTO cp VALUES (1,2)")
    cur.execute("INSERT INTO cc VALUES (1,1,2)")
    expect_error("composite FK orphan 1452", cur, "INSERT INTO cc VALUES (2,1,3)", 1452)
    cur.execute("DELETE FROM cp WHERE a = 1")
    check("composite cascade", rows(cur, "SELECT COUNT(*) FROM cc"), [(0,)])

    # Non-PK unique referenced column with ON UPDATE CASCADE
    cur.execute("CREATE TABLE fu (id INT PRIMARY KEY, code INT UNIQUE)")
    cur.execute(
        "CREATE TABLE fcu (id INT PRIMARY KEY, code INT, "
        "CONSTRAINT fk_code FOREIGN KEY (code) REFERENCES fu(code) ON UPDATE CASCADE)"
    )
    cur.execute("INSERT INTO fu VALUES (1,100)")
    cur.execute("INSERT INTO fcu VALUES (1,100)")
    cur.execute("UPDATE fu SET code = 200 WHERE id = 1")
    check("unique column update cascade", rows(cur, "SELECT code FROM fcu"), [(200,)])

    # Self-reference and multi-level cascade
    cur.execute(
        "CREATE TABLE selfref (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_self FOREIGN KEY (pid) REFERENCES selfref(id) ON DELETE CASCADE)"
    )
    cur.execute("INSERT INTO selfref VALUES (1,NULL),(2,1),(3,2)")
    cur.execute("DELETE FROM selfref WHERE id = 1")
    check("self-referential cascade", rows(cur, "SELECT COUNT(*) FROM selfref"), [(0,)])

    cur.execute("CREATE TABLE g (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE mid (id INT PRIMARY KEY, gid INT, "
        "CONSTRAINT fk_mid FOREIGN KEY (gid) REFERENCES g(id) ON DELETE CASCADE)"
    )
    cur.execute(
        "CREATE TABLE leaf (id INT PRIMARY KEY, mid_id INT, "
        "CONSTRAINT fk_leaf FOREIGN KEY (mid_id) REFERENCES mid(id) ON DELETE CASCADE)"
    )
    cur.execute("INSERT INTO g VALUES (1)")
    cur.execute("INSERT INTO mid VALUES (10,1)")
    cur.execute("INSERT INTO leaf VALUES (100,10)")
    cur.execute("DELETE FROM g WHERE id = 1")
    check(
        "multi-level cascade",
        rows(cur, "SELECT (SELECT COUNT(*) FROM mid), (SELECT COUNT(*) FROM leaf)"),
        [(0, 0)],
    )

    # Inline column REFERENCES and omitted ref column list (-> PK)
    cur.execute("CREATE TABLE fi (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE fic (id INT PRIMARY KEY, pid INT REFERENCES fi(id) ON DELETE CASCADE)"
    )
    cur.execute("INSERT INTO fi VALUES (7)")
    cur.execute("INSERT INTO fic VALUES (1,7)")
    expect_error("inline FK orphan 1452", cur, "INSERT INTO fic VALUES (2,8)", 1452)
    cur.execute("DELETE FROM fi WHERE id = 7")
    check("inline FK cascade", rows(cur, "SELECT COUNT(*) FROM fic"), [(0,)])
    cur.execute("CREATE TABLE fi2 (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE fi2c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES fi2)"
    )
    cur.execute("INSERT INTO fi2 VALUES (5)")
    cur.execute("INSERT INTO fi2c VALUES (1,5)")
    expect_error("omitted ref cols FK 1452", cur, "INSERT INTO fi2c VALUES (2,6)", 1452)

    # ALTER TABLE ADD / DROP FOREIGN KEY, including existing-row validation
    cur.execute("CREATE TABLE fa (id INT PRIMARY KEY)")
    cur.execute("CREATE TABLE fal (id INT PRIMARY KEY, pid INT)")
    cur.execute("INSERT INTO fa VALUES (1)")
    cur.execute("INSERT INTO fal VALUES (1,1)")
    cur.execute(
        "ALTER TABLE fal ADD CONSTRAINT fk_alter FOREIGN KEY (pid) REFERENCES fa(id) "
        "ON DELETE CASCADE ON UPDATE CASCADE"
    )
    expect_error("altered FK enforced 1452", cur, "INSERT INTO fal VALUES (2,9)", 1452)
    cur.execute("DROP TABLE fal")
    cur.execute("CREATE TABLE fal2 (id INT PRIMARY KEY, pid INT)")
    cur.execute("INSERT INTO fal2 VALUES (1,9)")
    expect_error(
        "ALTER ADD validates existing rows 1452",
        cur,
        "ALTER TABLE fal2 ADD CONSTRAINT fk_bad FOREIGN KEY (pid) REFERENCES fa(id)",
        1452,
    )
    expect_error(
        "ALTER DROP missing FK 1091",
        cur,
        "ALTER TABLE fal2 DROP FOREIGN KEY fk_bad",
        1091,
    )
    cur.execute("DROP TABLE fal2")
    cur.execute("DROP TABLE fa")

    # DDL validation errors
    cur.execute("CREATE TABLE ddlp (id INT PRIMARY KEY, a INT)")
    expect_error(
        "missing referenced table 1824",
        cur,
        "CREATE TABLE dd1 (x INT, FOREIGN KEY (x) REFERENCES no_parent(id))",
        1824,
    )
    expect_error(
        "missing referenced index 1822",
        cur,
        "CREATE TABLE dd2 (x INT, FOREIGN KEY (x) REFERENCES ddlp(a))",
        1822,
    )
    expect_error(
        "FK column count mismatch 1215",
        cur,
        "CREATE TABLE dd3 (x INT, y INT, FOREIGN KEY (x,y) REFERENCES ddlp(id))",
        1215,
    )
    expect_error(
        "FK unknown child column 1072",
        cur,
        "CREATE TABLE dd4 (x INT, FOREIGN KEY (nope) REFERENCES ddlp(id))",
        1072,
    )
    expect_error(
        "duplicate FK constraint name 1826",
        cur,
        "CREATE TABLE dd5 (x INT, CONSTRAINT dup FOREIGN KEY (x) REFERENCES ddlp(id), "
        "CONSTRAINT dup FOREIGN KEY (x) REFERENCES ddlp(id))",
        1826,
    )
    expect_error(
        "SET NULL on NOT NULL 1830",
        cur,
        "CREATE TABLE dd6 (x INT NOT NULL, CONSTRAINT fk6 FOREIGN KEY (x) REFERENCES ddlp(id) "
        "ON DELETE SET NULL)",
        1830,
    )
    cur.execute("CREATE TABLE ddchild (x INT, CONSTRAINT fk_dd FOREIGN KEY (x) REFERENCES ddlp(id))")
    expect_error("drop referenced parent 3730", cur, "DROP TABLE ddlp", 3730)
    cur.execute("DROP TABLE ddchild, ddlp")
    check("drop child,parent together", rows(cur, "SELECT 1"), [(1,)])

    # Metadata + SHOW CREATE TABLE
    cur.execute("CREATE TABLE mp (id INT PRIMARY KEY)")
    cur.execute(
        "CREATE TABLE mc (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_meta FOREIGN KEY (pid) REFERENCES mp(id) "
        "ON DELETE CASCADE ON UPDATE SET NULL)"
    )
    cur.execute("SHOW CREATE TABLE mc")
    create = cur.fetchone()[1]
    check(
        "SHOW CREATE TABLE FK",
        "CONSTRAINT `fk_meta` FOREIGN KEY (`pid`) REFERENCES `mp` (`id`) "
        "ON DELETE CASCADE ON UPDATE SET NULL" in create,
        True,
    )
    check(
        "referential_constraints metadata",
        rows(
            cur,
            "SELECT CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME, DELETE_RULE, UPDATE_RULE "
            "FROM information_schema.referential_constraints WHERE TABLE_NAME='mc'",
        ),
        [("fk_meta", "mc", "mp", "CASCADE", "SET NULL")],
    )
    check(
        "table_constraints metadata",
        rows(
            cur,
            "SELECT CONSTRAINT_NAME, CONSTRAINT_TYPE FROM information_schema.table_constraints "
            "WHERE TABLE_NAME='mc' ORDER BY CONSTRAINT_NAME",
        ),
        [("PRIMARY", "PRIMARY KEY"), ("fk_meta", "FOREIGN KEY")],
    )
    check(
        "key_column_usage metadata",
        rows(
            cur,
            "SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME "
            "FROM information_schema.key_column_usage WHERE TABLE_NAME='mc' "
            "AND CONSTRAINT_NAME='fk_meta'",
        ),
        [("fk_meta", "pid", "mp", "id")],
    )
    check(
        "columns COLUMN_KEY MUL",
        rows(
            cur,
            "SELECT COLUMN_NAME, COLUMN_KEY FROM information_schema.columns "
            "WHERE TABLE_NAME='mc' ORDER BY ORDINAL_POSITION",
        ),
        [("id", "PRI"), ("pid", "MUL")],
    )
    cur.execute("DROP TABLE mc")
    cur.execute("DROP TABLE mp")

    # Persistent objects left for the post-crash verification phase.
    cur.execute("CREATE TABLE pfkp (id INT PRIMARY KEY, code INT UNIQUE)")
    cur.execute(
        "CREATE TABLE pfkc (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_persist FOREIGN KEY (pid) REFERENCES pfkp(id) "
        "ON DELETE CASCADE ON UPDATE CASCADE)"
    )
    cur.execute(
        "CREATE TABLE pfks (id INT PRIMARY KEY, pid INT, "
        "CONSTRAINT fk_setnull_p FOREIGN KEY (pid) REFERENCES pfkp(id) "
        "ON DELETE SET NULL ON UPDATE SET NULL)"
    )
    cur.execute("CREATE TABLE pfka (id INT PRIMARY KEY, pid INT)")
    cur.execute("INSERT INTO pfkp VALUES (1,10),(2,20)")
    cur.execute("INSERT INTO pfkc VALUES (10,1),(11,2)")
    cur.execute("INSERT INTO pfks VALUES (1,2)")
    cur.execute("INSERT INTO pfka VALUES (1,1)")
    cur.execute(
        "ALTER TABLE pfka ADD CONSTRAINT fk_alter_p FOREIGN KEY (pid) REFERENCES pfkp(id) "
        "ON DELETE CASCADE ON UPDATE CASCADE"
    )
    check(
        "persistent FK setup counts",
        rows(
            cur,
            "SELECT (SELECT COUNT(*) FROM pfkc), (SELECT COUNT(*) FROM pfks), "
            "(SELECT COUNT(*) FROM pfka)",
        ),
        [(2, 1, 1)],
    )


def verify(cur):
    # DDL/catalog objects and constraints survived kill -9 + WAL replay.
    check(
        "persisted referential_constraints",
        rows(
            cur,
            "SELECT TABLE_NAME, CONSTRAINT_NAME, DELETE_RULE, UPDATE_RULE "
            "FROM information_schema.referential_constraints "
            "WHERE CONSTRAINT_NAME IN ('fk_persist','fk_setnull_p','fk_alter_p') ORDER BY TABLE_NAME",
        ),
        [
            ("pfka", "fk_alter_p", "CASCADE", "CASCADE"),
            ("pfkc", "fk_persist", "CASCADE", "CASCADE"),
            ("pfks", "fk_setnull_p", "SET NULL", "SET NULL"),
        ],
    )
    cur.execute("SHOW CREATE TABLE pfka")
    check(
        "persisted ALTER ADD FK in SHOW CREATE",
        "CONSTRAINT `fk_alter_p` FOREIGN KEY (`pid`) REFERENCES `pfkp` (`id`)" in cur.fetchone()[1],
        True,
    )
    expect_error("persisted child orphan 1452", cur, "INSERT INTO pfkc VALUES (99,999)", 1452)
    expect_error("persisted SET NULL child orphan 1452", cur, "INSERT INTO pfks VALUES (2,999)", 1452)

    # ON UPDATE CASCADE still works after restart.
    cur.execute("UPDATE pfkp SET id = 15 WHERE id = 1")
    check("persisted update cascade", rows(cur, "SELECT pid FROM pfkc WHERE id=10"), [(15,)])
    check("persisted alter update cascade", rows(cur, "SELECT pid FROM pfka WHERE id=1"), [(15,)])

    # ON DELETE CASCADE / SET NULL still work after restart.
    cur.execute("DELETE FROM pfkp WHERE id = 15")
    cur.execute("DELETE FROM pfkp WHERE id = 2")
    check("persisted cascade delete", rows(cur, "SELECT COUNT(*) FROM pfkc"), [(0,)])
    check("persisted alter cascade delete", rows(cur, "SELECT COUNT(*) FROM pfka"), [(0,)])
    check("persisted set null delete", rows(cur, "SELECT pid FROM pfks ORDER BY id"), [(None,)])

    # Re-add a row through the persisted ALTER FK and check it is enforced.
    cur.execute("INSERT INTO pfkp VALUES (3,30)")
    cur.execute("INSERT INTO pfka VALUES (2,3)")
    expect_error("persisted ALTER FK enforced", cur, "INSERT INTO pfka VALUES (3,9)", 1452)
    expect_error("drop referenced parent after restart", cur, "DROP TABLE pfkp", 3730)
    cur.execute("DROP TABLE pfka")
    cur.execute("DROP TABLE pfks")
    cur.execute("DROP TABLE pfkc")
    cur.execute("DROP TABLE pfkp")
    check("objects dropped", rows(cur, "SELECT 1"), [(1,)])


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
    print(f"\n== foreign keys {PHASE}: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
