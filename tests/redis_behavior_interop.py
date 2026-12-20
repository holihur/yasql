"""Executable Redis 8.0 behavior regressions shared by the three storage engines.

These checks cover the user-observable surfaces added/fixed for Redis 8.0
compatibility beyond the basic type matrix: keyspace DB semantics, RESP3
shapes, WATCH/MULTI overlay commits, eviction/OOM, INFO/MEMORY/CLIENT/COMMAND
metadata, Lua 5.1 libraries/FUNCTION, HLL accuracy, SORT BY/GET and SCAN.
"""
import time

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


def _array_entry_map(v):
    assert v[0] in ("*", "%"), v
    if v[0] == "%":
        return {k[1]: val for k, val in v[1]}
    items = v[1]
    assert len(items) % 2 == 0, v
    return {items[i][1]: items[i + 1] for i in range(0, len(items), 2)}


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
    assert r.cmd("EVAL", "local ok,e=pcall(function() return redis.call('NOPE') end); return tostring(ok)..':'..type(e)..':'..tostring(e)", "0") == (
        "$", b"false:string:ERR Unknown Redis command called from script"
    )
    assert r.cmd("EVAL", "redis.set_repl(redis.REPL_ALL); redis.replicate_commands(); redis.log(redis.LOG_WARNING, 'ok'); return 7", "0") == (":", "7")
    # Sandbox and metadata-driven script command restrictions.
    ro_global = r.cmd("EVAL", "myglobal = 42; return myglobal", "0")
    assert ro_global[0] == "-" and "readonly table" in ro_global[1], ro_global
    for script in (
        "return redis.call('TIME')[1]",
        "return redis.call('PUBLISH','lua:ch','m')",
        "return redis.call('SELECT',0)",
        "return string.sub(redis.call('INFO','server'),1,1)",
        "return redis.call('COMMAND','COUNT') > 0",
        "return redis.call('SLOWLOG','LEN')",
        "return redis.acl_check_cmd('get','x')",
    ):
        res = r.cmd("EVAL", script, "0")
        assert res[0] != "-", (script, res)
    for cmd in (("CLIENT", "ID"), ("CONFIG", "GET", "maxmemory"), ("ACL", "WHOAMI"), ("MONITOR",)):
        res = r.cmd("EVAL", "return redis.call(unpack(ARGV))", "0", *cmd)
        assert res[0] == "-" and "not allowed from script" in res[1], (cmd, res)
    for script in (
        "return redis.call('SET', KEYS[1], 'x')",
        "return redis.call('ZADD', KEYS[1], 1, 'm')",
        "return redis.call('XADD', KEYS[1], '*', 'f', 'v')",
        "return redis.call('SETBIT', KEYS[1], 0, 1)",
        "return redis.call('COPY', KEYS[1], KEYS[2])",
        "return redis.call('PUBLISH', 'lua:ch', 'm')",
    ):
        res = r.cmd("EVAL_RO", script, "2", "rokey", "rokey2")
        assert res[0] == "-" and "Write commands are not allowed from read-only scripts" in res[1], (script, res)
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

    # FUNCTION/FCALL lifecycle, flags, duplicate checks and DUMP/RESTORE.
    ok(r, "FUNCTION", "FLUSH")
    code = (
        "#!lua name=behavlib\n"
        "redis.register_function('add', function(keys, args) return #keys + #args end)\n"
        "redis.register_function{function_name='roadd', callback=function(keys, args) return #keys + #args end, flags={'no-writes'}, description='read only add'}\n"
        "redis.register_function('write', function(keys, args) "
        "redis.call('SET', KEYS[1], ARGV[1]); return redis.call('GET', KEYS[1]) end)\n"
        "redis.register_function{function_name='nowrite', callback=function(keys, args) "
        "local e = redis.pcall('SET', KEYS[1], 'x'); return e.err or 'OK' end, flags={'no-writes'}}\n"
    )
    assert r.cmd("FUNCTION", "LOAD", code) == ("$", b"behavlib")
    fl = r.cmd("FUNCTION", "LIST", "LIBRARYNAME", "behavlib", "WITHCODE")
    assert fl[0] == "*" and len(fl[1]) == 1, fl
    entry = _array_entry_map(fl[1][0])
    assert entry[b"library_name"] == ("$", b"behavlib") and entry[b"engine"] == ("$", b"LUA"), entry
    funcs = { _array_entry_map(f)[b"name"][1]: _array_entry_map(f) for f in entry[b"functions"][1] }
    assert set(funcs) == {b"add", b"roadd", b"write", b"nowrite"}, funcs
    assert funcs[b"roadd"][b"description"] == ("$", b"read only add")
    assert any("no-writes" in str(x) for x in funcs[b"roadd"][b"flags"][1])
    assert entry[b"library_code"][1].startswith(b"#!lua name=behavlib")
    assert integer(r, "FCALL", "add", "2", "k1", "k2", "a", "b") == 4
    assert integer(r, "FCALL_RO", "roadd", "2", "k1", "k2", "a", "b") == 4
    ro_err = r.cmd("FCALL_RO", "add", "1", "k1", "a")
    assert ro_err[0] == "-" and "write flag using *_ro" in ro_err[1], ro_err
    ro_err = r.cmd("FCALL_RO", "write", "1", "fk", "fv")
    assert ro_err[0] == "-" and "write flag using *_ro" in ro_err[1], ro_err
    assert r.cmd("GET", "fk") == ("$", None)
    assert r.cmd("FCALL", "write", "1", "fk", "fv") == ("$", b"fv")
    nw = r.cmd("FCALL_RO", "nowrite", "1", "fk2")
    assert nw[0] == "$" and b"Write commands are not allowed from read-only scripts" in nw[1], nw
    assert r.cmd("GET", "fk2") == ("$", None)
    st = r.cmd("FUNCTION", "STATS")
    assert st[0] == "*" and "libraries_count" in str(st), st
    dup = r.cmd("FUNCTION", "LOAD", "#!lua name=other\nredis.register_function('add', function() return 9 end)")
    assert dup[0] == "-" and "already exists" in dup[1], dup
    assert integer(r, "FCALL", "add", "1", "k") == 1
    bad_flush = r.cmd("FUNCTION", "FLUSH", "BOGUS")
    assert bad_flush[0] == "-" and "SYNC|ASYNC" in bad_flush[1], bad_flush
    dumped = bulk(r, "FUNCTION", "DUMP")
    assert dumped[:1] == b"\xf5" and dumped[-10:-8] == b"\x0c\x00"
    ok(r, "FUNCTION", "DELETE", "behavlib")
    assert r.cmd("FCALL", "add", "0")[0] == "-"
    ok(r, "FUNCTION", "RESTORE", dumped)
    assert integer(r, "FCALL", "add", "1", "k") == 1
    assert integer(r, "FCALL_RO", "roadd", "1", "k") == 1
    assert r.cmd("FCALL_RO", "add", "0")[0] == "-"
    ok(r, "FUNCTION", "FLUSH")
    assert r.cmd("FCALL", "add", "0")[0] == "-"
    ok(r, "FLUSHALL")


def pubsub_monitor_quit_checks(r, rp):
    # RESP2 subscribed clients are restricted and PING has the pubsub shape.
    sub = Resp(rp)
    try:
        sub.send("SUBSCRIBE", "behav:ch")
        assert sub.read()[1][0][1] == b"subscribe"
        err = sub.cmd("GET", "x")
        assert err[0] == "-" and "only (P|S)SUBSCRIBE" in err[1], err
        assert sub.cmd("PING") == ("*", [("$", b"pong"), ("$", b"")])
        assert sub.cmd("PING", "hello") == ("*", [("$", b"pong"), ("$", b"hello")])
        sub.send("UNSUBSCRIBE")
        un = sub.read()
        assert un[1][0][1] == b"unsubscribe" and un[1][2] == (":", "0"), un
        assert sub.cmd("SET", "after_unsub", "1") == ("+", "OK")
        sub.send("SSUBSCRIBE", "behav:shard")
        sh = sub.read()
        assert sh[1][0][1] == b"ssubscribe" and sh[1][1][1] == b"behav:shard", sh
        sub.send("SUNSUBSCRIBE")
        su = sub.read()
        assert su[1][0][1] == b"sunsubscribe", su
        sub.send("SUBSCRIBE", "behav:ch")
        sub.read()
        assert sub.cmd("RESET") == ("+", "RESET")
        assert sub.cmd("SET", "after_reset", "1") == ("+", "OK")
    finally:
        sub.close()

    q = Resp(rp)
    try:
        assert q.cmd("QUIT") == ("+", "OK")
    finally:
        q.close()

    # MONITOR streams commands from other connections.
    m = Resp(rp)
    try:
        m.send("MONITOR")
        assert m.read() == ("+", "OK")
        ok(r, "SET", "mon:probe", "1")
        line = m.read()
        assert line[0] == "+" and "SET" in line[1] and "mon:probe" in line[1], line
    finally:
        m.close()
    ok(r, "FLUSHALL")


def edge_semantics_checks(r, rp):
    ok(r, "FLUSHALL")
    ok(r, "SET", "lbits", "foobar")
    assert integer(r, "BITCOUNT", "lbits", "0", "10", "BIT") == 6
    assert integer(r, "BITCOUNT", "lbits", "0", "10", "BYTE") == 26
    assert r.cmd("BITFIELD", "bf1", "SET", "u8", "0", "255") == ("*", [(":", "0")])
    assert r.cmd("BITFIELD", "bf1", "OVERFLOW", "SAT", "INCRBY", "u8", "0", "10") == ("*", [(":", "255")])
    assert r.cmd("BITFIELD", "bf1", "OVERFLOW", "FAIL", "INCRBY", "u8", "0", "10") == ("*", [("$", None)])
    bad_bf = r.cmd("BITFIELD", "bf1", "SET", "u64", "0", "1")
    assert bad_bf[0] == "-" and "u64 is not supported" in bad_bf[1], bad_bf

    assert integer(r, "ZADD", "z1", "1", "a") == 1
    assert integer(r, "ZINTERCARD", "2", "z1", "z1", "LIMIT", "2") == 1
    assert integer(r, "ZADD", "z2", "1", "a", "2", "b") == 2
    assert r.cmd("ZMPOP", "1", "z2", "MIN") == (
        "*", [("$", b"z2"), ("*", [("*", [("$", b"a"), ("$", b"1")])])]
    )
    assert integer(r, "ZADD", "z2", "3", "c") == 1
    assert r.cmd("ZMPOP", "1", "z2", "MIN", "COUNT", "2") == (
        "*", [("$", b"z2"), ("*", [
            ("*", [("$", b"b"), ("$", b"2")]),
            ("*", [("$", b"c"), ("$", b"3")]),
        ])]
    )

    assert integer(r, "RPUSH", "sortm", "a", "10", "2") == 3
    bad_sort = r.cmd("SORT", "sortm")
    assert bad_sort[0] == "-" and "can't be converted into double" in bad_sort[1], bad_sort
    assert r.cmd("SORT", "sortm", "ALPHA") == ("*", [("$", b"10"), ("$", b"2"), ("$", b"a")])

    ok(r, "SET", "gex", "v")
    bad_gex = r.cmd("GETEX", "gex", "EX", "10", "PERSIST")
    assert bad_gex == ("-", "ERR syntax error"), bad_gex
    assert r.cmd("OBJECT", "ENCODING", "no_such_obj") == ("$", None)
    bad_freq = r.cmd("OBJECT", "FREQ", "gex")
    assert bad_freq[0] == "-" and "LFU maxmemory policy is not selected" in bad_freq[1], bad_freq
    ok(r, "CONFIG", "SET", "maxmemory-policy", "allkeys-lfu")
    assert integer(r, "OBJECT", "FREQ", "gex") == 0
    ok(r, "CONFIG", "SET", "maxmemory-policy", "noeviction")

    assert r.cmd("LPOP", "no_such_list", "0") == ("*", None)
    assert r.cmd("RPOP", "no_such_list", "0") == ("*", None)
    assert r.cmd("SPOP", "no_such_set", "0") == ("*", [])
    assert r.cmd("SPOP", "no_such_set") == ("$", None)
    assert r.cmd("BLPOP", "no_such_list", "0.01") == ("*", None)
    assert r.cmd("BRPOPLPUSH", "no_such_list", "no_such_dst", "0.01") == ("*", None)
    r3 = Resp(rp)
    try:
        map_pairs(r3.cmd("HELLO", "3"))
        assert r3.cmd("BLPOP", "no_such_list", "0.01") == ("_", None)
        assert r3.cmd("BRPOPLPUSH", "no_such_list", "no_such_dst", "0.01") == ("_", None)
    finally:
        r3.close()

    assert integer(r, "HSET", "hbad", "f", "abc") == 1
    bad_hi = r.cmd("HINCRBY", "hbad", "f", "1")
    assert bad_hi == ("-", "ERR hash value is not an integer"), bad_hi
    bad_hi2 = r.cmd("HINCRBY", "hbad", "f", "x")
    assert bad_hi2 == ("-", "ERR value is not an integer or out of range"), bad_hi2

    ok(r, "XGROUP", "CREATE", "xs", "grp", "0", "MKSTREAM")
    dup = r.cmd("XGROUP", "CREATE", "xs", "grp", "0")
    assert dup[0] == "-" and dup[1].startswith("BUSYGROUP "), dup
    assert r.cmd("XACK", "xs", "grp", "1-0") == (":", "0")
    assert r.cmd("XACK", "missing_stream", "grp", "1-0") == (":", "0")
    assert r.cmd("XADD", "xs", "1-1", "f", "v") == ("$", b"1-1")
    bad_sid = r.cmd("XSETID", "xs", "0-0")
    assert bad_sid[0] == "-" and "smaller than the target stream top item" in bad_sid[1], bad_sid
    for cmd in (
        ("XREADGROUP", "GROUP", "nog", "c", "STREAMS", "xs", ">"),
        ("XPENDING", "missing_stream", "grp"),
        ("XCLAIM", "missing_stream", "grp", "c", "0", "1-0"),
        ("XAUTOCLAIM", "missing_stream", "grp", "c", "0", "0-0"),
    ):
        err = r.cmd(*cmd)
        assert err[0] == "-" and err[1].startswith("NOGROUP ") and not err[1].startswith("ERR "), (cmd, err)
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
    assert r.cmd("PFDEBUG", "ENCODING", "pfm") == ("+", "dense")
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
    assert r.cmd("SLOWLOG", "LEN")[0] == ":"
    ok(r, "SLOWLOG", "RESET")
    assert r.cmd("SLOWLOG", "HELP")[0] == "*"
    assert r.cmd("LATENCY", "LATEST") == ("*", [])
    assert r.cmd("LATENCY", "RESET") == (":", "0")
    assert r.cmd("LATENCY", "DOCTOR")[0] in ("$", "*")
    assert r.cmd("LATENCY", "HELP")[0] == "*"
    assert r.cmd("LOLWUT")[0] == "$"
    dbg = r.cmd("DEBUG", "HELP")
    assert dbg[0] == "-" and "DEBUG command not allowed" in dbg[1], dbg
    assert r.cmd("DEBUG", "SLEEP", "0")[0] == "-"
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
    assert r.cmd("ACL", "SAVE")[0] == "-" and "ACL file" in r.cmd("ACL", "SAVE")[1]
    assert r.cmd("ACL", "LOAD")[0] == "-" and "ACL file" in r.cmd("ACL", "LOAD")[1]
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


def _text(item):
    val = item[1]
    return val.decode() if isinstance(val, (bytes, bytearray)) else str(val)


def audit_followup_checks(r, rp):
    ok(r, "FLUSHALL")
    # BITFIELD_RO/SORT_RO are read-only even when called via EVAL_RO/FCALL_RO.
    assert r.cmd("BITFIELD", "bfr", "SET", "u8", "0", "255") == ("*", [(":", "0")])
    bf_set = r.cmd("BITFIELD_RO", "bfr", "SET", "u8", "0", "1")
    assert bf_set == ("-", "ERR BITFIELD_RO only supports the GET subcommand"), bf_set
    bf_inc = r.cmd("BITFIELD_RO", "bfr", "INCRBY", "u8", "0", "5")
    assert bf_inc == ("-", "ERR BITFIELD_RO only supports the GET subcommand"), bf_inc
    assert r.cmd("BITFIELD_RO", "bfr", "GET", "u8", "0") == ("*", [(":", "255")])
    assert integer(r, "RPUSH", "srl", "3", "1", "2") == 3
    sr_store = r.cmd("SORT_RO", "srl", "STORE", "srdst")
    assert sr_store == ("-", "ERR syntax error"), sr_store
    assert r.cmd("EXISTS", "srdst") == (":", "0")
    for script, args in (
        ("return redis.call('BITFIELD_RO', KEYS[1], 'INCRBY', 'u8', '0', '5')", ("1", "bfr")),
        ("return redis.call('SORT_RO', KEYS[1], 'STORE', KEYS[2])", ("2", "srl", "srdst")),
    ):
        res = r.cmd("EVAL_RO", script, *args)
        assert res[0] == "-" and ("BITFIELD_RO" in res[1] or "syntax error" in res[1]), (script, res)
    assert r.cmd("EXISTS", "srdst") == (":", "0")
    assert r.cmd("BITFIELD_RO", "bfr", "GET", "u8", "0") == ("*", [(":", "255")])
    code = (
        "#!lua name=roaudit\n"
        "redis.register_function{function_name='robit', callback=function(keys,args) "
        "return redis.call('BITFIELD_RO', KEYS[1], 'INCRBY', 'u8', '0', '5') end, flags={'no-writes'}}\n"
        "redis.register_function{function_name='rosort', callback=function(keys,args) "
        "return redis.call('SORT_RO', KEYS[1], 'STORE', KEYS[2]) end, flags={'no-writes'}}\n"
    )
    ok(r, "FUNCTION", "FLUSH")
    assert r.cmd("FUNCTION", "LOAD", code) == ("$", b"roaudit")
    for fn, cargs in (("robit", ("1", "bfr")), ("rosort", ("2", "srl", "srdst"))):
        res = r.cmd("FCALL_RO", fn, *cargs)
        assert res[0] == "-" and ("BITFIELD_RO" in res[1] or "syntax error" in res[1]), (fn, res)
    assert r.cmd("EXISTS", "srdst") == (":", "0")
    assert r.cmd("BITFIELD_RO", "bfr", "GET", "u8", "0") == ("*", [(":", "255")])
    ok(r, "FUNCTION", "FLUSH")

    # MULTI SELECT ordering and WATCH-inside-MULTI reply semantics.
    ok(r, "FLUSHALL")
    ok(r, "SET", "mtx", "old")
    ok(r, "MULTI")
    assert r.cmd("SELECT", "1") == ("+", "QUEUED")
    assert r.cmd("SET", "mtx", "new") == ("+", "QUEUED")
    assert r.cmd("SELECT", "0") == ("+", "QUEUED")
    assert r.cmd("EXEC") == ("*", [("+", "OK"), ("+", "OK"), ("+", "OK")])
    assert r.cmd("GET", "mtx") == ("$", b"old")
    ok(r, "SELECT", "1")
    assert r.cmd("GET", "mtx") == ("$", b"new")
    ok(r, "SELECT", "0")
    ok(r, "SET", "wmulti", "old")
    ok(r, "MULTI")
    wm = r.cmd("WATCH", "wmulti")
    assert wm == ("-", "ERR WATCH inside MULTI is not allowed"), wm
    assert r.cmd("SET", "wmulti", "2") == ("+", "QUEUED")
    assert r.cmd("EXEC") == ("*", [("+", "OK")])
    assert r.cmd("GET", "wmulti") == ("$", b"2")

    # Expiration validation before key lookup and GETEX missing-key behavior.
    for cmd, msg in (
        (("EXPIRE", "nope", "100", "BAD"), "ERR Unsupported option BAD"),
        (("EXPIRE", "nope", "100", "NX", "XX"), "ERR NX and XX, GT or LT options at the same time are not compatible"),
        (("EXPIRE", "nope", "100", "GT", "LT"), "ERR GT and LT options at the same time are not compatible"),
        (("EXPIRE", "nope", "abc"), "ERR value is not an integer or out of range"),
    ):
        res = r.cmd(*cmd)
        assert res == ("-", msg), (cmd, res)
    assert r.cmd("GETEX", "missing_gex", "EX", "0") == ("$", None)
    assert r.cmd("GETEX", "missing_gex", "EX", "abc") == ("$", None)
    assert r.cmd("GETEX", "missing_gex", "PERSIST", "EX", "10") == ("-", "ERR syntax error")
    ok(r, "SET", "gexk", "v")
    bad_gex = r.cmd("GETEX", "gexk", "EX", "0")
    assert bad_gex[0] == "-" and "invalid expire time" in bad_gex[1], bad_gex

    # Remaining edge semantics / error formats.
    assert r.cmd("BITPOS", "no_bitpos", "0") == (":", "0")
    assert r.cmd("RPUSH", "lposl", "a", "b", "a") == (":", "3")
    assert r.cmd("LPOS", "lposl", "a", "COUNT", "-1") == ("-", "ERR COUNT can't be negative")
    assert r.cmd("LPOS", "lposl", "a", "MAXLEN", "-1") == ("-", "ERR MAXLEN can't be negative")
    assert integer(r, "ZADD", "zsrc", "1", "a", "2", "b", "3", "c") == 3
    assert integer(r, "ZRANGESTORE", "zdst", "zsrc", "+inf", "-inf", "BYSCORE", "REV", "LIMIT", "0", "2") == 2
    assert r.cmd("ZRANGE", "zdst", "0", "-1", "WITHSCORES") == (
        "*", [("$", b"b"), ("$", b"2"), ("$", b"c"), ("$", b"3")]
    )
    ok(r, "SET", "intenc", "123")
    assert r.cmd("OBJECT", "ENCODING", "intenc") == ("$", b"int")
    ok(r, "SET", "bigenc", "123456789012345678901234567890123456789012345")
    assert r.cmd("OBJECT", "ENCODING", "bigenc") == ("$", b"raw")
    ok(r, "SET", "smallenc", "abc")
    assert r.cmd("OBJECT", "ENCODING", "smallenc") == ("$", b"embstr")
    assert r.cmd("SCAN", "abc") == ("-", "ERR invalid cursor")
    assert r.cmd("SCAN", "-1") == ("-", "ERR invalid cursor")
    assert r.cmd("SCAN", "+1")[0] == "*"
    assert r.cmd("CLIENT", "REPLY", "BAD") == ("-", "ERR syntax error")
    bad_caching = r.cmd("CLIENT", "CACHING", "YES")
    assert bad_caching == (
        "-", "ERR CLIENT CACHING can be called only when the client is in tracking mode with OPTIN or OPTOUT mode enabled"
    ), bad_caching
    ok(r, "CLIENT", "TRACKING", "ON")
    bad_caching2 = r.cmd("CLIENT", "CACHING", "YES")
    assert bad_caching2 == (
        "-", "ERR CLIENT CACHING YES is only valid when tracking is enabled in OPTIN mode."
    ), bad_caching2
    ok(r, "CLIENT", "TRACKING", "ON", "OPTIN")
    ok(r, "CLIENT", "CACHING", "YES")
    ok(r, "CLIENT", "TRACKING", "OFF")
    psetex = r.cmd("PSETEX", "pkbad", "0", "v")
    assert psetex == ("-", "ERR invalid expire time in 'psetex' command"), psetex
    assert r.cmd("GETBIT", "pkbad", "abc") == ("-", "ERR bit offset is not an integer or out of range")
    assert r.cmd("GETBIT", "pkbad", "-1") == ("-", "ERR bit offset is not an integer or out of range")
    assert integer(r, "ZADD", "zneg", "1", "m") == 1
    zneg = r.cmd("ZUNIONSTORE", "zdst", "-1", "zneg")
    assert zneg == ("-", "ERR at least 1 input key is needed for 'zunionstore' command"), zneg
    geo_bad = r.cmd("GEOADD", "geon", "200", "100", "x")
    assert geo_bad == ("-", "ERR invalid longitude,latitude pair 200.000000,100.000000"), geo_bad
    geo_bad2 = r.cmd("GEOADD", "geon", "abc", "1", "x")
    assert geo_bad2 == ("-", "ERR value is not a valid float"), geo_bad2

    # Stream boundary replies, XPENDING idle units and XINFO lag/consumer counters.
    assert r.cmd("XADD", "xaudit", "1-1", "f", "v") == ("$", b"1-1")
    assert r.cmd("XADD", "xaudit", "1-2", "f", "v") == ("$", b"1-2")
    assert r.cmd("XGROUP", "CREATE", "xaudit", "g", "0") == ("+", "OK")
    assert r.cmd("XGROUP", "CREATE", "xaudit", "g", "0") == ("-", "BUSYGROUP Consumer Group name already exists")
    assert r.cmd("XACK", "xaudit", "g", "1-0") == (":", "0")
    assert r.cmd("XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "xaudit", ">")[0] == "*"
    summary = r.cmd("XPENDING", "xaudit", "g")
    assert summary == ("*", [(":", "1"), ("$", b"1-1"), ("$", b"1-1"), ("*", [("*", [("$", b"c"), ("$", b"1")])])])
    time.sleep(0.02)
    ext = r.cmd("XPENDING", "xaudit", "g", "-", "+", "10")
    row = ext[1][0][1]
    assert row[0] == ("$", b"1-1") and row[1] == ("$", b"c")
    idle = int(row[2][1])
    assert 0 <= idle < 1_000_000, idle
    xg = _array_entry_map(r.cmd("XINFO", "GROUPS", "xaudit")[1][0])
    assert xg[b"entries-read"] == (":", "1") and xg[b"lag"] == (":", "1")
    xc = _array_entry_map(r.cmd("XINFO", "CONSUMERS", "xaudit", "g")[1][0])
    assert xc[b"name"] == ("$", b"c") and int(xc[b"idle"][1]) >= 1 and int(xc[b"inactive"][1]) >= 1
    for cmd, msg in (
        (("XREADGROUP", "GROUP", "nog", "c", "STREAMS", "xaudit", ">"),
         "NOGROUP No such key 'xaudit' or consumer group 'nog' in XREADGROUP with GROUP option"),
        (("XPENDING", "nokey", "g"), "NOGROUP No such key 'nokey' or consumer group 'g'"),
        (("XCLAIM", "nokey", "g", "c", "0", "1-0"), "NOGROUP No such key 'nokey' or consumer group 'g'"),
        (("XAUTOCLAIM", "nokey", "g", "c", "0", "0-0"), "NOGROUP No such key 'nokey' or consumer group 'g'"),
    ):
        res = r.cmd(*cmd)
        assert res == ("-", msg), (cmd, res)
    xset = r.cmd("XGROUP", "SETID", "no_xgroup_key", "g", "0")
    assert xset[0] == "-" and "XGROUP subcommand requires the key to exist" in xset[1], xset

    # COMMAND/ACL metadata details.
    cinfo = r.cmd("COMMAND", "INFO", "config")
    centry = cinfo[1][0][1]
    subs = centry[9][1]
    assert len(subs) >= 5 and any(_text(x[1][0]) == "config|get" for x in subs), subs[:2]
    ginfo = r.cmd("COMMAND", "INFO", "get")
    gentry = ginfo[1][0][1]
    assert len(gentry[8][1]) >= 1, gentry[8]
    gflags = r.cmd("COMMAND", "GETKEYSANDFLAGS", "GET", "a")
    assert [ _text(x) for x in gflags[1][0][1][1][1] ] == ["RO", "access"], gflags
    sflags = r.cmd("COMMAND", "GETKEYSANDFLAGS", "SET", "k", "v")
    assert [ _text(x) for x in sflags[1][0][1][1][1] ] == ["OW", "update"], sflags
    docs = r.cmd("COMMAND", "DOCS", "get")
    dmap = _array_entry_map(docs[1][1])
    assert b"arguments" in dmap and len(dmap[b"arguments"][1]) >= 1, dmap
    sdocs = r.cmd("COMMAND", "DOCS", "set")
    smap = _array_entry_map(sdocs[1][1])
    assert b"arguments" in smap and b"history" in smap, smap
    assert len(r.cmd("ACL", "CAT")[1]) == 21
    bitmap = r.cmd("ACL", "CAT", "bitmap")
    assert b"bitcount" in [x[1] for x in bitmap[1]] and all(x[1] == x[1].lower() for x in bitmap[1])
    assert r.cmd("ACL", "CAT", "nosuch") == ("-", "ERR Unknown category 'nosuch'")
    gu = _array_entry_map(r.cmd("ACL", "GETUSER", "default"))
    assert b"selectors" in gu and gu[b"selectors"] == ("*", []), gu
    ok(r, "FLUSHALL")


def latest_audit_checks(r, rp):
    # ACL command/key enforcement against a real authenticated user.
    ok(r, "FLUSHALL")
    ok(r, "SET", "other", "secret")
    ok(r, "SET", "allowed", "yes")
    assert r.cmd("ACL", "SETUSER", "limited", "on", ">pw", "+get", "~allowed") == ("+", "OK")
    lr = Resp(rp)
    try:
        assert lr.cmd("AUTH", "limited", "pw") == ("+", "OK")
        assert lr.cmd("GET", "other") == ("-", "NOPERM No permissions to access a key")
        assert lr.cmd("GET", "allowed") == ("$", b"yes")
        assert lr.cmd("SET", "allowed", "x") == (
            "-", "NOPERM User limited has no permissions to run the 'set' command"
        )
        assert lr.cmd("PING") == (
            "-", "NOPERM User limited has no permissions to run the 'ping' command"
        )
        assert lr.cmd("INFO")[0] == "-" and "no permissions to run the 'info' command" in lr.cmd("INFO")[1]
    finally:
        lr.close()
        assert r.cmd("ACL", "DELUSER", "limited") == (":", "1")
    gu = _array_entry_map(r.cmd("ACL", "GETUSER", "default"))
    assert b"sanitize-payload" in [x[1] for x in gu[b"flags"][1]], gu
    assert any(b"sanitize-payload" in x[1] for x in r.cmd("ACL", "LIST")[1] if x[0] == "$")

    # OOM only blocks DENYOOM commands; cleanup/expiry/key management remain usable.
    ok(r, "FLUSHALL")
    ok(r, "CONFIG", "SET", "maxmemory", "200", "maxmemory-policy", "noeviction")
    ok(r, "SET", "big", "x" * 200)
    oom = r.cmd("SET", "blocked", "y" * 200)
    assert oom[0] == "-" and "OOM command not allowed" in oom[1], oom
    for cmd in (("EXPIRE", "big", "100"), ("PERSIST", "big"), ("RENAME", "big", "big2"),
                ("DEL", "big2")):
        res = r.cmd(*cmd)
        assert res[0] != "-" or "OOM" not in res[1], (cmd, res)
    ok(r, "SET", "big", "x" * 200)
    assert r.cmd("UNLINK", "big") == (":", "1")
    assert r.cmd("FLUSHDB") == ("+", "OK")
    ok(r, "CONFIG", "SET", "maxmemory", "0", "maxmemory-policy", "noeviction")

    # Lua/FUNCTION audit semantics: no-writes under FCALL, flag/metadata errors,
    # compile-time SCRIPT LOAD validation, error_reply and RESP3 map value access.
    ok(r, "FUNCTION", "FLUSH")
    ro_load = r.cmd(
        "FUNCTION", "LOAD",
        "#!lua name=roaudit2\n"
        "redis.register_function{function_name='w', callback=function(keys,args) "
        "return redis.call('set', keys[1], 'v') end, flags={'no-writes'}}",
    )
    assert ro_load == ("$", b"roaudit2"), ro_load
    fw = r.cmd("FCALL", "w", "1", "fk")
    assert fw[0] == "-" and "Write commands are not allowed from read-only scripts" in fw[1], fw
    assert r.cmd("GET", "fk") == ("$", None)
    assert r.cmd("FCALL_RO", "w", "1", "fk")[0] == "-"
    for bad_flags in ('{"write"}', '{"bogus"}', '{"no-writes","write"}'):
        res = r.cmd(
            "FUNCTION", "LOAD",
            f"#!lua name=badflags\nredis.register_function{{function_name='x', "
            f"callback=function() return 1 end, flags={bad_flags}}}",
        )
        assert res == ("-", "ERR Error registering functions: ERR unknown flag given"), (bad_flags, res)
    assert r.cmd("FUNCTION", "LOAD", "no") == ("-", "ERR Missing library metadata")
    assert r.cmd("FUNCTION", "LOAD", "#!lua bad") == ("-", "ERR Invalid library metadata")
    assert r.cmd("FUNCTION", "LOAD", "#!lua name=bad lib\nredis.register_function('f', function() end)") == (
        "-", "ERR Invalid metadata value given: lib"
    )
    assert r.cmd("FUNCTION", "LIST", "BAD") == ("-", "ERR Unknown argument BAD")
    assert r.cmd("FUNCTION", "DELETE", "missing") == ("-", "ERR Library not found")
    assert r.cmd("FCALL", "missing", "bad") == ("-", "ERR Function not found")
    bad_script = r.cmd("SCRIPT", "LOAD", "bad lua")
    assert bad_script[0] == "-" and bad_script[1].startswith(
        "ERR Error compiling script (new function): user_script:1:"
    ), bad_script
    assert r.cmd("SCRIPT", "DEBUG", "BAD") == ("-", "ERR Use SCRIPT DEBUG YES/SYNC/NO")
    assert r.cmd("EVAL", "return redis.error_reply('custom')", "0") == ("-", "ERR custom")
    assert r.cmd("EVAL", "return redis.error_reply('custom bad')", "0") == ("-", "custom bad")
    assert integer(r, "HSET", "lh2", "a", "1", "b", "2") == 2
    sm = r.cmd("EVAL", "redis.setresp(3); local r=redis.call('HGETALL', KEYS[1]); return tostring(r.map.a)..':'..tostring(r['a'])", "1", "lh2")
    assert sm == ("$", b"1:nil"), sm
    ok(r, "FUNCTION", "FLUSH")

    # Strict integer parsing and official error formats.
    assert integer(r, "RPUSH", "sl", "a", "b") == 2
    for cmd in (("LPOP", "sl", "02"), ("LPOP", "sl", "+2")):
        assert r.cmd(*cmd) == ("-", "ERR value is out of range, must be positive"), cmd
    assert integer(r, "SADD", "sset", "m") == 1
    assert r.cmd("SPOP", "sset", "01") == ("-", "ERR value is out of range, must be positive")
    ok(r, "SET", "ik", "v")
    assert r.cmd("EXPIRE", "ik", "+100") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("EXPIRE", "ik", "0100") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("INCRBY", "ic", "02") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("SETRANGE", "ik", "+1", "x") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("GETRANGE", "ik", "00", "1") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("SETBIT", "ik", "+7", "1") == ("-", "ERR bit offset is not an integer or out of range")
    assert r.cmd("GETBIT", "ik", "07") == ("-", "ERR bit offset is not an integer or out of range")
    assert r.cmd("SELECT", "+0") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("SELECT", "00") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("SET", "ik", "v", "EX", "+10") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("SET", "ik", "v", "EX", "010") == ("-", "ERR value is not an integer or out of range")
    assert integer(r, "HSET", "ih", "f", "1") == 1
    assert r.cmd("HINCRBY", "ih", "f", "01") == ("-", "ERR value is not an integer or out of range")
    assert integer(r, "ZADD", "iz", "1", "m") == 1
    assert r.cmd("ZRANGE", "iz", "+0", "-1") == ("-", "ERR value is not an integer or out of range")

    assert r.cmd("SWAPDB", "0", "bad") == ("-", "ERR invalid second DB index")
    assert r.cmd("SWAPDB", "0", "16") == ("-", "ERR DB index is out of range")
    assert r.cmd("XADD", "sx", "0-0", "f", "v") == (
        "-", "ERR The ID specified in XADD must be greater than 0-0"
    )
    assert r.cmd("ZADD", "iz", "NX", "XX", "1", "d") == (
        "-", "ERR XX and NX options at the same time are not compatible"
    )
    assert r.cmd("ZADD", "iz", "NaN", "m") == ("-", "ERR value is not a valid float")
    assert r.cmd("HINCRBYFLOAT", "ih", "f", "nan") == ("-", "ERR value is not a valid float")
    ok(r, "SET", "ek", "v", "PXAT", "9999999999999")
    assert r.cmd("EXPIRETIME", "ek") == (":", "10000000000")
    assert r.cmd("PEXPIRETIME", "ek") == (":", "9999999999999")
    r.cmd("DEL", "sx")
    assert r.cmd("XADD", "sx", "1-0", "f", "v") == ("$", b"1-0")
    ok(r, "XGROUP", "CREATE", "sx", "g", "$")
    xg = _array_entry_map(r.cmd("XINFO", "GROUPS", "sx")[1][0])
    assert xg[b"entries-read"] == ("$", None) and xg[b"lag"] == (":", "0"), xg

    # LCS IDX / WITHMATCHLEN / MINMATCHLEN.
    ok(r, "MSET", "lcs1", "ohmytext", "lcs2", "mynewtext")
    idx = _array_entry_map(r.cmd("LCS", "lcs1", "lcs2", "IDX"))
    assert idx[b"len"] == (":", "6"), idx
    matches = idx[b"matches"][1]
    assert len(matches) == 2, matches
    wm = _array_entry_map(r.cmd("LCS", "lcs1", "lcs2", "IDX", "WITHMATCHLEN"))
    first_match = wm[b"matches"][1][0][1]
    assert len(first_match) == 3 and first_match[2] == (":", "4"), first_match
    mm = _array_entry_map(r.cmd("LCS", "lcs1", "lcs2", "IDX", "MINMATCHLEN", "4"))
    assert len(mm[b"matches"][1]) == 1, mm
    # Latest audit: Lua ZSet score replies, cjson.null/number encoding, sandbox
    # globals, ZSet double formatting, PubSub counters, geo/object/EXEC/RDB.
    assert integer(r, "ZADD", "lua_z8", "0.1", "q") == 1
    assert r.cmd("EVAL", "return redis.call('ZSCORE', KEYS[1], ARGV[1])", "1", "lua_z8", "q") == ("$", b"0.1")
    assert r.cmd("EVAL", "local s=redis.call('ZSCORE',KEYS[1],ARGV[1]); return type(s)", "1", "lua_z8", "q") == ("$", b"string")
    assert r.cmd("EVAL", "return redis.call('ZINCRBY', KEYS[1], '2.5', ARGV[1])", "1", "lua_z8", "m") == ("$", b"2.5")
    assert r.cmd("EVAL", "return redis.call('ZMSCORE', KEYS[1], ARGV[1])", "1", "lua_z8", "m") == (
        "*", [("$", b"2.5")]
    )
    assert r.cmd("EVAL", "return cjson.encode({redis.call('ZSCORE', KEYS[1], ARGV[1])})", "1", "lua_z8", "q") == (
        "$", b'["0.1"]'
    )
    assert r.cmd("EVAL", "redis.setresp(3); local s=redis.call('ZSCORE',KEYS[1],ARGV[1]); return type(s)..':'..type(s.double)..':'..tostring(s.double)", "1", "lua_z8", "q") == (
        "$", b"table:number:0.1"
    )
    assert r.cmd("EVAL", "return cjson.null", "0") == ("$", None)
    assert r.cmd("EVAL", "return type(cjson.null)", "0") == ("$", b"userdata")
    assert r.cmd("EVAL", "return type(cjson.decode('[null]')[1])", "0") == ("$", b"userdata")
    assert r.cmd("EVAL", "return cjson.encode({1.0,2.5,-0.0,1e20,1e-7})", "0") == (
        "$", b"[1,2.5,-0,1e+20,1e-07]"
    )
    assert r.cmd("EVAL", "return type(os)..':'..type(os.clock)..':'..tostring(os.time)..':'..tostring(os.date)..':'..tostring(os.getenv)", "0") == (
        "$", b"table:function:nil:nil:nil"
    )
    for g in ("module", "print"):
        res = r.cmd("EVAL", f"return {g}", "0")
        assert res[0] == "-" and "nonexistent global variable" in res[1], res

    for val, expected in (("1e-7", b"1e-7"), ("1e20", b"1e+20"), ("-0", b"0")):
        r.cmd("DEL", "fmt_z8")
        assert integer(r, "ZADD", "fmt_z8", val, "m") == 1
        assert r.cmd("ZSCORE", "fmt_z8", "m") == ("$", expected), val
        assert r.cmd("ZRANGE", "fmt_z8", "0", "-1", "WITHSCORES") == (
            "*", [("$", b"m"), ("$", expected)]
        )

    sub8 = Resp(rp)
    try:
        assert sub8.cmd("SUBSCRIBE", "ch1")[1][0][1] == b"subscribe"
        assert sub8.cmd("SUBSCRIBE", "ch2")[1][0][1] == b"subscribe"
        assert sub8.cmd("SUBSCRIBE", "ch2")[1][0][1] == b"subscribe"
        ps = sub8.cmd("PSUBSCRIBE", "p*")
        assert ps[1][0][1] == b"psubscribe"
        ss = sub8.cmd("SSUBSCRIBE", "sh1")
        assert ss[1][0][1] == b"ssubscribe" and ss[1][2] == (":", "1")
        assert sub8.cmd("SUNSUBSCRIBE", "sh1")[1][2] == (":", "0")
        assert sub8.cmd("SUBSCRIBE", "ch3")[1][2] == (":", "4")
        assert sub8.cmd("UNSUBSCRIBE", "ch1")[1][2] == (":", "3")
    finally:
        sub8.close()
    # unsubscribe all / close frame reading needs reading each frame; read counters above are accurate for Redis 8.

    assert integer(r, "GEOADD", "geo_u8", "13", "38", "m") == 1
    assert r.cmd("GEOSEARCH", "geo_u8", "FROMLONLAT", "13", "38", "BYRADIUS", "nan", "km") == ("-", "ERR need numeric radius")
    assert r.cmd("GEOSEARCH", "geo_u8", "FROMLONLAT", "13", "38", "BYRADIUS", "inf", "km")[0] == "*"
    assert integer(r, "GEOADD", "geo_ulp8", "13.361389", "38.115556", "Palermo") == 1
    assert r.cmd("GEOSEARCH", "geo_ulp8", "FROMLONLAT", "13", "38", "BYRADIUS", "200", "km", "ASC", "WITHCOORD") == (
        "*", [("*", [("$", b"Palermo"), ("*", [("$", b"13.361389338970184"), ("$", b"38.1155563954963")])])]
    )
    assert r.cmd("HSETEX", "h0", "FIELDS", "-1", "a", "1") == ("-", "ERR invalid number of fields")
    assert r.cmd("HGETEX", "h0", "FIELDS", "0", "EX", "10") == ("-", "ERR Number of fields must be a positive integer")
    ok(r, "SET", "sr8", "123")
    assert r.cmd("SETRANGE", "sr8", "0", "4") == (":", "3")
    assert r.cmd("OBJECT", "ENCODING", "sr8") == ("$", b"raw")
    subexec = Resp(rp)
    try:
        assert subexec.cmd("SUBSCRIBE", "x")[0] == "*"
        assert subexec.cmd("EXEC") == (
            "-", "EXECABORT Transaction discarded because of: Can't execute 'exec': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context"
        )
    finally:
        subexec.close()
    ok(r, "SET", "rb8", "hello")
    dump8 = bulk(r, "DUMP", "rb8")
    assert dump8 and dump8 != b"YASQLDUMP1"
    ok(r, "RESTORE", "rb8_copy", "0", dump8)
    assert r.cmd("GET", "rb8_copy") == ("$", b"hello")

    assert r.cmd("LCS", "lcs1", "lcs2", "IDX", "BAD") == ("-", "ERR syntax error")
    assert r.cmd("LCS", "lcs1", "lcs2", "IDX", "LEN") == (
        "-", "ERR If you want both the length and indexes, please just use IDX."
    )

    # CLIENT KILL / TRACKING / REPLY suppression semantics.
    assert r.cmd("CLIENT", "KILL", "ID", "99999") == (":", "0")
    assert r.cmd("CLIENT", "KILL", "BAD") == ("-", "ERR No such client")
    assert r.cmd("CLIENT", "KILL", "ID", "abc") == ("-", "ERR client-id should be greater than 0")
    assert r.cmd("CLIENT", "NO-EVICT", "bad") == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "TRACKING", "ON", "REDIRECT", "999") == (
        "-", "ERR The client ID you want redirect to does not exist"
    )
    ti0 = _array_entry_map(r.cmd("CLIENT", "TRACKINGINFO"))
    assert ti0[b"redirect"] == (":", "-1"), ti0
    ok(r, "CLIENT", "TRACKING", "ON")
    ti1 = _array_entry_map(r.cmd("CLIENT", "TRACKINGINFO"))
    assert ti1[b"redirect"] == (":", "0"), ti1
    ok(r, "CLIENT", "TRACKING", "OFF")

    def no_reply(conn):
        conn.s.settimeout(0.12)
        try:
            data = conn.s.recv(1024)
            assert data == b"", data
        except TimeoutError:
            pass
        finally:
            conn.s.settimeout(5)
    off = Resp(rp)
    try:
        off.send("CLIENT", "REPLY", "OFF")
        no_reply(off)
        off.send("PING")
        no_reply(off)
        off.send("SET", "replyoff", "v")
        no_reply(off)
        off.send("CLIENT", "REPLY", "ON")
        assert off.read() == ("+", "OK")
        assert off.cmd("PING") == ("+", "PONG")
    finally:
        off.close()
    skip = Resp(rp)
    try:
        skip.send("CLIENT", "REPLY", "SKIP")
        no_reply(skip)
        skip.send("PING")
        no_reply(skip)
        skip.send("SET", "replyskip", "v")
        assert skip.read() == ("+", "OK")
    finally:
        skip.close()
    ok(r, "FLUSHALL")


def final_audit_checks(r, rp):
    ok(r, "FLUSHALL")
    # Arity/auth/SCAN/help/RESP3 framing and Redis 8 hash field TTL semantics.
    assert r.cmd("PING", "a", "b") == ("-", "ERR wrong number of arguments for 'ping' command")
    assert r.cmd("HELLO", "2", "x") == ("-", "ERR Syntax error in HELLO option 'x'")
    assert r.cmd("AUTH", "default", "anything") == ("+", "OK")
    assert r.cmd("SCAN", "-1") == ("-", "ERR invalid cursor")
    assert r.cmd("SCAN", "+1")[0] == "*"
    assert r.cmd("COMMAND", "LIST", "FILTERBY", "BAD", "x") == ("-", "ERR syntax error")
    assert r.cmd("PFADD", "pfempty") == (":", "1")
    assert r.cmd("PFADD", "pfempty") == (":", "0")
    assert integer(r, "GEOADD", "geo1", "13.361389", "38.115556", "Palermo") == 1
    gp = r.cmd("GEOPOS", "geo1", "Palermo")
    assert gp == ("*", [("*", [("$", b"13.361389338970184"), ("$", b"38.1155563954963")])]), gp

    # Hash field TTL semantics (Redis 8).
    assert integer(r, "HSET", "h8", "f1", "v1", "f2", "v2") == 2
    assert r.cmd("HSETEX", "h8", "EX", "0", "FIELDS", "1", "f0", "v0") == (":", "1")
    assert r.cmd("HGETALL", "h8") == ("*", [("$", b"f1"), ("$", b"v1"), ("$", b"f2"), ("$", b"v2")])
    assert r.cmd("HSETEX", "h8", "EX", "100", "KEEPTTL", "FIELDS", "1", "f1", "x") == (
        "-", "ERR Only one of EX, PX, EXAT, PXAT or KEEPTTL arguments can be specified"
    )
    assert r.cmd("HGETEX", "h8", "EX", "100", "PERSIST", "FIELDS", "1", "f1") == (
        "-", "ERR Mandatory argument FIELDS is missing or not at the right position"
    )
    assert r.cmd("HGETEX", "h8", "EX", "0", "FIELDS", "1", "f1") == ("*", [("$", b"v1")])
    assert r.cmd("HGETALL", "h8") == ("*", [("$", b"f2"), ("$", b"v2")])
    assert r.cmd("HEXPIRE", "h8", "-1", "FIELDS", "1", "f2") == (
        "-", "ERR invalid expire time, must be >= 0"
    )
    assert r.cmd("HEXPIRE", "h8", "10", "NX", "XX", "FIELDS", "1", "f2") == (
        "-", "ERR Mandatory argument FIELDS is missing or not at the right position"
    )
    assert r.cmd("HEXPIRE", "h8", "0", "FIELDS", "1", "f2") == ("*", [(":", "2")])
    assert r.cmd("HGETALL", "h8") == ("*", [])
    assert integer(r, "HSETEX", "honly", "EX", "0", "FIELDS", "1", "f", "v") == 1
    assert r.cmd("EXISTS", "honly") == (":", "0")

    # Lua 5.1 globals, constants, PUBSUB access, register_function/FCALL errors.
    ok(r, "FUNCTION", "FLUSH")
    assert r.cmd("EVAL", "return redis.call('PUBSUB','CHANNELS')", "0") == ("*", [])
    assert r.cmd("EVAL", "return foo", "0")[0] == "-"
    assert "nonexistent global variable 'foo'" in r.cmd("EVAL", "return foo", "0")[1]
    for name, val in (("REPL_NONE", "0"), ("REPL_AOF", "1"), ("REPL_REPLICA", "2"), ("REPL_ALL", "3")):
        assert r.cmd("EVAL", f"return redis.{name}", "0") == (":", val)
    for code, msg in (
        ("#!lua\nredis.register_function('f', function() end)", "ERR Library name was not given"),
        ("#!notlua name=x\nreturn 1", "ERR Engine 'notlua' not found"),
        ("#!lua name=x\nredis.register_function('f', function() end, 'extra')",
         "ERR Error registering functions: ERR wrong number of arguments to redis.register_function"),
        ("#!lua name=x\nredis.register_function('f')",
         "ERR Error registering functions: ERR calling redis.register_function with a single argument is only applicable to Lua table (representing named arguments)."),
    ):
        assert r.cmd("FUNCTION", "LOAD", code) == ("-", msg), code
    assert r.cmd("FUNCTION", "LOAD", "#!lua name=lib8\nredis.register_function('ro', function() return 1 end)") == ("$", b"lib8")
    assert r.cmd("FCALL", "ro", "bad") == ("-", "ERR Bad number of keys provided")
    assert r.cmd("FCALL", "ro", "-1") == ("-", "ERR Number of keys can't be negative")
    assert r.cmd("FCALL_RO", "ro", "bad") == ("-", "ERR Bad number of keys provided")
    ok(r, "FUNCTION", "FLUSH")

    # ACL DRYRUN channel/key/command denial and command normalization.
    ok(r, "ACL", "SETUSER", "dry8", "on", "nopass", "~*", "+subscribe", "&allowed")
    assert r.cmd("ACL", "DRYRUN", "dry8", "SUBSCRIBE", "sport") == (
        "$", b"User dry8 has no permissions to access the 'sport' channel"
    )
    assert r.cmd("ACL", "DRYRUN", "dry8", "SUBSCRIBE", "allowed") == ("+", "OK")
    assert r.cmd("ACL", "DRYRUN", "dry8", "GET", "k") == (
        "$", b"User dry8 has no permissions to run the 'get' command"
    )
    ok(r, "ACL", "SETUSER", "all8", "on", "nopass", "~*", "+@all")
    gu = _array_entry_map(r.cmd("ACL", "GETUSER", "all8"))
    assert gu[b"commands"] == ("$", b"+@all"), gu
    assert r.cmd("ACL", "DELUSER", "dry8", "all8") == (":", "2")

    # Official simple-string help payloads.
    for args, n in ((("CLIENT", "HELP"), 58), (("COMMAND", "HELP"), 21),
                    (("ACL", "HELP"), 29), (("PUBSUB", "HELP"), 14),
                    (("XINFO", "HELP"), 9), (("CONFIG", "HELP"), 11)):
        h = r.cmd(*args)
        assert h[0] == "*" and len(h[1]) == n and all(x[0] == "+" for x in h[1]), (args, len(h[1]) if h[0]=="*" else h)

    # RESP3 verbatim strings for INFO / CLIENT INFO / CLIENT LIST / LOLWUT.
    r3 = Resp(rp)
    try:
        assert r3.cmd("HELLO", "3")[0] == "%"
        for args in (("INFO", "server"), ("CLIENT", "INFO"), ("CLIENT", "LIST"), ("LOLWUT",)):
            res = r3.cmd(*args)
            assert res[0] == "=" and res[1].startswith(b"txt:"), (args, res)
    finally:
        r3.close()

    # SUBSCRIBE/PING queued inside MULTI/EXEC.
    m = Resp(rp)
    try:
        ok(m, "MULTI")
        assert m.cmd("SUBSCRIBE", "mch") == ("+", "QUEUED")
        assert m.cmd("PING") == ("+", "QUEUED")
        ex = m.cmd("EXEC")
        assert ex[0] == "*" and len(ex[1]) == 2, ex
        assert ex[1][0][1][0] == ("$", b"subscribe") and ex[1][1] == (
            "*", [("$", b"pong"), ("$", b"")]
        ), ex
    finally:
        m.close()
    # Latest independent audit: empty collection cleanup, stream history/FULL,
    # RESP shapes, string/key boundaries, config metadata and cjson errors.
    for setup, cmd, key, kind in (
        (("HSET", "eh", "f", "v"), ("HDEL", "eh", "f"), "eh", "hash"),
        (("SADD", "es", "a"), ("SREM", "es", "a"), "es", "set"),
        (("RPUSH", "el", "a"), ("LPOP", "el"), "el", "list"),
        (("ZADD", "ez", "1", "a"), ("ZREM", "ez", "a"), "ez", "zset"),
        (("HSET", "eh2", "f", "v"), ("HGETDEL", "eh2", "FIELDS", "1", "f"), "eh2", "hash"),
    ):
        r.cmd("DEL", key)
        r.cmd(*setup)
        r.cmd(*cmd)
        assert r.cmd("EXISTS", key) == (":", "0"), (key, kind)
        assert r.cmd("TYPE", key) == ("+", "none")

    assert r.cmd("SET", "vs", "v", "EX", "10", "PX", "20") == ("-", "ERR syntax error")
    ok(r, "SET", "s", "Hello World")
    assert r.cmd("GETRANGE", "s", "0", "-200") == ("$", b"H")
    ok(r, "SET", "emptybit", "")
    assert r.cmd("BITPOS", "emptybit", "0") == (":", "-1")
    assert r.cmd("BITPOS", "missingbit", "0") == (":", "0")

    # LCS tie-break and ranges match Redis 8.
    ok(r, "MSET", "lcs_a", "ohmytext", "lcs_b", "mynewtext")
    assert r.cmd("LCS", "lcs_a", "lcs_b") == ("$", b"mytext")
    idx = _array_entry_map(r.cmd("LCS", "lcs_a", "lcs_b", "IDX"))
    assert idx[b"len"] == (":", "6") and len(idx[b"matches"][1]) == 2, idx
    wm = _array_entry_map(r.cmd("LCS", "lcs_a", "lcs_b", "IDX", "WITHMATCHLEN"))
    assert wm[b"matches"][1][0][1][2] == (":", "4"), wm
    assert r.cmd("ZDIFF", "2", "lz8", "lz9", "WEIGHTS", "1", "2") == ("-", "ERR syntax error")
    assert r.cmd("ZDIFFSTORE", "lzd", "2", "lz8", "lz9", "AGGREGATE", "SUM") == ("-", "ERR syntax error")
    assert r.cmd("ZRANK", "lz8", "missing", "WITHSCORE") == ("*", None)

    assert integer(r, "SADD", "iset8", "1", "2", "3") == 3
    assert integer(r, "RPUSH", "ilist8", "a", "b") == 2
    assert r.cmd("OBJECT", "ENCODING", "iset8") == ("$", b"intset")
    assert r.cmd("OBJECT", "ENCODING", "ilist8") == ("$", b"listpack")
    assert r.cmd("LPOS", "ilist8", "a", "RANK", "0") == (
        "-", "ERR RANK can't be zero: use 1 to start from the first match, 2 from the second ... or use negative to start from the end of the list"
    )

    # Streams: history pending-only, FULL shape and LIMIT syntax validation.
    r.cmd("DEL", "s8")
    assert r.cmd("XADD", "s8", "1-0", "f", "v") == ("$", b"1-0")
    ok(r, "XGROUP", "CREATE", "s8", "g8", "0")
    hist = r.cmd("XREADGROUP", "GROUP", "g8", "c8", "STREAMS", "s8", "0")
    assert hist == ("*", [("*", [("$", b"s8"), ("*", [])])]), hist
    assert r.cmd("XTRIM", "s8", "MAXLEN", "1", "garbage") == ("-", "ERR syntax error")
    assert r.cmd("XTRIM", "s8", "MAXLEN", "1", "LIMIT", "1") == (
        "-", "ERR syntax error, LIMIT cannot be used without the special ~ option"
    )
    assert r.cmd("XADD", "sx8", "MAXLEN", "2", "LIMIT", "1", "*", "f", "v") == (
        "-", "ERR syntax error, LIMIT cannot be used without the special ~ option"
    )
    full = _array_entry_map(r.cmd("XINFO", "STREAM", "s8", "FULL", "COUNT", "1"))
    assert b"entries" in full and b"groups" in full and len(full[b"entries"][1]) == 1, full

    # PFDEBUG type/encoding and CONFIG metadata/error wording.
    r.cmd("DEL", "pfsmall")
    assert integer(r, "PFADD", "pfsmall", "a") == 1
    assert r.cmd("PFDEBUG", "ENCODING", "pfsmall") == ("+", "sparse")
    assert r.cmd("PFDEBUG", "BOGUS", "pfsmall") == ("-", "ERR Unknown PFDEBUG subcommand 'BOGUS'")
    cfg = r.cmd("CONFIG", "GET", "maxmemory*")[1]
    names = {cfg[i][1] for i in range(0, len(cfg), 2)}
    assert {b"maxmemory", b"maxmemory-policy", b"maxmemory-samples", b"maxmemory-eviction-tenacity", b"maxmemory-clients"} <= names
    assert r.cmd("CONFIG", "SET", "maxmemory", "abc") == (
        "-", "ERR CONFIG SET failed (possibly related to argument 'maxmemory') - argument must be a memory value"
    )
    assert r.cmd("CONFIG", "SET", "maxmemory-policy", "bogus") == (
        "-", "ERR CONFIG SET failed (possibly related to argument 'maxmemory-policy') - argument(s) must be one of the following: volatile-lru, volatile-lfu, volatile-random, volatile-ttl, allkeys-lru, allkeys-lfu, allkeys-random, noeviction"
    )
    for script, msg in (
        ("return cjson.encode(function() end)", "ERR user_script:1: Cannot serialise function: type not supported"),
        ("return cjson.encode(1/0)", "ERR user_script:1: Cannot serialise number: must not be NaN or Inf"),
        ("return cjson.encode()", "ERR user_script:1: bad argument #1 to 'encode' (expected 1 argument)"),
    ):
        res = r.cmd("EVAL", script, "0")
        assert res[0] == "-" and res[1].startswith(msg), (script, res)
    # Admin: SLOWLOG records real commands, CLIENT LIST/KILL operate on all connections.
    ok(r, "CONFIG", "SET", "slowlog-log-slower-than", "0")
    ok(r, "SLOWLOG", "RESET")
    assert r.cmd("PING") == ("+", "PONG")
    sl = r.cmd("SLOWLOG", "GET", "10")
    assert sl[0] == "*" and len(sl[1]) >= 1, sl
    found_ping = False
    for item in sl[1]:
        ent = item[1]
        assert len(ent) == 6 and ent[3][0] == "*", ent
        argv = [a[1] for a in ent[3][1]]
        if argv and argv[0] == b"PING":
            found_ping = True
    assert found_ping, sl
    assert int(r.cmd("SLOWLOG", "LEN")[1]) >= 1
    ok(r, "SLOWLOG", "RESET")
    ok(r, "CONFIG", "SET", "slowlog-log-slower-than", "10000")
    assert r.cmd("CONFIG", "GET", "hz") == ("*", [("$", b"hz"), ("$", b"10")])

    c1 = Resp(rp); c2 = Resp(rp)
    try:
        ok(c1, "CLIENT", "SETNAME", "list-one")
        ok(c2, "CLIENT", "SETNAME", "list-two")
        lid = int(c2.cmd("CLIENT", "ID")[1])
        ll = bulk(c1, "CLIENT", "LIST")
        assert ll.count(b"id=") >= 2 and b"name=list-one" in ll and b"name=list-two" in ll, ll
        assert c1.cmd("CLIENT", "KILL", "ID", str(lid)) == (":", "1")
        time.sleep(0.05)
        dead = False
        try:
            c2.cmd("PING")
        except Exception:
            dead = True
        assert dead, "killed client connection still answers"
    finally:
        c1.close()
        try: c2.close()
        except Exception: pass
    # Latest audit: conditional expiry composition, Stream COUNT 0, scan NOVALUES,
    # INCRBYFLOAT large/Inf and cjson.decode error locations.
    ok(r, "SET", "xk", "v")
    assert r.cmd("EXPIRE", "xk", "100") == (":", "1")
    assert r.cmd("EXPIRE", "xk", "150", "XX", "LT") == (":", "0")
    assert r.cmd("TTL", "xk") == (":", "100")
    assert r.cmd("EXPIRE", "xk", "50", "XX", "GT") == (":", "0")
    assert r.cmd("TTL", "xk") == (":", "100")

    r.cmd("DEL", "sc8")
    assert r.cmd("XADD", "sc8", "1-0", "f", "v") == ("$", b"1-0")
    assert r.cmd("XADD", "sc8", "2-0", "f", "v") == ("$", b"2-0")
    assert r.cmd("XRANGE", "sc8", "-", "+", "COUNT", "0") == ("*", None)
    assert r.cmd("XRANGE", "sc8", "-", "+", "COUNT", "-1") == ("*", None)
    rd = r.cmd("XREAD", "COUNT", "0", "STREAMS", "sc8", "0")
    assert rd[0] == "*" and len(rd[1][0][1][1][1]) == 2, rd

    assert integer(r, "HSET", "hs8", "a", "1", "b", "2") == 2
    hv = r.cmd("HSCAN", "hs8", "0", "NOVALUES")
    assert hv[0] == "*" and all(x[0] == "$" for x in hv[1][1][1]) and len(hv[1][1][1]) == 2, hv
    assert r.cmd("SSCAN", "hs8", "0", "NOVALUES") == ("-", "ERR NOVALUES option can only be used in HSCAN")
    assert r.cmd("ZSCAN", "hs8", "0", "NOVALUES") == ("-", "ERR NOVALUES option can only be used in HSCAN")

    ok(r, "SET", "float8", "1")
    big = r.cmd("INCRBYFLOAT", "float8", "1e100")
    assert big == ("$", b"9999999999999999999669353532207342619498699019828496079271391541752018669482644324418977840117055488"), big
    ok(r, "SET", "flinf8", "inf")
    assert r.cmd("INCRBYFLOAT", "flinf8", "1") == ("-", "ERR increment would produce NaN or Infinity")
    assert r.cmd("EVAL", "return cjson.decode('{')", "0") == (
        "-", "ERR user_script:1: Expected object key string but found T_END at character 2 script: 6c60bbb22c4b71b0415e4e539d6dc66cc27df21d, on @user_script:1."
    )
    # Latest audit: fractional INCRBYFLOAT/HINCRBYFLOAT, stream pending history counter,
    # empty XPENDING summary 4th element and geo option validation.
    ok(r, "SET", "dec8", "1")
    assert r.cmd("INCRBYFLOAT", "dec8", "0.1") == ("$", b"1.1")
    assert r.cmd("INCRBYFLOAT", "dec8", "0.1") == ("$", b"1.2")
    assert r.cmd("HINCRBYFLOAT", "hh8", "f", "0.1") == ("$", b"0.1")
    ok(r, "SET", "decx8", "3.0")
    assert r.cmd("INCRBYFLOAT", "decx8", "1.000000000000000005") == ("$", b"4.00000000000000001")

    r.cmd("DEL", "sp8")
    assert r.cmd("XADD", "sp8", "1-0", "f", "v") == ("$", b"1-0")
    ok(r, "XGROUP", "CREATE", "sp8", "g8", "0")
    assert r.cmd("XREADGROUP", "GROUP", "g8", "c8", "STREAMS", "sp8", ">")[0] == "*"
    assert r.cmd("XREADGROUP", "GROUP", "g8", "c8", "STREAMS", "sp8", "0")[0] == "*"
    pe = r.cmd("XPENDING", "sp8", "g8", "-", "+", "10")
    assert pe[1][0][1][3] == (":", "2"), pe
    r.cmd("DEL", "spempty")
    assert r.cmd("XADD", "spempty", "1-0", "f", "v") == ("$", b"1-0")
    ok(r, "XGROUP", "CREATE", "spempty", "g8", "0")
    assert r.cmd("XPENDING", "spempty", "g8") == (
        "*", [(":", "0"), ("$", None), ("$", None), ("*", None)]
    )

    assert integer(r, "GEOADD", "geo8", "13", "38", "m") == 1
    assert r.cmd("GEOSEARCH", "geo8", "FROMLONLAT", "13", "38", "BYRADIUS", "-1", "km") == (
        "-", "ERR radius cannot be negative"
    )
    assert r.cmd("GEOSEARCH", "geo8", "FROMLONLAT", "13", "38", "BYBOX", "-1", "1", "km") == (
        "-", "ERR height or width cannot be negative"
    )
    assert r.cmd("GEOSEARCH", "geo8", "FROMLONLAT", "13", "38", "BYRADIUS", "1", "km", "ANY", "ASC") == (
        "-", "ERR the ANY argument requires COUNT argument"
    )
    assert r.cmd("HSETEX", "he8", "FIELDS", "3", "a", "1", "b", "2") == (
        "-", "ERR wrong number of arguments for 'hsetex' command"
    )
    ok(r, "FLUSHALL")


def latest_round_checks(r, rp):
    ok(r, "SELECT", "0")
    ok(r, "FLUSHALL")
    # SWAPDB swaps overlapping keys without data loss.
    ok(r, "SET", "sw0", "v0")
    ok(r, "SELECT", "1"); ok(r, "SET", "sw1", "v1"); ok(r, "SET", "sw0", "other")
    ok(r, "SELECT", "0"); ok(r, "SWAPDB", "0", "1")
    ok(r, "SELECT", "1")
    assert bulk(r, "GET", "sw0") == b"v0" and r.cmd("GET", "sw1") == ("$", None)
    ok(r, "SELECT", "0")
    assert bulk(r, "GET", "sw0") == b"other" and bulk(r, "GET", "sw1") == b"v1"
    ok(r, "FLUSHALL")
    # GETRANGE negative start/end cross.
    ok(r, "SET", "gr", "v")
    assert r.cmd("GETRANGE", "gr", "-1", "-5") == ("$", b"")
    # GEO store ordering/STOREDIST/validation.
    ok(r, "FLUSHALL")
    assert integer(r, "GEOADD", "gg", "13.361389", "38.115556", "Palermo") == 1
    assert integer(r, "GEOADD", "gg", "15.087269", "37.502669", "Catania") == 1
    assert integer(r, "GEOSEARCHSTORE", "gd", "gg", "FROMLONLAT", "15", "37", "BYRADIUS", "200", "km", "ASC") == 2
    assert arr(r, "ZRANGE", "gd", "0", "-1") == [("$", b"Palermo"), ("$", b"Catania")]
    assert integer(r, "ZRANK", "gd", "Palermo") == 0
    assert integer(r, "GEOSEARCHSTORE", "gd2", "gg", "FROMLONLAT", "15", "37", "BYRADIUS", "200", "km", "ASC", "STOREDIST") == 2
    z2 = arr(r, "ZRANGE", "gd2", "0", "-1", "WITHSCORES")
    assert z2[0] == ("$", b"Catania") and z2[2] == ("$", b"Palermo")
    assert abs(float(z2[1][1]) - 56.4412578701582) < 1e-9
    assert r.cmd("GEOSEARCH", "gg", "FROMLONLAT", "200", "37", "BYRADIUS", "200", "km") == (
        "-", "ERR invalid longitude,latitude pair 200.000000,37.000000"
    )
    # ZSet BYLEX/WITHSCORES and negative LIMIT.
    ok(r, "FLUSHALL")
    assert integer(r, "ZADD", "zl", "0", "a", "0", "b", "0", "c") == 3
    assert r.cmd("ZRANGE", "zl", "-", "+", "BYLEX", "WITHSCORES") == (
        "-", "ERR syntax error, WITHSCORES not supported in combination with BYLEX"
    )
    assert r.cmd("ZRANGEBYSCORE", "zl", "-inf", "+inf", "LIMIT", "-1", "1") == ("*", [])
    # Stream max-deleted-entry-id/error/validation semantics.
    ok(r, "FLUSHALL")
    assert bulk(r, "XADD", "st", "1-1", "a", "1") == b"1-1"
    assert integer(r, "XDEL", "st", "1-1") == 1
    info = arr(r, "XINFO", "STREAM", "st")
    pairs = {info[i][1]: info[i + 1][1] for i in range(0, len(info), 2)}
    assert pairs[b"max-deleted-entry-id"] == b"1-1"
    assert r.cmd("XSETID", "st", "0-0") == (
        "-", "ERR The ID specified in XSETID is smaller than current max_deleted_entry_id"
    )
    assert r.cmd("XADD", "st", "LIMIT", "1", "*", "f", "1") == (
        "-", "ERR syntax error, LIMIT cannot be used without specifying a trimming strategy"
    )
    assert r.cmd("XINFO", "STREAM", "st", "BAD") == (
        "-", "ERR unknown subcommand or wrong number of arguments for 'STREAM'. Try XINFO HELP."
    )
    assert r.cmd("XGROUP", "CREATE", "st", "g2", "0-0", "ENTRIESREAD", "-2") == (
        "-", "ERR value for ENTRIESREAD must be positive or -1"
    )
    assert r.cmd("XAUTOCLAIM", "st", "gx", "c", "0", "0", "COUNT", "0") == (
        "-", "ERR COUNT must be > 0"
    )
    # Format/admin error wording and small maxmemory eviction baseline.
    ok(r, "FLUSHALL")
    assert r.cmd("MSET", "a", "1", "b") == ("-", "ERR wrong number of arguments for 'mset' command")
    assert r.cmd("MSETNX", "a", "1", "b") == ("-", "ERR wrong number of arguments for 'msetnx' command")
    assert r.cmd("EXEC", "extra") == (
        "-", "EXECABORT Transaction discarded because of: wrong number of arguments for 'exec' command"
    )
    assert r.cmd("HELLO", "bad") == ("-", "ERR Protocol version is not an integer or out of range")
    assert r.cmd("COMMAND", "GETKEYS", "get") == ("-", "ERR Invalid number of arguments specified for command")
    assert r.cmd("CONFIG", "SET", "maxmemory", "100", "bad") == ("-", "ERR syntax error")
    assert r.cmd("HSETEX", "h", "FIELDS", "x", "a", "1") == ("-", "ERR invalid number of fields")
    assert r.cmd("GEOADD", "g", "NX", "XX", "1", "1", "x") == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "TRACKING", "ON", "PREFIX", "a", "PREFIX", "b") == (
        "-", "ERR PREFIX option requires BCAST mode to be enabled"
    )
    assert r.cmd("CLIENT", "PAUSE", "1", "BAD") == ("-", "ERR CLIENT PAUSE mode must be WRITE or ALL")
    assert r.cmd("CLIENT", "PAUSE", "-1") == ("-", "ERR timeout is negative")
    assert r.cmd("SLOWLOG", "GET", "x") == ("-", "ERR count should be greater than or equal to -1")
    ok(r, "FLUSHALL")
    ok(r, "CONFIG", "SET", "maxmemory", "1", "maxmemory-policy", "allkeys-lru")
    assert r.cmd("SET", "oom", "v") == ("-", "OOM command not allowed when used memory > 'maxmemory'.")
    ok(r, "CONFIG", "SET", "maxmemory", "0", "maxmemory-policy", "noeviction")
    # PFDEBUG GETREG marks dense; large list encoding; RDB stream type.
    ok(r, "FLUSHALL")
    assert integer(r, "PFADD", "pfs", "a", "b") == 1
    assert r.cmd("PFDEBUG", "ENCODING", "pfs") == ("+", "sparse")
    arr(r, "PFDEBUG", "GETREG", "pfs")
    assert r.cmd("PFDEBUG", "ENCODING", "pfs") == ("+", "dense")
    assert integer(r, "RPUSH", "l200", *[str(i) for i in range(200)]) == 200
    assert r.cmd("OBJECT", "ENCODING", "l200") == ("$", b"listpack")
    assert bulk(r, "XADD", "sdump", "1-1", "a", "1") == b"1-1"
    sd = bulk(r, "DUMP", "sdump")
    assert sd[:1] == b"\x15"
    ok(r, "FLUSHALL")


def final_round_checks(r, rp):
    ok(r, "SELECT", "0")
    ok(r, "FLUSHALL")
    def flat(res):
        d = {}
        for i in range(0, len(res[1]), 2):
            k = res[1][i][1] if isinstance(res[1][i], tuple) else res[1][i]
            d[k] = res[1][i + 1]
        return d
    # Stream FULL max-deleted / XAUTOCLAIM deleted PEL / approximate trim / TIME / LASTID / SETID.
    ok(r, "FLUSHALL")
    assert bulk(r, "XADD", "sf8", "1-1", "a", "1") == b"1-1"
    assert integer(r, "XDEL", "sf8", "1-1") == 1
    full = flat(r.cmd("XINFO", "STREAM", "sf8", "FULL"))
    assert full[b"max-deleted-entry-id"][1] == b"1-1", full
    ok(r, "FLUSHALL")
    assert bulk(r, "XADD", "sa8", "1-1", "a", "1") == b"1-1"
    assert bulk(r, "XADD", "sa8", "2-2", "b", "2") == b"2-2"
    ok(r, "XGROUP", "CREATE", "sa8", "g", "0")
    r.cmd("XREADGROUP", "GROUP", "g", "c", "STREAMS", "sa8", ">")
    assert integer(r, "XDEL", "sa8", "1-1") == 1
    ac = r.cmd("XAUTOCLAIM", "sa8", "g", "c2", "0", "0")
    assert ac[0] == "*" and ac[1][2] == ("*", [("$", b"1-1")]), ac
    ok(r, "FLUSHALL")
    for i in range(1, 201):
        assert bulk(r, "XADD", "trim8", f"{i}-1", "f", f"v{i}") == f"{i}-1".encode()
    assert integer(r, "XTRIM", "trim8", "MAXLEN", "~", "10") == 100
    assert integer(r, "XLEN", "trim8") == 100
    ok(r, "FLUSHALL")
    for i in range(1, 101):
        bulk(r, "XADD", "trim8", f"{i}-1", "f", f"v{i}")
    assert bulk(r, "XADD", "trim8", "MAXLEN", "~", "10", "111-1", "f", "v") == b"111-1"
    assert integer(r, "XLEN", "trim8") == 101
    ok(r, "FLUSHALL")
    assert bulk(r, "XADD", "sc8", "1-1", "a", "1") == b"1-1"
    ok(r, "XGROUP", "CREATE", "sc8", "g", "0")
    r.cmd("XREADGROUP", "GROUP", "g", "c", "STREAMS", "sc8", ">")
    assert r.cmd("XCLAIM", "sc8", "g", "c2", "0", "1-1", "TIME", "1000")[0] == "*"
    pe = r.cmd("XPENDING", "sc8", "g", "-", "+", "10")
    assert int(pe[1][0][1][2][1]) > 1_000_000, pe
    assert r.cmd("XCLAIM", "sc8", "g", "c2", "0", "1-1", "LASTID", "5-0")[0] == "*"
    grp = flat(r.cmd("XINFO", "GROUPS", "sc8")[1][0])
    assert grp[b"last-delivered-id"][1] == b"5-0", grp
    assert r.cmd("XGROUP", "SETID", "sc8", "g", "0", "BOGUS") == (
        "-", "ERR unknown subcommand or wrong number of arguments for 'SETID'. Try XGROUP HELP."
    )
    # ZSet store variants reject WITHSCORES.
    ok(r, "FLUSHALL")
    assert integer(r, "ZADD", "zs8", "1", "a") == 1
    for cmd in ("ZUNIONSTORE", "ZINTERSTORE", "ZDIFFSTORE"):
        assert r.cmd(cmd, "zd8", "1", "zs8", "WITHSCORES") == ("-", "ERR syntax error"), cmd
    # Random commands vary across calls.
    ok(r, "FLUSHALL")
    assert integer(r, "HSET", "hr8", "a", "1", "b", "2", "c", "3", "d", "4") == 4
    assert len({str(r.cmd("HRANDFIELD", "hr8", "2")) for _ in range(20)}) > 1
    assert integer(r, "SADD", "sr8", "a", "b", "c", "d") == 4
    assert len({str(r.cmd("SRANDMEMBER", "sr8", "2")) for _ in range(20)}) > 1
    assert integer(r, "ZADD", "zr8", "1", "a", "2", "b", "3", "c", "4", "d") == 4
    assert len({str(r.cmd("ZRANDMEMBER", "zr8", "2")) for _ in range(20)}) > 1
    # ACL selector enforcement / GETUSER / DRYRUN.
    r.cmd("ACL", "DELUSER", "sel8")
    ok(r, "ACL", "SETUSER", "sel8", "on", "nopass", "-@all", "+ping", "~root:*", "&*",
       "(", "+get", "~allowed:*", "&chan:*", ")")
    gu = r.cmd("ACL", "GETUSER", "sel8")
    assert b"allowed:*" in str(gu).encode() and b"selectors" in str(gu).encode()
    assert r.cmd("ACL", "DRYRUN", "sel8", "GET", "allowed:1") == ("+", "OK")
    assert b"no permissions" in str(r.cmd("ACL", "DRYRUN", "sel8", "GET", "other")).encode()
    assert integer(r, "ACL", "DELUSER", "sel8") == 1
    # CLIENT tracking invalidations (normal + BCAST PREFIX), TRACKINGINFO.
    c1 = Resp(rp); c2 = Resp(rp)
    try:
        c1.cmd("HELLO", "3")
        ok(c1, "CLIENT", "TRACKING", "ON")
        assert c1.cmd("GET", "tk8") in (("_", None), ("$", None))
        ok(c2, "SET", "tk8", "v1")
        c1.s.settimeout(1.5)
        push = c1.read()
        assert push[0] == ">" and b"invalidate" in str(push).encode() and b"tk8" in str(push).encode(), push
        c1.s.settimeout(5)
        assert c1.cmd("CLIENT", "TRACKING", "ON", "OPTIN", "OPTOUT") == (
            "-", "ERR You can't specify both OPTIN mode and OPTOUT mode"
        )
        assert c1.cmd("CLIENT", "TRACKING", "ON", "BCAST") == (
            "-", "ERR You can't switch BCAST mode on/off before disabling tracking for this client, and then re-enabling it with a different mode."
        )
        ok(c1, "CLIENT", "TRACKING", "OFF")
        ok(c1, "CLIENT", "TRACKING", "ON", "BCAST", "PREFIX", "p8:")
        ok(c2, "SET", "p8:x", "v")
        c1.s.settimeout(1.5)
        push = c1.read()
        assert push[0] == ">" and b"p8:x" in str(push).encode(), push
        ok(c2, "FLUSHDB")
        push = c1.read()
        assert push[0] == ">" and b"invalidate" in str(push).encode(), push
        c1.s.settimeout(5)
        ti = c1.cmd("CLIENT", "TRACKINGINFO")
        assert b"bcast" in str(ti).encode() and b"p8:" in str(ti).encode(), ti
        ok(c1, "CLIENT", "TRACKING", "OFF")
        # OPTIN only tracks after CLIENT CACHING YES.
        ok(c1, "CLIENT", "TRACKING", "ON", "OPTIN")
        assert c1.cmd("GET", "tkopt") in (("_", None), ("$", None))
        ok(c2, "SET", "tkopt", "v1")
        c1.s.settimeout(0.15)
        got_push = False
        try:
            p0 = c1.s.recv(4096)
            got_push = bool(p0)
        except TimeoutError:
            pass
        except OSError:
            pass
        assert not got_push
        c1.s.settimeout(5)
        ok(c1, "CLIENT", "CACHING", "YES")
        assert c1.cmd("GET", "tkopt") == ("$", b"v1")
        ok(c2, "SET", "tkopt", "v2")
        c1.s.settimeout(1.5)
        push = c1.read()
        assert push[0] == ">" and b"tkopt" in str(push).encode(), push
        c1.s.settimeout(5)
        ok(c1, "CLIENT", "TRACKING", "OFF")
    finally:
        c1.close(); c2.close()
    # CLIENT PAUSE delays another connection; UNPAUSE releases it.
    a = Resp(rp); b = Resp(rp)
    try:
        ok(a, "CLIENT", "PAUSE", "180", "ALL")
        t0 = time.time()
        assert b.cmd("PING") == ("+", "PONG")
        assert time.time() - t0 >= 0.10
        ok(a, "CLIENT", "UNPAUSE")
    finally:
        a.close(); b.close()
    # CONFIG port / appendfsync / latency-monitor-threshold + LATENCY events + OBJECT IDLETIME.
    assert r.cmd("CONFIG", "GET", "port")[1][1][1] == str(rp).encode()
    ok(r, "CONFIG", "SET", "appendfsync", "everysec")
    ok(r, "CONFIG", "SET", "latency-monitor-threshold", "1")
    ok(r, "FLUSHALL")
    r.cmd("EVAL", "local x=0 for i=1,2000000 do x=x+i end return x", "0")
    time.sleep(0.05)
    latest = r.cmd("LATENCY", "LATEST")
    assert latest[0] == "*" and any(b"command" in str(x).encode() for x in latest[1]), latest
    hist = r.cmd("LATENCY", "HISTORY", "command")
    assert hist[0] == "*" and len(hist[1]) >= 1, hist
    assert int(r.cmd("LATENCY", "RESET")[1]) >= 1
    ok(r, "CONFIG", "SET", "latency-monitor-threshold", "0")
    ok(r, "SET", "idle8", "v")
    time.sleep(1.10)
    assert int(r.cmd("OBJECT", "IDLETIME", "idle8")[1]) >= 1
    # Latest audit: INFO server real port/run_id/uptime and keyspace subexpiry.
    info = bulk(r, "INFO", "server").decode()
    assert "tcp_port:%d" % rp in info and "run_id:0000000000000000000000000000000000000000" not in info, info
    assert "uptime_in_seconds:0\r\n" not in info, info
    ks = bulk(r, "INFO", "keyspace").decode()
    assert "subexpiry=0" in ks, ks
    # Latest audit: read-only radius variants reject STORE/STOREDIST before any write.
    ok(r, "FLUSHALL")
    assert integer(r, "GEOADD", "gro", "13.361389", "38.115556", "Palermo") == 1
    assert r.cmd("GEORADIUS_RO", "gro", "13", "38", "100", "km", "STORE", "gdest") == ("-", "ERR syntax error")
    assert r.cmd("GEORADIUSBYMEMBER_RO", "gro", "Palermo", "100", "km", "STOREDIST", "gdest2") == ("-", "ERR syntax error")
    assert r.cmd("EVAL_RO", "return redis.call('GEORADIUS_RO','gro',13,38,100,'km','STORE','gdest')", "0")[0] == "-"
    assert integer(r, "EXISTS", "gdest", "gdest2") == 0
    # LMPOP / ZMPOP COUNT validation must not mutate.
    assert integer(r, "RPUSH", "lm8", "a", "b") == 2
    assert r.cmd("LMPOP", "1", "lm8", "LEFT", "COUNT", "0") == ("-", "ERR count should be greater than 0")
    assert r.cmd("LMPOP", "1", "lm8", "LEFT", "COUNT", "-1") == ("-", "ERR count should be greater than 0")
    assert integer(r, "LLEN", "lm8") == 2
    assert integer(r, "ZADD", "zm8", "1", "a", "2", "b") == 2
    assert r.cmd("ZMPOP", "1", "zm8", "MIN", "COUNT", "0") == ("-", "ERR count should be greater than 0")
    assert integer(r, "ZCARD", "zm8") == 2
    # BITPOS missing-key semantics.
    assert r.cmd("BITPOS", "nokey8", "1") == (":", "-1")
    assert r.cmd("BITPOS", "nokey8", "0") == (":", "0")
    # Lua standard libraries / redis API / cjson exports.
    assert r.cmd("EVAL", "return type(bit.bswap)..type(bit.rol)..type(bit.ror)", "0") == ("$", b"functionfunctionfunction")
    assert r.cmd("EVAL", "return struct.size('i4')", "0") == (":", "4")
    assert r.cmd("EVAL", "return redis.sha1hex(nil)", "0") == ("$", b"da39a3ee5e6b4b0d3255bfef95601890afd80709")
    assert r.cmd("EVAL", "local x=0 for i=1,50000 do x=x+i end return type(os.clock())..':'..tostring(os.clock()>0)", "0") == ("$", b"number:true")
    for expr in ("redis.REDIS_VERSION", "redis.REDIS_VERSION_NUM", "redis.breakpoint", "redis.debug",
                 "cjson.decode_invalid_numbers", "cjson.encode_invalid_numbers", "cjson.new"):
        res = r.cmd("EVAL", "return type(%s)~='nil' and 1 or 0" % expr, "0")
        assert res == (":", "1"), (expr, res)
    # COMMAND GETKEYS SORT/EVAL/PING boundaries.
    assert r.cmd("COMMAND", "GETKEYS", "SORT", "k", "STORE", "dst") == ("*", [("$", b"k"), ("$", b"dst")])
    assert r.cmd("COMMAND", "GETKEYS", "PING") == ("-", "ERR The command has no key arguments")
    assert r.cmd("COMMAND", "GETKEYS", "EVAL", "return 1", "0") == ("*", [])
    # ACL modifier validation and admin boundaries.
    assert r.cmd("ACL", "SETUSER", "badhash8", "on", "#deadbeef") == (
        "-", "ERR Error in ACL SETUSER modifier '#deadbeef': The password hash must be exactly 64 characters and contain only lowercase hexadecimal characters")
    assert r.cmd("ACL", "SETUSER", "badcmd8", "on", "+boguscommand") == (
        "-", "ERR Error in ACL SETUSER modifier '+boguscommand': Unknown command or category name in ACL")
    assert r.cmd("ACL", "SETUSER", "bad name8", "on") == ("-", "ERR Usernames can't contain spaces or null characters")
    ok(r, "ACL", "SETUSER", "rpass8", "on", ">pw", "resetpass")
    assert r.cmd("ACL", "DELUSER", "default") == ("-", "ERR The 'default' user cannot be removed")
    assert r.cmd("ACL", "GENPASS", "0") == ("-", "ERR ACL GENPASS argument must be the number of bits for the output password, a positive number up to 4096")
    assert r.cmd("ACL", "GENPASS", "abc") == ("-", "ERR value is not an integer or out of range")
    assert r.cmd("ACL", "LOG", "BAD") == ("-", "ERR value is not an integer or out of range")
    assert integer(r, "ACL", "DELUSER", "rpass8") == 1
    # CONFIG keys/ranges, MEMORY USAGE options, XGROUP missing-key errors, float/stream boundaries.
    assert r.cmd("CONFIG", "SET", "databases", "16") == (
        "-", "ERR CONFIG SET failed (possibly related to argument 'databases') - can't set immutable config")
    assert r.cmd("CONFIG", "SET", "slowlog-max-len", "-1") == (
        "-", "ERR CONFIG SET failed (possibly related to argument 'slowlog-max-len') - argument must be between 0 and 9223372036854775807 inclusive")
    for ck in ("list-max-listpack-size", "hash-max-listpack-entries", "hash-max-listpack-value",
               "set-max-intset-entries", "zset-max-listpack-entries", "zset-max-listpack-value"):
        assert len(r.cmd("CONFIG", "GET", ck)[1]) == 2, ck
    assert r.cmd("MEMORY", "USAGE", "somekey", "BOGUS", "0") == ("-", "ERR syntax error")
    assert r.cmd("XGROUP", "DESTROY", "missing8", "g") == (
        "-", "ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically.")
    ok(r, "SET", "ws8", " 1")
    assert r.cmd("INCRBYFLOAT", "ws8", "1") == ("-", "ERR value is not a valid float")
    assert integer(r, "HSET", "wh8", "f", "1") == 1
    assert r.cmd("HINCRBYFLOAT", "wh8", "f", "inf") == ("-", "ERR value is NaN or Infinity")
    assert integer(r, "HSET", "wh8", "f", "inf") == 0
    assert r.cmd("HINCRBYFLOAT", "wh8", "f", "1") == ("-", "ERR increment would produce NaN or Infinity")
    assert bulk(r, "XADD", "xt0", "1-1", "a", "1") == b"1-1"
    assert integer(r, "XTRIM", "xt0", "MAXLEN", "0") == 1
    assert integer(r, "EXISTS", "xt0") == 1 and r.cmd("TYPE", "xt0") == ("+", "stream") and integer(r, "XLEN", "xt0") == 0
    # LATENCY HISTOGRAM records real commands.
    hg = r.cmd("LATENCY", "HISTOGRAM")
    assert hg[0] == "*" and len(hg[1]) >= 1, hg
    ok(r, "FLUSHALL")


def latest_audit_round_checks(r, rp):
    # RESP2 connections must not receive out-of-band invalidate frames.
    c1 = Resp(rp)
    c2 = Resp(rp)
    try:
        ok(c2, "FLUSHALL")
        ok(c1, "CLIENT", "TRACKING", "ON")
        c1.cmd("GET", "r2track")
        ok(c2, "SET", "r2track", "v")
        c1.s.settimeout(0.15)
        data = b""
        try:
            data = c1.s.recv(4096)
        except (TimeoutError, OSError):
            data = b""
        assert not data, data
        c1.s.settimeout(5)
        ok(c1, "CLIENT", "TRACKING", "OFF")
        ok(c1, "CLIENT", "TRACKING", "ON", "BCAST")
        ok(c2, "FLUSHDB")
        c1.s.settimeout(0.15)
        data = b""
        try:
            data = c1.s.recv(4096)
        except (TimeoutError, OSError):
            data = b""
        assert not data, data
        c1.s.settimeout(5)
        ok(c1, "CLIENT", "TRACKING", "OFF")
    finally:
        c1.close()
        c2.close()
    # INCRBYFLOAT/HINCRBYFLOAT official long-double parsing/formatting.
    r.cmd("DEL", "fb9")
    assert r.cmd("INCRBYFLOAT", "fb9", "1e100") == (
        "$", b"9999999999999999999669353532207342619498699019828496079271391541752018669482644324418977840117055488")
    r.cmd("DEL", "fa9")
    assert r.cmd("INCRBYFLOAT", "fa9", "0x10") == ("$", b"16")
    ok(r, "SET", "fh9", "0x10")
    assert r.cmd("INCRBYFLOAT", "fh9", "1") == ("$", b"17")
    r.cmd("DEL", "f999")
    v999 = r.cmd("INCRBYFLOAT", "f999", "1e999")
    assert v999[0] == "$" and len(v999[1]) == 1000 and v999[1].startswith(b"1000000000000000000030087767474952398"), v999[:120]
    assert integer(r, "HSET", "h9", "f", "1") == 1
    assert r.cmd("HINCRBYFLOAT", "h9", "f", "0x10") == ("$", b"17")
    r.cmd("DEL", "h999")
    hv999 = r.cmd("HINCRBYFLOAT", "h999", "f", "1e999")
    assert hv999[0] == "$" and len(hv999[1]) == 1000 and hv999[1].startswith(b"1000000000000000000030087767474952398"), hv999[:120]
    r.cmd("DEL", "fneg9")
    assert r.cmd("INCRBYFLOAT", "fneg9", "1e-100") == ("$", b"0")
    # Container scan COUNT validation and legacy ZRANGEBYLEX negative LIMIT.
    assert integer(r, "HSET", "hs9", "a", "1", "b", "2") == 2
    assert r.cmd("HSCAN", "hs9", "0", "COUNT", "0") == ("-", "ERR syntax error")
    assert r.cmd("HSCAN", "hs9", "0", "COUNT", "-1") == ("-", "ERR syntax error")
    assert integer(r, "SADD", "ss9", "a", "b") == 2
    assert r.cmd("SSCAN", "ss9", "0", "COUNT", "0") == ("-", "ERR syntax error")
    assert r.cmd("SSCAN", "ss9", "0", "COUNT", "-1") == ("-", "ERR syntax error")
    assert integer(r, "ZADD", "zs9", "1", "a") == 1
    assert r.cmd("ZSCAN", "zs9", "0", "COUNT", "0") == ("-", "ERR syntax error")
    assert r.cmd("ZSCAN", "zs9", "0", "COUNT", "-1") == ("-", "ERR syntax error")
    assert integer(r, "ZADD", "zl9", "0", "a", "0", "b", "0", "c") == 3
    assert r.cmd("ZRANGEBYLEX", "zl9", "-", "+", "LIMIT", "-1", "1") == ("*", [])
    assert r.cmd("ZREVRANGEBYLEX", "zl9", "+", "-", "LIMIT", "-1", "1") == ("*", [])
    assert len(r.cmd("ZRANGEBYLEX", "zl9", "-", "+", "LIMIT", "0", "-1")[1]) == 3
    # CLIENT LIST TYPE/ID validation and filtering.
    assert r.cmd("CLIENT", "LIST", "TYPE", "bad") == ("-", "ERR Unknown client type 'bad'")
    assert r.cmd("CLIENT", "LIST", "TYPE", "master") == ("$", b"")
    assert r.cmd("CLIENT", "LIST", "TYPE", "replica") == ("$", b"")
    assert r.cmd("CLIENT", "LIST", "TYPE", "pubsub") == ("$", b"")
    assert r.cmd("CLIENT", "LIST", "TYPE") == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "LIST", "ID") == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "LIST", "ID", "abc") == ("-", "ERR Invalid client ID")
    assert r.cmd("CLIENT", "LIST", "ID", "999") == ("$", b"")
    normal = r.cmd("CLIENT", "LIST", "TYPE", "normal")
    assert normal[0] == "$" and b"id=" in normal[1], normal
    # Geo coordinate shortest-decimal / scientific formatting matches fpconv_dtoa.
    r.cmd("DEL", "gg9")
    assert integer(r, "GEOADD", "gg9", "0.000002682209014892578", "0.0000012673605809254695", "a") == 1
    assert r.cmd("GEOPOS", "gg9", "a") == (
        "*", [("*", [("$", b"2.682209014892578e-6"), ("$", b"1.2673605809254695e-6")])])
    # WAITAOF validation and result.
    assert r.cmd("WAITAOF", "1", "0", "0") == (
        "-", "ERR WAITAOF cannot be used when numlocal is set but appendonly is disabled.")
    assert r.cmd("WAITAOF", "0", "0", "0") == ("*", [(":", "0"), (":", "0")])
    assert r.cmd("WAITAOF", "-1", "0", "0") == ("-", "ERR value is out of range, value must between 0 and 1")
    assert r.cmd("WAITAOF", "1", "-1", "0") == ("-", "ERR value is out of range, must be positive")
    assert r.cmd("WAITAOF", "1", "0", "-1") == ("-", "ERR timeout is negative")
    # Lua redis.acl_check_cmd boolean return and official validation errors.
    assert r.cmd("EVAL", "return type(redis.acl_check_cmd('PING'))", "0") == ("$", b"boolean")
    assert r.cmd("EVAL", "return redis.acl_check_cmd('GET')", "0") == (":", "1")
    bad_cmd = r.cmd("EVAL", "return redis.acl_check_cmd('NOPE')", "0")
    assert bad_cmd[0] == "-" and bad_cmd[1].startswith("ERR Invalid command passed to redis.acl_check_cmd()"), bad_cmd
    no_arg = r.cmd("EVAL", "return redis.acl_check_cmd()", "0")
    assert no_arg[0] == "-" and no_arg[1].startswith("ERR Please specify at least one argument for this redis lib call"), no_arg
    # ZPOP count error text, TRACKINGINFO BCAST default prefix, LOLWUT version art.
    assert integer(r, "ZADD", "zp9", "1", "a") == 1
    assert r.cmd("ZPOPMAX", "zp9", "abc") == ("-", "ERR value is out of range, must be positive")
    assert r.cmd("ZPOPMIN", "zp9", "abc") == ("-", "ERR value is out of range, must be positive")
    ok(r, "CLIENT", "TRACKING", "OFF")
    ok(r, "CLIENT", "TRACKING", "ON", "BCAST")
    ti = r.cmd("CLIENT", "TRACKINGINFO")
    assert "('$', b'prefixes'), ('*', [('$', b'')])" in str(ti), ti
    ok(r, "CLIENT", "TRACKING", "OFF")
    lw = r.cmd("LOLWUT", "VERSION", "5")
    assert lw[0] == "$" and len(lw[1]) > 1000 and b"Georg Nees - schotter" in lw[1], len(lw[1]) if lw[0] == "$" else lw
    assert r.cmd("LOLWUT") == ("$", b"Redis ver. 8.0.0\n")
    ok(r, "FLUSHALL")


def latest_stream_hll_metadata_checks(r, rp):
    ok(r, "FLUSHALL")
    # Stream trimming must not update max-deleted-entry-id; only XDEL/XSETID do.
    assert bulk(r, "XADD", "trim11", "1-1", "f", "v") == b"1-1"
    assert bulk(r, "XADD", "trim11", "2-2", "f", "v") == b"2-2"
    assert integer(r, "XTRIM", "trim11", "MAXLEN", "1") == 1
    xs = str(r.cmd("XINFO", "STREAM", "trim11"))
    assert "('$', b'max-deleted-entry-id'), ('$', b'0-0')" in xs, xs
    assert r.cmd("XSETID", "trim11", "0-1") == (
        "-", "ERR The ID specified in XSETID is smaller than the target stream top item")
    # HLL is stored as Redis HYLL string and works with String commands and RDB.
    assert integer(r, "PFADD", "hll11", "a", "b") == 1
    raw = bulk(r, "GET", "hll11")
    assert raw[:4] == b"HYLL" and len(raw) == 24, (raw[:8], len(raw))
    assert integer(r, "STRLEN", "hll11") == 24
    assert bulk(r, "GETRANGE", "hll11", "0", "3") == b"HYLL"
    assert integer(r, "PFCOUNT", "hll11") == 2
    assert integer(r, "APPEND", "hll11", "x") == 25
    assert integer(r, "PFCOUNT", "hll11") == 2  # cached cardinality remains valid
    r.cmd("DEL", "hllbad")
    assert integer(r, "PFADD", "hllbad", "a", "b") == 1
    assert integer(r, "APPEND", "hllbad", "x") == 25
    assert r.cmd("PFCOUNT", "hllbad") == ("-", "INVALIDOBJ Corrupted HLL object detected")
    r.cmd("DEL", "hllcopy")
    ok(r, "SET", "hllcopy", raw[:24])
    assert integer(r, "PFCOUNT", "hllcopy") == 2
    assert integer(r, "PFADD", "hllcopy", "c") == 1
    assert integer(r, "PFCOUNT", "hllcopy") == 3
    dump = r.cmd("DUMP", "hllcopy")[1]
    assert dump[:1] == b"\x00"
    r.cmd("DEL", "hllrestore")
    ok(r, "RESTORE", "hllrestore", "0", dump)
    assert integer(r, "PFCOUNT", "hllrestore") == 3
    # CLIENT LIST validation/filter combinations.
    cid = str(r.cmd("CLIENT", "ID")[1])
    assert r.cmd("CLIENT", "LIST", "TYPE", "normal", "ID", cid) == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "LIST", "TYPE", "normal", "TYPE", "normal") == ("-", "ERR syntax error")
    assert r.cmd("CLIENT", "LIST", "ID", cid, "TYPE", "normal") == ("-", "ERR Invalid client ID")
    assert r.cmd("CLIENT", "LIST", "TYPE", "bad") == ("-", "ERR Unknown client type 'bad'")
    assert r.cmd("CLIENT", "LIST", "TYPE", "master") == ("$", b"")
    listed = r.cmd("CLIENT", "LIST", "TYPE", "normal", "ID", cid)
    # Cannot combine TYPE and ID: use ID alone to verify row.
    listed = r.cmd("CLIENT", "LIST", "ID", cid)
    assert listed[0] == "$" and b"id=" in listed[1], listed
    # COMMAND GETKEYS flags for BITFIELD and not_key pubsub commands.
    assert r.cmd("COMMAND", "GETKEYSANDFLAGS", "BITFIELD", "a", "GET", "u8", "0") == (
        "*", [("*", [("$", b"a"), ("*", [("+", "RO"), ("+", "access")])])])
    assert r.cmd("COMMAND", "GETKEYSANDFLAGS", "BITFIELD", "a", "SET", "u8", "0", "1") == (
        "*", [("*", [("$", b"a"), ("*", [("+", "RW"), ("+", "access"), ("+", "update")])])])
    for cmd in (("COMMAND", "GETKEYS", "SSUBSCRIBE", "ch"),
                ("COMMAND", "GETKEYSANDFLAGS", "SSUBSCRIBE", "ch"),
                ("COMMAND", "GETKEYS", "SPUBLISH", "ch", "m"),
                ("COMMAND", "GETKEYS", "PUBLISH", "ch", "m")):
        assert r.cmd(*cmd) == ("-", "ERR The command has no key arguments"), cmd
    # OBJECT encoding listpackex / REFCOUNT shared integers.
    assert integer(r, "HSET", "henc11", "f", "v") == 1
    assert r.cmd("OBJECT", "ENCODING", "henc11") == ("$", b"listpack")
    assert r.cmd("HEXPIRE", "henc11", "100", "FIELDS", "1", "f") == ("*", [(":", "1")])
    assert r.cmd("OBJECT", "ENCODING", "henc11") == ("$", b"listpackex")
    assert r.cmd("HPERSIST", "henc11", "FIELDS", "1", "f") == ("*", [(":", "1")])
    assert r.cmd("OBJECT", "ENCODING", "henc11") == ("$", b"listpackex")
    ok(r, "SET", "sharednum", "123")
    assert integer(r, "OBJECT", "REFCOUNT", "sharednum") == 2147483647
    ok(r, "SET", "plainstr", "hello")
    assert integer(r, "OBJECT", "REFCOUNT", "plainstr") == 1
    # BGSAVE/BGREWRITEAOF child scheduling, validation and MULTI/EXEC behavior.
    assert r.cmd("BGSAVE", "BOGUS") == ("-", "ERR syntax error")
    assert r.cmd("BGSAVE", "SCHEDULE", "x") == ("-", "ERR syntax error")
    assert r.cmd("BGSAVE") == ("+", "Background saving started")
    assert r.cmd("BGSAVE") == ("-", "ERR Background save already in progress")
    assert r.cmd("BGSAVE", "SCHEDULE") == ("-", "ERR Background save already in progress")
    assert r.cmd("SAVE") == ("-", "ERR Background save already in progress")
    assert r.cmd("BGREWRITEAOF") == ("+", "Background append only file rewriting scheduled")
    time.sleep(0.35)
    assert r.cmd("BGREWRITEAOF") == ("+", "Background append only file rewriting started")
    assert r.cmd("BGSAVE") == (
        "-", "ERR Another child process is active (AOF?): can't BGSAVE right now. Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.")
    assert r.cmd("BGSAVE", "SCHEDULE") == ("+", "Background saving scheduled")
    time.sleep(0.35)
    assert r.cmd("MULTI") == ("+", "OK")
    assert r.cmd("BGSAVE") == ("+", "QUEUED")
    assert r.cmd("EXEC") == ("*", [("+", "Background saving scheduled")])
    # COMMAND INFO with no arguments returns all top-level command metadata.
    all_info = r.cmd("COMMAND", "INFO")
    assert all_info[0] == "*" and len(all_info[1]) == 265, len(all_info[1]) if all_info[0] == "*" else all_info
    assert any(isinstance(e, tuple) and e[0] == "*" and isinstance(e[1], list) and ("$", b"get") in e[1] for e in all_info[1]), "COMMAND INFO missing get metadata"
    # INFO sections expose commandstats/latencystats and real field names.
    cs = bulk(r, "INFO", "commandstats").decode()
    assert "# Commandstats" in cs and "cmdstat_" in cs, cs[:200]
    ls = bulk(r, "INFO", "latencystats").decode()
    assert "# Latencystats" in ls and "latency_percentiles_usec_" in ls, ls[:200]
    for field in ("total_net_input_bytes", "instantaneous_ops_per_sec", "expired_subkeys"):
        assert field in bulk(r, "INFO", "stats").decode(), field
    for field in ("used_memory_rss", "used_memory_startup", "allocator_active"):
        assert field in bulk(r, "INFO", "memory").decode(), field
    for field in ("rdb_last_save_time", "aof_rewrites", "current_cow_peak"):
        assert field in bulk(r, "INFO", "persistence").decode(), field
    for field in ("tracking_clients", "pubsub_clients", "watching_clients"):
        assert field in bulk(r, "INFO", "clients").decode(), field
    # CONFIG RESETSTAT clears commandstats and latencystats.
    ok(r, "SET", "resetstat11", "1")
    assert bulk(r, "GET", "resetstat11") == b"1"
    ok(r, "CONFIG", "RESETSTAT")
    cs2 = bulk(r, "INFO", "commandstats").decode()
    assert "cmdstat_set:" not in cs2 and "cmdstat_get:" not in cs2, cs2[:300]
    assert "cmdstat_config|resetstat:" in cs2, cs2[:300]
    ls2 = bulk(r, "INFO", "latencystats").decode()
    assert "latency_percentiles_usec_set:" not in ls2 and "latency_percentiles_usec_get:" not in ls2, ls2[:300]
    # CONFIG GET * exposes 203 params incl. listpack/compress/HLL/LFU options.
    cfg = r.cmd("CONFIG", "GET", "*")[1]
    assert len(cfg) // 2 == 203, len(cfg) // 2
    names = {cfg[i][1] for i in range(0, len(cfg), 2)}
    for key in (b"list-compress-depth", b"lfu-decay-time", b"hll-sparse-max-bytes",
                b"client-output-buffer-limit"):
        assert key in names, key
    assert r.cmd("CONFIG", "GET", "hll-sparse-max-bytes") == ("*", [("$", b"hll-sparse-max-bytes"), ("$", b"3000")])
    # Lua numeric-to-RESP C cast semantics.
    assert r.cmd("EVAL", "return 0/0", "0") == (":", "-9223372036854775808")
    assert r.cmd("EVAL", "return 2^63", "0") == (":", "-9223372036854775808")
    assert r.cmd("EVAL", "return 2^62", "0") == (":", "4611686018427387904")
    # List/Set arity and count validation.
    assert integer(r, "RPUSH", "lpop11", "a", "b", "c") == 3
    assert r.cmd("LPOP", "lpop11", "1", "2") == ("-", "ERR wrong number of arguments for 'lpop' command")
    assert r.cmd("RPOP", "lpop11", "1", "2") == ("-", "ERR wrong number of arguments for 'rpop' command")
    assert r.cmd("LPOP", "lpop11", "abc") == ("-", "ERR value is out of range, must be positive")
    assert integer(r, "SADD", "spop11", "a", "b") == 2
    assert r.cmd("SPOP", "spop11", "1", "2") == ("-", "ERR syntax error")
    assert r.cmd("SRANDMEMBER", "spop11", "1", "2") == ("-", "ERR syntax error")
    assert r.cmd("SPOP", "spop11", "abc") == ("-", "ERR value is out of range, must be positive")
    assert r.cmd("SRANDMEMBER", "spop11", "abc") == ("-", "ERR value is not an integer or out of range")
    # ZSet range LIMIT validation.
    assert integer(r, "ZADD", "zr11", "1", "a", "2", "b", "3", "c") == 3
    lim_err = "ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX"
    assert r.cmd("ZRANGESTORE", "zdst11", "zr11", "0", "-1", "LIMIT", "0", "1") == ("-", lim_err)
    assert r.cmd("ZRANGESTORE", "zdst11", "zr11", "0", "-1", "REV", "LIMIT", "0", "1") == ("-", lim_err)
    assert r.cmd("ZRANGE", "zr11", "0", "-1", "LIMIT", "0", "1") == ("-", lim_err)
    assert r.cmd("ZREVRANGE", "zr11", "0", "-1", "LIMIT", "0", "1") == ("-", lim_err)
    assert r.cmd("ZREVRANGE", "zr11", "0", "-1", "WITHSCORES", "LIMIT", "0", "1") == ("-", lim_err)
    assert r.cmd("ZRANGESTORE", "zdst11", "zr11", "0", "-1", "WITHSCORES") == ("-", "ERR syntax error")
    # Stream XPENDING count<=0 yields empty result after group validation.
    assert bulk(r, "XADD", "xpd11", "1-0", "f", "v") == b"1-0"
    ok(r, "XGROUP", "CREATE", "xpd11", "g", "0")
    arr(r, "XREADGROUP", "GROUP", "g", "c", "STREAMS", "xpd11", ">")
    assert r.cmd("XPENDING", "xpd11", "g", "-", "+", "0") == ("*", [])
    assert r.cmd("XPENDING", "xpd11", "g", "-", "+", "-1") == ("*", [])
    assert r.cmd("XPENDING", "xpd11", "g", "-", "+", "-2") == ("*", [])
    assert r.cmd("XPENDING", "xpd11", "g", "-", "+", "-1", "c") == ("*", [])
    assert r.cmd("XPENDING", "xpd11", "nog", "-", "+", "0") == (
        "-", "NOGROUP No such key 'xpd11' or consumer group 'nog'")
    # Lua struct native-endian signed integers (i1/i2/i3/i4/i8).
    for fmt, val in (("i1", -5), ("i2", -5), ("i3", -5), ("i4", -5), ("i8", -5)):
        assert r.cmd("EVAL", "return struct.unpack('%s', struct.pack('%s', %d))" % (fmt, fmt, val), "0") == (":", str(val)), fmt
    assert r.cmd("EVAL", "return struct.unpack('>i4', struct.pack('>i4', -5))", "0") == (":", "-5")
    assert r.cmd("EVAL", "return struct.unpack('<i4', struct.pack('<i4', -5))", "0") == (":", "-5")
    # LASTSAVE stays stable until a completed SAVE.
    ls1 = integer(r, "LASTSAVE")
    time.sleep(1.05)
    assert integer(r, "LASTSAVE") == ls1
    ok(r, "SAVE")
    ls2 = integer(r, "LASTSAVE")
    assert ls2 > ls1, (ls1, ls2)
    # PFMERGE includes an existing destination key as one of the inputs.
    assert integer(r, "PFADD", "pfm_dest", "a", "b", "c", "d") == 1
    assert integer(r, "PFADD", "pfm_src", "c", "d", "e") == 1
    ok(r, "PFMERGE", "pfm_dest", "pfm_src")
    assert integer(r, "PFCOUNT", "pfm_dest") == 5
    # Lua {set=...} table replies and redis.setresp validation error period.
    for proto in (2, 3):
        cc = Resp(rp)
        try:
            if proto == 3:
                assert cc.cmd("HELLO", "3")[0] == "%"
            got = cc.cmd("EVAL", "return {set={a=true,b=true}}", "0")
            assert got[0] == ("~" if proto == 3 else "*") and len(got[1]) == 2, got
            elems = {x[1] for x in got[1] if isinstance(x, tuple)}
            assert elems == {b"a", b"b"}, got
            got2 = cc.cmd("EVAL", "redis.setresp(3) return {set={a=true,b=true}}", "0")
            assert got2[0] == ("~" if proto == 3 else "*") and len(got2[1]) == 2, got2
        finally:
            cc.close()
    bad_ver = r.cmd("EVAL", "return redis.setresp(4)", "0")
    assert bad_ver[0] == "-" and bad_ver[1].startswith("ERR RESP version must be 2 or 3. script:"), bad_ver
    # Stream entries-read/lag accounting after XDEL/XTRIM/XSETID/deleted history.
    r.cmd("DEL", "sr14")
    for sid in ("1-1", "1-2", "1-3"):
        assert bulk(r, "XADD", "sr14", sid, "f", "v") == sid.encode()
    assert integer(r, "XDEL", "sr14", "1-2") == 1
    assert integer(r, "XTRIM", "sr14", "MAXLEN", "1") == 1
    assert bulk(r, "XADD", "sr14", "MAXLEN", "1", "1-4", "f", "v") == b"1-4"
    ok(r, "XSETID", "sr14", "5-5")
    assert bulk(r, "XADD", "sr14", "6-0", "f", "v") == b"6-0"
    ok(r, "XGROUP", "CREATE", "sr14", "g", "0")
    arr(r, "XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "sr14", ">")
    xg14 = _array_entry_map(r.cmd("XINFO", "GROUPS", "sr14")[1][0])
    assert xg14[b"entries-read"] == (":", "4") and xg14[b"lag"] == (":", "1"), xg14
    full14 = _array_entry_map(r.cmd("XINFO", "STREAM", "sr14", "FULL"))
    grp14 = _array_entry_map(full14[b"groups"][1][0])
    assert grp14[b"entries-read"] == (":", "4") and grp14[b"lag"] == (":", "1"), grp14
    arr(r, "XREADGROUP", "GROUP", "g", "c", "STREAMS", "sr14", ">")
    xg14 = _array_entry_map(r.cmd("XINFO", "GROUPS", "sr14")[1][0])
    assert xg14[b"entries-read"] == (":", "5") and xg14[b"lag"] == (":", "0"), xg14
    # RESP3 verbatim replies for MEMORY DOCTOR and LATENCY DOCTOR.
    c3 = Resp(rp)
    try:
        assert c3.cmd("HELLO", "3")[0] == "%"
        for cmd in (("MEMORY", "DOCTOR"), ("LATENCY", "DOCTOR")):
            vr = c3.cmd(*cmd)
            assert vr[0] == "=" and vr[1].startswith(b"txt:"), (cmd, vr[0], vr[1][:20])
    finally:
        c3.close()
    # Redis 8 CLIENT INFO/LIST and INFO metadata fields.
    ci = bulk(r, "CLIENT", "INFO").decode()
    assert "watch=" in ci and "io-thread=" in ci, ci
    cl = bulk(r, "CLIENT", "LIST").decode()
    assert "watch=" in cl and "io-thread=" in cl, cl
    for sec, fields in (
        ("server", ("listener0:", "server_time_usec:", "gcc_version:", "atomicvar_api:", "monotonic_clock:", "process_supervised:", "io_threads_active:")),
        ("stats", ("acl_access_denied_auth:", "acl_access_denied_cmd:", "acl_access_denied_key:", "acl_access_denied_channel:")),
        ("replication", ("master_replid2:", "repl_backlog_active:", "repl_backlog_size:", "repl_backlog_first_byte_offset:", "repl_backlog_histlen:")),
        ("cpu", ("used_cpu_sys_main_thread:", "used_cpu_user_main_thread:", "used_cpu_sys_children:", "used_cpu_user_children:")),
        ("errorstats", ("errorstat_ERR:",)),
    ):
        txt = bulk(r, "INFO", sec).decode()
        for fld in fields:
            assert fld in txt, (sec, fld, txt[:200])
    ok(r, "FLUSHALL")


def redis_behavior_checks(rp):
    r = Resp(rp)
    try:
        keyspace_and_resp3_checks(r, rp)
        watch_and_multi_checks(r, rp)
        lua_and_function_checks(r, rp)
        config_info_eviction_checks(r)
        sort_hll_scan_client_checks(r)
        edge_semantics_checks(r, rp)
        pubsub_monitor_quit_checks(r, rp)
        admin_command_checks(r)
        audit_followup_checks(r, rp)
        latest_audit_checks(r, rp)
        final_audit_checks(r, rp)
        latest_round_checks(r, rp)
        final_round_checks(r, rp)
        latest_audit_round_checks(r, rp)
        latest_stream_hll_metadata_checks(r, rp)
    finally:
        r.close()
