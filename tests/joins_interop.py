#!/usr/bin/env python3
"""Real-client (mysql-connector) checks for RIGHT/NATURAL/USING joins and
correlated subqueries.

Usage: tests/joins_interop.py <port>
Exits non-zero on the first failed expectation.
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


def cols(cur, sql):
    cur.execute(sql)
    names = [d[0] for d in cur.description]
    cur.fetchall()
    return names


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
    cur.execute("CREATE TABLE ja (id INT PRIMARY KEY, av VARCHAR(8))")
    cur.execute("CREATE TABLE jb (id INT PRIMARY KEY, bv VARCHAR(8))")
    cur.execute("CREATE TABLE jc (id INT PRIMARY KEY, cv VARCHAR(8))")
    cur.execute("INSERT INTO ja VALUES (1,'a1'),(2,'a2'),(4,'a4')")
    cur.execute("INSERT INTO jb VALUES (2,'b2'),(3,'b3'),(4,'b4')")
    cur.execute("INSERT INTO jc VALUES (2,'c2'),(3,'c3'),(4,'c4')")

    # RIGHT JOIN
    check(
        "right join on",
        rows(cur, "SELECT ja.id, ja.av, jb.id, jb.bv FROM ja RIGHT JOIN jb ON ja.id=jb.id ORDER BY jb.id"),
        [(2, "a2", 2, "b2"), (None, None, 3, "b3"), (4, "a4", 4, "b4")],
    )
    check(
        "right outer join",
        rows(cur, "SELECT jb.id FROM ja RIGHT OUTER JOIN jb ON ja.id=jb.id ORDER BY jb.id"),
        [(2,), (3,), (4,)],
    )

    # NATURAL LEFT/RIGHT JOIN + merged columns
    check(
        "natural join columns",
        cols(cur, "SELECT * FROM ja NATURAL JOIN jb ORDER BY id"),
        ["id", "av", "bv"],
    )
    check(
        "natural join rows",
        rows(cur, "SELECT * FROM ja NATURAL JOIN jb ORDER BY id"),
        [(2, "a2", "b2"), (4, "a4", "b4")],
    )
    check(
        "natural left join",
        rows(cur, "SELECT * FROM ja NATURAL LEFT JOIN jb ORDER BY id"),
        [(1, "a1", None), (2, "a2", "b2"), (4, "a4", "b4")],
    )
    check(
        "natural right join merged/qualified",
        rows(
            cur,
            "SELECT id, ja.id, jb.id, av, bv FROM ja NATURAL RIGHT JOIN jb ORDER BY id",
        ),
        [(2, 2, 2, "a2", "b2"), (3, None, 3, None, "b3"), (4, 4, 4, "a4", "b4")],
    )

    # JOIN USING: merged columns, aliases, qualifiers, multiple joins
    check(
        "using join columns",
        cols(cur, "SELECT * FROM ja JOIN jb USING (id) ORDER BY id"),
        ["id", "av", "bv"],
    )
    check(
        "using join rows",
        rows(cur, "SELECT * FROM ja JOIN jb USING (id) ORDER BY id"),
        [(2, "a2", "b2"), (4, "a4", "b4")],
    )
    check(
        "using right join alias/merged",
        rows(
            cur,
            "SELECT x.id AS lid, x.av, y.bv, id AS merged FROM ja AS x "
            "RIGHT JOIN jb AS y USING (id) ORDER BY merged",
        ),
        [(2, "a2", "b2", 2), (None, None, "b3", 3), (4, "a4", "b4", 4)],
    )
    check(
        "multiple using joins",
        rows(
            cur,
            "SELECT ja.id, jb.id, jc.id, id, cv FROM ja JOIN jb USING (id) "
            "JOIN jc USING (id) ORDER BY id",
        ),
        [(2, 2, 2, 2, "c2"), (4, 4, 4, 4, "c4")],
    )
    check(
        "multiple using star columns",
        cols(cur, "SELECT * FROM ja JOIN jb USING (id) JOIN jc USING (id)"),
        ["id", "av", "bv", "cv"],
    )

    # join errors
    expect_error("ambiguous join column", cur, "SELECT id FROM ja JOIN jb ON ja.id=jb.id", 1052)
    expect_error("using unknown column", cur, "SELECT * FROM ja JOIN jb USING (nope)", 1054)
    expect_error(
        "natural join with ON",
        cur,
        "SELECT * FROM ja NATURAL JOIN jb ON ja.id=jb.id",
        1064,
    )
    expect_error("full join unsupported", cur, "SELECT * FROM ja FULL JOIN jb ON ja.id=jb.id", 1235)

    # Correlated subqueries
    cur.execute("CREATE TABLE cu (id INT PRIMARY KEY, name VARCHAR(8))")
    cur.execute("CREATE TABLE co (id INT PRIMARY KEY, uid INT, amount INT)")
    cur.execute("CREATE TABLE cp (id INT PRIMARY KEY, oid INT, note VARCHAR(8))")
    cur.execute("INSERT INTO cu VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d')")
    cur.execute("INSERT INTO co VALUES (10,1,5),(11,1,7),(12,2,3),(13,NULL,9)")
    cur.execute("INSERT INTO cp VALUES (100,10,'p'),(101,12,'q'),(102,11,'a')")

    got = rows(
        cur,
        "SELECT id, (SELECT SUM(amount) FROM co WHERE co.uid = cu.id) AS total "
        "FROM cu ORDER BY id",
    )
    check(
        "correlated scalar projection",
        got,
        [(1, 12), (2, 3), (3, None), (4, None)],
    )
    check("correlated scalar numeric type", isinstance(got[0][1], int), True)
    check(
        "correlated scalar empty -> NULL",
        rows(cur, "SELECT (SELECT amount FROM co WHERE co.uid = 99)"),
        [(None,)],
    )
    check(
        "correlated EXISTS",
        rows(cur, "SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid=cu.id) ORDER BY id"),
        [("a",), ("b",)],
    )
    check(
        "correlated NOT EXISTS",
        rows(cur, "SELECT name FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid=cu.id) ORDER BY id"),
        [("c",), ("d",)],
    )
    check(
        "multi-level nested correlation",
        rows(
            cur,
            "SELECT cu.name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid=cu.id "
            "AND EXISTS (SELECT 1 FROM cp WHERE cp.oid=co.id)) ORDER BY cu.id",
        ),
        [("a",), ("b",)],
    )
    check(
        "correlated unqualified outer column",
        rows(cur, "SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM cp WHERE cp.note=name) ORDER BY id"),
        [("a",)],
    )
    check(
        "correlated outer alias",
        rows(
            cur,
            "SELECT x.name FROM cu AS x WHERE EXISTS (SELECT 1 FROM co "
            "WHERE co.uid=x.id AND co.amount=3)",
        ),
        [("b",)],
    )
    check(
        "correlated IN",
        rows(cur, "SELECT name FROM cu WHERE id IN (SELECT uid FROM co WHERE amount > cu.id) ORDER BY id"),
        [("a",), ("b",)],
    )
    check(
        "correlated NOT IN with NULL",
        rows(cur, "SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co) ORDER BY id"),
        [],
    )
    check(
        "correlated NOT IN ignoring NULL",
        rows(
            cur,
            "SELECT name FROM cu WHERE id NOT IN "
            "(SELECT uid FROM co WHERE uid IS NOT NULL) ORDER BY id",
        ),
        [("c",), ("d",)],
    )
    check(
        "correlated NOT IN empty subquery",
        rows(cur, "SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co WHERE amount > 100) ORDER BY id"),
        [("a",), ("b",), ("c",), ("d",)],
    )
    cur.execute("CREATE TABLE s1 (id INT, v INT)")
    cur.execute("CREATE TABLE s2 (id INT, v INT)")
    cur.execute("INSERT INTO s1 VALUES (1, 10)")
    cur.execute("INSERT INTO s2 VALUES (1, 20)")
    check(
        "outer column shadowed by inner column",
        rows(cur, "SELECT (SELECT v FROM s2 WHERE s2.id = s1.id) FROM s1"),
        [(20,)],
    )
    check(
        "correlated subquery in JOIN ON",
        rows(
            cur,
            "SELECT cu.name, co.amount FROM cu JOIN co ON co.uid=cu.id AND "
            "co.amount = (SELECT MAX(amount) FROM co AS c2 WHERE c2.uid=cu.id) ORDER BY cu.id",
        ),
        [("a", 7), ("b", 3)],
    )
    cur.execute(
        "UPDATE cu SET name = (SELECT note FROM cp WHERE cp.oid IN "
        "(SELECT id FROM co WHERE co.uid = cu.id) LIMIT 1) WHERE id = 2"
    )
    check("correlated UPDATE", rows(cur, "SELECT name FROM cu WHERE id=2"), [("q",)])
    cur.execute("DELETE FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid=cu.id)")
    check(
        "correlated DELETE",
        rows(cur, "SELECT id FROM cu ORDER BY id"),
        [(1,), (2,)],
    )

    # Outer JOIN WHERE predicates must be applied after null extension
    cur.execute("CREATE TABLE lja (id INT PRIMARY KEY, v INT)")
    cur.execute("INSERT INTO lja VALUES (1,10),(2,20)")
    cur.execute("CREATE TABLE ljb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))")
    cur.execute("INSERT INTO ljb VALUES (10,1,'x'),(11,NULL,'y')")
    cur.execute("CREATE INDEX idx_ljb_a ON ljb (a_id)")
    check(
        "LEFT JOIN WHERE IS NULL anti-join",
        rows(cur, "SELECT lja.id, ljb.id FROM lja LEFT JOIN ljb ON ljb.a_id=lja.id WHERE ljb.id IS NULL ORDER BY lja.id"),
        [(2, None)],
    )
    check(
        "RIGHT JOIN WHERE IS NULL anti-join",
        rows(cur, "SELECT ljb.id FROM lja RIGHT JOIN ljb ON ljb.a_id=lja.id WHERE lja.id IS NULL ORDER BY ljb.id"),
        [(11,)],
    )
    check(
        "LEFT JOIN ON residual + WHERE IS NULL",
        rows(cur, "SELECT lja.id FROM lja LEFT JOIN ljb ON ljb.a_id=lja.id AND ljb.note='x' WHERE ljb.id IS NULL"),
        [(2,)],
    )
    check(
        "LEFT JOIN WHERE right IS NULL",
        rows(cur, "SELECT lja.id FROM lja LEFT JOIN ljb ON ljb.a_id=lja.id WHERE ljb.note IS NULL"),
        [(2,)],
    )
    check(
        "INNER JOIN WHERE pushdown regression",
        rows(cur, "SELECT lja.id, ljb.id FROM lja JOIN ljb ON ljb.a_id=lja.id WHERE ljb.id=10"),
        [(1, 10)],
    )
    cur.execute("DROP TABLE ljb")
    cur.execute("DROP TABLE lja")

    # correlated errors
    expect_error("scalar subquery multiple rows", cur, "SELECT (SELECT uid FROM co) AS x", 1242)
    expect_error("scalar subquery two columns", cur, "SELECT (SELECT uid, amount FROM co LIMIT 1)", 1241)
    expect_error(
        "IN subquery two columns",
        cur,
        "SELECT name FROM cu WHERE id IN (SELECT uid, amount FROM co)",
        1241,
    )
    expect_error(
        "correlated unknown column",
        cur,
        "SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = nope)",
        1054,
    )

    # prepared statement with parameter inside correlated subquery
    pcur = cnx.cursor(prepared=True)
    pcur.execute(
        "SELECT id, (SELECT SUM(amount) FROM co WHERE co.uid = cu.id AND amount > %s) "
        "FROM cu ORDER BY id",
        (4,),
    )
    check("prepared correlated subquery", pcur.fetchall(), [(1, 12), (2, None)])
    pcur.close()

    cnx.close()
    if fails:
        print(f"\n{len(fails)} failure(s): {', '.join(fails)}")
        return 1
    print(f"\n== joins/subqueries interop: {checks} checks passed ==")
    return 0


if __name__ == "__main__":
    sys.exit(main())
