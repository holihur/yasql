#!/usr/bin/env python3
"""Real MySQL client (mysql-connector-python) charset regression for yasql."""
import os
import socket
import struct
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
    cur.execute("SELECT LENGTH('中文') AS `长度`")
    rows = cur.fetchall()
    assert rows == [(4,)], rows
    assert cur.description[0][0] == "长度", cur.description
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
    run_raw_protocol_checks()



def _lenenc(buf, pos):
    x = buf[pos]
    if x < 0xfb:
        return x, pos + 1
    if x == 0xfc:
        return struct.unpack_from("<H", buf, pos + 1)[0], pos + 3
    raise AssertionError("unexpected lenenc")


class RawClient:
    """Minimal MySQL v4.1 wire client used to assert field charset ids/bytes."""

    def __init__(self, charset_id):
        self.sock = socket.create_connection(("127.0.0.1", PORT))
        self._read()
        caps = 0x0008a207
        p = struct.pack("<IIB", caps, 16777216, charset_id) + b"\0" * 23
        p += b"root\0" + b"\0" + b"mysql_native_password\0"
        self.sock.sendall(struct.pack("<I", len(p))[:3] + b"\x01" + p)
        r = self._read()
        assert r[0] == 0, r

    def _read(self):
        h = b""
        while len(h) < 4:
            h += self.sock.recv(4 - len(h))
        n = h[0] | (h[1] << 8) | (h[2] << 16)
        d = b""
        while len(d) < n:
            d += self.sock.recv(n - len(d))
        self.seq = h[3]
        return d

    def query(self, sql, encoding):
        payload = b"\x03" + sql.encode(encoding)
        self.sock.sendall(len(payload).to_bytes(3, "little") + bytes([(self.seq + 1) & 255]) + payload)
        first = self._read()
        if first[0] in (0, 0xFF):
            return first
        ncols, _ = _lenenc(first, 0)
        fields = []
        names = []
        for _ in range(ncols):
            cd = self._read()
            pos = 0
            vals = []
            for _ in range(6):
                l, pos = _lenenc(cd, pos)
                vals.append(cd[pos:pos + l])
                pos += l
            assert cd[pos] == 0x0C
            pos += 1
            fields.append(struct.unpack_from("<H", cd, pos)[0])
            names.append(vals[4])
        self._read()  # column EOF
        rows = []
        while True:
            rp = self._read()
            if rp[0] == 0xFE and len(rp) < 9:
                break
            vals = []
            pos = 0
            while pos < len(rp):
                if rp[pos] == 0xFB:
                    vals.append(None)
                    pos += 1
                else:
                    l, pos = _lenenc(rp, pos)
                    vals.append(rp[pos:pos + l])
                    pos += l
            rows.append(vals)
        return fields, names, rows


def run_raw_protocol_checks():
    gbk = RawClient(28)
    fields, names, rows = gbk.query("SELECT '中文'", "gbk")
    assert fields == [28], fields
    assert rows == [[b"\xd6\xd0\xce\xc4"]], rows
    fields, names, rows = gbk.query("SELECT '中文' AS `名称`", "gbk")
    assert fields == [28], fields
    assert names == ["名称".encode("gbk")], names
    assert rows == [[b"\xd6\xd0\xce\xc4"]], rows
    utf = RawClient(255)
    fields, names, rows = utf.query("SELECT '中文😀' AS `名称`", "utf8")
    assert fields == [255], fields
    assert names == ["名称".encode("utf8")], names
    assert rows == [[b"\xe4\xb8\xad\xe6\x96\x87\xf0\x9f\x98\x80"]], rows
    fields, names, rows = utf.query("SELECT v FROM charset_rt WHERE id=2", "utf8")
    assert fields == [255], fields
    assert rows == [[b"\xe4\xb8\xad\xe6\x96\x87"]], rows
    fields, names, rows = gbk.query("SELECT v FROM charset_rt WHERE id=2", "gbk")
    assert fields == [28], fields
    assert rows == [[b"\xd6\xd0\xce\xc4"]], rows
    print("ok raw-protocol field charset ids/bytes/names")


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
