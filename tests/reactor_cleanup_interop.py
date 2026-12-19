#!/usr/bin/env python3
"""Real-client regression: deferred-handoff reactor connections must release
locks and read views when the client disconnects."""
import sys

import mysql.connector

PORT = int(sys.argv[1])
fails = 0


def connect(autocommit=True):
    return mysql.connector.connect(
        host="127.0.0.1",
        port=PORT,
        user="root",
        password="",
        autocommit=autocommit,
        ssl_disabled=True,
    )


def ok(label):
    print(f"  ok   {label}")


def fail(label, detail):
    global fails
    fails += 1
    print(f"  FAIL {label}: {detail}")


def main():
    setup = connect()
    sc = setup.cursor()
    sc.execute("CREATE TABLE reactor_g (id INT PRIMARY KEY AUTO_INCREMENT, v INT)")
    sc.execute("INSERT INTO reactor_g (v) VALUES (100)")
    setup.close()

    # This auto-increment autocommit INSERT triggers deferred handoff to the
    # writer reactor on wal-fast. Leaving the transaction open and closing the
    # socket exercises ReactorConn::drop cleanup.
    a = connect()
    ac = a.cursor()
    ac.execute("INSERT INTO reactor_g (v) VALUES (101)")
    ac.execute("START TRANSACTION")
    ac.execute("SELECT id FROM reactor_g WHERE id BETWEEN 1 AND 10 FOR UPDATE")
    ac.fetchall()
    a.close()

    b = connect(autocommit=False)
    bc = b.cursor()
    bc.execute("SET SESSION innodb_lock_wait_timeout = 0")
    bc.execute("BEGIN")
    try:
        bc.execute("INSERT INTO reactor_g (id, v) VALUES (5, 5)")
        bc.execute("COMMIT")
        ok("reactor disconnect releases gap locks")
    except mysql.connector.Error as exc:
        fail("reactor disconnect releases gap locks", str(exc))
        try:
            bc.execute("ROLLBACK")
        except mysql.connector.Error:
            pass
    b.close()

    c = connect()
    cc = c.cursor()
    cc.execute("SELECT COUNT(*) FROM reactor_g WHERE id = 5")
    got = cc.fetchone()[0]
    if got == 1:
        ok("row inserted after reactor disconnect")
    else:
        fail("row inserted after reactor disconnect", f"count={got}")
    c.close()
    if fails:
        print(f"\n{len(fails)} failure(s)")
        return 1
    print("\n== reactor cleanup interop: 2 checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
