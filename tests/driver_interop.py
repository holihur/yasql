#!/usr/bin/env python3
"""Real-driver interop check for yasql using mysql-connector-python.

Exercises both the text protocol and the binary (prepared statement) protocol,
including NULL handling and driver-side error mapping.

Usage: tests/driver_interop.py [port]
"""

import sys

import mysql.connector

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 3306
errors = []


def check(label, got, want):
    if got == want:
        print(f"ok   {label}: {got!r}")
    else:
        errors.append(f"{label}: expected {want!r}, got {got!r}")
        print(f"FAIL {label}: expected {want!r}, got {got!r}")


def main():
    conn = mysql.connector.connect(
        host="127.0.0.1", port=PORT, user="root", password="", autocommit=True
    )
    print(f"connected to yasql {conn.server_info}")

    cur = conn.cursor()
    cur.execute("DROP TABLE IF EXISTS drv")
    cur.execute(
        "CREATE TABLE drv (id INT PRIMARY KEY AUTO_INCREMENT, "
        "name VARCHAR(32), score DOUBLE)"
    )
    cur.executemany(
        "INSERT INTO drv (name, score) VALUES (%s, %s)",
        [("alice", 9.5), ("bob", None), ("carol", 3.25)],
    )
    check("executemany affected rows", cur.rowcount, 3)

    cur.execute("SELECT id, name, score FROM drv ORDER BY id")
    check("text protocol rows", cur.fetchall(), [(1, "alice", 9.5), (2, "bob", None), (3, "carol", 3.25)])

    # binary protocol: prepared cursors
    pcur = conn.cursor(prepared=True)
    pcur.execute("SELECT id, name, score FROM drv WHERE id = %s", (2,))
    check("prepared select row", pcur.fetchall(), [(2, "bob", None)])

    pcur.execute("SELECT name FROM drv WHERE score > %s AND id < %s", (3.0, 10))
    check("prepared select with two params", pcur.fetchall(), [("alice",), ("carol",)])

    pcur.execute("SELECT id FROM drv WHERE name = %s", ("nobody",))
    check("prepared select empty", pcur.fetchall(), [])

    pcur.execute("INSERT INTO drv (name, score) VALUES (%s, %s)", ("dave", 1.0))
    check("prepared insert rowcount", pcur.rowcount, 1)
    check("prepared insert lastrowid", pcur.lastrowid, 4)

    pcur.execute("UPDATE drv SET score = %s WHERE name = %s", (2.5, "dave"))
    check("prepared update rowcount", pcur.rowcount, 1)

    pcur.execute("DELETE FROM drv WHERE name = %s", ("dave",))
    check("prepared delete rowcount", pcur.rowcount, 1)

    cur.execute("SELECT id, name FROM drv ORDER BY id")
    check("rows after prepared writes", cur.fetchall(), [(1, "alice"), (2, "bob"), (3, "carol")])
    cur.close()
    pcur.close()

    # error mapping through the driver, then proof the session still works
    bad = conn.cursor()
    for sql, expected in (
        ("SELECT * FROM nope", 1146),
        ("SELECT nope FROM drv", 1054),
        ("SELEC 1", 1064),
    ):
        try:
            bad.execute(sql)
            errors.append(f"{sql} unexpectedly succeeded")
            print(f"FAIL {sql} unexpectedly succeeded")
        except mysql.connector.Error as exc:
            check(f"driver error for {sql!r}", exc.errno, expected)

    bad.execute("SELECT id FROM drv ORDER BY id LIMIT 1")
    check("session alive after errors", bad.fetchall(), [(1,)])
    bad.execute("DROP TABLE IF EXISTS drv")

    # BLOB: binary parameter round-trip preserves arbitrary bytes & metadata
    bad.execute("DROP TABLE IF EXISTS bl")
    bad.execute("CREATE TABLE bl (id INT PRIMARY KEY AUTO_INCREMENT, b BLOB)")
    blob = b"\x00\xff\xfe\x80abc\x01"
    pcur = conn.cursor(prepared=True)
    pcur.execute("INSERT INTO bl (b) VALUES (%s)", (blob,))
    pcur.close()
    bad.execute("SELECT b FROM bl WHERE id = 1")
    check("blob binary param text select", bad.fetchone()[0], blob)
    pcur = conn.cursor(prepared=True)
    pcur.execute("SELECT b FROM bl WHERE id = %s", (1,))
    check("blob binary select", pcur.fetchone()[0], blob)
    pcur.close()
    bad.execute("SHOW COLUMNS FROM bl")
    cols_rows = bad.fetchall()
    check("blob column type", cols_rows[1][1], "blob")
    bad.execute("SELECT LENGTH(b) FROM bl WHERE id = 1")
    check("blob length", bad.fetchone()[0], len(blob))
    bad.execute("DROP TABLE IF EXISTS bl")
    conn.close()

    if errors:
        print(f"\n{len(errors)} failure(s)")
        return 1
    print("\nall driver checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
