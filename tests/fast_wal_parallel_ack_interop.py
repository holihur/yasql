#!/usr/bin/env python3
"""Real mysql-connector regression for parallel ACK workers / incremental
apply+ACK / literal SELECT fast paths under concurrent writers and readers."""
import sys
import threading

import mysql.connector

PORT = int(sys.argv[1])
fails = []
checks = 0
lock = threading.Lock()


def check(label, got, want):
    global checks
    with lock:
        checks += 1
        if got == want:
            print(f"  ok   {label}")
        else:
            fails.append(label)
            print(f"  FAIL {label}: expected {want!r}, got {got!r}")


def connect():
    return mysql.connector.connect(
        host="127.0.0.1",
        port=PORT,
        user="root",
        password="",
        autocommit=True,
        ssl_disabled=True,
    )


def rows(cur, sql):
    cur.execute(sql)
    return cur.fetchall()


def main():
    root = connect()
    cur = root.cursor()
    cur.execute("CREATE TABLE p_load (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))")
    cur.execute("CREATE INDEX idx_p_load_w ON p_load (w)")
    cur.execute("CREATE TABLE p_ctr (id INT PRIMARY KEY, n INT)")
    cur.execute("INSERT INTO p_ctr VALUES (1, 0)")

    errors = []

    def writer(t):
        c = connect()
        q = c.cursor()
        try:
            for i in range(30):
                if i % 10 == 9:
                    q.execute("UPDATE p_ctr SET n = n + 1 WHERE id = 1")
                else:
                    q.execute(
                        "INSERT INTO p_load (w, v) VALUES (%s, %s)",
                        (t % 2, f"row-{t}-{i}"),
                    )
        except Exception as exc:  # noqa: BLE001
            with lock:
                errors.append(f"writer {t}: {exc}")
        finally:
            c.close()

    reader_counts = []

    def reader(t):
        c = connect()
        q = c.cursor()
        try:
            local = []
            for i in range(25):
                if i % 5 == 0:
                    q.execute("SELECT id, v FROM p_load WHERE id = %s", ((i % 50) + 1,))
                    local.append(len(q.fetchall()))
                else:
                    q.execute(
                        "SELECT v FROM p_load WHERE w = %s ORDER BY id DESC LIMIT 5",
                        (t % 2,),
                    )
                    got = q.fetchall()
                    if len(got) > 5:
                        raise AssertionError(f"LIMIT 5 violated: {len(got)} rows")
                    local.append(len(got))
            with lock:
                reader_counts.extend(local)
        except Exception as exc:  # noqa: BLE001
            with lock:
                errors.append(f"reader {t}: {exc}")
        finally:
            c.close()

    threads = [threading.Thread(target=writer, args=(t,)) for t in range(4)]
    threads += [threading.Thread(target=reader, args=(t,)) for t in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    check("real-client concurrent errors", errors, [])
    check("inserted row count", rows(cur, "SELECT COUNT(*) FROM p_load"), [(4 * 27,)])
    check("update counter", rows(cur, "SELECT n FROM p_ctr WHERE id = 1"), [(4 * 3,)])
    check("reader result lengths valid", all(0 <= n <= 5 for n in reader_counts), True)
    check("latest top-5 visible", len(rows(cur, "SELECT v FROM p_load WHERE w = 0 ORDER BY id DESC LIMIT 5")), 5)
    cur.execute("SELECT v FROM p_load WHERE w = 0 ORDER BY id DESC LIMIT 5")
    got = [r[0] for r in cur.fetchall()]
    check("top-5 descending unique rows", len(set(got)), 5)
    root.close()
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== fast-wal parallel ACK interop: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
