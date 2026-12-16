#!/usr/bin/env python3
"""Real mysql-connector regression: switching databases on one connection must
not reuse fast-path plans cached for a same-named table in another database."""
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
        cur.execute("CREATE DATABASE a")
        cur.execute("CREATE DATABASE b")
        cur.execute("USE a")
        cur.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        cur.execute("INSERT INTO t VALUES (1, 111)")
        cur.execute("USE b")
        cur.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        cur.execute("INSERT INTO t VALUES (1, 222)")
        cur.execute("USE a")
        check("USE a read a.t", rows(cur, "SELECT v FROM t WHERE id = 1"), [(111,)])
        cur.execute("USE b")
        check("USE b read b.t", rows(cur, "SELECT v FROM t WHERE id = 1"), [(222,)])
        cur.execute("USE a")
        cur.execute("INSERT INTO t VALUES (2, 333)")
        cur.execute("USE b")
        check("USE b count after write to a.t", rows(cur, "SELECT COUNT(*) FROM t"), [(1,)])
        check("USE b reads still b.t", rows(cur, "SELECT v FROM t WHERE id = 1"), [(222,)])
        cur.execute("USE a")
        check("USE a got its own insert", rows(cur, "SELECT COUNT(*) FROM t"), [(2,)])
    finally:
        cnx.close()

    # Separate physical connections selecting database at handshake
    # (mysql-connector's database= path, equivalent to COM_INIT_DB).
    ca = mysql.connector.connect(
        host="127.0.0.1", port=PORT, user="root", password="",
        database="a", autocommit=True, ssl_disabled=True,
    )
    cb = mysql.connector.connect(
        host="127.0.0.1", port=PORT, user="root", password="",
        database="b", autocommit=True, ssl_disabled=True,
    )
    try:
        ac, bc = ca.cursor(), cb.cursor()
        check("handshake database=a", rows(ac, "SELECT v FROM t WHERE id = 1"), [(111,)])
        check("handshake database=b", rows(bc, "SELECT v FROM t WHERE id = 1"), [(222,)])
        bc.execute("INSERT INTO t VALUES (2, 444)")
        check("handshake b write stays in b", rows(bc, "SELECT v FROM t WHERE id = 2"), [(444,)])
        check("handshake a unaffected", rows(ac, "SELECT v FROM t WHERE id = 2"), [(333,)])
    finally:
        ca.close()
        cb.close()

    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== cross-db cache interop: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
