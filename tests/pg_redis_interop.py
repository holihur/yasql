#!/usr/bin/env python3
"""Raw-wire PostgreSQL v3 + Redis RESP2 regression and persistence checks."""
import os, shutil, signal, socket, struct, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get("YASQL_BIN", os.path.join(ROOT, "target/debug/yasql"))


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def wait_ports(ports, proc):
    for port in ports:
        ok = False
        for _ in range(120):
            if proc.poll() is not None:
                raise RuntimeError("server exited early")
            try:
                c = socket.create_connection(("127.0.0.1", port), 0.2)
                c.close()
                ok = True
                break
            except OSError:
                time.sleep(0.05)
        if not ok:
            raise RuntimeError(f"port {port} did not open")


class Resp:
    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.s.settimeout(5)

    def close(self):
        self.s.close()

    def readline(self):
        buf = b""
        while not buf.endswith(b"\r\n"):
            c = self.s.recv(1)
            if not c:
                raise EOFError
            buf += c
        return buf[:-2]

    def read(self):
        line = self.readline()
        t, rest = line[:1], line[1:]
        if t in (b"+", b"-", b":"):
            return (t.decode(), rest.decode())
        if t in (b"$", b"="):
            n = int(rest)
            if n < 0:
                return ("$", None)
            data = b""
            while len(data) < n + 2:
                data += self.s.recv(n + 2 - len(data))
            return (t.decode(), data[:n])
        if t == b"*":
            n = int(rest)
            return ("*", [self.read() for _ in range(max(0, n))] if n >= 0 else None)
        if t == b"%":
            n = int(rest)
            return ("%", [(self.read(), self.read()) for _ in range(n)])
        if t == b"~":
            n = int(rest)
            return ("~", [self.read() for _ in range(n)])
        if t == b">":
            n = int(rest)
            return (">", [self.read() for _ in range(n)])
        if t == b"_":
            return ("_", None)
        if t == b"#":
            return ("#", rest == b"t")
        if t == b",":
            return (",", rest.decode())
        raise RuntimeError(f"bad RESP {line!r}")

    def send(self, *args):
        out = b"*%d\r\n" % len(args)
        for a in args:
            b = a if isinstance(a, bytes) else str(a).encode()
            out += b"$%d\r\n" % len(b) + b + b"\r\n"
        self.s.sendall(out)

    def cmd(self, *args):
        self.send(*args)
        return self.read()


def mk_server(storage, data_dir, password=""):
    mp, pgp, rp = free_port(), free_port(), free_port()
    args = [BIN, "--port", str(mp), "--pg-port", str(pgp), "--redis-port", str(rp), "--storage", storage]
    if data_dir:
        args += ["--data-dir", data_dir]
    if password:
        args += ["--password", password]
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait_ports([mp, pgp, rp], proc)
    return proc, mp, pgp, rp


class Pg:
    def __init__(self, port, password=None):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.s.settimeout(5)
        # reject SSL request
        self.s.sendall(struct.pack("!II", 8, 80877103))
        assert self.s.recv(1) == b"N", "PG must decline SSLRequest with N"
        startup = struct.pack("!I", 196608) + b"user\x00root\x00database\x00yasql\x00\x00"
        self.s.sendall(struct.pack("!I", len(startup) + 4) + startup)
        if password is not None:
            tag, body = self.msg()
            assert tag == b"R" and struct.unpack("!I", body)[0] == 3
            pw = password.encode() + b"\0"
            self.send(b"p", pw)
        deadline = 20
        while deadline > 0:
            tag, body = self.msg()
            if tag == b"Z":
                break
            deadline -= 1
        else:
            raise AssertionError("no ReadyForQuery")

    def close(self):
        self.s.close()

    def send(self, tag, body):
        self.s.sendall(tag + struct.pack("!I", len(body) + 4) + body)

    def msg(self):
        tag = self.s.recv(1)
        if not tag:
            raise EOFError
        hdr = self.s.recv(4)
        while len(hdr) < 4:
            hdr += self.s.recv(4 - len(hdr))
        ln = struct.unpack("!I", hdr)[0]
        body = b""
        while len(body) < ln - 4:
            body += self.s.recv(ln - 4 - len(body))
        return tag, body

    def query(self, sql):
        self.send(b"Q", sql.encode() + b"\0")
        msgs = []
        while True:
            tag, body = self.msg()
            msgs.append((tag, body))
            if tag == b"Z":
                return msgs


def pg_rows(msgs):
    rows = []
    for tag, body in msgs:
        if tag != b"D":
            continue
        n = struct.unpack("!H", body[:2])[0]
        pos = 2
        row = []
        for _ in range(n):
            ln = struct.unpack("!i", body[pos:pos + 4])[0]
            pos += 4
            if ln < 0:
                row.append(None)
            else:
                row.append(body[pos:pos + ln].decode())
                pos += ln
        rows.append(row)
    return rows


def redis_checks(rp):
    r = Resp(rp)
    try:
        assert r.cmd("PING") == ("+", "PONG")
        assert r.cmd("SET", "k1", "v1") == ("+", "OK")
        assert r.cmd("GET", "k1") == ("$", b"v1")
        assert r.cmd("SET", "k1", "v2", "NX") == ("$", None)
        assert r.cmd("INCR", "ctr") == (":", "1")
        assert r.cmd("DECR", "ctr") == (":", "0")
        assert r.cmd("HSET", "h", "f1", "a", "f2", "b") == (":", "2")
        assert r.cmd("HGET", "h", "f1") == ("$", b"a")
        assert r.cmd("HGETALL", "h") == ("*", [("$", b"f1"), ("$", b"a"), ("$", b"f2"), ("$", b"b")])
        assert r.cmd("SADD", "s", "a", "b") == (":", "2")
        assert sorted(x[1] for x in r.cmd("SMEMBERS", "s")[1]) == [b"a", b"b"]
        assert r.cmd("LPUSH", "l", "a") == (":", "1")
        assert r.cmd("RPUSH", "l", "b") == (":", "2")
        assert r.cmd("LRANGE", "l", "0", "-1") == ("*", [("$", b"a"), ("$", b"b")])
        assert r.cmd("LPOP", "l") == ("$", b"a")
        assert r.cmd("TYPE", "h") == ("+", "hash")
        assert r.cmd("EXPIRE", "k1", "100") == (":", "1")
        assert int(r.cmd("TTL", "k1")[1]) >= 0
        assert r.cmd("SET", "exp", "x", "PX", "80") == ("+", "OK")
        time.sleep(0.15)
        assert r.cmd("GET", "exp") == ("$", None)
        keys = [x[1] for x in r.cmd("KEYS", "*")[1]]
        assert b"h" in keys and b"s" in keys
        assert r.cmd("GET", "h")[0] == "-"
        assert r.cmd("DEL", "k1", "h") == (":", "2")
        assert r.cmd("DBSIZE")[0] == ":"
        assert r.cmd("FLUSHDB") == ("+", "OK")
        assert r.cmd("DBSIZE") == (":", "0")
        script = "return redis.call('SET', KEYS[1], ARGV[1])"
        import hashlib
        sha = hashlib.sha1(script.encode()).hexdigest()
        assert r.cmd("EVAL", script, "1", "evk", "evv") == ("+", "OK")
        assert r.cmd("GET", "evk") == ("$", b"evv")
        assert r.cmd("SCRIPT", "LOAD", script) == ("$", sha.encode())
        assert r.cmd("SCRIPT", "EXISTS", sha, "0" * 40) == ("*", [(":", "1"), (":", "0")])
        assert r.cmd("EVALSHA", sha, "1", "evk", "evv2") == ("+", "OK")
        assert r.cmd("GET", "evk") == ("$", b"evv2")
        assert r.cmd("EVAL", "return {redis.status_reply('HI'), redis.sha1hex('abc'), 1.7, false}", "0") == (
            "*",
            [("+", "HI"), ("$", b"a9993e364706816aba3e25717850c26c9cd0d89d"), (":", "1"), ("$", None)],
        )
        assert r.cmd("SET", "evstr", "notint") == ("+", "OK")
        assert r.cmd("EVAL", "return redis.pcall('incr', KEYS[1])['err']", "1", "evstr") == (
            "$",
            b"ERR value is not an integer or out of range",
        )
        assert r.cmd("SCRIPT", "FLUSH") == ("+", "OK")
        assert r.cmd("EVALSHA", sha, "0")[0] == "-"
        # Command framework / RESP3 / CLIENT / COMMAND / INFO / SELECT / CONFIG.
        assert r.cmd("GET") == ("-", "ERR wrong number of arguments for 'get' command")
        assert r.cmd("CLIENT", "ID", "x") == ("-", "ERR wrong number of arguments for 'client|id' command")
        assert r.cmd("CLIENT", "FOO")[0] == "-"
        assert "unknown subcommand" in r.cmd("CLIENT", "FOO")[1]
        assert r.cmd("CLIENT", "SETNAME", "pyclient") == ("+", "OK")
        assert r.cmd("CLIENT", "GETNAME") == ("$", b"pyclient")
        assert r.cmd("CLIENT", "SETINFO", "LIB-NAME", "redis-py") == ("+", "OK")
        assert r.cmd("CLIENT", "SETINFO", "LIB-VER", "6.4.0") == ("+", "OK")
        cid = r.cmd("CLIENT", "ID")
        assert cid[0] == ":"
        cinfo = r.cmd("CLIENT", "INFO")
        assert cinfo[0] == "$" and b"name=pyclient" in cinfo[1]
        assert r.cmd("COMMAND", "COUNT") == (":", "265")
        ci = r.cmd("COMMAND", "INFO", "get")
        assert ci[0] == "*" and len(ci[1]) == 1 and ci[1][0][1][0] == ("$", b"get")
        assert ci[1][0][1][1] == (":", "2")
        flag0 = ci[1][0][1][2][1][0]
        assert flag0[1] in (b"readonly", "readonly")
        cl = r.cmd("COMMAND", "LIST", "FILTERBY", "PATTERN", "get*")
        assert cl[0] == "*" and ("$", b"get") in cl[1] and ("$", b"getrange") in cl[1]
        assert r.cmd("INFO", "server")[0] == "$" and b"redis_version:8.0.0" in r.cmd("INFO", "server")[1]
        assert r.cmd("CONFIG", "GET", "maxmemory") == (
            "*", [("$", b"maxmemory"), ("$", b"0")]
        )
        assert r.cmd("MODULE", "LIST") == ("*", [])
        tm = r.cmd("TIME")
        assert tm[0] == "*" and len(tm[1]) == 2 and tm[1][0][1].isdigit()
        # SELECT isolates Redis DB namespaces through the generic KV interface.
        assert r.cmd("SELECT", "1") == ("+", "OK")
        assert r.cmd("SET", "selkey", "one") == ("+", "OK")
        assert r.cmd("SELECT", "0") == ("+", "OK")
        assert r.cmd("GET", "selkey") == ("$", None)
        assert r.cmd("SELECT", "1") == ("+", "OK")
        assert r.cmd("GET", "selkey") == ("$", b"one")
        assert r.cmd("SELECT", "16") == ("-", "ERR DB index is out of range")
        assert r.cmd("SELECT", "0") == ("+", "OK")
        # HELLO switches to RESP3 maps and back to RESP2 arrays.
        hello2 = r.cmd("HELLO", "2")
        assert hello2[0] == "*" and len(hello2[1]) == 14
        assert ("$", b"proto") in hello2[1] and ("$", b"8.0.0") in hello2[1]
        hello3 = r.cmd("HELLO", "3")
        assert hello3[0] == "%"
        hmap = {k[1]: v for k, v in hello3[1]}
        assert hmap[b"server"] == ("$", b"redis")
        assert hmap[b"version"] == ("$", b"8.0.0")
        assert hmap[b"proto"] == (":", "3")
        assert hmap[b"mode"] == ("$", b"standalone")
        assert hmap[b"modules"] == ("*", [])
        assert r.cmd("HELLO", "4") == ("-", "NOPROTO unsupported protocol version")
        assert r.cmd("INFO", "server")[0] == "="
        assert r.cmd("CLIENT", "ID") == cid
        assert r.cmd("RESET") == ("+", "RESET")
        assert r.cmd("CLIENT", "GETNAME") == ("$", None)
        assert r.cmd("AUTH", "x")[0] in ("+", "-")
    finally:
        r.close()


def pg_checks(pgp):
    p = Pg(pgp)
    try:
        msgs = p.query("SELECT 1")
        assert pg_rows(msgs) == [["1"]], msgs
        assert any(t == b"C" for t, _ in msgs)
        p.query("CREATE TABLE pg_t (id INT PRIMARY KEY, v VARCHAR(16))")
        p.query("INSERT INTO pg_t VALUES (1, 'hello')")
        assert pg_rows(p.query("SELECT id, v FROM pg_t WHERE id = 1")) == [["1", "hello"]]
        err = p.query("SELEC bad syntax")
        assert any(t == b"E" for t, _ in err)
        # Extended Query: Parse/Bind/Describe/Execute/Sync with $1 parameter.
        p.send(b"P", b"s1\x00SELECT $1\x00" + struct.pack("!H", 0))
        bind = b"p1\x00" + b"s1\x00" + struct.pack("!H", 0) + struct.pack("!H", 1) + struct.pack("!i", 2) + b"42"
        p.send(b"B", bind)
        p.send(b"D", b"Pp1\x00")
        p.send(b"E", b"p1\x00\x00\x00\x00\x00")
        p.send(b"S", b"")
        msgs = []
        while True:
            tag, body = p.msg()
            msgs.append((tag, body))
            if tag == b"Z":
                break
        assert pg_rows(msgs) == [["42"]], msgs
        assert any(t == b"1" for t, _ in msgs) and any(t == b"2" for t, _ in msgs)
    finally:
        p.close()



def concurrency_checks(rp, pgp):
    import threading
    errors = []
    def redis_worker(wid):
        try:
            r = Resp(rp)
            for i in range(20):
                r.cmd("INCR", "conc_ctr")
                r.cmd("SET", f"conc:{wid}:{i}", str(i))
                assert r.cmd("GET", f"conc:{wid}:{i}") == ("$", str(i).encode())
            r.close()
        except Exception as e:
            errors.append(e)
    ths = [threading.Thread(target=redis_worker, args=(i,)) for i in range(4)]
    for t in ths: t.start()
    for t in ths: t.join()
    assert not errors, errors
    r = Resp(rp)
    assert r.cmd("GET", "conc_ctr") == ("$", b"80")
    r.close()
    p = Pg(pgp)
    try:
        p.query("CREATE TABLE pg_conc (id INT PRIMARY KEY)")
        p.close()
    except Exception:
        p.close(); raise
    def pg_worker(wid):
        try:
            c = Pg(pgp)
            for i in range(10):
                msgs = c.query(f"INSERT INTO pg_conc VALUES ({wid * 100 + i})")
                assert any(t == b"C" for t, _ in msgs)
            c.close()
        except Exception as e:
            errors.append(e)
    ths = [threading.Thread(target=pg_worker, args=(i,)) for i in range(4)]
    for t in ths: t.start()
    for t in ths: t.join()
    assert not errors, errors
    p = Pg(pgp)
    rows = pg_rows(p.query("SELECT COUNT(*) FROM pg_conc"))
    assert rows == [["40"]], rows
    p.close()


def pg_extended_error_and_type_checks(pgp):
    p = Pg(pgp)
    try:
        # Parse error returns ErrorResponse and ReadyForQuery.
        p.send(b"P", b"bad\x00SELECT FROM\x00" + struct.pack("!H", 0))
        p.send(b"S", b"")
        tags = []
        while True:
            tag, _ = p.msg(); tags.append(tag)
            if tag == b"Z": break
        assert b"E" in tags, tags
        # Extended string parameter and NULL parameter.
        p.send(b"P", b"sstr\x00SELECT $1\x00" + struct.pack("!H", 0))
        p.send(b"B", b"pstr\x00sstr\x00" + struct.pack("!H", 0) + struct.pack("!H", 1) + struct.pack("!i", 5) + b"hello")
        p.send(b"E", b"pstr\x00" + struct.pack("!I", 0))
        p.send(b"S", b"")
        tags = []
        while True:
            tag, body = p.msg(); tags.append((tag, body))
            if tag == b"Z": break
        assert pg_rows(tags) == [["hello"]], tags
        p.send(b"P", b"snull\x00SELECT $1\x00" + struct.pack("!H", 0))
        p.send(b"B", b"pnull\x00snull\x00" + struct.pack("!H", 0) + struct.pack("!H", 1) + struct.pack("!i", -1))
        p.send(b"E", b"pnull\x00" + struct.pack("!I", 0))
        p.send(b"S", b"")
        tags = []
        while True:
            tag, body = p.msg(); tags.append((tag, body))
            if tag == b"Z": break
        assert pg_rows(tags) == [[None]], tags
    finally:
        p.close()

def main():
    if not os.path.exists(BIN):
        raise SystemExit(f"missing binary {BIN}; run cargo build first")
    for storage in ("memory", "wal", "wal-fast"):
        d = tempfile.mkdtemp(prefix=f"yasql-{storage}-") if storage != "memory" else None
        proc = None
        try:
            proc, mp, pgp, rp = mk_server(storage, d)
            redis_checks(rp)
            from redis_data_interop import redis_data_checks, redis_verify_persist
            from redis_tx_pubsub_interop import redis_tx_pubsub_checks
            from redis_behavior_interop import redis_behavior_checks
            redis_tx_pubsub_checks(rp)
            redis_behavior_checks(rp)
            redis_data_checks(rp)
            pg_checks(pgp)
            concurrency_checks(rp, pgp)
            pg_extended_error_and_type_checks(pgp)
            # Persistence across kill -9 for WAL engines.
            if storage != "memory":
                r = Resp(rp)
                r.cmd("FUNCTION", "FLUSH")
                fcode = "#!lua name=persistlib\nredis.register_function{function_name='pf', callback=function(keys,args) return 'ok' end, flags={'no-writes'}}"
                assert r.cmd("FUNCTION", "LOAD", fcode) == ("$", b"persistlib")
                assert r.cmd("SET", "persist", "yes") == ("+", "OK")
                assert r.cmd("MULTI") == ("+", "OK")
                assert r.cmd("SET", "tx_persist", "atomic") == ("+", "QUEUED")
                assert r.cmd("HSET", "tx_hash", "field", "value") == ("+", "QUEUED")
                ex = r.cmd("EXEC")
                assert ex == ("*", [("+", "OK"), (":", "1")]), ex
                r.close()
                proc.send_signal(signal.SIGKILL)
                proc.wait(timeout=5)
                proc = None
                proc, mp, pgp, rp = mk_server(storage, d)
                r = Resp(rp)
                assert r.cmd("GET", "persist") == ("$", b"yes"), f"{storage} lost KV data"
                assert r.cmd("GET", "tx_persist") == ("$", b"atomic"), f"{storage} lost MULTI/EXEC transaction"
                assert r.cmd("HGET", "tx_hash", "field") == ("$", b"value"), f"{storage} lost MULTI/EXEC hash"
                assert r.cmd("FCALL", "pf", "0") == ("$", b"ok"), f"{storage} lost FUNCTION registry"
                r.close()
                p = Pg(pgp)
                assert pg_rows(p.query("SELECT id, v FROM pg_t WHERE id = 1")) == [["1", "hello"]]
                p.close()
                redis_verify_persist(rp)
            print(f"ok {storage}: redis resp + pg wire + concurrency + persistence")
        finally:
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
            if d:
                shutil.rmtree(d, ignore_errors=True)
    # Password authentication path for PG and Redis.
    proc = None
    d = tempfile.mkdtemp(prefix="yasql-auth-")
    try:
        proc, mp, pgp, rp = mk_server("memory", None, password="secret")
        p = Pg(pgp, password="secret")
        assert pg_rows(p.query("SELECT 2")) == [["2"]]
        p.close()
        r = Resp(rp)
        assert r.cmd("GET", "x")[0] == "-"
        assert r.cmd("AUTH", "secret") == ("+", "OK")
        assert r.cmd("SET", "a", "b") == ("+", "OK")
        r.close()
        print("ok auth: pg cleartext + redis AUTH")
    finally:
        if proc is not None:
            proc.terminate()
            try: proc.wait(timeout=5)
            except subprocess.TimeoutExpired: proc.kill()
        shutil.rmtree(d, ignore_errors=True)
    print("PASS: pg/redis protocol interoperability")


if __name__ == "__main__":
    main()
