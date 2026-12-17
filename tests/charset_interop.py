#!/usr/bin/env python3
"""Real MySQL client (mysql-connector-python) charset regression for yasql."""
import os
import sys
import mysql.connector

PORT = int(os.environ.get("YASQL_CHARSET_PORT", "3411"))
PHASE = sys.argv[1] if len(sys.argv) > 1 else "full"

CASES = [
    ("utf8mb4", "utf8mb4", "中文🚀"),
    ("gbk", "中文", "中文"),
    ("big5", "中文", "中文"),
    ("sjis", "日本語", "日本語"),
    ("euckr", "한국어", "한국어"),
    ("cp1251", "Привет", "Привет"),
    ("latin1", "café", "café"),
    ("ascii", "ascii", "ascii"),
]


def connect(charset):
    return mysql.connector.connect(
        host="127.0.0.1",
        port=PORT,
        user="root",
        password="",
        charset=charset,
        use_pure=True,
        autocommit=True,
    )


def run_full():
    c0 = connect("utf8mb4")
    cur0 = c0.cursor()
    cur0.execute("DROP TABLE IF EXISTS charset_rt")
    cur0.execute("CREATE TABLE charset_rt (id INT PRIMARY KEY, v VARCHAR(128))")
    cur0.close()
    c0.close()
    for idx, (cs, text, _label) in enumerate(CASES, 1):
        c = connect(cs)
        cur = c.cursor()
        cur.execute("SELECT @@character_set_client, @@character_set_connection, @@character_set_results")
        vars_ = cur.fetchone()
        assert vars_ == (cs, cs, cs), (cs, vars_)
        # prepared statement parameter + result transcoding
        cur.execute("INSERT INTO charset_rt VALUES (%s, %s)", (idx, text))
        cur.execute("SELECT v FROM charset_rt WHERE id = %s", (idx,))
        got = cur.fetchall()
        assert got == [(text,)], (cs, got, text)
        # literal query uses the connection charset
        cur.execute("SELECT v FROM charset_rt WHERE id = %s AND v = %s", (idx, text))
        got = cur.fetchall()
        assert got == [(text,)], (cs, got, text)
        cur.close()
        c.close()
        print(f"ok real-client {cs}")

    c = connect("gbk")
    cur = c.cursor()
    cur.execute("SET NAMES utf8mb4 COLLATE utf8mb4_general_ci")
    cur.execute("SELECT @@character_set_client, @@collation_connection")
    assert cur.fetchone() == ("utf8mb4", "utf8mb4_general_ci")
    cur.execute("SET NAMES gbk")
    for sql, code in [
        ("SET NAMES dec8", 1115),
        ("SET NAMES utf8mb4 COLLATE no_such_collation", 1273),
        ("SET NAMES utf8mb4 COLLATE latin1_swedish_ci", 1253),
    ]:
        try:
            cur.execute(sql)
            raise AssertionError(f"expected error for {sql}")
        except mysql.connector.Error as e:
            assert e.errno == code, (sql, e.errno, code)
    cur.execute("DROP DATABASE IF EXISTS charset_db")
    cur.execute("CREATE DATABASE charset_db DEFAULT CHARACTER SET latin1 COLLATE latin1_swedish_ci")
    cur.execute("SHOW CREATE DATABASE charset_db")
    ddl = cur.fetchone()[1]
    assert "latin1" in ddl and "latin1_swedish_ci" in ddl, ddl
    cur.execute("SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='charset_db'")
    assert cur.fetchone() == ("latin1", "latin1_swedish_ci")
    cur.close()
    c.close()
    print("ok real-client metadata/errors")


def run_verify():
    for idx, (cs, text, _label) in enumerate(CASES, 1):
        c = connect(cs)
        cur = c.cursor()
        cur.execute("SELECT v FROM charset_rt WHERE id = %s", (idx,))
        assert cur.fetchall() == [(text,)], cs
        cur.close()
        c.close()
    c = connect("gbk")
    cur = c.cursor()
    cur.execute("SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='charset_db'")
    assert cur.fetchone() == ("latin1", "latin1_swedish_ci")
    cur.close()
    c.close()
    print("ok real-client restart persistence")


if __name__ == "__main__":
    if PHASE == "verify":
        run_verify()
    else:
        run_full()
