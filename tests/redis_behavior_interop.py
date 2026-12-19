"""Executable Redis 8.0 behavior regressions shared by the three storage engines.

These checks cover the user-observable surfaces added/fixed for Redis 8.0
compatibility beyond the basic type matrix: keyspace DB semantics, RESP3
shapes, WATCH/MULTI overlay commits, eviction/OOM, INFO/MEMORY/CLIENT/COMMAND
metadata, Lua 5.1 libraries/FUNCTION, HLL accuracy, SORT BY/GET and SCAN.
"""
from pg_redis_interop import Resp


def b(v):
    return v if isinstance(v, bytes) else str(v).encode()


def ok(r, *args):
    res = r.cmd(*args)
    assert res == ("+", "OK"), (args, res)
    return res


def integer(r, *args):
    res = r.cmd(*args)
    assert res[0] == ":", (args, res)
    return int(res[1])


def bulk(r, *args):
    res = r.cmd(*args)
    assert res[0] == "$", (args, res)
    return res[1]


def arr(r, *args):
    res = r.cmd(*args)
    assert res[0] in ("*", "~", ">"), (args, res)
    return res[1]


def map_pairs(res):
    assert res[0] == "%", res
    return {k[1] if k[0] == "$" else k[1]: v for k, v in res[1]}


def info_fields(r, section=None):
    text = bulk(r, "INFO", section) if section else bulk(r, "INFO")
    out = {}
    for line in text.decode().splitlines():
        if line and not line.startswith("#") and ":" in line:
            k, v = line.split(":", 1)
            out[k] = v
    return out


def keyspace_and_resp3_checks(r, rp):
    ok(r, "FLUSHALL")
    ok(r, "SET", "dbk", "v0")
    assert integer(r, "MOVE", "dbk", "1") == 1
    assert r.cmd("GET", "dbk") == ("$", None)
    assert integer(r, "EXISTS", "dbk") == 0
    ok(r, "SELECT", "1")
    assert r.cmd("GET", "dbk") == ("$", b"v0")
    assert r.cmd("SET", "src", "v1") == ("+", "OK")
    assert integer(r, "COPY", "src", "copy0", "DB", "0") == 1
    assert integer(r, "COPY", "src", "copy0", "DB", "0") == 0  # exists, no REPLACE
    assert integer(r, "COPY", "src", "copy0", "DB", "0", "REPLACE") == 1
    ok(r, "SELECT", "0")
    assert r.cmd("GET", "copy0") == ("$", b"v1")
    ok(r, "SET", "only0", "zero")
    ok(r, "SWAPDB", "0", "1")
    assert r.cmd("GET", "only0") == ("$", None)
    assert r.cmd("GET", "dbk") == ("$", b"v0")
    ok(r, "SELECT", "1")
    assert r.cmd("GET", "only0") == ("$", b"zero")
    ok(r, "SELECT", "0")
    ok(r, "FLUSHALL")

    # RESP3 map and nested score-pair shapes.
    r3 = Resp(rp)
    try:
        hello = r3.cmd("HELLO", "3")
        hm = map_pairs(hello)
        assert hm[b"proto"] == (":", "3"), hm
        assert integer(r3, "HSET", "h3", "f1", "v1", "f2", "v2") == 2
        h = r3.cmd("HGETALL", "h3")
        assert map_pairs(h) == {b"f1": ("$", b"v1"), b"f2": ("$", b"v2")}, h
        assert integer(r3, "ZADD", "z3", "1.5", "m1", "2", "m2") == 2
        zr = r3.cmd("ZRANGE", "z3", "0", "-1", "WITHSCORES")
        assert zr[0] == "*" and len(zr[1]) == 2, zr
        assert zr[1][0] == ("*", [("$", b"m1"), (",", "1.5")]), zr
        assert zr[1][1] == ("*", [("$", b"m2"), (",", "2")]), zr
        cg = r3.cmd("CONFIG", "GET", "maxmemory")
        assert cg[0] == "%" and len(cg[1]) == 1, cg
        hr = r3.cmd("HRANDFIELD", "h3", "2", "WITHVALUES")
        assert hr[0] == "*" and len(hr[1]) == 2 and all(x[0] == "*" and len(x[1]) == 2 for x in hr[1]), hr
    finally:
        r3.close()
    ok(r, "FLUSHALL")


def watch_and_multi_checks(r, rp):
    ok(r, "FLUSHALL")
    ok(r, "SET", "wk", "orig")
    w = Resp(rp)
    try:
        ok(w, "WATCH", "wk")
        ok(r, "SET", "wk", "tmp")
        ok(r, "SET", "wk", "orig")  # modify then restore must still abort
        ok(w, "MULTI")
        assert w.cmd("SET", "wk", "new") == ("+", "QUEUED")
        assert w.cmd("EXEC") == ("*", None)
        assert r.cmd("GET", "wk") == ("$", b"orig")
        ok(w, "WATCH", "wk2")
        ok(w, "MULTI")
        assert w.cmd("SET", "wk2", "v2") == ("+", "QUEUED")
        assert w.cmd("EXEC") == ("*", [("+", "OK")])
        assert r.cmd("GET", "wk2") == ("$", b"v2")
        ok(w, "MULTI")
        assert w.cmd("INCR", "wk2") == ("+", "QUEUED")  # runtime error at EXEC
        assert w.cmd("SET", "wk3", "ok") == ("+", "QUEUED")
        ex = w.cmd("EXEC")
        assert ex[0] == "*" and ex[1][0][0] == "-" and ex[1][1] == ("+", "OK"), ex
        assert r.cmd("GET", "wk3") == ("$", b"ok")
        ok(w, "MULTI")
        assert w.cmd("SET", "wk2", "str") == ("+", "QUEUED")
        ok(w, "DISCARD")
        assert r.cmd("GET", "wk2") == ("$", b"v2")
    finally:
        w.close()

    # MULTI/EXEC commits as one overlay batch (atomic multi-key write).
    ok(r, "FLUSHALL")
    ok(r, "MULTI")
    assert r.cmd("MSET", "a", "1", "b", "2") == ("+", "QUEUED")
    assert r.cmd("INCR", "a") == ("+", "QUEUED")
    assert r.cmd("RENAME", "b", "c") == ("+", "QUEUED")
    assert r.cmd("DEL", "a", "c") == ("+", "QUEUED")
    assert r.cmd("MSET", "multi1", "11", "multi2", "22") == ("+", "QUEUED")
    ex = r.cmd("EXEC")
    assert ex[0] == "*" and len(ex[1]) == 5, ex
    assert ex[1][0] == ("+", "OK") and ex[1][1] == (":", "2") and ex[1][2] == ("+", "OK")
    assert int(ex[1][3][1]) == 2
    assert r.cmd("MGET", "multi1", "multi2") == ("*", [("$", b"11"), ("$", b"22")])
    assert r.cmd("EXISTS", "a", "c") == (":", "0")

    # MSETNX never partially writes.
    r.cmd("DEL", "nx1", "nx2")
    assert integer(r, "MSETNX", "nx1", "1", "nx2", "2") == 1
    assert integer(r, "MSETNX", "nx1", "x", "nx3", "3") == 0
    assert r.cmd("GET", "nx3") == ("$", None)
    ok(r, "FLUSHALL")


def lua_and_function_checks(r, rp):
    ok(r, "FLUSHALL")
    assert r.cmd("EVAL", "return cjson.encode({1,'x'})", "0") == ("$", b'[1,"x"]')
    assert r.cmd("EVAL", "local t=cjson.decode('[1,2,{\"a\":3}]'); return t[3].a + t[1]", "0") == (":", "4")
    assert r.cmd("EVAL", "return bit.band(7,3)..':'..bit.bor(1,2)..':'..bit.bxor(5,3)", "0") == ("$", b"3:3:6")
    assert r.cmd("EVAL", "local s=cmsgpack.pack({1,'a',true}); local t=cmsgpack.unpack(s); return t[1]..':'..t[2]..':'..tostring(t[3])", "0") == ("$", b"1:a:true")
    assert r.cmd("EVAL", "return struct.unpack('>I2', struct.pack('>I2', 258))", "0") == (":", "258")
    assert r.cmd("EVAL", "return redis.status_reply('HI')", "0") == ("+", "HI")
    assert r.cmd("EVAL", "return redis.error_reply('ERR boom')", "0")[0] == "-"
    assert r.cmd("EVAL", "local e=redis.pcall('NOPE'); return e.err", "0")[0] == "$"
    assert r.cmd("EVAL", "redis.set_repl(redis.REPL_ALL); redis.replicate_commands(); redis.log(redis.LOG_WARNING, 'ok'); return 7", "0") == (":", "7")
    assert r.cmd("EVAL_RO", "return redis.call('SET', KEYS[1], 'x')", "1", "rokey")[0] == "-"
    assert r.cmd("GET", "rokey") == ("$", None)

    # HGETALL through Lua follows RESP2 flat arrays by default and RESP3 maps
    # after redis.setresp(3) for RESP3 clients.
    assert integer(r, "HSET", "lh", "a", "1", "b", "2") == 2
    assert r.cmd("EVAL", "return redis.call('HGETALL', KEYS[1])", "1", "lh") == (
        "*", [("$", b"a"), ("$", b"1"), ("$", b"b"), ("$", b"2")]
    )
    assert r.cmd("EVAL", "redis.setresp(3); return redis.call('HGETALL', KEYS[1])", "1", "lh") == (
        "*", [("$", b"a"), ("$", b"1"), ("$", b"b"), ("$", b"2")]
    )
    r3 = Resp(rp)
    try:
        map_pairs(r3.cmd("HELLO", "3"))
        m = map_pairs(r3.cmd("EVAL", "redis.setresp(3); return redis.call('HGETALL', KEYS[1])", "1", "lh"))
        assert m == {b"a": ("$", b"1"), b"b": ("$", b"2")}, m
        z = r3.cmd("EVAL", "redis.setresp(3); return redis.call('ZRANGE', KEYS[1], 0, -1, 'WITHSCORES')", "1", "lz")
        assert z == ("*", []), z
        assert integer(r3, "ZADD", "lz", "1.5", "m") == 1
        z = r3.cmd("EVAL", "redis.setresp(3); return redis.call('ZRANGE', KEYS[1], 0, -1, 'WITHSCORES')", "1", "lz")
        assert z == ("*", [("*", [("$", b"m"), (",", "1.5")])]), z
    finally:
        r3.close()

    # Script cache commands.
    sha = bulk(r, "SCRIPT", "LOAD", "return 42")
    assert sha and len(sha) == 40
    assert integer(r, "EVALSHA", sha.decode(), "0") == 42
    assert r.cmd("SCRIPT", "EXISTS", sha.decode(), "0" * 40) == ("*", [(":", "1"), (":", "0")])
    assert r.cmd("SCRIPT", "HELP")[0] == "*" and len(r.cmd("SCRIPT", "HELP")[1]) >= 4
    ok(r, "SCRIPT", "FLUSH")
    assert r.cmd("SCRIPT", "EXISTS", sha.decode()) == ("*", [(":", "0")])

    # FUNCTION/FCALL lifecycle, including DUMP/RESTORE and read-only guard.
    ok(r, "FUNCTION", "FLUSH")
    code = (
        "#!lua name=behavlib\n"
        "redis.register_function('add', function(keys, args) return #keys + #args end)\n"
        "redis.register_function('write', function(keys, args) "
        "redis.call('SET', KEYS[1], ARGV[1]); return redis.call('GET', KEYS[1]) end)\n"
    )
    assert r.cmd("FUNCTION", "LOAD", code) == ("$", b"behavlib")
    fl = r.cmd("FUNCTION", "LIST", "LIBRARYNAME", "behavlib", "WITHCODE")
    assert fl[0] == "*" and fl[1][0][0] == "*" and fl[1][0][1][0] == ("$", b"behavlib"), fl
    assert integer(r, "FCALL", "add", "2", "k1", "k2", "a", "b") == 4
    assert integer(r, "FCALL_RO", "add", "1", "k1", "a") == 2
    assert r.cmd("FCALL_RO", "write", "1", "fk", "fv")[0] == "-"
    assert r.cmd("GET", "fk") == ("$", None)
    assert r.cmd("FCALL", "write", "1", "fk", "fv") == ("$", b"fv")
    st = r.cmd("FUNCTION", "STATS")
    assert st[0] == "*" and "libraries_count" in str(st), st
    dumped = bulk(r, "FUNCTION", "DUMP")
    assert dumped.startswith(b"YASQLFUNC1")
    ok(r, "FUNCTION", "DELETE", "behavlib")
    assert r.cmd("FCALL", "add", "0")[0] == "-"
    ok(r, "FUNCTION", "RESTORE", dumped)
    assert integer(r, "FCALL", "add", "1", "k") == 1
    ok(r, "FUNCTION", "FLUSH")
    assert r.cmd("FCALL", "add", "0")[0] == "-"
    ok(r, "FLUSHALL")


def config_info_eviction_checks(r):
    ok(r, "FLUSHALL")
    ok(r, "CONFIG", "SET", "maxmemory", "0", "maxmemory-policy", "noeviction")
    ok(r, "CONFIG", "RESETSTAT")
    ok(r, "SET", "ck", "cv")
    assert r.cmd("GET", "ck") == ("$", b"cv")
    assert r.cmd("GET", "missing_for_info") == ("$", None)
    stats = info_fields(r, "stats")
    assert int(stats["total_commands_processed"]) >= 3, stats
    assert int(stats["keyspace_hits"]) >= 1 and int(stats["keyspace_misses"]) >= 1, stats
    assert "redis_version:8.0.0" in bulk(r, "INFO", "server").decode()

    # allkeys-random eviction keeps writes succeeding while memory is bounded.
    ok(r, "FLUSHALL")
    ok(r, "CONFIG", "SET", "maxmemory", "1024", "maxmemory-policy", "allkeys-random")
    for i in range(80):
        ok(r, "SET", f"ev{i}", "x" * 100)
    assert integer(r, "DBSIZE") <= 20
    st = info_fields(r, "stats")
    assert int(st["evicted_keys"]) >= 50, st
    assert int(info_fields(r, "memory")["maxmemory"]) == 1024

    # noeviction reports OOM once used memory exceeds maxmemory.
    ok(r, "FLUSHALL")
    ok(r, "CONFIG", "SET", "maxmemory", "200", "maxmemory-policy", "noeviction")
    ok(r, "SET", "too_big", "x" * 200)
    oom = r.cmd("SET", "blocked", "y" * 200)
    assert oom[0] == "-" and "OOM command not allowed" in oom[1], oom
    assert r.cmd("GET", "blocked") == ("$", None)
    ok(r, "CONFIG", "SET", "maxmemory", "0", "maxmemory-policy", "noeviction")
    assert r.cmd("CONFIG", "GET", "maxmemory") == ("*", [("$", b"maxmemory"), ("$", b"0")])
    ok(r, "FLUSHALL")


def sort_hll_scan_client_checks(r):
    ok(r, "FLUSHALL")
    assert integer(r, "RPUSH", "nums", "3", "1", "2") == 3
    ok(r, "MSET", "weight_1", "30", "weight_2", "10", "weight_3", "20",
       "obj_1", "one", "obj_2", "two", "obj_3", "three")
    assert r.cmd("SORT", "nums") == ("*", [("$", b"1"), ("$", b"2"), ("$", b"3")])
    assert r.cmd("SORT", "nums", "BY", "weight_*", "GET", "obj_*") == (
        "*", [("$", b"two"), ("$", b"three"), ("$", b"one")]
    )
    assert integer(r, "SORT", "nums", "STORE", "sorted_nums") == 3
    assert arr(r, "LRANGE", "sorted_nums", "0", "-1") == [("$", b"1"), ("$", b"2"), ("$", b"3")]
    assert r.cmd("SORT_RO", "nums") == r.cmd("SORT", "nums")

    # HyperLogLog convergence and PFDEBUG register/encoding visibility.
    assert integer(r, "PFADD", "pf1", *[f"u{i}" for i in range(500)]) == 1
    assert integer(r, "PFADD", "pf2", *[f"u{i}" for i in range(500, 1000)]) == 1
    assert integer(r, "PFADD", "pf1", "u0") == 0
    n1 = integer(r, "PFCOUNT", "pf1")
    assert 400 <= n1 <= 600, n1
    assert r.cmd("PFMERGE", "pfm", "pf1", "pf2") == ("+", "OK")
    n = integer(r, "PFCOUNT", "pfm")
    assert 900 <= n <= 1100, n
    regs = arr(r, "PFDEBUG", "GETREG", "pfm")
    assert len(regs) == 16384 and all(x[0] == ":" for x in regs[:32])
    assert r.cmd("PFDEBUG", "ENCODING", "pfm") == ("$", b"dense")
    assert integer(r, "PFDEBUG", "TODENSE", "pfm") == 0
    assert r.cmd("PFSELFTEST") == ("+", "OK")
    assert r.cmd("PFDEBUG", "GETREG", "missing_pf")[0] == "-"

    # Cursor SCAN pages cover the complete keyspace and terminate at 0.
    for i in range(30):
        ok(r, "SET", f"scank:{i}", "x")
    cursor = "0"
    seen = set()
    pages = 0
    for _ in range(100):
        res = arr(r, "SCAN", cursor, "MATCH", "scank:*", "COUNT", "7")
        cursor = res[0][1].decode()
        seen.update(x[1] for x in res[1][1])
        pages += 1
        if cursor == "0":
            break
    assert cursor == "0" and pages > 1
    assert seen == {f"scank:{i}".encode() for i in range(30)}, len(seen)

    # CLIENT / COMMAND metadata + MEMORY helpers.
    assert r.cmd("CLIENT", "GETNAME") == ("$", None)
    ok(r, "CLIENT", "SETNAME", "behav-client")
    assert r.cmd("CLIENT", "GETNAME") == ("$", b"behav-client")
    ok(r, "CLIENT", "SETINFO", "LIB-NAME", "checklib")
    ci = bulk(r, "CLIENT", "INFO")
    assert b"name=behav-client" in ci and b"lib-name=checklib" in ci and b"resp=2" in ci, ci
    assert r.cmd("CLIENT", "ID")[0] == ":"
    assert r.cmd("CLIENT", "GETREDIR") == (":", "-1")
    assert r.cmd("CLIENT", "LIST")[0] == "$" and b"id=" in r.cmd("CLIENT", "LIST")[1]
    ti = arr(r, "CLIENT", "TRACKINGINFO")
    assert any(x[1] == b"flags" for x in ti if x[0] == "$"), ti
    assert r.cmd("COMMAND", "GETKEYS", "SET", "gk", "gv") == ("*", [("$", b"gk")])
    kf = r.cmd("COMMAND", "GETKEYSANDFLAGS", "MSET", "k1", "v1", "k2", "v2")
    assert kf[0] == "*" and len(kf[1]) == 2 and kf[1][0][1][0] == ("$", b"k1"), kf
    assert r.cmd("COMMAND", "GETKEYSANDFLAGS", "GET", "gk")[0] == "*"
    mu = integer(r, "MEMORY", "USAGE", "scank:0")
    assert mu > 0
    ms = r.cmd("MEMORY", "STATS")
    assert ms[0] == "*" and any(x[1] == b"keys.count" for x in ms[1] if x[0] == "$"), ms
    assert r.cmd("MEMORY", "DOCTOR")[0] == "$"
    ok(r, "MEMORY", "PURGE")
    assert r.cmd("MEMORY", "HELP")[0] == "*"


def admin_command_checks(r):
    ok(r, "FLUSHALL")
    assert r.cmd("LASTSAVE")[0] == ":"
    assert r.cmd("TIME")[0] == "*" and len(r.cmd("TIME")[1]) == 2
    assert arr(r, "ROLE")[0] == ("$", b"master")
    assert r.cmd("SLOWLOG", "LEN") == (":", "0")
    assert r.cmd("SLOWLOG", "GET") == ("*", [])
    ok(r, "SLOWLOG", "RESET")
    assert r.cmd("SLOWLOG", "HELP")[0] == "*"
    assert r.cmd("LATENCY", "LATEST") == ("*", [])
    assert r.cmd("LATENCY", "RESET") == (":", "0")
    assert r.cmd("LATENCY", "DOCTOR")[0] in ("$", "*")
    assert r.cmd("LATENCY", "HELP")[0] == "*"
    assert r.cmd("LOLWUT")[0] == "$"
    assert r.cmd("DEBUG", "HELP")[0] == "*"
    assert r.cmd("DEBUG", "SLEEP", "0") == ("+", "OK")
    assert r.cmd("MODULE", "LIST") == ("*", [])
    assert r.cmd("MODULE", "HELP")[0] == "*"
    for cmd in (("ASKING",), ("READONLY",), ("READWRITE",), ("SFLUSH",), ("RESTORE-ASKING", "k", "0", "x")):
        res = r.cmd(*cmd)
        assert res[0] == "-", (cmd, res)
    assert "NOKEY" in r.cmd("MIGRATE", "127.0.0.1", "1", "no_such_key", "0", "100")[1]
    assert r.cmd("ACL", "WHOAMI") == ("$", b"default")
    assert r.cmd("ACL", "USERS")[0] == "*" and ("$", b"default") in r.cmd("ACL", "USERS")[1]
    assert any(b"user default" in x[1] for x in r.cmd("ACL", "LIST")[1] if x[0] == "$")
    assert len(r.cmd("ACL", "CAT")[1]) >= 5
    gu = r.cmd("ACL", "GETUSER", "default")
    assert gu[0] == "*" and any(x[1] == b"flags" for x in gu[1] if x[0] == "$"), gu
    gp = bulk(r, "ACL", "GENPASS", "32")
    assert len(gp) == 8 and all(c in b"0123456789abcdef" for c in gp)
    assert r.cmd("ACL", "DRYRUN", "default", "PING") == ("+", "OK")
    assert r.cmd("ACL", "LOG", "RESET") == ("+", "OK")
    ok(r, "ACL", "SETUSER", "acltest", "on", ">secret", "+@all", "~*", "&*")
    assert ("$", b"acltest") in r.cmd("ACL", "USERS")[1]
    assert r.cmd("ACL", "GETUSER", "acltest")[0] == "*"
    assert r.cmd("ACL", "DELUSER", "acltest") == (":", "1")
    assert r.cmd("ACL", "GETUSER", "acltest") == ("$", None)
    assert r.cmd("ACL", "DRYRUN", "acltest", "PING")[0] == "-"
    assert "secret" not in str(r.cmd("ACL", "LIST")[1])
    ok(r, "ACL", "SAVE")
    ok(r, "ACL", "LOAD")
    assert r.cmd("ACL", "HELP")[0] == "*"
    assert r.cmd("CONFIG", "HELP")[0] == "*"
    assert r.cmd("CLIENT", "HELP")[0] == "*"
    assert r.cmd("COMMAND", "HELP")[0] == "*"
    assert r.cmd("OBJECT", "HELP")[0] == "*"
    assert r.cmd("XINFO", "HELP")[0] == "*"
    assert r.cmd("FUNCTION", "HELP")[0] == "*"
    assert r.cmd("PUBSUB", "HELP")[0] == "*"
    assert r.cmd("SCRIPT", "HELP")[0] == "*"
    ok(r, "FLUSHALL")


def redis_behavior_checks(rp):
    r = Resp(rp)
    try:
        keyspace_and_resp3_checks(r, rp)
        watch_and_multi_checks(r, rp)
        lua_and_function_checks(r, rp)
        config_info_eviction_checks(r)
        sort_hll_scan_client_checks(r)
        admin_command_checks(r)
    finally:
        r.close()
