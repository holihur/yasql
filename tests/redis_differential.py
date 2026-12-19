"""Protocol/value differential against a real local redis-server.

Starts a throwaway redis-server (the Docker/test image ships Redis 7.x, whose
RESP2/RESP3 core reply shapes match Redis 8.0 for these commands) and compares
the yasql RESP server's replies command-by-command for both RESP2 and RESP3.
"""
import shutil
import subprocess
import time

from pg_redis_interop import Resp, free_port, wait_ports


def _start_redis():
    if shutil.which("redis-server") is None:
        raise RuntimeError("redis-server is required for the Redis protocol differential gate")
    port = free_port()
    proc = subprocess.Popen(
        ["redis-server", "--port", str(port), "--save", "", "--appendonly", "no", "--daemonize", "no"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_ports([port], proc)
    except Exception:
        proc.kill()
        raise
    return proc, port


def _canon(v):
    """Recursively canonicalize RESPV values while preserving protocol shapes."""
    if isinstance(v, tuple) and len(v) == 2 and isinstance(v[0], str):
        kind, val = v
        if kind == "%":
            return ("%", tuple(sorted((( _canon(k), _canon(x)) for k, x in val), key=repr)))
        if kind in ("*", "~", ">"):
            return (kind, None) if val is None else (kind, tuple(_canon(x) for x in val))
        if kind == "_":
            return ("_", None)
        if kind == ",":
            return (",", round(float(val), 6))
        if kind == "#":
            return ("#", val)
        return v
    if isinstance(v, list):
        return tuple(_canon(x) for x in v)
    if isinstance(v, tuple):
        return tuple(_canon(x) for x in v)
    return v


def _pair_list(cmd, v):
    """Normalize map/pair-like replies including their RESP2/RESP3 shape."""
    name = cmd[0].upper()
    if name == "HGETALL":
        if v[0] == "%":
            pairs = tuple(sorted(((_canon(k), _canon(x)) for k, x in v[1]), key=repr))
            return ("map", pairs)
        if v[0] == "*":
            items = v[1]
            pairs = tuple(sorted(((_canon(items[i]), _canon(items[i + 1])) for i in range(0, len(items), 2)), key=repr))
            return ("flat", pairs)
    if name in ("SMEMBERS", "SINTER", "SUNION", "SDIFF", "HKEYS", "HVALS"):
        if v[0] in ("*", "~"):
            return (v[0], tuple(sorted((_canon(x) for x in v[1]), key=repr)))
    if name == "KEYS" and v[0] == "*":
        return ("*", tuple(sorted((_canon(x) for x in v[1]), key=repr)))
    if name in ("SPOP", "SRANDMEMBER"):
        return None
    return _canon(v)


DIFF_SCRIPT = [
    ("PING",),
    ("SET", "d:str", "hello"),
    ("GET", "d:str"),
    ("SET", "d:str", "no", "NX"),
    ("SET", "d:str", "yes", "XX", "GET"),
    ("APPEND", "d:str", "!"),
    ("GETRANGE", "d:str", "0", "2"),
    ("SETRANGE", "d:str", "1", "E"),
    ("STRLEN", "d:str"),
    ("INCR", "d:int"),
    ("INCRBY", "d:int", "4"),
    ("INCRBYFLOAT", "d:int", "0.5"),
    ("MSET", "d:a", "1", "d:b", "2"),
    ("MGET", "d:a", "d:b", "d:missing"),
    ("EXISTS", "d:a", "d:b", "d:missing"),
    ("TYPE", "d:a"),
    ("RENAME", "d:a", "d:a2"),
    ("COPY", "d:a2", "d:a3"),
    ("DEL", "d:a2"),
    ("HSET", "d:h", "f1", "v1", "f2", "2"),
    ("HGET", "d:h", "f1"),
    ("HMGET", "d:h", "f1", "nope", "f2"),
    ("HLEN", "d:h"),
    ("HGETALL", "d:h"),
    ("HSETNX", "d:h", "f1", "x"),
    ("HINCRBY", "d:h", "f2", "3"),
    ("HDEL", "d:h", "f1"),
    ("SADD", "d:s", "a", "b", "c"),
    ("SCARD", "d:s"),
    ("SISMEMBER", "d:s", "b"),
    ("SMISMEMBER", "d:s", "a", "z"),
    ("SMEMBERS", "d:s"),
    ("SREM", "d:s", "b"),
    ("LPUSH", "d:l", "a", "b"),
    ("RPUSH", "d:l", "c"),
    ("LRANGE", "d:l", "0", "-1"),
    ("LINDEX", "d:l", "1"),
    ("LSET", "d:l", "1", "B"),
    ("LINSERT", "d:l", "BEFORE", "c", "x"),
    ("LREM", "d:l", "1", "x"),
    ("LPOP", "d:l"),
    ("RPOP", "d:l"),
    ("LMOVE", "d:l", "d:l2", "LEFT", "RIGHT"),
    ("LRANGE", "d:l2", "0", "-1"),
    ("ZADD", "d:z", "1.5", "m1", "2", "m2", "-1", "m3"),
    ("ZCARD", "d:z"),
    ("ZSCORE", "d:z", "m1"),
    ("ZCOUNT", "d:z", "0", "3"),
    ("ZRANGE", "d:z", "0", "-1"),
    ("ZRANGE", "d:z", "0", "-1", "WITHSCORES"),
    ("ZRANGEBYSCORE", "d:z", "-inf", "2", "WITHSCORES"),
    ("ZREVRANGE", "d:z", "0", "-1", "WITHSCORES"),
    ("ZINCRBY", "d:z", "0.5", "m1"),
    ("ZPOPMIN", "d:z"),
    ("BITCOUNT", "d:bits"),
    ("SETBIT", "d:bits", "7", "1"),
    ("GETBIT", "d:bits", "7"),
    ("BITCOUNT", "d:bits"),
    ("BITPOS", "d:bits", "1"),
    ("BITOP", "OR", "d:bitor", "d:bits"),
    ("GET", "d:bitor"),
    ("BITFIELD", "d:bf", "SET", "u8", "0", "255", "GET", "u8", "0"),
    ("GEOADD", "d:g", "13.361389", "38.115556", "Palermo"),
    ("GEODIST", "d:g", "Palermo", "Palermo"),
    ("PFADD", "d:pf", "a", "b", "c"),
    ("PFCOUNT", "d:pf"),
    ("XADD", "d:x", "1-1", "f", "v"),
    ("XADD", "d:x", "1-2", "f", "v2"),
    ("XLEN", "d:x"),
    ("XRANGE", "d:x", "-", "+"),
    ("XREVRANGE", "d:x", "+", "-", "COUNT", "1"),
    ("XGROUP", "CREATE", "d:x", "g", "0"),
    ("XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "d:x", ">"),
    ("XPENDING", "d:x", "g"),
    ("XACK", "d:x", "g", "1-1"),
    ("XDEL", "d:x", "1-1"),
    ("XLEN", "d:x"),
    ("SET", "d:w:1", "30"),
    ("SET", "d:w:2", "10"),
    ("SET", "d:w:3", "20"),
    ("SET", "d:o:1", "one"),
    ("SET", "d:o:2", "two"),
    ("SET", "d:o:3", "three"),
    ("RPUSH", "d:nums", "3", "1", "2"),
    ("SORT", "d:nums"),
    ("SORT", "d:nums", "BY", "d:w:*", "GET", "d:o:*"),
    ("SORT", "d:nums", "STORE", "d:sorted"),
    ("LRANGE", "d:sorted", "0", "-1"),
    ("SORT_RO", "d:nums", "BY", "d:w:*"),
    ("EVAL", "return {1,'two',false,true}", "0"),
    ("EVAL", "return cjson.encode({1,2,3})", "0"),
    ("EVAL", "return bit.band(6,3)", "0"),
    ("EVAL", "return redis.status_reply('OK')", "0"),
    ("EVAL", "return redis.call('HGETALL', KEYS[1])", "1", "d:h"),
    ("EVAL", "redis.setresp(3); return redis.call('HGETALL', KEYS[1])", "1", "d:h"),
    ("EVAL", "return cmsgpack.unpack(cmsgpack.pack({1,'a'}))[2]", "0"),
    ("EVAL", "return struct.unpack('>I2', struct.pack('>I2', 258))", "0"),
    ("SET", "d:tx", "1"),
    ("MULTI",),
    ("INCR", "d:tx"),
    ("INCR", "d:tx"),
    ("EXEC",),
    ("GET", "d:tx"),
    ("MULTI",),
    ("SET", "d:tx2", "x"),
    ("DISCARD",),
    ("GET", "d:tx2"),
    ("CLIENT", "GETNAME"),
    ("CLIENT", "SETNAME", "diff-client"),
    ("CLIENT", "GETNAME"),
    ("COMMAND", "GETKEYS", "SET", "k", "v"),
    ("COMMAND", "GETKEYS", "MSET", "k1", "v1", "k2", "v2"),
    # Boundary semantics fixed after audit.
    ("SET", "d:lbits", "foobar"),
    ("BITCOUNT", "d:lbits", "0", "10", "BIT"),
    ("BITCOUNT", "d:lbits", "0", "10", "BYTE"),
    ("BITFIELD", "d:bf2", "SET", "u8", "0", "255"),
    ("BITFIELD", "d:bf2", "OVERFLOW", "SAT", "INCRBY", "u8", "0", "10"),
    ("BITFIELD", "d:bf2", "OVERFLOW", "FAIL", "INCRBY", "u8", "0", "10"),
    ("BITFIELD", "d:bf2", "SET", "u64", "0", "1"),
    ("ZINTERCARD", "2", "d:z", "d:z", "LIMIT", "2"),
    ("ZADD", "d:zpop", "1", "a", "2", "b"),
    ("ZMPOP", "1", "d:zpop", "MIN"),
    ("ZADD", "d:zpop", "1", "a", "2", "b"),
    ("ZMPOP", "1", "d:zpop", "MIN", "COUNT", "2"),
    ("RPUSH", "d:sortm", "a", "10", "2"),
    ("SORT", "d:sortm"),
    ("SORT", "d:sortm", "ALPHA"),
    ("SET", "d:gex", "v"),
    ("GETEX", "d:gex", "EX", "10", "PERSIST"),
    ("OBJECT", "ENCODING", "d:missing_obj"),
    ("OBJECT", "FREQ", "d:gex"),
    ("LPOP", "d:missing_list", "0"),
    ("RPOP", "d:missing_list", "0"),
    ("SPOP", "d:missing_set", "0"),
    ("SPOP", "d:missing_set"),
    ("BLPOP", "d:missing_list", "0.01"),
    ("BRPOPLPUSH", "d:missing_list", "d:missing_dst", "0.01"),
    ("HSET", "d:hbad", "f", "abc"),
    ("HINCRBY", "d:hbad", "f", "1"),
    ("HINCRBY", "d:hbad", "f", "x"),
    ("XGROUP", "CREATE", "d:x2", "g", "0", "MKSTREAM"),
    ("XGROUP", "CREATE", "d:x2", "g", "0"),
    ("XACK", "d:x2", "g", "1-0"),
    ("XADD", "d:x2", "1-1", "f", "v"),
    ("XSETID", "d:x2", "0-0"),
    # Follow-up audit semantics and exact error formats.
    ("BITFIELD", "d:bfr", "SET", "u8", "0", "255"),
    ("BITFIELD_RO", "d:bfr", "SET", "u8", "0", "1"),
    ("BITFIELD_RO", "d:bfr", "INCRBY", "u8", "0", "5"),
    ("BITFIELD_RO", "d:bfr", "GET", "u8", "0"),
    ("RPUSH", "d:srl", "3", "1", "2"),
    ("SORT_RO", "d:srl", "STORE", "d:srdst"),
    ("EXISTS", "d:srdst"),
    ("SET", "d:mtx", "old"),
    ("MULTI",),
    ("SELECT", "1"),
    ("SET", "d:mtx", "new"),
    ("SELECT", "0"),
    ("EXEC",),
    ("GET", "d:mtx"),
    ("SELECT", "1"),
    ("GET", "d:mtx"),
    ("SELECT", "0"),
    ("SET", "d:wmulti", "old"),
    ("MULTI",),
    ("WATCH", "d:wmulti"),
    ("SET", "d:wmulti", "2"),
    ("EXEC",),
    ("GET", "d:wmulti"),
    ("EXPIRE", "d:nope", "100", "BAD"),
    ("EXPIRE", "d:nope", "100", "NX", "XX"),
    ("EXPIRE", "d:nope", "100", "GT", "LT"),
    ("EXPIRE", "d:nope", "abc"),
    ("GETEX", "d:missing_gex", "EX", "0"),
    ("GETEX", "d:missing_gex", "EX", "abc"),
    ("GETEX", "d:missing_gex", "PERSIST", "EX", "10"),
    ("SET", "d:gexk", "v"),
    ("GETEX", "d:gexk", "EX", "0"),
    ("BITPOS", "d:no_bitpos", "0"),
    ("RPUSH", "d:lposl", "a", "b", "a"),
    ("LPOS", "d:lposl", "a", "COUNT", "-1"),
    ("LPOS", "d:lposl", "a", "MAXLEN", "-1"),
    ("ZADD", "d:zsrc", "1", "a", "2", "b", "3", "c"),
    ("ZRANGESTORE", "d:zdst", "d:zsrc", "+inf", "-inf", "BYSCORE", "REV", "LIMIT", "0", "2"),
    ("ZRANGE", "d:zdst", "0", "-1", "WITHSCORES"),
    ("SET", "d:intenc", "123"),
    ("OBJECT", "ENCODING", "d:intenc"),
    ("SET", "d:bigenc", "123456789012345678901234567890123456789012345"),
    ("OBJECT", "ENCODING", "d:bigenc"),
    ("SET", "d:smallenc", "abc"),
    ("OBJECT", "ENCODING", "d:smallenc"),
    ("SCAN", "abc"),
    ("CLIENT", "REPLY", "BAD"),
    ("CLIENT", "REPLY", "ON"),
    ("CLIENT", "CACHING", "YES"),
    ("CLIENT", "TRACKING", "ON"),
    ("CLIENT", "CACHING", "YES"),
    ("CLIENT", "TRACKING", "ON", "OPTIN"),
    ("CLIENT", "CACHING", "YES"),
    ("CLIENT", "TRACKING", "OFF"),
    ("PSETEX", "d:pkbad", "0", "v"),
    ("GETBIT", "d:pkbad", "abc"),
    ("GETBIT", "d:pkbad", "-1"),
    ("ZADD", "d:zneg", "1", "m"),
    ("ZUNIONSTORE", "d:zdst", "-1", "d:zneg"),
    ("GEOADD", "d:geon", "200", "100", "x"),
    ("GEOADD", "d:geon", "abc", "1", "x"),
    ("XADD", "d:xaudit", "1-1", "f", "v"),
    ("XADD", "d:xaudit", "1-2", "f", "v"),
    ("XGROUP", "CREATE", "d:xaudit", "g", "0"),
    ("XGROUP", "CREATE", "d:xaudit", "g", "0"),
    ("XACK", "d:xaudit", "g", "1-0"),
    ("XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "d:xaudit", ">"),
    ("XINFO", "GROUPS", "d:xaudit"),
    ("XREADGROUP", "GROUP", "nog", "c", "STREAMS", "d:xaudit", ">"),
    ("XPENDING", "d:nokey", "g"),
    ("XCLAIM", "d:nokey", "g", "c", "0", "1-0"),
    ("XAUTOCLAIM", "d:nokey", "g", "c", "0", "0-0"),
    ("XGROUP", "SETID", "d:no_xgroup_key", "g", "0"),
    ("COMMAND", "GETKEYSANDFLAGS", "GET", "a"),
    ("COMMAND", "GETKEYSANDFLAGS", "SET", "k", "v"),
    ("ACL", "CAT"),
    ("ACL", "CAT", "nosuch"),
    ("ACL", "GETUSER", "default"),
]


def _run_sequence(r, proto):
    # Start from a clean DB and a clean name on each server.
    r.cmd("FLUSHALL")
    if proto == 3:
        hello = r.cmd("HELLO", "3")
        assert hello[0] == "%", hello
    r.cmd("CLIENT", "SETNAME", "")
    out = []
    for cmd in DIFF_SCRIPT:
        res = r.cmd(*cmd)
        out.append((cmd, res))
    return out


def differential_checks(yasql_port):
    proc, real_port = _start_redis()
    try:
        for proto in (2, 3):
            ry = Resp(yasql_port)
            rr = Resp(real_port)
            try:
                a = _run_sequence(ry, proto)
                b = _run_sequence(rr, proto)
                for (cmd, av), (_cmd2, bv) in zip(a, b):
                    if cmd[0].upper() in ("PFCOUNT",):
                        # HLL uses a different hash/estimator but must stay accurate.
                        assert abs(int(av[1]) - int(bv[1])) <= 2, (proto, cmd, av, bv)
                        continue
                    ca = _pair_list(cmd, av)
                    cb = _pair_list(cmd, bv)
                    if ca is None:
                        continue
                    assert ca == cb, f"RESP{proto} {cmd}: yasql={av!r} redis={bv!r}"
            finally:
                ry.close()
                rr.close()
        # WATCH modify-then-restore must abort on both servers.
        for port in (yasql_port, real_port):
            r = Resp(port)
            w = Resp(port)
            try:
                r.cmd("FLUSHALL")
                assert r.cmd("SET", "d:watch", "orig") == ("+", "OK")
                assert w.cmd("WATCH", "d:watch") == ("+", "OK")
                assert r.cmd("SET", "d:watch", "tmp") == ("+", "OK")
                assert r.cmd("SET", "d:watch", "orig") == ("+", "OK")
                assert w.cmd("MULTI") == ("+", "OK")
                assert w.cmd("SET", "d:watch", "new") == ("+", "QUEUED")
                assert w.cmd("EXEC") == ("*", None)
            finally:
                r.close()
                w.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
