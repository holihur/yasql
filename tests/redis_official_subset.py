"""Client-observable subset adapted from Redis 8.0.0 official test groups.

Source baseline: redis/redis tag 8.0.0 (commit
e91a340e241cf0abe3c6a0c254214fbe4aa1d95f), tests/unit/type/*.tcl,
tests/unit/expire.tcl, tests/unit/script.tcl, tests/unit/multi.tcl and
tests/unit/protocol.tcl.  The assertions are re-expressed over raw RESP so
the same subset can run against yasql without copying upstream Tcl sources.
"""
from pg_redis_interop import Resp


def _ok(r, *args):
    res = r.cmd(*args)
    assert res == ("+", "OK"), (args, res)


def _int(r, *args):
    res = r.cmd(*args)
    assert res[0] == ":", (args, res)
    return int(res[1])


def official_subset_checks(rp):
    r = Resp(rp)
    try:
        _ok(r, "FLUSHALL")

        # tests/unit/type/string.tcl
        _ok(r, "SET", "os:s", "Hello")
        assert _int(r, "APPEND", "os:s", " World") == 11
        assert r.cmd("GETRANGE", "os:s", "0", "4") == ("$", b"Hello")
        assert _int(r, "SETRANGE", "os:s", "6", "Redis") == 11
        assert r.cmd("GET", "os:s") == ("$", b"Hello Redis")
        _ok(r, "SET", "os:n", "10")
        assert _int(r, "INCR", "os:n") == 11 and _int(r, "INCRBY", "os:n", "4") == 15
        assert _int(r, "MSETNX", "os:m1", "a", "os:m2", "b") == 1
        assert _int(r, "MSETNX", "os:m2", "x", "os:m3", "y") == 0
        assert r.cmd("GET", "os:m3") == ("$", None)

        # tests/unit/type/hash.tcl
        assert _int(r, "HSET", "os:h", "f1", "v1", "f2", "2") == 2
        assert r.cmd("HGET", "os:h", "f1") == ("$", b"v1")
        assert _int(r, "HINCRBY", "os:h", "f2", "3") == 5
        assert _int(r, "HDEL", "os:h", "f1") == 1
        assert _int(r, "HLEN", "os:h") == 1

        # tests/unit/type/list.tcl
        assert _int(r, "RPUSH", "os:l", "a", "b", "c") == 3
        assert _int(r, "LPUSH", "os:l", "z") == 4
        assert r.cmd("LRANGE", "os:l", "0", "-1") == (
            "*", [("$", b"z"), ("$", b"a"), ("$", b"b"), ("$", b"c")]
        )
        assert r.cmd("LPOP", "os:l") == ("$", b"z")
        _ok(r, "LTRIM", "os:l", "0", "1")
        assert r.cmd("LRANGE", "os:l", "0", "-1") == ("*", [("$", b"a"), ("$", b"b")])

        # tests/unit/type/set.tcl
        assert _int(r, "SADD", "os:s1", "a", "b", "c") == 3
        assert _int(r, "SADD", "os:s2", "b", "c", "d") == 3
        assert {x[1] for x in r.cmd("SINTER", "os:s1", "os:s2")[1]} == {b"b", b"c"}
        assert _int(r, "SISMEMBER", "os:s1", "a") == 1
        assert _int(r, "SMOVE", "os:s1", "os:s2", "a") == 1
        assert _int(r, "SREM", "os:s2", "d") == 1

        # tests/unit/type/zset.tcl
        assert _int(r, "ZADD", "os:z", "1", "a", "2", "b", "3", "c") == 3
        assert r.cmd("ZSCORE", "os:z", "b") == ("$", b"2")
        assert r.cmd("ZRANGE", "os:z", "0", "-1") == (
            "*", [("$", b"a"), ("$", b"b"), ("$", b"c")]
        )
        assert r.cmd("ZRANGEBYSCORE", "os:z", "1", "2") == ("*", [("$", b"a"), ("$", b"b")])
        assert r.cmd("ZINCRBY", "os:z", "2", "a") == ("$", b"3")
        assert r.cmd("ZPOPMIN", "os:z") == ("*", [("$", b"b"), ("$", b"2")])

        # tests/unit/type/bitops.tcl
        assert _int(r, "SETBIT", "os:b", "7", "1") == 0
        assert _int(r, "GETBIT", "os:b", "7") == 1
        assert _int(r, "BITCOUNT", "os:b") == 1
        assert _int(r, "BITOP", "NOT", "os:bn", "os:b") == 1
        assert r.cmd("GET", "os:bn") == ("$", b"\xfe")
        assert r.cmd("BITFIELD", "os:bf", "SET", "u8", "0", "255", "GET", "u8", "0") == (
            "*", [(":", "0"), (":", "255")]
        )

        # tests/unit/type/incr.tcl / expire.tcl
        _ok(r, "SET", "os:exp", "v", "PX", "60")
        assert _int(r, "TTL", "os:exp") >= 0
        assert _int(r, "PERSIST", "os:exp") == 1
        assert _int(r, "TTL", "os:exp") == -1
        assert _int(r, "EXPIRE", "os:exp", "100", "NX") == 1
        assert _int(r, "EXPIRE", "os:exp", "200", "NX") == 0
        assert r.cmd("GETEX", "os:exp", "PERSIST") == ("$", b"v")

        # tests/unit/type/stream.tcl
        assert r.cmd("XADD", "os:st", "1-1", "f", "v") == ("$", b"1-1")
        assert r.cmd("XADD", "os:st", "1-2", "f", "v2") == ("$", b"1-2")
        assert _int(r, "XLEN", "os:st") == 2
        assert r.cmd("XRANGE", "os:st", "-", "+")[0] == "*"
        _ok(r, "XGROUP", "CREATE", "os:st", "g", "0")
        assert r.cmd("XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "os:st", ">")[0] == "*"
        assert _int(r, "XACK", "os:st", "g", "1-1") == 1

        # tests/unit/multi.tcl
        _ok(r, "SET", "os:tx", "1")
        _ok(r, "MULTI")
        assert r.cmd("INCR", "os:tx") == ("+", "QUEUED")
        assert r.cmd("INCR", "os:tx") == ("+", "QUEUED")
        assert r.cmd("EXEC") == ("*", [(":", "2"), (":", "3")])
        _ok(r, "WATCH", "os:tx")
        _ok(r, "SET", "os:tx", "9")
        _ok(r, "SET", "os:tx", "3")
        _ok(r, "MULTI")
        assert r.cmd("GET", "os:tx") == ("+", "QUEUED")
        assert r.cmd("EXEC") == ("*", None)

        # tests/unit/script.tcl
        assert r.cmd("EVAL", "return cjson.encode({1,2,3})", "0") == ("$", b"[1,2,3]")
        assert r.cmd("EVAL", "return bit.bxor(5,3)", "0") == (":", "6")
        assert r.cmd("EVAL", "return redis.status_reply('OK')", "0") == ("+", "OK")
        assert _int(r, "HSET", "os:lh", "a", "1") == 1
        assert r.cmd("EVAL", "return redis.call('HGETALL', KEYS[1])", "1", "os:lh") == (
            "*", [("$", b"a"), ("$", b"1")]
        )
        sha = r.cmd("SCRIPT", "LOAD", "return 1")[1]
        assert r.cmd("EVALSHA", sha, "0") == (":", "1")

        # tests/unit/protocol.tcl - RESP3 aggregate shapes.
        r3 = Resp(rp)
        try:
            assert r3.cmd("HELLO", "3")[0] == "%"
            h = r3.cmd("HGETALL", "os:lh")
            assert h[0] == "%" and h[1][0] == (("$", b"a"), ("$", b"1")), h
            assert _int(r3, "ZADD", "os:z3", "1.5", "m") == 1
            z = r3.cmd("ZRANGE", "os:z3", "0", "-1", "WITHSCORES")
            assert z == ("*", [("*", [("$", b"m"), (",", "1.5")])]), z
        finally:
            r3.close()
        _ok(r, "FLUSHALL")
    finally:
        r.close()
