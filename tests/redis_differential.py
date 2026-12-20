"""Protocol/value differential against a real local redis-server.

Starts a throwaway redis-server (the Docker/test image ships Redis 7.x, whose
RESP2/RESP3 core reply shapes match Redis 8.0 for these commands) and compares
the yasql RESP server's replies command-by-command for both RESP2 and RESP3.
"""
import os
import pathlib
import shutil
import subprocess
import time

from pg_redis_interop import Resp, free_port, wait_ports


def _redis_binary():
    for cand in (os.environ.get("REDIS8_SERVER"), "/tmp/redis8-src/src/redis-server", shutil.which("redis-server")):
        if cand and pathlib.Path(cand).exists():
            return cand
    raise RuntimeError("redis-server is required for the Redis protocol differential gate")


def _redis_major(binary):
    out = subprocess.run([binary, "--version"], text=True, capture_output=True).stdout
    for tok in out.split():
        if tok.startswith("v="):
            try:
                return int(tok[2:].split(".")[0])
            except ValueError:
                pass
    return 0


def _start_redis():
    binary = _redis_binary()
    port = free_port()
    proc = subprocess.Popen(
        [binary, "--port", str(port), "--save", "", "--appendonly", "no", "--daemonize", "no"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_ports([port], proc)
    except Exception:
        proc.kill()
        raise
    return proc, port, _redis_major(binary)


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
    # Latest audit cases: strict parsing, exact errors, LCS, XINFO/expiry,
    # CLIENT validation and Lua/FUNCTION metadata/semantics.
    ("MSET", "lc1", "ohmytext", "lc2", "mynewtext"),
    ("LCS", "lc1", "lc2", "IDX"),
    ("LCS", "lc1", "lc2", "IDX", "WITHMATCHLEN"),
    ("LCS", "lc1", "lc2", "IDX", "MINMATCHLEN", "4"),
    ("LCS", "lc1", "lc2", "IDX", "BAD"),
    ("LCS", "lc1", "lc2", "IDX", "LEN"),
    ("RPUSH", "d:ist", "a", "b"),
    ("LPOP", "d:ist", "02"),
    ("LPOP", "d:ist", "+2"),
    ("SADD", "d:isset", "m"),
    ("SPOP", "d:isset", "01"),
    ("SET", "d:ik", "v"),
    ("EXPIRE", "d:ik", "+100"),
    ("EXPIRE", "d:ik", "0100"),
    ("INCRBY", "d:ic", "02"),
    ("SETRANGE", "d:ik", "+1", "x"),
    ("GETRANGE", "d:ik", "00", "1"),
    ("SETBIT", "d:ik", "+7", "1"),
    ("GETBIT", "d:ik", "07"),
    ("SELECT", "+0"),
    ("SELECT", "00"),
    ("SET", "d:ik", "v", "EX", "+10"),
    ("SET", "d:ik", "v", "EX", "010"),
    ("HSET", "d:ih", "f", "1"),
    ("HINCRBY", "d:ih", "f", "01"),
    ("ZADD", "d:iz", "1", "m"),
    ("ZRANGE", "d:iz", "+0", "-1"),
    ("SWAPDB", "0", "bad"),
    ("SWAPDB", "0", "16"),
    ("XADD", "d:sx0", "0-0", "f", "v"),
    ("ZADD", "d:iz", "NX", "XX", "1", "d"),
    ("ZADD", "d:iz", "NaN", "m"),
    ("HINCRBYFLOAT", "d:ih", "f", "nan"),
    ("SET", "d:ek", "v", "PXAT", "9999999999999"),
    ("EXPIRETIME", "d:ek"),
    ("PEXPIRETIME", "d:ek"),
    ("DEL", "d:sxg"),
    ("XADD", "d:sxg", "1-0", "f", "v"),
    ("XGROUP", "CREATE", "d:sxg", "g", "$"),
    ("XINFO", "GROUPS", "d:sxg"),
    ("CLIENT", "KILL", "ID", "99999"),
    ("CLIENT", "KILL", "BAD"),
    ("CLIENT", "KILL", "ID", "abc"),
    ("CLIENT", "NO-EVICT", "bad"),
    ("CLIENT", "TRACKING", "ON", "REDIRECT", "999"),
    ("CLIENT", "TRACKINGINFO"),
    ("CLIENT", "TRACKING", "ON"),
    ("CLIENT", "TRACKINGINFO"),
    ("CLIENT", "TRACKING", "OFF"),
    ("SCRIPT", "DEBUG", "BAD"),
    ("SCRIPT", "LOAD", "bad lua"),
    ("EVAL", "return redis.error_reply('custom')", "0"),
    ("EVAL", "return redis.error_reply('custom bad')", "0"),
    ("EVAL", "return redis.call('GET')", "0"),
    ("EVAL", "return redis.pcall('GET')", "0"),
    ("FUNCTION", "FLUSH"),
    ("FUNCTION", "LOAD", "#!lua name=badflags\nredis.register_function{function_name='x', callback=function() return 1 end, flags={'bogus'}}"),
    ("FUNCTION", "LOAD", "#!lua name=badfn\nredis.register_function{function_name='x', callback=function() return 1 end, flags={'no-writes','write'}}"),
    ("FUNCTION", "LOAD", "no"),
    ("FUNCTION", "LOAD", "#!lua bad"),
    ("FUNCTION", "LOAD", "#!lua name=bad lib\nredis.register_function('f', function() end)"),
    ("FUNCTION", "LIST", "BAD"),
    ("FUNCTION", "DELETE", "missing"),
    ("FCALL", "missing", "bad"),
    ("FUNCTION", "LOAD", "#!lua name=roaud\nredis.register_function{function_name='w', callback=function(keys,args) return redis.call('set', keys[1], 'v') end, flags={'no-writes'}}"),
    ("FCALL", "w", "1", "d:rokey"),
    ("GET", "d:rokey"),
    ("FCALL_RO", "w", "1", "d:rokey"),
    ("HSET", "d:lh2", "a", "1", "b", "2"),
    ("EVAL", "redis.setresp(3); local r=redis.call('HGETALL', KEYS[1]); return tostring(r.map.a)..':'..tostring(r['a'])", "1", "d:lh2"),
    ("FUNCTION", "FLUSH"),
    ("SET", "d:acl:other", "secret"),
    ("SET", "d:acl:allowed", "yes"),
    ("ACL", "SETUSER", "dlim", "reset", "on", ">pw", "+get", "~d:acl:allowed"),
    ("AUTH", "dlim", "pw"),
    ("GET", "d:acl:other"),
    ("GET", "d:acl:allowed"),
    ("SET", "d:acl:allowed", "x"),
    ("PING",),
    ("INFO",),
]

LATEST_SCRIPT = [
    ("PING",),
    ("PING", "a"),
    ("PING", "a", "b"),
    ("HELLO", "2", "x"),
    ("AUTH", "default", "anything"),
    ("AUTH", "default", ""),
    ("SCAN", "-1"),
    ("SCAN", "+1"),
    ("SCAN", "abc"),
    ("ZADD", "lz", "GT", "LT", "1", "m"),
    ("ZADD", "lz", "NX", "GT", "1", "m"),
    ("COMMAND", "LIST", "FILTERBY", "BAD", "x"),
    ("PFADD", "lpf"),
    ("PFADD", "lpf"),
    ("GEOADD", "lg", "13.361389", "38.115556", "Palermo"),
    ("GEOPOS", "lg", "Palermo"),
    ("HSET", "lh8", "f1", "v1", "f2", "v2"),
    ("HSETEX", "lh8", "EX", "0", "FIELDS", "1", "f0", "v0"),
    ("HGETALL", "lh8"),
    ("HSETEX", "lh8", "EX", "100", "KEEPTTL", "FIELDS", "1", "f1", "x"),
    ("HGETEX", "lh8", "EX", "100", "PERSIST", "FIELDS", "1", "f1"),
    ("HGETEX", "lh8", "EX", "0", "FIELDS", "1", "f1"),
    ("HGETALL", "lh8"),
    ("HEXPIRE", "lh8", "-1", "FIELDS", "1", "f2"),
    ("HEXPIRE", "lh8", "10", "NX", "XX", "FIELDS", "1", "f2"),
    ("HEXPIRE", "lh8", "0", "FIELDS", "1", "f2"),
    ("HGETALL", "lh8"),
    ("HSET", "lh8", "f", "v"),
    ("HGETEX", "lh8", "EX", "0", "FIELDS", "1", "f"),
    ("EXISTS", "lh8"),
    ("EVAL", "return redis.call('PUBSUB','CHANNELS')", "0"),
    ("EVAL", "return foo", "0"),
    ("EVAL", "return redis.REPL_NONE", "0"),
    ("EVAL", "return redis.REPL_ALL", "0"),
    ("FUNCTION", "FLUSH"),
    ("FUNCTION", "LOAD", ""),
    ("FUNCTION", "LOAD", "#!notlua name=x\nreturn 1"),
    ("FUNCTION", "LOAD", "#!lua\nredis.register_function('f', function() end)"),
    ("FUNCTION", "LOAD", "#!lua name=x\nredis.register_function('f', function() end, 'extra')"),
    ("FUNCTION", "LOAD", "#!lua name=x\nredis.register_function('f')"),
    ("FUNCTION", "LOAD", "#!lua name=x\nredis.register_function()"),
    ("FUNCTION", "LOAD", "#!lua name=lib\nredis.register_function('ro', function() return 1 end)"),
    ("FCALL", "ro", "bad"),
    ("FCALL", "ro", "-1"),
    ("FCALL_RO", "ro", "bad"),
    ("FCALL_RO", "ro", "0"),
    ("ACL", "SETUSER", "uall", "on", "nopass", "~*", "+@all"),
    ("ACL", "GETUSER", "uall"),
    ("ACL", "SETUSER", "chuser", "on", "nopass", "+subscribe", "~*", "&allowed"),
    ("ACL", "DRYRUN", "chuser", "SUBSCRIBE", "sport"),
    ("ACL", "DRYRUN", "chuser", "SUBSCRIBE", "allowed"),
    ("ACL", "DRYRUN", "chuser", "GET", "k"),
    ("ACL", "DRYRUN", "chuser", "NOPE"),
    ("ACL", "DRYRUN", "chuser", "GET"),
    ("CLIENT", "HELP"),
    ("COMMAND", "HELP"),
    ("ACL", "HELP"),
    ("PUBSUB", "HELP"),
    ("CONFIG", "HELP"),
    ("FUNCTION", "HELP"),
    ("SCRIPT", "HELP"),
    ("XINFO", "HELP"),
    ("XGROUP", "HELP"),
    ("OBJECT", "HELP"),
    ("HSET", "d:eh", "f", "v"),
    ("HDEL", "d:eh", "f"),
    ("EXISTS", "d:eh"),
    ("TYPE", "d:eh"),
    ("SADD", "d:es", "a"),
    ("SREM", "d:es", "a"),
    ("EXISTS", "d:es"),
    ("RPUSH", "d:el", "a"),
    ("LPOP", "d:el"),
    ("EXISTS", "d:el"),
    ("ZADD", "d:ez", "1", "a"),
    ("ZREM", "d:ez", "a"),
    ("EXISTS", "d:ez"),
    ("DEL", "d:sh"),
    ("XADD", "d:sh", "1-0", "f", "v"),
    ("XGROUP", "CREATE", "d:sh", "g", "0"),
    ("XREADGROUP", "GROUP", "g", "c", "STREAMS", "d:sh", "0"),
    ("XREADGROUP", "GROUP", "g", "c", "STREAMS", "d:sh", ">"),
    ("XTRIM", "d:sh", "MAXLEN", "1", "garbage"),
    ("XTRIM", "d:sh", "MAXLEN", "1", "LIMIT", "1"),
    ("XADD", "d:sx", "MAXLEN", "2", "LIMIT", "1", "*", "f", "v"),
    ("ZADD", "d:zr", "1", "m"),
    ("ZRANK", "d:zr", "missing", "WITHSCORE"),
    ("ZREVRANK", "d:zr", "missing", "WITHSCORE"),
    ("GEOADD", "d:geo", "13.361389", "38.115556", "Palermo"),
    ("GEOSEARCH", "d:geo", "FROMLONLAT", "13", "38", "BYRADIUS", "200", "km", "ASC", "WITHCOORD"),
    ("PFADD", "d:pf1", "a"),
    ("PFDEBUG", "ENCODING", "d:pf1"),
    ("PFDEBUG", "BOGUS", "d:pf1"),
    ("SET", "d:sv", "v", "EX", "10", "PX", "20"),
    ("SET", "d:sg", "Hello World"),
    ("GETRANGE", "d:sg", "0", "-200"),
    ("SET", "d:se", ""),
    ("BITPOS", "d:se", "0"),
    ("BITPOS", "d:missing_bit", "0"),
    ("MSET", "d:l1", "ohmytext", "d:l2", "mynewtext"),
    ("LCS", "d:l1", "d:l2"),
    ("LCS", "d:l1", "d:l2", "IDX"),
    ("LCS", "d:l1", "d:l2", "IDX", "WITHMATCHLEN"),
    ("ZDIFF", "2", "d:zr", "d:zr", "WEIGHTS", "1", "2"),
    ("ZDIFFSTORE", "d:zd", "2", "d:zr", "d:zr", "AGGREGATE", "SUM"),
    ("SADD", "d:iset", "1", "2", "3"),
    ("RPUSH", "d:ilist", "a", "b"),
    ("OBJECT", "ENCODING", "d:iset"),
    ("OBJECT", "ENCODING", "d:ilist"),
    ("LPOS", "d:ilist", "a", "RANK", "0"),
    ("CONFIG", "SET", "maxmemory", "abc"),
    ("CONFIG", "SET", "maxmemory-policy", "bogus"),
    ("EVAL", "return cjson.encode(function() end)", "0"),
    ("EVAL", "return cjson.encode(1/0)", "0"),
    ("EVAL", "return cjson.encode()", "0"),
    ("SET", "d:dec", "1"),
    ("INCRBYFLOAT", "d:dec", "0.1"),
    ("INCRBYFLOAT", "d:dec", "0.1"),
    ("HINCRBYFLOAT", "d:hhdec", "f", "0.1"),
    ("SET", "d:decx", "3.0"),
    ("INCRBYFLOAT", "d:decx", "1.000000000000000005"),
    ("DEL", "d:spempty"),
    ("XADD", "d:spempty", "1-0", "f", "v"),
    ("XGROUP", "CREATE", "d:spempty", "g", "0"),
    ("XPENDING", "d:spempty", "g"),
    ("GEOADD", "d:geo8", "13", "38", "m"),
    ("GEOSEARCH", "d:geo8", "FROMLONLAT", "13", "38", "BYRADIUS", "-1", "km"),
    ("GEOSEARCH", "d:geo8", "FROMLONLAT", "13", "38", "BYBOX", "-1", "1", "km"),
    ("GEOSEARCH", "d:geo8", "FROMLONLAT", "13", "38", "BYRADIUS", "1", "km", "ANY", "ASC"),
    ("HSETEX", "d:he8", "FIELDS", "3", "a", "1", "b", "2"),
    ("ZADD", "d:lua_z", "0.1", "q"),
    ("EVAL", "return redis.call('ZSCORE', KEYS[1], ARGV[1])", "1", "d:lua_z", "q"),
    ("EVAL", "return redis.call('ZINCRBY', KEYS[1], '2.5', ARGV[1])", "1", "d:lua_z", "m"),
    ("EVAL", "return redis.call('ZMSCORE', KEYS[1], ARGV[1])", "1", "d:lua_z", "m"),
    ("EVAL", "return cjson.encode({redis.call('ZSCORE', KEYS[1], ARGV[1])})", "1", "d:lua_z", "q"),
    ("EVAL", "redis.setresp(3); local s=redis.call('ZSCORE',KEYS[1],ARGV[1]); return type(s)..':'..type(s.double)..':'..tostring(s.double)", "1", "d:lua_z", "q"),
    ("EVAL", "return cjson.null", "0"),
    ("EVAL", "return type(cjson.null)", "0"),
    ("EVAL", "return type(cjson.decode('[null]')[1])", "0"),
    ("EVAL", "return cjson.encode({1.0,2.5,-0.0,1e20,1e-7})", "0"),
    ("EVAL", "return type(os)..':'..type(os.clock)..':'..tostring(os.time)..':'..tostring(os.date)..':'..tostring(os.getenv)", "0"),
    ("EVAL", "return type(module)", "0"),
    ("EVAL", "return type(print)", "0"),
    ("ZADD", "d:fmt_z", "1e-7", "m"),
    ("ZSCORE", "d:fmt_z", "m"),
    ("ZADD", "d:fmt_z", "1e20", "big"),
    ("ZSCORE", "d:fmt_z", "big"),
    ("ZADD", "d:fmt_z", "-0", "z"),
    ("ZSCORE", "d:fmt_z", "z"),
    ("ZRANGE", "d:fmt_z", "0", "-1", "WITHSCORES"),
    ("GEOADD", "d:geo_nan", "13", "38", "m"),
    ("GEOSEARCH", "d:geo_nan", "FROMLONLAT", "13", "38", "BYRADIUS", "nan", "km"),
    ("GEOSEARCH", "d:geo_nan", "FROMLONLAT", "13", "38", "BYRADIUS", "inf", "km"),
    ("GEOADD", "d:geo_ulp", "13.361389", "38.115556", "Palermo"),
    ("GEOSEARCH", "d:geo_ulp", "FROMLONLAT", "13", "38", "BYRADIUS", "200", "km", "ASC", "WITHCOORD"),
    ("HSETEX", "d:hfields", "FIELDS", "-1", "a", "1"),
    ("HGETEX", "d:hfields", "FIELDS", "0", "EX", "10"),
    ("SET", "d:sr_obj", "123"),
    ("SETRANGE", "d:sr_obj", "0", "4"),
    ("OBJECT", "ENCODING", "d:sr_obj"),
    # Latest audit: read-only guards, count validation, Lua stdlib and admin errors.
    ("GEOADD", "d:ro_geo", "13.361389", "38.115556", "Palermo"),
    ("GEORADIUS_RO", "d:ro_geo", "13", "38", "100", "km", "STORE", "d:ro_dst"),
    ("GEORADIUSBYMEMBER_RO", "d:ro_geo", "Palermo", "100", "km", "STOREDIST", "d:ro_dst2"),
    ("RPUSH", "d:lm8", "a", "b"),
    ("LMPOP", "1", "d:lm8", "LEFT", "COUNT", "0"),
    ("LMPOP", "1", "d:lm8", "LEFT", "COUNT", "-1"),
    ("LMPOP", "1", "d:lm8", "LEFT", "COUNT", "x"),
    ("LLEN", "d:lm8"),
    ("ZADD", "d:zm8", "1", "a"),
    ("ZMPOP", "1", "d:zm8", "MIN", "COUNT", "0"),
    ("ZMPOP", "1", "d:zm8", "MIN", "COUNT", "-1"),
    ("ZCARD", "d:zm8"),
    ("BITPOS", "d:missing_bit8", "1"),
    ("EVAL", "return bit.bswap(1)..':'..bit.rol(1,1)..':'..bit.ror(2,1)", "0"),
    ("EVAL", "return struct.size('i4')", "0"),
    ("EVAL", "return tostring(redis.REDIS_VERSION)..':'..tostring(redis.REDIS_VERSION_NUM)", "0"),
    ("EVAL", "return type(redis.breakpoint)..type(redis.debug)", "0"),
    ("EVAL", "return redis.sha1hex(nil)", "0"),
    ("EVAL", "return type(cjson.decode_invalid_numbers)..type(cjson.encode_max_depth)..type(cjson.new)", "0"),
    ("EVAL", "return type(cjson.new().encode)..':'..cjson.encode_number_precision(14)", "0"),
    ("EVAL", "return cjson.encode_number_precision(99)", "0"),
    ("CLIENT", "TRACKING", "OFF"),
    ("CLIENT", "TRACKING", "ON", "OPTIN", "OPTOUT"),
    ("CLIENT", "TRACKING", "ON"),
    ("CLIENT", "TRACKING", "ON", "BCAST"),
    ("CLIENT", "TRACKING", "OFF"),
    ("COMMAND", "GETKEYS", "SORT", "k", "STORE", "dst"),
    ("COMMAND", "GETKEYSANDFLAGS", "SORT", "k", "STORE", "dst"),
    ("COMMAND", "GETKEYS", "PING"),
    ("COMMAND", "GETKEYS", "EVAL", "return 1", "0"),
    ("COMMAND", "GETKEYS", "EVAL", "return 1", "2", "k1"),
    ("ACL", "SETUSER", "d:badhash", "on", "#deadbeef"),
    ("ACL", "SETUSER", "d:badcmd", "on", "+boguscommand"),
    ("ACL", "SETUSER", "d:badcat", "on", "+@boguscat"),
    ("ACL", "SETUSER", "d badname", "on"),
    ("ACL", "SETUSER", "d:rpass", "on", ">pw", "resetpass"),
    ("ACL", "GETUSER", "d:rpass"),
    ("ACL", "DELUSER", "default"),
    ("ACL", "GENPASS", "0"),
    ("ACL", "GENPASS", "abc"),
    ("ACL", "LOG", "BAD"),
    ("ACL", "DELUSER", "d:rpass"),
    ("XADD", "d:xt0", "1-1", "a", "1"),
    ("XTRIM", "d:xt0", "MAXLEN", "0"),
    ("EXISTS", "d:xt0"),
    ("TYPE", "d:xt0"),
    ("XLEN", "d:xt0"),
    ("XGROUP", "DESTROY", "d:missing_xg", "g"),
    ("XGROUP", "SETID", "d:missing_xg", "g", "0"),
    ("SET", "d:ws8", " 1"),
    ("INCRBYFLOAT", "d:ws8", "1"),
    ("HSET", "d:wh8", "f", "1"),
    ("HINCRBYFLOAT", "d:wh8", "f", "inf"),
    ("HSET", "d:wh8", "f", "inf"),
    ("HINCRBYFLOAT", "d:wh8", "f", "1"),
    ("SET", "d:fi8", "inf"),
    ("INCRBYFLOAT", "d:fi8", "1"),
    ("CONFIG", "SET", "databases", "16"),
    ("CONFIG", "SET", "slowlog-max-len", "-1"),
    ("CONFIG", "GET", "list-max-listpack-size"),
    ("CONFIG", "GET", "hash-max-listpack-entries"),
    ("CONFIG", "GET", "zset-max-listpack-value"),
    ("MEMORY", "USAGE", "d:sr_obj", "BOGUS", "0"),
    ("MEMORY", "USAGE", "d:sr_obj", "SAMPLES", "-1"),
    # Ninth audit: long-double inputs, container counts, CLIENT LIST filters, Geo format, WAITAOF, Lua ACL.
    ("DEL", "d:fb9"),
    ("INCRBYFLOAT", "d:fb9", "1e100"),
    ("DEL", "d:fa9"),
    ("INCRBYFLOAT", "d:fa9", "0x10"),
    ("SET", "d:fh9", "0x10"),
    ("INCRBYFLOAT", "d:fh9", "1"),
    ("DEL", "d:f999"),
    ("INCRBYFLOAT", "d:f999", "1e999"),
    ("HSET", "d:h9", "f", "1"),
    ("HINCRBYFLOAT", "d:h9", "f", "0x10"),
    ("DEL", "d:h999"),
    ("HINCRBYFLOAT", "d:h999", "f", "1e999"),
    ("HSET", "d:hs9", "a", "1", "b", "2"),
    ("HSCAN", "d:hs9", "0", "COUNT", "0"),
    ("HSCAN", "d:hs9", "0", "COUNT", "-1"),
    ("SADD", "d:ss9", "a", "b"),
    ("SSCAN", "d:ss9", "0", "COUNT", "0"),
    ("SSCAN", "d:ss9", "0", "COUNT", "-1"),
    ("ZADD", "d:zs9", "1", "a"),
    ("ZSCAN", "d:zs9", "0", "COUNT", "0"),
    ("ZSCAN", "d:zs9", "0", "COUNT", "-1"),
    ("ZADD", "d:zl9", "0", "a", "0", "b", "0", "c"),
    ("ZRANGEBYLEX", "d:zl9", "-", "+", "LIMIT", "-1", "1"),
    ("ZREVRANGEBYLEX", "d:zl9", "+", "-", "LIMIT", "-1", "1"),
    ("CLIENT", "LIST", "TYPE", "bad"),
    ("CLIENT", "LIST", "TYPE", "master"),
    ("CLIENT", "LIST", "TYPE", "replica"),
    ("CLIENT", "LIST", "TYPE", "pubsub"),
    ("CLIENT", "LIST", "TYPE"),
    ("CLIENT", "LIST", "ID"),
    ("CLIENT", "LIST", "ID", "abc"),
    ("CLIENT", "LIST", "ID", "999"),
    ("GEOADD", "d:gg9", "0.000002682209014892578", "0.0000012673605809254695", "a"),
    ("GEOPOS", "d:gg9", "a"),
    ("WAITAOF", "1", "0", "0"),
    ("WAITAOF", "0", "0", "0"),
    ("WAITAOF", "-1", "0", "0"),
    ("WAITAOF", "1", "-1", "0"),
    ("WAITAOF", "1", "0", "-1"),
    ("EVAL", "return type(redis.acl_check_cmd('PING'))", "0"),
    ("EVAL", "return redis.acl_check_cmd('GET')", "0"),
    ("EVAL", "return redis.acl_check_cmd('NOPE')", "0"),
    ("EVAL", "return redis.acl_check_cmd()", "0"),
    ("ZADD", "d:zp9", "1", "a"),
    ("ZPOPMAX", "d:zp9", "abc"),
    ("ZPOPMIN", "d:zp9", "abc"),
    ("CLIENT", "TRACKING", "OFF"),
    ("CLIENT", "TRACKING", "ON", "BCAST"),
    ("CLIENT", "TRACKINGINFO"),
    ("CLIENT", "TRACKING", "OFF"),
    # Latest audit: Stream trim metadata, HYLL string encoding, metadata command flags.
    ("XADD", "d:trim11", "1-1", "f", "v"),
    ("XADD", "d:trim11", "2-2", "f", "v"),
    ("XTRIM", "d:trim11", "MAXLEN", "1"),
    ("XINFO", "STREAM", "d:trim11"),
    ("XSETID", "d:trim11", "0-1"),
    ("PFADD", "d:hll11", "a", "b"),
    ("GET", "d:hll11"),
    ("STRLEN", "d:hll11"),
    ("GETRANGE", "d:hll11", "0", "3"),
    ("PFCOUNT", "d:hll11"),
    ("APPEND", "d:hll11", "x"),
    ("PFCOUNT", "d:hll11"),
    ("PFADD", "d:hllbad", "a", "b"),
    ("APPEND", "d:hllbad", "x"),
    ("PFCOUNT", "d:hllbad"),
    ("HSET", "d:henc11", "f", "v"),
    ("HEXPIRE", "d:henc11", "100", "FIELDS", "1", "f"),
    ("OBJECT", "ENCODING", "d:henc11"),
    ("HPERSIST", "d:henc11", "FIELDS", "1", "f"),
    ("OBJECT", "ENCODING", "d:henc11"),
    ("SET", "d:sharednum", "123"),
    ("OBJECT", "REFCOUNT", "d:sharednum"),
    ("SET", "d:plainstr", "hello"),
    ("OBJECT", "REFCOUNT", "d:plainstr"),
    ("COMMAND", "GETKEYSANDFLAGS", "BITFIELD", "a", "GET", "u8", "0"),
    ("COMMAND", "GETKEYSANDFLAGS", "BITFIELD", "a", "SET", "u8", "0", "1"),
    ("COMMAND", "GETKEYS", "SSUBSCRIBE", "ch"),
    ("COMMAND", "GETKEYSANDFLAGS", "SSUBSCRIBE", "ch"),
    ("COMMAND", "GETKEYS", "SPUBLISH", "ch", "m"),
    ("COMMAND", "GETKEYS", "PUBLISH", "ch", "m"),
    ("EVAL", "return 0/0", "0"),
    ("EVAL", "return 2^63", "0"),
    ("EVAL", "return 2^62", "0"),
    ("BGSAVE", "BOGUS"),
    ("BGSAVE", "SCHEDULE", "x"),
    # Latest audit: List/Set/ZSet/XPending validation and Lua struct endianness.
    ("RPUSH", "d:lpop11", "a", "b", "c"),
    ("LPOP", "d:lpop11", "1", "2"),
    ("LPOP", "d:lpop11", "1"),
    ("RPOP", "d:lpop11", "1", "2"),
    ("SADD", "d:spop11", "a", "b"),
    ("SPOP", "d:spop11", "1", "2"),
    ("SRANDMEMBER", "d:spop11", "1", "2"),
    ("SPOP", "d:spop11", "abc"),
    ("SRANDMEMBER", "d:spop11", "abc"),
    ("ZADD", "d:zr11", "1", "a", "2", "b", "3", "c"),
    ("ZRANGESTORE", "d:zdst11", "d:zr11", "0", "-1", "LIMIT", "0", "1"),
    ("ZRANGESTORE", "d:zdst11", "d:zr11", "0", "-1", "REV", "LIMIT", "0", "1"),
    ("ZRANGE", "d:zr11", "0", "-1", "LIMIT", "0", "1"),
    ("ZREVRANGE", "d:zr11", "0", "-1", "LIMIT", "0", "1"),
    ("ZREVRANGE", "d:zr11", "0", "-1", "WITHSCORES", "LIMIT", "0", "1"),
    ("XADD", "d:xpd11", "1-0", "f", "v"),
    ("XGROUP", "CREATE", "d:xpd11", "g", "0"),
    ("XREADGROUP", "GROUP", "g", "c", "STREAMS", "d:xpd11", ">"),
    ("XPENDING", "d:xpd11", "g", "-", "+", "0"),
    ("XPENDING", "d:xpd11", "g", "-", "+", "-1"),
    ("XPENDING", "d:xpd11", "g", "-", "+", "-2"),
    ("XPENDING", "d:xpd11", "g", "-", "+", "-1", "c"),
    ("XPENDING", "d:xpd11", "nog", "-", "+", "0"),
    ("EVAL", "return struct.unpack('i1', struct.pack('i1', -5))", "0"),
    ("EVAL", "return struct.unpack('i2', struct.pack('i2', -5))", "0"),
    ("EVAL", "return struct.unpack('i3', struct.pack('i3', -5))", "0"),
    ("EVAL", "return struct.unpack('i4', struct.pack('i4', -5))", "0"),
    ("EVAL", "return struct.unpack('i8', struct.pack('i8', -5))", "0"),
    ("EVAL", "return struct.unpack('>i4', struct.pack('>i4', -5))", "0"),
    ("EVAL", "return struct.unpack('<i4', struct.pack('<i4', -5))", "0"),
    ("EVAL", "return redis.setresp(4)", "0"),
    ("PFADD", "d:pfm14", "a", "b", "c", "d"),
    ("PFADD", "d:pfm14s", "c", "d", "e"),
    ("PFMERGE", "d:pfm14", "d:pfm14s"),
    ("PFCOUNT", "d:pfm14"),
    ("XADD", "d:sr14", "1-1", "f", "v"),
    ("XADD", "d:sr14", "1-2", "f", "v"),
    ("XADD", "d:sr14", "1-3", "f", "v"),
    ("XDEL", "d:sr14", "1-2"),
    ("XTRIM", "d:sr14", "MAXLEN", "1"),
    ("XADD", "d:sr14", "MAXLEN", "1", "1-4", "f", "v"),
    ("XSETID", "d:sr14", "5-5"),
    ("XADD", "d:sr14", "6-0", "f", "v"),
    ("XGROUP", "CREATE", "d:sr14", "g", "0"),
    ("XREADGROUP", "GROUP", "g", "c", "COUNT", "1", "STREAMS", "d:sr14", ">"),
    ("XINFO", "GROUPS", "d:sr14"),
    ("XREADGROUP", "GROUP", "g", "c", "STREAMS", "d:sr14", ">"),
    ("XINFO", "GROUPS", "d:sr14"),
]


def _run_sequence(r, proto, seq=None):
    # Start from a clean DB and a clean name on each server.
    r.cmd("FLUSHALL")
    if proto == 3:
        hello = r.cmd("HELLO", "3")
        assert hello[0] == "%", hello
    r.cmd("CLIENT", "SETNAME", "")
    out = []
    for cmd in (DIFF_SCRIPT if seq is None else seq):
        res = r.cmd(*cmd)
        out.append((cmd, res))
    return out


def differential_checks(yasql_port):
    proc, real_port, real_major = _start_redis()
    seq = DIFF_SCRIPT
    if real_major and real_major < 8:
        cut = next((i for i, c in enumerate(seq) if c[:3] == ("ACL", "SETUSER", "dlim")), len(seq))
        seq = seq[:cut]
    try:
        for proto in (2, 3):
            ry = Resp(yasql_port)
            rr = Resp(real_port)
            try:
                a = _run_sequence(ry, proto, seq)
                b = _run_sequence(rr, proto, seq)
                for (cmd, av), (_cmd2, bv) in zip(a, b):
                    if real_major and real_major < 8 and tuple(c.upper() if i == 0 else c for i, c in enumerate(cmd[:2])) == ("ACL", "CAT"):
                        continue
                    if real_major and real_major < 8 and tuple(c.upper() if i == 0 else c for i, c in enumerate(cmd)) == ("ACL", "GETUSER", "default"):
                        continue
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
        if real_major == 0 or real_major >= 8:
            for proto in (2, 3):
                ry = Resp(yasql_port)
                rr = Resp(real_port)
                try:
                    a = _run_sequence(ry, proto, LATEST_SCRIPT)
                    b = _run_sequence(rr, proto, LATEST_SCRIPT)
                    for (cmd, av), (_cmd2, bv) in zip(a, b):
                        ca = _pair_list(cmd, av)
                        cb = _pair_list(cmd, bv)
                        assert ca == cb, f"RESP{proto} latest {cmd}: yasql={av!r} redis={bv!r}"
                finally:
                    ry.close()
                    rr.close()
            # RESP3 verbatim strings for explicitly named commands.
            ry = Resp(yasql_port)
            rr = Resp(real_port)
            try:
                assert ry.cmd("FLUSHALL") == rr.cmd("FLUSHALL")
                assert ry.cmd("HELLO", "3")[0] == "%"
                assert rr.cmd("HELLO", "3")[0] == "%"
                for cmd in (("INFO", "server"), ("CLIENT", "INFO"), ("CLIENT", "LIST"), ("LOLWUT",)):
                    yv = ry.cmd(*cmd)
                    rv = rr.cmd(*cmd)
                    assert yv[0] == "=" and rv[0] == "=", (cmd, yv[0], rv[0])
                    assert yv[1].startswith(b"txt:") and rv[1].startswith(b"txt:"), (cmd, yv[1][:20])
            finally:
                ry.close()
                rr.close()
            # MULTI SUBSCRIBE/PING/EXEC reply shape.
            ry = Resp(yasql_port)
            rr = Resp(real_port)
            try:
                ry.cmd("FLUSHALL"); rr.cmd("FLUSHALL")
                for cmd in (("MULTI",), ("SUBSCRIBE", "mch"), ("PING",), ("EXEC",)):
                    yv = ry.cmd(*cmd)
                    rv = rr.cmd(*cmd)
                    assert yv == rv, (cmd, yv, rv)
            finally:
                ry.close()
                rr.close()
            if real_major >= 8:
                ry = Resp(yasql_port); rr = Resp(real_port)
                try:
                    for setup_cmds, checks in (
                        ([("SET", "rbx", "hello")], [("GET", "rbx")]),
                        ([("HSET", "rbx", "a", "1", "b", "2")], [("HLEN", "rbx"), ("HGET", "rbx", "a"), ("HGET", "rbx", "b")]),
                        ([("RPUSH", "rbx", "a", "b")], [("LRANGE", "rbx", "0", "-1")]),
                        ([("SADD", "rbx", "a", "b")], [("SCARD", "rbx"), ("SISMEMBER", "rbx", "a"), ("SISMEMBER", "rbx", "b")]),
                        ([("ZADD", "rbx", "1", "a", "2.5", "b")], [("ZRANGE", "rbx", "0", "-1", "WITHSCORES")]),
                        ([("PFADD", "rbx", "a", "b", "c")], [("PFCOUNT", "rbx"), ("STRLEN", "rbx")]),
                    ):
                        ry.cmd("FLUSHALL"); rr.cmd("FLUSHALL")
                        for cmd in setup_cmds:
                            ry.cmd(*cmd); rr.cmd(*cmd)
                        y_dump = ry.cmd("DUMP", "rbx")[1]
                        r_dump = rr.cmd("DUMP", "rbx")[1]
                        ry.cmd("DEL", "rbx"); rr.cmd("DEL", "rbx")
                        assert rr.cmd("RESTORE", "rbx", "0", y_dump) == ("+", "OK")
                        assert ry.cmd("RESTORE", "rbx", "0", r_dump) == ("+", "OK")
                        for chk in checks:
                            yv = ry.cmd(*chk); rv = rr.cmd(*chk)
                            assert yv == rv, (chk, yv, rv)
                finally:
                    ry.close(); rr.close()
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
