"""Real RESP regression for Redis core data types and keyspace semantics.

Used by tests/pg_redis_interop.py across memory, wal and wal-fast engines.
"""
from pg_redis_interop import Resp


def b(v):
    return v if isinstance(v, bytes) else str(v).encode()


def cmd_ok(r, *args):
    res = r.cmd(*args)
    assert res == ("+", "OK"), (args, res)
    return res


def cmd_int(r, *args):
    res = r.cmd(*args)
    assert res[0] == ":", (args, res)
    return int(res[1])


def redis_data_checks(rp):
    r = Resp(rp)
    try:
        assert r.cmd("FLUSHALL") == ("+", "OK")

        # ---- strings / bitmaps ----
        assert r.cmd("SET", "s", "v", "EX", "100", "NX") == ("+", "OK")
        assert cmd_int(r, "TTL", "s") > 0
        assert r.cmd("SET", "s", "x", "NX") == ("$", None)
        assert r.cmd("SET", "s", "x", "XX", "GET") == ("$", b"v")
        assert r.cmd("GET", "s") == ("$", b"x")
        cmd_int(r, "EXPIRE", "s", "100")
        assert r.cmd("SET", "s", "v2", "KEEPTTL", "GET") == ("$", b"x")
        assert r.cmd("GET", "s") == ("$", b"v2")
        assert cmd_int(r, "TTL", "s") > 0
        assert cmd_int(r, "PERSIST", "s") == 1
        assert cmd_int(r, "TTL", "s") == -1
        assert cmd_int(r, "APPEND", "s", "!") == 3
        assert cmd_int(r, "STRLEN", "s") == 3
        assert r.cmd("GETRANGE", "s", "0", "1") == ("$", b"v2")
        assert cmd_int(r, "SETRANGE", "s", "1", "X") == 3
        assert r.cmd("GET", "s") == ("$", b"vX!")
        assert r.cmd("GETSET", "s", "old") == ("$", b"vX!")
        assert r.cmd("GETDEL", "s") == ("$", b"old")
        assert r.cmd("GET", "s") == ("$", None)
        assert cmd_int(r, "SETNX", "s", "1") == 1
        assert cmd_ok(r, "SETEX", "s", "100", "abc")
        assert cmd_ok(r, "PSETEX", "p", "100000", "abc")
        assert r.cmd("GETEX", "s", "EX", "200") == ("$", b"abc")
        assert cmd_int(r, "TTL", "s") > 0
        assert r.cmd("GETEX", "s", "PERSIST") == ("$", b"abc")
        assert cmd_int(r, "TTL", "s") == -1
        assert cmd_ok(r, "MSET", "a", "1", "b", "2")
        assert r.cmd("MGET", "a", "b", "nope") == ("*", [("$", b"1"), ("$", b"2"), ("$", None)])
        assert cmd_int(r, "MSETNX", "c", "3", "a", "4") == 0
        assert r.cmd("GET", "c") == ("$", None)
        assert cmd_int(r, "INCR", "ctr") == 1
        assert cmd_int(r, "INCRBY", "ctr", "5") == 6
        assert cmd_int(r, "DECR", "ctr") == 5
        assert cmd_int(r, "DECRBY", "ctr", "2") == 3
        assert r.cmd("INCRBYFLOAT", "f", "1.5") == ("$", b"1.5")
        assert r.cmd("INCRBYFLOAT", "f", "0.25") == ("$", b"1.75")
        assert cmd_int(r, "SETBIT", "bits", "7", "1") == 0
        assert cmd_int(r, "GETBIT", "bits", "7") == 1
        assert cmd_int(r, "BITCOUNT", "bits") == 1
        assert cmd_int(r, "SETBIT", "bits", "0", "1") == 0
        assert cmd_int(r, "BITCOUNT", "bits") == 2
        assert cmd_int(r, "BITPOS", "bits", "1") == 0
        assert cmd_int(r, "BITOP", "OR", "bor", "bits", "missing") == 1
        assert r.cmd("GET", "bor") == ("$", b"\x81")
        bf = r.cmd("BITFIELD", "bf", "SET", "u8", "0", "255", "GET", "u8", "0")
        assert bf == ("*", [(":", "0"), (":", "255")]), bf

        # ---- keyspace ----
        assert cmd_int(r, "EXISTS", "a", "a", "nope") == 2
        assert r.cmd("TYPE", "a") == ("+", "string")
        assert cmd_int(r, "TOUCH", "a", "nope") == 1
        assert cmd_ok(r, "RENAME", "a", "a2")
        assert cmd_int(r, "RENAMENX", "a2", "b") == 0
        assert cmd_int(r, "COPY", "a2", "a3") == 1
        assert r.cmd("GET", "a3") == ("$", b"1")
        d = r.cmd("DUMP", "a2")
        assert d[0] == "$" and d[1]
        assert r.cmd("RESTORE", "a4", "0", d[1]) == ("+", "OK")
        assert r.cmd("GET", "a4") == ("$", b"1")
        assert r.cmd("OBJECT", "ENCODING", "a2") == ("$", b"embstr")
        assert r.cmd("RANDOMKEY")[0] == "$"
        assert cmd_int(r, "EXPIRE", "a2", "100", "NX") == 1
        assert cmd_int(r, "EXPIRE", "a2", "200", "NX") == 0
        assert cmd_int(r, "EXPIRE", "a2", "200", "XX") == 1
        assert cmd_int(r, "EXPIRE", "a2", "100", "GT") == 0
        assert cmd_int(r, "EXPIRE", "a2", "300", "GT") == 1
        assert cmd_int(r, "PERSIST", "a2") == 1
        assert r.cmd("RENAME", "a2", "a") == ("+", "OK")
        assert r.cmd("FLUSHDB") == ("+", "OK")
        for i in range(30):
            cmd_ok(r, "SET", f"scan{i}", "x")
        cursor, seen = "0", set()
        while True:
            res = r.cmd("SCAN", cursor, "MATCH", "scan*", "COUNT", "7")
            assert res[0] == "*"
            cursor = res[1][0][1].decode()
            seen.update(x[1] for x in res[1][1][1])
            if cursor == "0":
                break
        assert seen == {f"scan{i}".encode() for i in range(30)}, seen
        assert {x[1] for x in r.cmd("KEYS", "scan1?")[1]} == {f"scan{i}".encode() for i in range(10, 20)}

        # ---- hashes ----
        assert cmd_int(r, "HSET", "h", "f1", "v1", "f2", "2") == 2
        assert cmd_ok(r, "HMSET", "h", "f3", "3")
        assert cmd_int(r, "HSETNX", "h", "f1", "x") == 0
        assert r.cmd("HGET", "h", "f1") == ("$", b"v1")
        assert r.cmd("HMGET", "h", "f1", "f3", "no") == ("*", [("$", b"v1"), ("$", b"3"), ("$", None)])
        assert cmd_int(r, "HLEN", "h") == 3
        assert {x[1] for x in r.cmd("HKEYS", "h")[1]} == {b"f1", b"f2", b"f3"}
        assert {x[1] for x in r.cmd("HVALS", "h")[1]} == {b"v1", b"2", b"3"}
        ha = r.cmd("HGETALL", "h")[1]
        assert {ha[i][1]: ha[i + 1][1] for i in range(0, len(ha), 2)} == {b"f1": b"v1", b"f2": b"2", b"f3": b"3"}
        assert cmd_int(r, "HEXISTS", "h", "f2") == 1
        assert cmd_int(r, "HINCRBY", "h", "f2", "3") == 5
        assert r.cmd("HINCRBYFLOAT", "h", "f2", "0.5") == ("$", b"5.5")
        assert cmd_int(r, "HSTRLEN", "h", "f1") == 2
        hf = r.cmd("HRANDFIELD", "h", "2")
        assert hf[0] == "*" and len(hf[1]) == 2
        hcursor, hfields = "0", set()
        while True:
            res = r.cmd("HSCAN", "h", hcursor, "COUNT", "2")
            assert res[0] == "*"
            hcursor = res[1][0][1].decode()
            vals = res[1][1][1]
            hfields.update(vals[i][1] for i in range(0, len(vals), 2))
            if hcursor == "0":
                break
        assert hfields == {b"f1", b"f2", b"f3"}
        assert cmd_int(r, "HDEL", "h", "f1", "f3") == 2
        assert cmd_int(r, "HLEN", "h") == 1
        assert r.cmd("HEXPIRE", "h", "100", "FIELDS", "1", "f2") == ("*", [(":", "1")])
        ttls = r.cmd("HTTL", "h", "FIELDS", "1", "f2")
        assert ttls[0] == "*" and int(ttls[1][0][1]) > 0
        assert r.cmd("HTTL", "h", "FIELDS", "1", "nope") == ("*", [(":", "-2")])
        assert r.cmd("HPERSIST", "h", "FIELDS", "1", "f2") == ("*", [(":", "1")])
        # Redis 8 hash field expiry + HSETEX/HGETEX.
        assert r.cmd("HSETEX", "hx", "FNX", "EX", "100", "FIELDS", "2", "a", "1", "b", "2") == (":", "1")
        assert r.cmd("HSETEX", "hx", "FNX", "FIELDS", "1", "a", "9") == (":", "0")
        assert r.cmd("HSETEX", "hx", "FXX", "FIELDS", "1", "missing", "9") == (":", "0")
        assert r.cmd("HGETEX", "hx", "FIELDS", "2", "a", "b") == ("*", [("$", b"1"), ("$", b"2")])
        assert r.cmd("HGETEX", "hx", "PERSIST", "FIELDS", "1", "a") == ("*", [("$", b"1")])
        assert r.cmd("HSET", "hx", "c", "3") == (":", "1")
        assert r.cmd("HEXPIRE", "hx", "100", "FIELDS", "1", "c") == ("*", [(":", "1")])
        assert int(r.cmd("HTTL", "hx", "FIELDS", "1", "c")[1][0][1]) > 0
        assert r.cmd("HGETEX", "hx", "PERSIST", "FIELDS", "1", "c") == ("*", [("$", b"3")])
        assert r.cmd("HTTL", "hx", "FIELDS", "1", "c") == ("*", [(":", "-1")])

        # ---- lists ----
        assert cmd_int(r, "LPUSH", "l", "a") == 1
        assert cmd_int(r, "RPUSH", "l", "b", "c") == 3
        assert cmd_int(r, "LPUSHX", "missing", "x") == 0
        assert cmd_int(r, "RPUSHX", "l", "d") == 4
        assert r.cmd("LRANGE", "l", "0", "-1") == ("*", [("$", b"a"), ("$", b"b"), ("$", b"c"), ("$", b"d")])
        assert r.cmd("LINDEX", "l", "1") == ("$", b"b")
        assert r.cmd("LSET", "l", "1", "B") == ("+", "OK")
        assert cmd_int(r, "LINSERT", "l", "BEFORE", "c", "bc") == 5
        assert cmd_int(r, "LREM", "l", "1", "bc") == 1
        assert cmd_int(r, "LPOS", "l", "c") == 2
        assert r.cmd("LPOP", "l") == ("$", b"a")
        assert r.cmd("RPOP", "l", "2") == ("*", [("$", b"d"), ("$", b"c")])
        assert cmd_int(r, "LLEN", "l") == 1
        assert r.cmd("LMOVE", "l", "l2", "LEFT", "RIGHT") == ("$", b"B")
        assert r.cmd("RPOPLPUSH", "l2", "l") == ("$", b"B")
        lmp = r.cmd("LMPOP", "1", "l", "LEFT")
        assert lmp[0] == "*" and lmp[1][0][1] == b"l" and lmp[1][1][1] == [("$", b"B")]
        assert cmd_int(r, "LPUSH", "triml", "a", "b", "c", "d") == 4
        assert r.cmd("LTRIM", "triml", "1", "2") == ("+", "OK")
        assert r.cmd("LRANGE", "triml", "0", "-1") == ("*", [("$", b"c"), ("$", b"b")])

        # ---- sets ----
        assert cmd_int(r, "SADD", "sa", "a", "b", "c") == 3
        assert cmd_int(r, "SADD", "sb", "b", "c", "d") == 3
        assert cmd_int(r, "SCARD", "sa") == 3
        assert cmd_int(r, "SISMEMBER", "sa", "b") == 1
        assert r.cmd("SMISMEMBER", "sa", "a", "z") == ("*", [(":", "1"), (":", "0")])
        assert {x[1] for x in r.cmd("SMEMBERS", "sa")[1]} == {b"a", b"b", b"c"}
        assert {x[1] for x in r.cmd("SDIFF", "sa", "sb")[1]} == {b"a"}
        assert cmd_int(r, "SDIFFSTORE", "dst", "sa", "sb") == 1
        assert {x[1] for x in r.cmd("SINTER", "sa", "sb")[1]} == {b"b", b"c"}
        assert cmd_int(r, "SINTERCARD", "2", "sa", "sb") == 2
        assert cmd_int(r, "SINTERSTORE", "dst2", "sa", "sb") == 2
        assert {x[1] for x in r.cmd("SUNION", "sa", "sb")[1]} == {b"a", b"b", b"c", b"d"}
        assert cmd_int(r, "SUNIONSTORE", "dst3", "sa", "sb") == 4
        assert cmd_int(r, "SREM", "sa", "a") == 1
        assert cmd_int(r, "SMOVE", "sa", "sb", "b") == 1
        assert cmd_int(r, "SISMEMBER", "sa", "b") == 0
        assert cmd_int(r, "SISMEMBER", "sb", "b") == 1
        assert r.cmd("SPOP", "sa")[0] == "$"
        rand = r.cmd("SRANDMEMBER", "sb", "-5")
        assert rand[0] == "*" and len(rand[1]) == 5
        sc = "0"
        sseen = set()
        while True:
            res = r.cmd("SSCAN", "sb", sc, "COUNT", "2")
            sc = res[1][0][1].decode()
            sseen.update(x[1] for x in res[1][1][1])
            if sc == "0":
                break
        assert sseen == {x[1] for x in r.cmd("SMEMBERS", "sb")[1]}

        # ---- sorted sets ----
        assert cmd_int(r, "ZADD", "z", "1", "a", "2", "b", "3", "c") == 3
        assert cmd_int(r, "ZADD", "z", "NX", "9", "a") == 0
        assert cmd_int(r, "ZADD", "z", "XX", "CH", "4", "a") == 1
        assert r.cmd("ZSCORE", "z", "a") == ("$", b"4")
        assert r.cmd("ZMSCORE", "z", "a", "nope") == ("*", [("$", b"4"), ("$", None)])
        assert cmd_int(r, "ZCARD", "z") == 3
        assert cmd_int(r, "ZCOUNT", "z", "2", "4") == 3
        assert r.cmd("ZRANGE", "z", "0", "-1", "WITHSCORES") == (
            "*", [("$", b"b"), ("$", b"2"), ("$", b"c"), ("$", b"3"), ("$", b"a"), ("$", b"4")]
        )
        assert r.cmd("ZREVRANGE", "z", "0", "1") == ("*", [("$", b"a"), ("$", b"c")])
        assert r.cmd("ZRANGEBYSCORE", "z", "2", "3", "WITHSCORES") == (
            "*", [("$", b"b"), ("$", b"2"), ("$", b"c"), ("$", b"3")]
        )
        assert r.cmd("ZRANGEBYSCORE", "z", "(2", "+inf", "LIMIT", "0", "1") == ("*", [("$", b"c")])
        assert cmd_int(r, "ZRANK", "z", "c") == 1
        assert cmd_int(r, "ZREVRANK", "z", "c") == 1
        cmd_int(r, "ZADD", "lexz", "0", "a", "0", "b", "0", "c")
        assert r.cmd("ZRANGEBYLEX", "lexz", "[a", "(c") == ("*", [("$", b"a"), ("$", b"b")])
        assert cmd_int(r, "ZLEXCOUNT", "lexz", "[a", "[c") == 3
        assert r.cmd("ZINCRBY", "z", "0.5", "b") == ("$", b"2.5")
        assert r.cmd("ZADD", "z", "INCR", "0.5", "b") == ("$", b"3")
        assert cmd_int(r, "ZREM", "z", "nope") == 0
        cmd_int(r, "ZADD", "z2", "5", "a", "6", "d")
        assert r.cmd("ZUNION", "2", "z", "z2", "WITHSCORES")[0] == "*"
        assert cmd_int(r, "ZUNIONSTORE", "zu", "2", "z", "z2") == 4
        assert cmd_int(r, "ZINTERSTORE", "zi", "2", "z", "z2") == 1
        assert cmd_int(r, "ZINTERCARD", "2", "z", "z2") == 1
        assert cmd_int(r, "ZDIFFSTORE", "zd", "2", "z", "z2") == 2
        assert r.cmd("ZRANGESTORE", "zrs", "z", "0", "-1") == (":", "3")
        assert r.cmd("ZPOPMIN", "z", "1")[0] == "*"
        assert r.cmd("ZRANDMEMBER", "z", "2")[0] == "*"
        zc = "0"
        zseen = set()
        while True:
            res = r.cmd("ZSCAN", "z", zc, "COUNT", "2")
            zc = res[1][0][1].decode()
            vals = res[1][1][1]
            for i in range(0, len(vals), 2):
                zseen.add(vals[i][1])
            if zc == "0":
                break
        assert zseen == {x[1] for x in r.cmd("ZRANGE", "z", "0", "-1")[1]}

        # ---- geo / HLL ----
        assert cmd_int(r, "GEOADD", "geo", "13.361389", "38.115556", "Palermo") == 1
        assert cmd_int(r, "GEOADD", "geo", "15.087269", "37.502669", "Catania") == 1
        pos = r.cmd("GEOPOS", "geo", "Palermo", "nope")
        assert pos[0] == "*" and len(pos[1]) == 2 and pos[1][1] == ("*", None)
        assert abs(float(pos[1][0][1][0][1]) - 13.361389) < 0.001
        dist = float(r.cmd("GEODIST", "geo", "Palermo", "Catania", "km")[1])
        assert 166 < dist < 167, dist
        assert r.cmd("GEOHASH", "geo", "Palermo")[1][0][1] == b"sqc8b49rny0"
        gs = r.cmd("GEOSEARCH", "geo", "FROMMEMBER", "Palermo", "BYRADIUS", "200", "km", "ASC", "WITHDIST")
        assert gs[0] == "*" and len(gs[1]) == 2 and gs[1][0][1][0][1] == b"Palermo"
        assert cmd_int(r, "GEOSEARCHSTORE", "geodst", "geo", "FROMLONLAT", "15.087269", "37.502669", "BYRADIUS", "200", "km") == 2
        assert cmd_int(r, "PFADD", "hll", "a", "b", "c") == 1
        assert cmd_int(r, "PFCOUNT", "hll") == 3
        assert cmd_int(r, "PFADD", "hll", "d") == 1
        assert cmd_int(r, "PFADD", "hll", "d") == 0
        assert cmd_int(r, "PFADD", "hll2", "x", "y") == 1
        assert cmd_ok(r, "PFMERGE", "hll3", "hll", "hll2")
        assert cmd_int(r, "PFCOUNT", "hll3") == 6

        # ---- streams ----
        e1 = r.cmd("XADD", "st", "1-1", "f", "v")
        assert e1 == ("$", b"1-1"), e1
        e2 = r.cmd("XADD", "st", "1-2", "f", "v2")
        assert e2 == ("$", b"1-2"), e2
        assert cmd_int(r, "XLEN", "st") == 2
        xr = r.cmd("XRANGE", "st", "-", "+")
        assert xr[0] == "*" and len(xr[1]) == 2
        assert r.cmd("XREVRANGE", "st", "+", "-", "COUNT", "1")[1][0][1][0][1] == b"1-2"
        assert cmd_int(r, "XDEL", "st", "1-1") == 1
        assert cmd_int(r, "XLEN", "st") == 1
        assert cmd_int(r, "XTRIM", "st", "MAXLEN", "1") == 0
        assert cmd_ok(r, "XGROUP", "CREATE", "st", "g", "0", "MKSTREAM")
        xg = r.cmd("XREADGROUP", "GROUP", "g", "c", "COUNT", "10", "STREAMS", "st", ">")
        assert xg[0] == "*" and len(xg[1]) == 1, xg
        assert r.cmd("XPENDING", "st", "g")[1][0] == (":", "1")
        assert cmd_int(r, "XACK", "st", "g", "1-2") == 1
        assert r.cmd("XPENDING", "st", "g")[1][0] == (":", "0")
        assert r.cmd("XINFO", "STREAM", "st")[0] == "*"

        cmd_ok(r, "SET", "persist", "yes")
        # Mark representative keys of every data type for post-kill-9 checks.
        cmd_ok(r, "SET", "p_str", "persisted")
        cmd_int(r, "HSET", "p_hash", "field", "value")
        cmd_int(r, "RPUSH", "p_list", "one", "two")
        cmd_int(r, "SADD", "p_set", "x", "y")
        cmd_int(r, "ZADD", "p_zset", "1.5", "m")
        cmd_int(r, "GEOADD", "p_geo", "13.361389", "38.115556", "Palermo")
        cmd_int(r, "PFADD", "p_hll", "a", "b")
        r.cmd("XADD", "p_stream", "1-1", "f", "v")
    finally:
        r.close()


def redis_verify_persist(rp):
    r = Resp(rp)
    try:
        assert r.cmd("GET", "persist") == ("$", b"yes")
        assert r.cmd("GET", "p_str") == ("$", b"persisted")
        assert r.cmd("HGET", "p_hash", "field") == ("$", b"value")
        assert r.cmd("LRANGE", "p_list", "0", "-1") == ("*", [("$", b"one"), ("$", b"two")])
        assert {x[1] for x in r.cmd("SMEMBERS", "p_set")[1]} == {b"x", b"y"}
        assert r.cmd("ZSCORE", "p_zset", "m") == ("$", b"1.5")
        assert abs(float(r.cmd("GEOPOS", "p_geo", "Palermo")[1][0][1][0][1]) - 13.361389) < 0.001
        assert cmd_int(r, "PFCOUNT", "p_hll") == 2
        assert r.cmd("XLEN", "p_stream") == (":", "1")
    finally:
        r.close()
