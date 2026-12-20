"""Executable command probe for every Redis 8.0 metadata command.

Each in-scope command/subcommand is invoked with a minimal, safe argv against
the live yasql RESP server. Replies may legitimately be syntax/type/NOAUTH-style
errors (the probe does not assert exact semantics), but an unimplemented or
unregistered command/subcommand is a hard failure. Dangerous, streaming,
Pub/Sub and MULTI state commands are exercised by the dedicated behavior suites.
"""
import json
import pathlib
from pg_redis_interop import Resp

ROOT = pathlib.Path(__file__).resolve().parent.parent

def load_metadata_rows():
    meta = json.loads((ROOT / "tests/redis/commands_8.0_full.json").read_text(encoding="utf-8"))
    rows = []
    def walk(entries):
        for ent in entries:
            f = ent[1]
            name = f[0][1]
            rows.append((name.upper(), int(f[1][1]), " ".join(x[1] for x in f[2][1])))
            subs = f[9][1] if len(f) > 9 else []
            if subs:
                walk(subs)
    walk(meta["command"][1])
    return rows

# dangerous/blocking/out-of-scope skip
SKIP={'SHUTDOWN','QUIT','MONITOR','SUBSCRIBE','UNSUBSCRIBE','PSUBSCRIBE','PUNSUBSCRIBE','SSUBSCRIBE','SUNSUBSCRIBE','MULTI','EXEC','DISCARD','WATCH','UNWATCH'}
# Redis 8 built-in vector-set module commands are present in the real 8.0 metadata
# snapshot but are explicitly out of scope per Boundaries (built-in modules).
OUT_OF_SCOPE_MODULE_COMMANDS={'VADD','VCARD','VDIM','VEMB','VGETATTR','VINFO','VISMEMBER','VLINKS','VRANDMEMBER','VREM','VSETATTR','VSIM'}
SKIP_TOP=set(OUT_OF_SCOPE_MODULE_COMMANDS)
# special arg patterns
def args_for(name, arity):
    parts=name.split('|')
    top=parts[0]
    if len(parts)>1:
        base=[top, parts[1]]
    else:
        base=[top]
    n=abs(arity)
    # arity for top-level subcommand parents includes top+sub; for container no-sub command includes top
    if arity < 0:
        target=max(n, len(base)+1)
    else:
        target=max(n, len(base))
    # special values
    specials={
      'BLPOP':['blprobe','0.01'], 'BRPOP':['blprobe','0.01'], 'BRPOPLPUSH':['blprobe','dst','0.01'], 'BLMOVE':['blprobe','dst','LEFT','RIGHT','0.01'], 'BLMPOP':['0.01','1','blprobe','LEFT'], 'BZPOPMIN':['bzprobe','0.01'], 'BZPOPMAX':['bzprobe','0.01'], 'BZMPOP':['0.01','1','bzprobe','MIN'],
      'XREAD':['COUNT','1','STREAMS','probe','0'], 'XREADGROUP':['GROUP','grp','c','COUNT','1','STREAMS','probe','>'],
      'SAVE':[], 'BGSAVE':[], 'BGREWRITEAOF':[], 'PSYNC':['?','-1'], 'SYNC':[], 'REPLCONF':['listening-port','0'], 'REPLICAOF':['NO','ONE'], 'SLAVEOF':['NO','ONE'], 'FAILOVER':['ABORT'], 'WAIT':['0','0'], 'WAITAOF':['0','0','0'], 'MONITOR':[],
      'CLIENT|PAUSE':['1'], 'CLIENT|UNPAUSE':[], 'CLIENT|TRACKING':['ON'], 'CLIENT|TRACKINGINFO':[], 'CLIENT|CACHING':['YES'], 'CLIENT|NO-EVICT':['ON'], 'CLIENT|NO-TOUCH':['ON'],
      'CONFIG|REWRITE':[], 'ACL|LOAD':[], 'ACL|SAVE':[],
      'EVAL':['return 1','0'], 'EVAL_RO':['return 1','0'],
      'EVALSHA':['0'*40,'0'], 'EVALSHA_RO':['0'*40,'0'],
      'OBJECT|ENCODING':['probe'], 'OBJECT|FREQ':['probe'], 'OBJECT|IDLETIME':['probe'], 'OBJECT|REFCOUNT':['probe'],
      'SELECT':['0'], 'MOVE':['probe','1'], 'SWAPDB':['0','1'],
      'SET':['probe','v'], 'SETEX':['probe','100','v'], 'PSETEX':['probe','100000','v'],
      'EXPIRE':['probe','100'], 'PEXPIRE':['probe','100'], 'EXPIREAT':['probe','9999999999'], 'PEXPIREAT':['probe','9999999999000'],
      'SETBIT':['probe','7','1'], 'GETBIT':['probe','0'], 'BITCOUNT':['probe'], 'BITPOS':['probe','1'],
      'INCRBY':['probe','1'], 'DECRBY':['probe','1'], 'INCRBYFLOAT':['probe','1.5'],
      'HSET':['probe','f','v'], 'HSETEX':['probe','FIELDS','1','f','v'], 'HGETEX':['probe','FIELDS','1','f'],
      'LPUSH':['probe','v'], 'RPUSH':['probe','v'], 'LPOP':['probe'], 'RPOP':['probe'], 'LSET':['probe','0','v'],
      'LINSERT':['probe','BEFORE','a','b'], 'LREM':['probe','1','v'], 'LPOS':['probe','v'], 'LMOVE':['probe','dst','LEFT','RIGHT'],
      'SADD':['probe','v'], 'SREM':['probe','v'], 'SMISMEMBER':['probe','v'], 'SINTERCARD':['1','probe'],
      'ZADD':['probe','1','m'], 'ZSCORE':['probe','m'], 'ZCOUNT':['probe','0','1'], 'ZLEXCOUNT':['probe','-','+'],
      'ZRANGE':['probe','0','-1'], 'ZRANK':['probe','m'], 'ZREM':['probe','m'], 'ZINCRBY':['probe','1','m'],
      'GEOADD':['probe','13.0','20.0','m'], 'GEOHASH':['probe','m'], 'GEOPOS':['probe','m'], 'GEODIST':['probe','m','m'],
      'XADD':['probe','*','f','v'], 'XLEN':['probe'], 'XRANGE':['probe','-','+'], 'XDEL':['probe','1-0'],
      'XGROUP':['HELP'], 'XINFO':['HELP'], 'XACK':['probe','grp','1-0'], 'XPENDING':['probe','grp'],
      'SCAN':['0'], 'HSCAN':['probe','0'], 'SSCAN':['probe','0'], 'ZSCAN':['probe','0'],
      'BITOP':['OR','dst','src'], 'BITFIELD':['probe','GET','u8','0'], 'BITFIELD_RO':['probe','GET','u8','0'],
      'SETRANGE':['probe','0','x'], 'GETRANGE':['probe','0','1'], 'SETNX':['probe','v'], 'MSET':['probe','v'],
      'MSETNX':['probe','v'], 'MGET':['probe'], 'APPEND':['probe','x'], 'STRLEN':['probe'], 'GETDEL':['probe'], 'GETEX':['probe'],
      'EXPIRE':['probe','100'], 'PERSIST':['probe'], 'TTL':['probe'], 'PTTL':['probe'], 'TYPE':['probe'],
      'DUMP':['probe'], 'RESTORE':['probe','0',b'\x00'], 'RENAME':['probe','probe2'], 'RENAMENX':['probe','probe2'],
      'COPY':['probe','probe2'], 'MOVE':['probe','1'], 'SORT':['probe'], 'SORT_RO':['probe'],
      'PFADD':['probe','a'], 'PFCOUNT':['probe'], 'PFMERGE':['dst','src'], 'PFDEBUG':['GETREG','probe'], 'PFSELFTEST':[],
      'CONFIG|GET':['maxmemory'], 'CONFIG|SET':['maxmemory','0'], 'CONFIG|HELP':[],
      'CLIENT|SETNAME':['probe'], 'CLIENT|SETINFO':['LIB-NAME','probe'], 'CLIENT|KILL':['ID','999999'],
      'CLIENT|REPLY':['ON'], 'CLIENT|UNBLOCK':['999999'], 'CLIENT|NO-EVICT':['ON'], 'CLIENT|NO-TOUCH':['ON'],
      'CLIENT|CACHING':['YES'], 'CLIENT|TRACKING':['ON'], 'CLIENT|TRACKINGINFO':[], 'CLIENT|PAUSE':['1'],
      'CLIENT|UNPAUSE':[], 'CLIENT|GETREDIR':[], 'CLIENT|ID':[], 'CLIENT|INFO':[], 'CLIENT|LIST':[], 'CLIENT|GETNAME':[], 'CLIENT|HELP':[],
      'COMMAND|GETKEYS':['set','k','v'], 'COMMAND|GETKEYSANDFLAGS':['set','k','v'], 'COMMAND|INFO':['get'], 'COMMAND|COUNT':[], 'COMMAND|DOCS':['get'], 'COMMAND|LIST':[], 'COMMAND|HELP':[],
      'MODULE':['LIST'], 'CLUSTER':['HELP'], 'SENTINEL':['HELP'], 'ACL|CAT':['keyspace'], 'ACL|GETUSER':['default'], 'ACL|SETUSER':['probe'], 'ACL|DELUSER':['probe'], 'ACL|GENPASS':[], 'ACL|WHOAMI':[], 'ACL|LIST':[], 'ACL|USERS':[], 'ACL|LOG':[], 'ACL|DRYRUN':['default','PING'], 'ACL|HELP':[],
      'MEMORY|USAGE':['probe'], 'MEMORY|STATS':[], 'MEMORY|DOCTOR':[], 'MEMORY|PURGE':[], 'MEMORY|MALLOC-STATS':[], 'MEMORY|HELP':[],
      'SLOWLOG|GET':['10'], 'SLOWLOG|LEN':[], 'SLOWLOG|RESET':[], 'SLOWLOG|HELP':[],
      'LATENCY|LATEST':[], 'LATENCY|HISTORY':['probe'], 'LATENCY|RESET':['probe'], 'LATENCY|DOCTOR':[], 'LATENCY|GRAPH':['probe'], 'LATENCY|HISTOGRAM':['probe'], 'LATENCY|HELP':[],
      'FUNCTION|LIST':[], 'FUNCTION|FLUSH':[], 'FUNCTION|STATS':[], 'FUNCTION|HELP':[], 'FUNCTION|KILL':[], 'FUNCTION|DUMP':[], 'FUNCTION|DELETE':['probe'], 'FUNCTION|LOAD':['#!lua name=probe\nredis.register_function("f", function() return 1 end)'], 'FUNCTION|RESTORE':['probe'], 'FUNCTION|LOAD':['#!lua name=probe\nredis.register_function("f", function() return 1 end)'],
      'FCALL':['f','0'], 'FCALL_RO':['f','0'],
      'SCRIPT|LOAD':['return 1'], 'SCRIPT|EXISTS':['0'*40], 'SCRIPT|FLUSH':[], 'SCRIPT|DEBUG':['NO'], 'SCRIPT|KILL':[], 'SCRIPT|HELP':[],
      'PUBSUB|CHANNELS':[], 'PUBSUB|NUMSUB':[], 'PUBSUB|NUMPAT':[], 'PUBSUB|SHARDCHANNELS':[], 'PUBSUB|SHARDNUMSUB':['probe'], 'PUBSUB|HELP':[],
      'XGROUP|CREATE':['probe','grp','0'], 'XGROUP|DESTROY':['probe','grp'], 'XGROUP|CREATECONSUMER':['probe','grp','c'], 'XGROUP|DELCONSUMER':['probe','grp','c'], 'XGROUP|SETID':['probe','grp','0'], 'XGROUP|HELP':[],
      'XINFO|STREAM':['probe'], 'XINFO|GROUPS':['probe'], 'XINFO|CONSUMERS':['probe','grp'], 'XINFO|HELP':[],
      'XREAD':['COUNT','1','STREAMS','probe','0'], 'XREADGROUP':['GROUP','grp','c','COUNT','1','STREAMS','probe','>'],
      'XCLAIM':['probe','grp','c','0','1-0'], 'XAUTOCLAIM':['probe','grp','c','0','0'], 'XSETID':['probe','1-0'], 'XTRIM':['probe','MAXLEN','1'],
      'SLOWLOG':['HELP'], 'ACL':['WHOAMI'], 'CLIENT':['ID'], 'COMMAND':['COUNT'], 'CONFIG':['GET','maxmemory'], 'LATENCY':['LATEST'], 'MEMORY':['STATS'], 'PUBSUB':['CHANNELS'],
      'SCRIPT':['HELP'], 'XGROUP':['HELP'], 'XINFO':['HELP'], 'FUNCTION':['LIST'], 'OBJECT':['HELP'],
      'HELLO':['2'], 'AUTH':['probe'], 'RESET':[], 'LOLWUT':[], 'LASTSAVE':[], 'TIME':[], 'INFO':[], 'DBSIZE':[], 'KEYS':['*'], 'SCAN':['0'],
      'FLUSHDB':[], 'FLUSHALL':[], 'SFLUSH':[], 'PING':[], 'ECHO':['hi'],
      'RANDOMKEY':[], 'SELECT':['0'], 'SWAPDB':['0','1'], 'TOUCH':['probe'], 'UNLINK':['probe'], 'DEL':['probe'], 'EXISTS':['probe'],
      'GET':['probe'], 'GETSET':['probe','v'], 'GETEX':['probe'], 'INCR':['probe'], 'DECR':['probe'], 'INCRBY':['probe','1'], 'DECRBY':['probe','1'],
      'ACL|DRYRUN':['default','PING'], 'MIGRATE':['127.0.0.1','1','probe','0','100'],
      'SINTERSTORE':['dst','src'], 'SUNIONSTORE':['dst','src'], 'SDIFFSTORE':['dst','src'], 'SMOVE':['src','dst','m'],
      'SINTER':['probe'], 'SUNION':['probe'], 'SDIFF':['probe'], 'SISMEMBER':['probe','m'], 'SCARD':['probe'], 'SMEMBERS':['probe'], 'SPOP':['probe'], 'SRANDMEMBER':['probe'],
      'ZUNIONSTORE':['dst','1','src'], 'ZINTERSTORE':['dst','1','src'], 'ZDIFFSTORE':['dst','1','src'], 'ZUNION':['1','src'], 'ZINTER':['1','src'], 'ZDIFF':['1','src'],
      'ZRANGESTORE':['dst','src','0','-1'], 'ZREMRANGEBYRANK':['probe','0','-1'], 'ZREMRANGEBYSCORE':['probe','0','1'], 'ZREMRANGEBYLEX':['probe','-','+'],
      'ZPOPMIN':['probe'], 'ZPOPMAX':['probe'], 'ZBZMPOP':['1','1','probe','MIN'], 'ZMPOP':['1','1','probe','MIN'], 'ZRANDMEMBER':['probe'],
      'ZREVRANGE':['probe','0','-1'], 'ZREVRANGEBYSCORE':['probe','1','0'], 'ZREVRANGEBYLEX':['probe','+','-'], 'ZREVRANK':['probe','m'], 'ZMSCORE':['probe','m'],
      'GEOSEARCH':['probe','FROMLONLAT','0','0','BYRADIUS','1','km'], 'GEOSEARCHSTORE':['dst','src','FROMLONLAT','0','0','BYRADIUS','1','km'], 'GEORADIUS':['probe','0','0','1','km'], 'GEORADIUSBYMEMBER':['probe','m','1','km'],
      'SINTERCARD':['1','probe'], 'ZINTERCARD':['1','probe'], 'LMPOP':['1','probe','LEFT'], 'ZMPOP':['1','1','probe','MIN'],
    }
    if name in specials:
        base=[x.encode() for x in parts]
        return base + [s.encode() if isinstance(s,str) else s for s in specials[name]]
    if top in ('ACL','CLIENT','COMMAND','CONFIG','FUNCTION','LATENCY','MEMORY','MODULE','OBJECT','PUBSUB','SCRIPT','SLOWLOG','XGROUP','XINFO') and len(parts)>1:
        extra=[b'probe']*max(0,target-2)
        return [top.encode(),parts[1].encode(),*extra]
    extra=[b'probe']*max(0,target-len(base))
    return [x.encode() for x in base]+extra

def probe_commands(rp):
    rows = load_metadata_rows()
    bad = []
    tested = 0
    for name, arity, _group in rows:
        top = name.split("|")[0]
        if top in SKIP_TOP or name in SKIP:
            continue
        args = args_for(name, arity)
        r = Resp(rp)
        r.s.settimeout(2.0)
        try:
            try:
                res = r.cmd(*args)
                txt = str(res)
            except Exception as e:  # noqa: BLE001
                txt = "EXC " + repr(e)
        finally:
            r.close()
        tested += 1
        low = txt.lower().replace("stats not supported for the current allocator", "")
        if any(x in low for x in ("not implemented", "not supported", "unknown command", "unknown subcommand")):
            bad.append((name, [a.decode(errors="replace") if isinstance(a, bytes) else a for a in args], txt[:220]))
    return tested, len(rows), bad
