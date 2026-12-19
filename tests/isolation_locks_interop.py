#!/usr/bin/env python3
"""Real-client concurrency checks for isolation levels, row locks, wait
timeouts, deadlocks and parallel writes.

Usage: tests/isolation_locks_interop.py <port> <full|verify_iso>
"""
import sys
import threading
import time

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
    t0 = time.time()
    try:
        cur.execute(sql)
        fails.append(label)
        print(f"  FAIL {label}: expected error {code} but statement succeeded")
        return 0.0
    except Error as exc:
        elapsed = time.time() - t0
        if exc.errno == code:
            print(f"  ok   {label} -> {exc.errno} ({elapsed:.2f}s)")
            return elapsed
        fails.append(label)
        print(f"  FAIL {label}: expected error {code}, got {exc.errno} ({exc.msg})")
        return elapsed


def connect(user="root", password="", database=None, autocommit=True):
    kw = dict(
        host="127.0.0.1",
        port=PORT,
        user=user,
        password=password,
        autocommit=autocommit,
        ssl_disabled=True,
    )
    if database is not None:
        kw["database"] = database
    return mysql.connector.connect(**kw)


def full():
    root = connect()
    cur = root.cursor()
    cur.execute("CREATE TABLE iso (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO iso VALUES (1, 10), (2, 20)")

    # Isolation variables: default, session, global, tx_isolation forms
    check(
        "default isolation",
        rows(cur, "SELECT @@transaction_isolation"),
        [("REPEATABLE-READ",)],
    )
    cur.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    check("session isolation set", rows(cur, "SELECT @@transaction_isolation"), [("READ-COMMITTED",)])
    check("tx_isolation alias", rows(cur, "SELECT @@tx_isolation"), [("READ-COMMITTED",)])
    cur.execute("SET GLOBAL TRANSACTION ISOLATION LEVEL SERIALIZABLE")
    g = connect()
    gc = g.cursor()
    check("global isolation new connection", rows(gc, "SELECT @@transaction_isolation"), [("SERIALIZABLE",)])
    check("session isolation unchanged", rows(cur, "SELECT @@transaction_isolation"), [("READ-COMMITTED",)])
    cur.execute("SET GLOBAL TRANSACTION ISOLATION LEVEL REPEATABLE READ")
    g.close()
    cur.execute("SET tx_isolation = 'READ-UNCOMMITTED'")
    check("tx_isolation set", rows(cur, "SELECT @@transaction_isolation"), [("READ-UNCOMMITTED",)])
    cur.execute("SET SESSION transaction_isolation = 'SERIALIZABLE'")
    check("transaction_isolation set", rows(cur, "SELECT @@transaction_isolation"), [("SERIALIZABLE",)])
    cur.execute("SET @@session.transaction_isolation = 'REPEATABLE-READ'")
    check("@@session isolation set", rows(cur, "SELECT @@transaction_isolation"), [("REPEATABLE-READ",)])
    cur.execute("SET SESSION innodb_lock_wait_timeout = 1")
    check("lock wait timeout variable", rows(cur, "SELECT @@innodb_lock_wait_timeout"), [(1,)])
    cur.execute("SET SESSION innodb_lock_wait_timeout = 0")
    cur.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")

    # READ UNCOMMITTED dirty read and rollback clearing the overlay
    a = connect(autocommit=False)
    ac = a.cursor()
    b = connect(autocommit=False)
    bc = b.cursor()
    bc.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED")
    r = connect()  # default REPEATABLE READ
    rc = r.cursor()
    ac.execute("BEGIN")
    ac.execute("UPDATE iso SET v = 111 WHERE id = 1")
    check("dirty read sees uncommitted", rows(bc, "SELECT v FROM iso WHERE id = 1"), [(111,)])
    check("repeatable read hides uncommitted", rows(rc, "SELECT v FROM iso WHERE id = 1"), [(10,)])
    bc.execute("BEGIN")
    check("dirty read inside RU txn", rows(bc, "SELECT v FROM iso WHERE id = 1"), [(111,)])
    ac.execute("ROLLBACK")
    check("RU rollback clears dirty row", rows(bc, "SELECT v FROM iso WHERE id = 1"), [(10,)])
    bc.execute("ROLLBACK")
    a.close()
    b.close()
    r.close()

    # READ COMMITTED non-repeatable read vs REPEATABLE READ snapshot
    c_rc = connect(autocommit=False)
    cc = c_rc.cursor()
    cc.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    cc.execute("BEGIN")
    check("RC first read", rows(cc, "SELECT v FROM iso WHERE id = 1"), [(10,)])
    cur.execute("UPDATE iso SET v = 30 WHERE id = 1")
    check("RC sees committed change", rows(cc, "SELECT v FROM iso WHERE id = 1"), [(30,)])
    cc.execute("COMMIT")
    c_rr = connect(autocommit=False)
    rr = c_rr.cursor()
    rr.execute("BEGIN")
    check("RR first read", rows(rr, "SELECT v FROM iso WHERE id = 1"), [(30,)])
    cur.execute("UPDATE iso SET v = 40 WHERE id = 1")
    check("RR keeps snapshot", rows(rr, "SELECT v FROM iso WHERE id = 1"), [(30,)])
    rr.execute("COMMIT")
    c_rc.close()
    c_rr.close()

    # RC statement rebase preserves local uncommitted writes
    c_rc = connect(autocommit=False)
    cc = c_rc.cursor()
    cc.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    cc.execute("BEGIN")
    cc.execute("UPDATE iso SET v = 99 WHERE id = 2")
    cur.execute("UPDATE iso SET v = 41 WHERE id = 1")
    check(
        "RC rebase keeps own writes",
        rows(cc, "SELECT id, v FROM iso ORDER BY id"),
        [(1, 41), (2, 99)],
    )
    cc.execute("COMMIT")
    c_rc.close()

    # FOR UPDATE wait timeout 1205, then lock release and current read
    la = connect(autocommit=False)
    lac = la.cursor()
    lb = connect(autocommit=False)
    lbc = lb.cursor()
    lbc.execute("SET SESSION innodb_lock_wait_timeout = 1")
    lac.execute("BEGIN")
    lac.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
    lac.fetchall()
    lbc.execute("BEGIN")
    elapsed = expect_error("FOR UPDATE timeout 1205", lbc, "SELECT v FROM iso WHERE id = 1 FOR UPDATE", 1205)
    check("timeout honors 1s", 0.8 <= elapsed <= 3.0, True)
    expect_error("locked row blocks UPDATE", lbc, "UPDATE iso SET v = 5 WHERE id = 1", 1205)
    lac.execute("COMMIT")
    lac.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
    lac.fetchall()
    check("FOR UPDATE sees latest committed", rows(lac, "SELECT v FROM iso WHERE id = 1"), [(41,)])
    lac.execute("ROLLBACK")
    lbc.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
    lbc.fetchall()
    lbc.execute("UPDATE iso SET v = 42 WHERE id = 1")
    lbc.execute("COMMIT")
    check("update after lock release", rows(cur, "SELECT v FROM iso WHERE id = 1"), [(42,)])
    la.close()
    lb.close()

    # FOR SHARE shared compatibility and writer blocking
    sa = connect(autocommit=False)
    sac = sa.cursor()
    sb = connect(autocommit=False)
    sbc = sb.cursor()
    sbc.execute("SET SESSION innodb_lock_wait_timeout = 1")
    sac.execute("BEGIN")
    sac.execute("SELECT v FROM iso WHERE id = 1 FOR SHARE")
    sac.fetchall()
    sbc.execute("BEGIN")
    check("FOR SHARE compatible", rows(sbc, "SELECT v FROM iso WHERE id = 1 FOR SHARE"), [(42,)])
    expect_error("FOR SHARE blocks UPDATE", sbc, "UPDATE iso SET v = 55 WHERE id = 1", 1205)
    sac.execute("COMMIT")
    sbc.execute("UPDATE iso SET v = 56 WHERE id = 1")
    sbc.execute("COMMIT")
    check("update after share release", rows(cur, "SELECT v FROM iso WHERE id = 1"), [(56,)])
    sa.close()
    sb.close()

    # SERIALIZABLE plain SELECT table shared lock blocks concurrent insert
    ser = connect(autocommit=False)
    serc = ser.cursor()
    serc.execute("SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE")
    serc.execute("BEGIN")
    serc.execute("SELECT COUNT(*) FROM iso")
    serc.fetchall()
    wi = connect(autocommit=False)
    wic = wi.cursor()
    wic.execute("SET SESSION innodb_lock_wait_timeout = 1")
    wic.execute("BEGIN")
    expect_error("serializable blocks insert", wic, "INSERT INTO iso VALUES (3, 3)", 1205)
    serc.execute("COMMIT")
    wic.execute("INSERT INTO iso VALUES (3, 3)")
    wic.execute("COMMIT")
    check("insert proceeds after serializable commit", rows(cur, "SELECT COUNT(*) FROM iso"), [(3,)])
    ser.close()
    wi.close()

    # Deadlock between two connections: one victim 1213/40001, other proceeds
    ready_a = threading.Event()
    ready_b = threading.Event()
    go = threading.Event()
    results = {}

    def deadlock_a():
        c = connect(autocommit=False)
        cc = c.cursor()
        cc.execute("BEGIN")
        cc.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
        cc.fetchall()
        ready_a.set()
        go.wait(5)
        try:
            cc.execute("SELECT v FROM iso WHERE id = 2 FOR UPDATE")
            results["A"] = None
        except Error as exc:
            results["A"] = (exc.errno, getattr(exc, "sqlstate", None))
        c.commit()
        c.close()

    def deadlock_b():
        c = connect(autocommit=False)
        cc = c.cursor()
        cc.execute("BEGIN")
        cc.execute("SELECT v FROM iso WHERE id = 2 FOR UPDATE")
        cc.fetchall()
        ready_b.set()
        go.wait(5)
        try:
            cc.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
            results["B"] = None
        except Error as exc:
            results["B"] = (exc.errno, getattr(exc, "sqlstate", None))
        try:
            c.rollback()
        except Error:
            pass
        c.close()

    # Create the table rows 1,2 are needed; id=3 exists too, id2 still exists.
    ta = threading.Thread(target=deadlock_a)
    tb = threading.Thread(target=deadlock_b)
    ta.start()
    tb.start()
    # Wait for both initial row locks before letting them cross-lock.
    # Use a small polling wait because setup happens inside threads.
    check("deadlock threads ready", (ready_a.wait(5), ready_b.wait(5)), (True, True))
    go.set()
    ta.join(5)
    tb.join(5)
    vals = [results.get("A"), results.get("B")]
    deadlocks = [v for v in vals if v is not None and v[0] == 1213 and v[1] == "40001"]
    check("exactly one deadlock victim 1213/40001", len(deadlocks), 1)
    # Locks released after victim rollback/winner commit
    after = connect(autocommit=False)
    afc = after.cursor()
    afc.execute("SET SESSION innodb_lock_wait_timeout = 0")
    afc.execute("BEGIN")
    afc.execute("SELECT v FROM iso WHERE id = 1 FOR UPDATE")
    afc.fetchall()
    afc.execute("SELECT v FROM iso WHERE id = 2 FOR UPDATE")
    afc.fetchall()
    afc.execute("ROLLBACK")
    after.close()

    # Next-key/gap locks: range FOR UPDATE blocks inserts in gaps, missing-key
    # equality gap locks, UPDATE range gaps and ROLLBACK TO SAVEPOINT release.
    cur.execute("CREATE TABLE gap (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO gap VALUES (1, 10), (10, 100), (20, 200)")
    ga = connect(autocommit=False)
    gac = ga.cursor()
    gb = connect(autocommit=False)
    gbc = gb.cursor()
    gbc.execute("SET SESSION innodb_lock_wait_timeout = 1")
    gac.execute("BEGIN")
    gac.execute("SELECT * FROM gap WHERE id BETWEEN 1 AND 10 FOR UPDATE")
    gac.fetchall()
    gbc.execute("BEGIN")
    expect_error("range FOR UPDATE blocks gap insert", gbc, "INSERT INTO gap VALUES (5, 50)", 1205)
    gbc.execute("ROLLBACK")
    gac.execute("ROLLBACK")

    gac.execute("BEGIN")
    gac.execute("SELECT * FROM gap WHERE id = 15 FOR UPDATE")
    gac.fetchall()
    gbc.execute("BEGIN")
    expect_error("missing-key FOR UPDATE blocks gap insert", gbc, "INSERT INTO gap VALUES (15, 150)", 1205)
    gbc.execute("ROLLBACK")
    gac.execute("ROLLBACK")

    gac.execute("BEGIN")
    gac.execute("UPDATE gap SET v = v + 1 WHERE id BETWEEN 1 AND 10")
    gbc.execute("BEGIN")
    expect_error("UPDATE range blocks gap insert", gbc, "INSERT INTO gap VALUES (4, 40)", 1205)
    gbc.execute("ROLLBACK")
    gac.execute("ROLLBACK")

    gac.execute("BEGIN")
    gac.execute("SAVEPOINT sp_gap")
    gac.execute("SELECT * FROM gap WHERE id BETWEEN 1 AND 10 FOR UPDATE")
    gac.fetchall()
    gbc.execute("BEGIN")
    expect_error("savepoint gap lock blocks insert", gbc, "INSERT INTO gap VALUES (3, 30)", 1205)
    gbc.execute("ROLLBACK")
    gac.execute("ROLLBACK TO SAVEPOINT sp_gap")
    gbc.execute("BEGIN")
    gbc.execute("INSERT INTO gap VALUES (3, 30)")
    gbc.execute("COMMIT")
    gac.execute("ROLLBACK")
    check(
        "gap insert after savepoint rollback",
        rows(cur, "SELECT COUNT(*) FROM gap WHERE id = 3"),
        [(1,)],
    )
    ga.close()
    gb.close()

    # Secondary-index non-unique equality/range gap locks block phantom inserts.
    cur.execute("CREATE TABLE secgap (id INT PRIMARY KEY, k INT, v INT, KEY idx_k (k))")
    cur.execute("INSERT INTO secgap VALUES (1, 10, 1), (2, 10, 2), (3, 20, 3)")
    sa = connect(autocommit=False)
    sac = sa.cursor()
    sb = connect(autocommit=False)
    sbc = sb.cursor()
    sbc.execute("SET SESSION innodb_lock_wait_timeout = 1")
    sac.execute("BEGIN")
    sac.execute("SELECT * FROM secgap WHERE k = 10 FOR UPDATE")
    sac.fetchall()
    sbc.execute("BEGIN")
    expect_error("secondary equality gap blocks insert", sbc, "INSERT INTO secgap VALUES (4, 10, 9)", 1205)
    sbc.execute("ROLLBACK")
    sac.execute("ROLLBACK")
    sac.execute("BEGIN")
    sac.execute("SELECT * FROM secgap WHERE k BETWEEN 10 AND 15 FOR UPDATE")
    sac.fetchall()
    sbc.execute("BEGIN")
    expect_error("secondary range gap blocks insert", sbc, "INSERT INTO secgap VALUES (5, 12, 9)", 1205)
    sbc.execute("ROLLBACK")
    sac.execute("ROLLBACK")

    # SAVEPOINT rolls back a lock mode upgrade (S -> X -> S), retaining the S lock.
    sac.execute("BEGIN")
    sac.execute("SELECT * FROM secgap WHERE id = 1 FOR SHARE")
    sac.fetchall()
    sac.execute("SAVEPOINT sp_up")
    sac.execute("SELECT * FROM secgap WHERE id = 1 FOR UPDATE")
    sac.fetchall()
    sbc.execute("BEGIN")
    expect_error("X upgrade blocks share before rollback", sbc, "SELECT * FROM secgap WHERE id = 1 FOR SHARE", 1205)
    sbc.execute("ROLLBACK")
    sac.execute("ROLLBACK TO SAVEPOINT sp_up")
    sbc.execute("BEGIN")
    sbc.execute("SELECT * FROM secgap WHERE id = 1 FOR SHARE")
    sbc.fetchall()
    expect_error("original S lock remains after rollback", sbc, "SELECT * FROM secgap WHERE id = 1 FOR UPDATE", 1205)
    sbc.execute("ROLLBACK")
    sac.execute("ROLLBACK")

    # RR locking read sees current committed value, subsequent plain read stays on snapshot.
    sac.execute("BEGIN")
    check("RR snapshot initial", rows(sac, "SELECT v FROM secgap WHERE id = 1"), [(1,)])
    cur.execute("UPDATE secgap SET v = 20 WHERE id = 1")
    check("RR locking current read", rows(sac, "SELECT v FROM secgap WHERE id = 1 FOR UPDATE"), [(20,)])
    check("RR plain read stable", rows(sac, "SELECT v FROM secgap WHERE id = 1"), [(1,)])
    sac.execute("ROLLBACK")

    # Savepoint-pinned read view survives a locking-read rebase/MVCC GC.
    sac.execute("BEGIN")
    check("RR savepoint snapshot", rows(sac, "SELECT v FROM secgap WHERE id = 1"), [(20,)])
    cur.execute("UPDATE secgap SET v = 30 WHERE id = 1")
    sac.execute("SAVEPOINT sp_gc")
    check("RR locking read before savepoint rollback", rows(sac, "SELECT v FROM secgap WHERE id = 1 FOR UPDATE"), [(30,)])
    sac.execute("ROLLBACK TO SAVEPOINT sp_gc")
    check("RR savepoint restores row/version", rows(sac, "SELECT id, v FROM secgap WHERE id = 1"), [(1, 20)])
    sac.execute("COMMIT")
    sa.close()
    sb.close()

    # RR DML keeps plain SELECT on the original snapshot while range DML
    # performs current reads including rows committed after the snapshot.
    cur.execute("CREATE TABLE rrd (id INT PRIMARY KEY, k INT, v INT)")
    cur.execute("INSERT INTO rrd VALUES (1, 10, 1), (2, 20, 10)")
    ra = connect(autocommit=False)
    rac = ra.cursor()
    rb = connect(autocommit=False)
    rbc = rb.cursor()
    rbc.execute("SET SESSION innodb_lock_wait_timeout = 1")
    rac.execute("BEGIN")
    check("RR DML initial snapshot", rows(rac, "SELECT v FROM rrd WHERE id = 2"), [(10,)])
    cur.execute("UPDATE rrd SET v = 20 WHERE id = 2")
    rac.execute("UPDATE rrd SET v = 99 WHERE id = 1")
    check("RR plain read stable after UPDATE", rows(rac, "SELECT v FROM rrd WHERE id = 2"), [(10,)])
    check("RR own UPDATE visible", rows(rac, "SELECT v FROM rrd WHERE id = 1"), [(99,)])
    rac.execute("COMMIT")
    check("RR UPDATE commit applies", rows(cur, "SELECT id, v FROM rrd ORDER BY id"), [(1, 99), (2, 20)])

    rac.execute("BEGIN")
    check("RR DELETE initial snapshot", rows(rac, "SELECT v FROM rrd WHERE id = 2"), [(20,)])
    cur.execute("UPDATE rrd SET v = 30 WHERE id = 2")
    rac.execute("DELETE FROM rrd WHERE id = 1")
    check("RR plain read stable after DELETE", rows(rac, "SELECT v FROM rrd WHERE id = 2"), [(20,)])
    rac.execute("COMMIT")
    check("RR DELETE commit applies", rows(cur, "SELECT id, v FROM rrd ORDER BY id"), [(2, 30)])

    rac.execute("BEGIN")
    cur.execute("INSERT INTO rrd VALUES (3, 15, 3)")
    rac.execute("UPDATE rrd SET v = 99 WHERE k BETWEEN 10 AND 20")
    rac.execute("COMMIT")
    check(
        "RR range UPDATE current read includes new row",
        rows(cur, "SELECT id, v FROM rrd ORDER BY id"),
        [(2, 99), (3, 99)],
    )

    cur.execute("CREATE TABLE rrd2 (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO rrd2 VALUES (1, 10), (10, 20)")
    rac.execute("BEGIN")
    cur.execute("INSERT INTO rrd2 VALUES (5, 5)")
    rac.execute("DELETE FROM rrd2 WHERE id BETWEEN 1 AND 10")
    rac.execute("COMMIT")
    check("RR range DELETE current read includes new row", rows(cur, "SELECT COUNT(*) FROM rrd2"), [(0,)])

    # Tables without declared indexes still have an implicit clustered gap lock.
    cur.execute("CREATE TABLE nopk (a INT, b INT)")
    cur.execute("INSERT INTO nopk VALUES (1, 1)")
    rac.execute("BEGIN")
    rac.execute("SELECT * FROM nopk WHERE a = 1 FOR UPDATE")
    rac.fetchall()
    rbc.execute("BEGIN")
    expect_error("no-index table gap blocks insert", rbc, "INSERT INTO nopk VALUES (1, 2)", 1205)
    rbc.execute("ROLLBACK")
    rac.execute("ROLLBACK")
    rbc.execute("BEGIN")
    rbc.execute("INSERT INTO nopk VALUES (1, 2)")
    rbc.execute("COMMIT")
    ra.close()
    rb.close()

    # Local uncommitted DML changes must survive later statement rebases.
    cur.execute("CREATE TABLE rw (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO rw VALUES (1, 1), (2, 2)")
    cur.execute("CREATE TABLE rwy (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO rwy VALUES (1, 1)")
    rwa = connect(autocommit=False)
    rwac = rwa.cursor()
    rwb = connect(autocommit=False)
    rwbc = rwb.cursor()
    rwac.execute("BEGIN")
    rwac.execute("UPDATE rw SET v = 11 WHERE id = 1")
    rwbc.execute("BEGIN")
    rwbc.execute("UPDATE rw SET v = 22 WHERE id = 2")
    rwbc.execute("COMMIT")
    rwac.execute("UPDATE rw SET v = 111 WHERE id = 2")
    check("RR own writes survive rebase in view", rows(rwac, "SELECT id, v FROM rw ORDER BY id"), [(1, 11), (2, 111)])
    rwac.execute("COMMIT")
    check("RR writes survive rebase on commit", rows(cur, "SELECT id, v FROM rw ORDER BY id"), [(1, 11), (2, 111)])

    rwac.execute("BEGIN")
    rwac.execute("INSERT INTO rw VALUES (10, 10)")
    rwbc.execute("BEGIN")
    rwbc.execute("UPDATE rwy SET v = 2 WHERE id = 1")
    rwbc.execute("COMMIT")
    rwac.execute("UPDATE rw SET v = 112 WHERE id = 1")
    rwac.execute("COMMIT")
    check("RR insert survives rebase on commit", rows(cur, "SELECT v FROM rw WHERE id = 10"), [(10,)])

    rwac.execute("BEGIN")
    rwac.execute("DELETE FROM rw WHERE id = 2")
    rwac.execute("UPDATE rw SET v = 50 WHERE id = 1")
    rwbc.execute("BEGIN")
    rwbc.execute("UPDATE rwy SET v = 3 WHERE id = 1")
    rwbc.execute("COMMIT")
    rwac.execute("UPDATE rwy SET v = 99 WHERE id = 1")
    rwac.execute("COMMIT")
    check("RR cross-table/delete survive rebase", rows(cur, "SELECT id, v FROM rw ORDER BY id"), [(1, 50), (10, 10)])
    check("RR cross-table update applied", rows(cur, "SELECT v FROM rwy WHERE id = 1"), [(99,)])

    rwc = connect(autocommit=False)
    rwcc = rwc.cursor()
    rwcc.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    rwcc.execute("BEGIN")
    rwcc.execute("UPDATE rw SET v = 60 WHERE id = 1")
    rwbc.execute("BEGIN")
    rwbc.execute("UPDATE rwy SET v = 4 WHERE id = 1")
    rwbc.execute("COMMIT")
    check("RC rebase keeps local update", rows(rwcc, "SELECT v FROM rw WHERE id = 1"), [(60,)])
    rwcc.execute("COMMIT")
    check("RC local update committed", rows(cur, "SELECT v FROM rw WHERE id = 1"), [(60,)])
    rwa.close()
    rwb.close()
    rwc.close()

    # Concurrent FOR UPDATE increments are serialised without lost updates
    cur.execute("CREATE TABLE lockctr (id INT PRIMARY KEY, n INT)")
    cur.execute("INSERT INTO lockctr VALUES (1, 0)")
    errs = []

    def incr_worker():
        try:
            c = connect(autocommit=False)
            cc = c.cursor()
            for _ in range(5):
                cc.execute("BEGIN")
                cc.execute("SELECT n FROM lockctr WHERE id = 1 FOR UPDATE")
                cc.fetchall()
                cc.execute("UPDATE lockctr SET n = n + 1 WHERE id = 1")
                cc.execute("COMMIT")
            c.close()
        except Error as exc:
            errs.append((exc.errno, str(exc)))

    workers = [threading.Thread(target=incr_worker) for _ in range(4)]
    for t in workers:
        t.start()
    for t in workers:
        t.join(10)
    check("concurrent FOR UPDATE increments error-free", errs, [])
    check("concurrent FOR UPDATE counter", rows(cur, "SELECT n FROM lockctr WHERE id = 1"), [(20,)])

    # Disjoint row updates proceed concurrently without blocking
    barrier = threading.Barrier(2)
    disjoint_errs = []

    def upd_worker(rid, val):
        try:
            c = connect(autocommit=False)
            cc = c.cursor()
            cc.execute("BEGIN")
            barrier.wait(5)
            cc.execute(f"UPDATE iso SET v = {val} WHERE id = {rid}")
            time.sleep(0.05)
            cc.execute("COMMIT")
            c.close()
        except Error as exc:
            disjoint_errs.append((exc.errno, str(exc)))

    t1 = threading.Thread(target=upd_worker, args=(1, 101))
    t2 = threading.Thread(target=upd_worker, args=(2, 202))
    t1.start()
    t2.start()
    t1.join(5)
    t2.join(5)
    check("parallel disjoint updates", disjoint_errs, [])
    check(
        "disjoint update results",
        rows(cur, "SELECT id, v FROM iso WHERE id IN (1,2) ORDER BY id"),
        [(1, 101), (2, 202)],
    )

    # Leave a global setting to verify WAL persistence across crash restart.
    cur.execute("SET GLOBAL TRANSACTION ISOLATION LEVEL READ COMMITTED")
    root.close()


def verify_iso():
    root = connect()
    cur = root.cursor()
    check(
        "global isolation persisted across WAL restart",
        rows(cur, "SELECT @@transaction_isolation"),
        [("READ-COMMITTED",)],
    )
    cur.execute("SET GLOBAL TRANSACTION ISOLATION LEVEL REPEATABLE READ")
    root.close()
    root2 = connect()
    cur2 = root2.cursor()
    check(
        "global isolation restored",
        rows(cur2, "SELECT @@transaction_isolation"),
        [("REPEATABLE-READ",)],
    )
    root2.close()


def main():
    if PHASE == "full":
        full()
    elif PHASE == "verify_iso":
        verify_iso()
    else:
        raise SystemExit(f"unknown phase {PHASE!r}")
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== isolation/locks {PHASE}: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
