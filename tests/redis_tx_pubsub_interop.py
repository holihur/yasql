"""Transactions, Pub/Sub, blocking commands, active expiry and Lua extras."""
import threading
import time
from pg_redis_interop import Resp


def redis_tx_pubsub_checks(rp):
    r = Resp(rp)
    try:
        # -- MULTI / EXEC / DISCARD / WATCH --
        assert r.cmd("MULTI") == ("+", "OK")
        assert r.cmd("SET", "tx:k", "1") == ("+", "QUEUED")
        assert r.cmd("INCR", "tx:k") == ("+", "QUEUED")
        assert r.cmd("EXEC") == ("*", [("+", "OK"), (":", "2")])
        assert r.cmd("GET", "tx:k") == ("$", b"2")
        assert r.cmd("DISCARD")[0] == "-"
        assert r.cmd("MULTI") == ("+", "OK")
        assert r.cmd("SET", "tx:k", "7") == ("+", "QUEUED")
        assert r.cmd("DISCARD") == ("+", "OK")
        assert r.cmd("GET", "tx:k") == ("$", b"2")
        assert r.cmd("EXEC")[0] == "-"
        w = Resp(rp)
        try:
            assert w.cmd("WATCH", "tx:k") == ("+", "OK")
            assert r.cmd("SET", "tx:k", "9") == ("+", "OK")
            assert w.cmd("MULTI") == ("+", "OK")
            assert w.cmd("SET", "tx:k", "10") == ("+", "QUEUED")
            assert w.cmd("EXEC") == ("*", None)
            assert r.cmd("GET", "tx:k") == ("$", b"9")
            assert w.cmd("WATCH", "tx:k") == ("+", "OK")
            assert w.cmd("MULTI") == ("+", "OK")
            assert w.cmd("INCR", "tx:k") == ("+", "QUEUED")
            assert w.cmd("EXEC") == ("*", [(":", "10")])
            assert w.cmd("MULTI") == ("+", "OK")
            assert w.cmd("GET")[0] == "-"
            ab = w.cmd("EXEC")
            assert ab[0] == "-" and "EXECABORT" in ab[1], ab
        finally:
            w.close()

        # -- Pub/Sub --
        sub = Resp(rp)
        try:
            sub.send("SUBSCRIBE", "chan1")
            assert sub.read() == ("*", [("$", b"subscribe"), ("$", b"chan1"), (":", "1")])
            assert r.cmd("PUBLISH", "chan1", "hello") == (":", "1")
            assert sub.read() == ("*", [("$", b"message"), ("$", b"chan1"), ("$", b"hello")])
            sub.send("PSUBSCRIBE", "news.*")
            assert sub.read() == ("*", [("$", b"psubscribe"), ("$", b"news.*"), (":", "2")])
            assert r.cmd("PUBLISH", "news.1", "hi") == (":", "1")
            pm = sub.read()
            assert pm[0] == "*" and pm[1][0][1] == b"pmessage" and pm[1][1][1] == b"news.*" and pm[1][2][1] == b"news.1" and pm[1][3][1] == b"hi", pm
            chans = r.cmd("PUBSUB", "CHANNELS")
            assert chans[0] == "*" and ("$", b"chan1") in chans[1], chans
            assert r.cmd("PUBSUB", "NUMSUB", "chan1") == ("*", [("$", b"chan1"), (":", "1")])
            assert r.cmd("PUBSUB", "NUMPAT") == (":", "1")
            sub.send("UNSUBSCRIBE")
            un = sub.read()
            assert un[1][0][1] == b"unsubscribe", un
            sub.send("PUNSUBSCRIBE")
            pun = sub.read()
            assert pun[1][0][1] == b"punsubscribe", pun
        finally:
            sub.close()
        time.sleep(0.05)
        assert r.cmd("PUBSUB", "CHANNELS") == ("*", [])

        # -- blocking list/zset/stream --
        t0 = time.time()
        assert r.cmd("BLPOP", "bl", "0.05") == ("*", None)
        assert time.time() - t0 >= 0.04
        out = {}
        def run(key, fn):
            c = Resp(rp)
            try:
                out[key] = fn(c)
            finally:
                c.close()
        th = threading.Thread(target=run, args=("blpop", lambda c: c.cmd("BLPOP", "bl", "1")))
        th.start(); time.sleep(0.1)
        assert r.cmd("LPUSH", "bl", "v") == (":", "1")
        th.join(3); assert not th.is_alive() and out.get("blpop") == ("*", [("$", b"bl"), ("$", b"v")]), out
        th = threading.Thread(target=run, args=("blmove", lambda c: c.cmd("BLMOVE", "bsrc", "bdst", "LEFT", "RIGHT", "1")))
        th.start(); time.sleep(0.1)
        assert r.cmd("LPUSH", "bsrc", "m") == (":", "1")
        th.join(3); assert out.get("blmove") == ("$", b"m"), out
        assert r.cmd("LRANGE", "bdst", "0", "-1") == ("*", [("$", b"m")])
        assert r.cmd("BZPOPMIN", "bz", "0.05") == ("*", None)
        th = threading.Thread(target=run, args=("bzpop", lambda c: c.cmd("BZPOPMIN", "bz", "1")))
        th.start(); time.sleep(0.1)
        assert r.cmd("ZADD", "bz", "1.5", "m") == (":", "1")
        th.join(3); assert out.get("bzpop") == ("*", [("$", b"bz"), ("$", b"m"), ("$", b"1.5")]), out
        th = threading.Thread(target=run, args=("blmpop", lambda c: c.cmd("BLMPOP", "1", "1", "bm", "LEFT")))
        th.start(); time.sleep(0.1)
        assert r.cmd("RPUSH", "bm", "x") == (":", "1")
        th.join(3); assert out.get("blmpop") == ("*", [("$", b"bm"), ("*", [("$", b"x")])]), out
        assert r.cmd("XADD", "xs", "1-1", "f", "v")[0] == "$"
        th = threading.Thread(target=run, args=("xread", lambda c: c.cmd("XREAD", "BLOCK", "1000", "STREAMS", "xs", "$")))
        th.start(); time.sleep(0.1)
        assert r.cmd("XADD", "xs", "1-2", "f", "v2") == ("$", b"1-2")
        th.join(3); assert not th.is_alive() and out.get("xread")[0] == "*", out
        assert out["xread"][1][0][1][0][1] == b"xs"
        assert out["xread"][1][0][1][1][1][0][1][0][1] == b"1-2"

        # -- active expiry --
        assert r.cmd("SET", "expk", "v", "PX", "50") == ("+", "OK")
        time.sleep(0.25)
        assert r.cmd("GET", "expk") == ("$", None)
        assert r.cmd("EXISTS", "expk") == (":", "0")

        # -- Lua cjson / bit / read-only guard --
        assert r.cmd("EVAL", "return cjson.encode({1,2,3})", "0") == ("$", b"[1,2,3]")
        assert r.cmd("EVAL", "return cjson.decode('[1,2,3]')[2]", "0") == (":", "2")
        assert r.cmd("EVAL", "return cjson.decode('null') == cjson.null", "0") == (":", "1")
        assert r.cmd("EVAL", "return bit.band(6,3)..':'..bit.bor(1,2)..':'..bit.bxor(5,3)", "0") == ("$", b"2:3:6")
        assert r.cmd("EVAL_RO", "return redis.call('set','bad','1')", "0")[0] == "-"
        assert r.cmd("GET", "bad") == ("$", None)

        cmd_ok = r.cmd("SET", "txpersist", "ok")
        assert cmd_ok == ("+", "OK")
    finally:
        r.close()
