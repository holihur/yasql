//! Redis data-command execution over the byte-oriented `KvStore` trait.
//! Values are stored as opaque encoded `KvValue`s in the generic KV layer.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use yasql_core::types::{MysqlError, SqlResult};
use crate::kv::{decode_value, encode_value, now_ms, HashField, KvEntry, KvRawOp, KvStore, KvValue, PendingEntry, RespValue, StreamConsumer, StreamData, StreamEntry, StreamGroup};

pub(crate) fn rand_u64() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static C: AtomicU64 = AtomicU64::new(0x9e3779b97f4a7c15);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut z = now ^ C.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}
pub(crate) fn rand_index(n: usize) -> usize {
    if n == 0 { 0 } else { (rand_u64() as usize) % n }
}
pub(crate) fn rand_unique_indices(n: usize, count: usize) -> Vec<usize> {
    let take = count.min(n);
    let mut idx: Vec<usize> = (0..n).collect();
    for i in 0..take {
        let j = i + rand_index(n - i);
        idx.swap(i, j);
    }
    idx.truncate(take);
    idx
}
type AccessInfo = (i64, u64);
type AccessMap = HashMap<(u32, Vec<u8>), AccessInfo>;
fn access_map() -> &'static Mutex<AccessMap> {
    static M: OnceLock<Mutex<AccessMap>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}
pub fn touch_key(db: u32, key: &[u8]) {
    let now = now_ms();
    let mut m = access_map().lock().unwrap_or_else(|e| e.into_inner());
    let e = m.entry((db, key.to_vec())).or_insert((now, 0));
    e.0 = now;
    e.1 = e.1.saturating_add(1);
}
pub fn key_access_meta(db: u32, key: &[u8]) -> (i64, u64) {
    access_map().lock().unwrap_or_else(|e| e.into_inner()).get(&(db, key.to_vec())).copied().unwrap_or((0, 0))
}
fn key_idle_seconds(db: u32, key: &[u8]) -> Option<i64> {
    let m = access_map().lock().unwrap_or_else(|e| e.into_inner());
    m.get(&(db, key.to_vec())).map(|(t, _)| ((now_ms() - *t).max(0)) / 1000)
}
pub(crate) fn error(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", msg.into())
}
pub(crate) fn wrongtype() -> MysqlError {
    error("WRONGTYPE Operation against a key holding the wrong kind of value")
}
pub(crate) fn syntax() -> MysqlError {
    error("ERR syntax error")
}
pub(crate) fn not_int() -> MysqlError {
    error("ERR value is not an integer or out of range")
}
pub(crate) fn parse_i64(b: &[u8]) -> SqlResult<i64> {
    let s = std::str::from_utf8(b).map_err(|_| not_int())?;
    let bytes = s.as_bytes();
    if bytes.is_empty() { return Err(not_int()); }
    let (neg, digits) = if bytes[0] == b'-' { (true, &bytes[1..]) } else { (false, bytes) };
    if digits.is_empty() || !digits.iter().all(|c| c.is_ascii_digit()) {
        return Err(not_int());
    }
    if digits.len() > 1 && digits[0] == b'0' { return Err(not_int()); }
    if neg && digits == b"0" { return Err(not_int()); }
    s.parse::<i64>().map_err(|_| not_int())
}
pub(crate) fn parse_u64(b: &[u8]) -> SqlResult<u64> {
    let s = std::str::from_utf8(b).map_err(|_| not_int())?;
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(|c| c.is_ascii_digit()) {
        return Err(not_int());
    }
    if bytes.len() > 1 && bytes[0] == b'0' { return Err(not_int()); }
    s.parse::<u64>().map_err(|_| not_int())
}
pub(crate) fn parse_cursor(b: &[u8]) -> SqlResult<u64> {
    let raw = std::str::from_utf8(b).map_err(|_| error("ERR invalid cursor"))?;
    let bytes = raw.as_bytes();
    if bytes.is_empty() { return Err(error("ERR invalid cursor")); }
    let digits = if bytes[0] == b'+' { &bytes[1..] } else { bytes };
    if digits.is_empty() || !digits.iter().all(|c| c.is_ascii_digit()) {
        return Err(error("ERR invalid cursor"));
    }
    let mut value = 0u128;
    for &d in digits {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add((d - b'0') as u128))
            .ok_or_else(|| error("ERR invalid cursor"))?;
        if value > u64::MAX as u128 { return Err(error("ERR invalid cursor")); }
    }
    Ok(value as u64)
}

pub(crate) fn parse_f64(b: &[u8]) -> SqlResult<f64> {
    let s = std::str::from_utf8(b).map_err(|_| error("ERR value is not a valid float"))?;
    let v = s.parse::<f64>().map_err(|_| error("ERR value is not a valid float"))?;
    if v.is_nan() {
        return Err(error("ERR value is not a valid float"));
    }
    if v.is_infinite() {
        return Err(error("ERR value is NaN or Infinity"));
    }
    Ok(v)
}
pub(crate) fn fmt_f64(v: f64) -> String {
    if v == 0.0 {
        "0".to_string()
    } else if v.is_infinite() {
        if v > 0.0 { "inf".into() } else { "-inf".into() }
    } else {
        let raw = format!("{:.17}", v);
        if raw.contains('.') {
            let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
            if trimmed == "-0" { "0".into() } else { trimmed.to_string() }
        } else { raw }
    }
}
pub(crate) fn bulk(b: impl AsRef<[u8]>) -> RespValue {
    RespValue::Bulk(Some(b.as_ref().to_vec()))
}
pub(crate) fn simple(s: &str) -> RespValue {
    RespValue::Simple(s.to_string())
}
pub(crate) fn upper(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_ascii_uppercase()
}
pub(crate) fn eqi(b: &[u8], s: &str) -> bool {
    b.eq_ignore_ascii_case(s.as_bytes())
}

pub(crate) fn live_entry(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<KvEntry>> {
    let Some(e) = store.get_raw(key)? else { return Ok(None) };
    if e.expire_at_ms.is_some_and(|t| t <= now_ms()) {
        store.del_raw(key)?;
        return Ok(None);
    }
    Ok(Some(e))
}
pub(crate) fn load(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<(KvValue, Option<i64>)>> {
    match live_entry(store, key)? {
        Some(e) => Ok(Some((decode_value(&e.value)?, e.expire_at_ms))),
        None => Ok(None),
    }
}
pub(crate) fn save(store: &mut dyn KvStore, key: &[u8], value: &KvValue, exp: Option<i64>) -> SqlResult<()> {
    match value {
        KvValue::Hash(h) => {
            if h.iter().any(|f| f.expire_at_ms.is_some()) { mark_listpackex(store.db(), key); }
        }
        _ => clear_listpackex(store.db(), key),
    }
    store.set_raw(key, encode_value(value), exp)
}
pub(crate) fn save_nonempty(store: &mut dyn KvStore, key: &[u8], value: &KvValue, exp: Option<i64>, empty: bool) -> SqlResult<()> {
    let is_empty = match value {
        KvValue::Hash(h) => h.is_empty(),
        KvValue::List(l) => l.is_empty(),
        KvValue::Set(s) => s.is_empty(),
        KvValue::ZSet(z) => z.is_empty(),
        _ => false,
    };
    if empty || is_empty { store.del_raw(key)?; } else { save(store, key, value, exp)?; }
    Ok(())
}
pub(crate) fn type_name(v: &KvValue) -> &'static str {
    match v {
        KvValue::Str(_) | KvValue::Hll(_) => "string",
        KvValue::Hash(_) => "hash",
        KvValue::Set(_) => "set",
        KvValue::List(_) => "list",
        KvValue::ZSet(_) => "zset",
        KvValue::Stream(_) => "stream",
    }
}
pub(crate) fn live_entry_exp(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<i64>> {
    Ok(live_entry(store, key)?.and_then(|e| e.expire_at_ms))
}
pub(crate) fn find_bytes(v: &[Vec<u8>], x: &[u8]) -> bool {
    v.iter().any(|m| m == x)
}

pub(crate) fn glob_match(pat: &[u8], s: &[u8]) -> bool {
    fn go(p: &[u8], s: &[u8]) -> bool {
        if p.is_empty() { return s.is_empty(); }
        match p[0] {
            b'*' => {
                if p.len() == 1 { return true; }
                (0..=s.len()).any(|i| go(&p[1..], &s[i..]))
            }
            b'?' => !s.is_empty() && go(&p[1..], &s[1..]),
            b'[' => {
                if s.is_empty() { return false; }
                let mut i = 1usize;
                let neg = i < p.len() && (p[i] == b'^' || p[i] == b'!');
                if neg { i += 1; }
                let mut matched = false;
                while i < p.len() && p[i] != b']' {
                    if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
                        if p[i] <= s[0] && s[0] <= p[i + 2] { matched = true; }
                        i += 3;
                    } else {
                        if p[i] == s[0] { matched = true; }
                        i += 1;
                    }
                }
                if i >= p.len() || matched == neg { return false; }
                go(&p[i + 1..], &s[1..])
            }
            b'\\' if p.len() > 1 => !s.is_empty() && p[1] == s[0] && go(&p[2..], &s[1..]),
            c => !s.is_empty() && c == s[0] && go(&p[1..], &s[1..]),
        }
    }
    go(pat, s)
}

pub(crate) fn all_entries(store: &mut dyn KvStore) -> SqlResult<Vec<(Vec<u8>, KvEntry)>> {
    let mut out = Vec::new();
    let mut cursor = 0u64;
    loop {
        let (next, page) = store.scan_raw(cursor, 512)?;
        out.extend(page);
        if next == 0 || next == cursor { break; }
        cursor = next;
    }
    Ok(out)
}

pub(crate) fn live_keys(store: &mut dyn KvStore) -> SqlResult<Vec<Vec<u8>>> {
    let now = now_ms();
    let entries = all_entries(store)?;
    let mut keys = Vec::new();
    let mut expired = Vec::new();
    for (k, e) in entries {
        if e.expire_at_ms.is_some_and(|t| t <= now) {
            expired.push(k);
        } else {
            keys.push(k);
        }
    }
    for k in expired { store.del_raw(&k)?; }
    Ok(keys)
}

fn pruning_hash(mut h: Vec<HashField>) -> Vec<HashField> {
    let now = now_ms();
    h.retain(|f| f.expire_at_ms.is_none_or(|t| t > now));
    h
}
pub(crate) fn load_hash(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<(Vec<HashField>, Option<i64>)>> {
    let Some((v, exp)) = load(store, key)? else { return Ok(None) };
    let KvValue::Hash(h) = v else { return Err(wrongtype()) };
    let h = pruning_hash(h);
    if h.is_empty() {
        store.del_raw(key)?;
        return Ok(None);
    }
    Ok(Some((h, exp)))
}
pub(crate) fn get_hash_field(h: &[HashField], field: &[u8]) -> Option<Vec<u8>> {
    h.iter().find(|f| f.field == field).map(|f| f.value.clone())
}
pub(crate) type ListValue = Option<(Vec<Vec<u8>>, Option<i64>)>;
pub(crate) fn get_list(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<ListValue> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::List(l), exp)) => Ok(Some((l, exp))),
        Some(_) => Err(wrongtype()),
    }
}
pub(crate) type SetValue = Option<(Vec<Vec<u8>>, Option<i64>)>;
pub(crate) fn get_set(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<SetValue> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::Set(s), exp)) => Ok(Some((s, exp))),
        Some(_) => Err(wrongtype()),
    }
}
pub(crate) type ZSetValue = Option<(Vec<(Vec<u8>, f64)>, Option<i64>)>;
pub(crate) fn get_zset(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<ZSetValue> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::ZSet(z), exp)) => Ok(Some((z, exp))),
        Some(_) => Err(wrongtype()),
    }
}
pub(crate) type StreamValue = Option<(StreamData, Option<i64>)>;
pub(crate) fn get_stream(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<StreamValue> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::Stream(s), exp)) => Ok(Some((s, exp))),
        Some(_) => Err(wrongtype()),
    }
}
pub(crate) fn get_string(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<(Vec<u8>, Option<i64>)>> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::Str(s), exp)) => Ok(Some((s, exp))),
        Some(_) => Err(wrongtype()),
    }
}

pub fn execute_data(store: &mut dyn KvStore, name: &str, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    match name {
        "PING" => {
            if args.len() > 1 { return Err(error("ERR wrong number of arguments for 'ping' command")); }
            Ok(match args.first() { Some(v) => bulk(v), None => simple("PONG") })
        }
        "ECHO" => Ok(bulk(&args[0])),
        "SELECT" | "AUTH" => Ok(simple("OK")),
        "DEL" | "UNLINK" => cmd_del(store, args),
        "EXISTS" => cmd_exists(store, args),
        "TYPE" => cmd_type(store, args),
        "TTL" => cmd_ttl(store, args, false),
        "PTTL" => cmd_ttl(store, args, true),
        "EXPIRE" => cmd_expire(store, args, false, false),
        "PEXPIRE" => cmd_expire(store, args, true, false),
        "EXPIREAT" => cmd_expire(store, args, false, true),
        "PEXPIREAT" => cmd_expire(store, args, true, true),
        "EXPIRETIME" => cmd_expiretime(store, args, false),
        "PEXPIRETIME" => cmd_expiretime(store, args, true),
        "PERSIST" => cmd_persist(store, args),
        "TOUCH" => cmd_touch(store, args),
        "KEYS" => cmd_keys(store, args),
        "SCAN" => cmd_scan(store, args),
        "RANDOMKEY" => cmd_randomkey(store),
        "RENAME" => cmd_rename(store, args, false),
        "RENAMENX" => cmd_rename(store, args, true),
        "COPY" => cmd_copy(store, args),
        "DUMP" => cmd_dump(store, args),
        "RESTORE" => cmd_restore(store, args),
        "OBJECT" => cmd_object(store, args),
        "MOVE" => cmd_move(store, args),
        "SWAPDB" => cmd_swapdb(store, args),
        "GET" => cmd_get(store, args),
        "SET" => cmd_set(store, args),
        "SETNX" => cmd_setnx(store, args),
        "SETEX" => cmd_setex(store, args, false),
        "PSETEX" => cmd_setex(store, args, true),
        "GETSET" => cmd_getset(store, args),
        "GETDEL" => cmd_getdel(store, args),
        "GETEX" => cmd_getex(store, args),
        "APPEND" => cmd_append(store, args),
        "STRLEN" => cmd_strlen(store, args),
        "GETRANGE" | "SUBSTR" => cmd_getrange(store, args),
        "SETRANGE" => cmd_setrange(store, args),
        "MGET" => cmd_mget(store, args),
        "MSET" => cmd_mset(store, args),
        "MSETNX" => cmd_msetnx(store, args),
        "INCR" => incrby_impl(store, &args[0], 1),
        "DECR" => incrby_impl(store, &args[0], -1),
        "INCRBY" => cmd_incrby_arg(store, args, 1),
        "DECRBY" => cmd_incrby_arg(store, args, -1),
        "INCRBYFLOAT" => cmd_incrbyfloat(store, args),
        "GETBIT" => cmd_getbit(store, args),
        "SETBIT" => cmd_setbit(store, args),
        "BITCOUNT" => cmd_bitcount(store, args),
        "BITPOS" => cmd_bitpos(store, args),
        "BITOP" => cmd_bitop(store, args),
        "BITFIELD" => cmd_bitfield(store, args, false),
        "BITFIELD_RO" => cmd_bitfield(store, args, true),
        "LCS" => cmd_lcs(store, args),
        "HSET" => cmd_hset(store, args, false),
        "HMSET" => cmd_hset(store, args, true),
        "HSETNX" => cmd_hsetnx(store, args),
        "HGET" => cmd_hget(store, args),
        "HMGET" => cmd_hmget(store, args),
        "HGETALL" => cmd_hgetall(store, args),
        "HDEL" => cmd_hdel(store, args),
        "HEXISTS" => cmd_hexists(store, args),
        "HLEN" => cmd_hlen(store, args),
        "HKEYS" => cmd_hkeys(store, args, true),
        "HVALS" => cmd_hkeys(store, args, false),
        "HINCRBY" => cmd_hincrby(store, args),
        "HINCRBYFLOAT" => cmd_hincrbyfloat(store, args),
        "HSTRLEN" => cmd_hstrlen(store, args),
        "HRANDFIELD" => cmd_hrandfield(store, args),
        "HSCAN" => cmd_hscan(store, args),
        "HEXPIRE" => cmd_hexpire(store, args, false, false),
        "HPEXPIRE" => cmd_hexpire(store, args, true, false),
        "HEXPIREAT" => cmd_hexpire(store, args, false, true),
        "HPEXPIREAT" => cmd_hexpire(store, args, true, true),
        "HTTL" => cmd_httl(store, args, false, false),
        "HPTTL" => cmd_httl(store, args, true, false),
        "HEXPIRETIME" => cmd_httl(store, args, false, true),
        "HPEXPIRETIME" => cmd_httl(store, args, true, true),
        "HPERSIST" => cmd_hpersist(store, args),
        "HGETDEL" => cmd_hgetdel(store, args),
        "HGETEX" => cmd_hgetex(store, args),
        "HSETEX" => cmd_hsetex(store, args),
        "WAIT" => Ok(RespValue::Integer(0)),
        "WAITAOF" => Ok(RespValue::Array(Some(vec![RespValue::Integer(0), RespValue::Integer(0)]))),
        "MIGRATE" => Err(error("NOKEY No keys to migrate")),
        "LPUSH" => cmd_push(store, args, true, false),
        "RPUSH" => cmd_push(store, args, false, false),
        "LPUSHX" => cmd_push(store, args, true, true),
        "RPUSHX" => cmd_push(store, args, false, true),
        "LPOP" => cmd_pop(store, args, true),
        "RPOP" => cmd_pop(store, args, false),
        "LLEN" => cmd_llen(store, args),
        "LRANGE" => cmd_lrange(store, args),
        "LINDEX" => cmd_lindex(store, args),
        "LSET" => cmd_lset(store, args),
        "LREM" => cmd_lrem(store, args),
        "LTRIM" => cmd_ltrim(store, args),
        "LINSERT" => cmd_linsert(store, args),
        "LPOS" => cmd_lpos(store, args),
        "LMOVE" => cmd_lmove(store, args),
        "RPOPLPUSH" => cmd_rpoplpush(store, args),
        "LMPOP" => cmd_lmpop(store, args),
        "BLPOP" => cmd_bpop(store, args, true),
        "BRPOP" => cmd_bpop(store, args, false),
        "BLMOVE" => cmd_blmove(store, args),
        "BRPOPLPUSH" => cmd_brpoplpush(store, args),
        "BLMPOP" => cmd_blmpop(store, args),
        "SADD" => cmd_sadd(store, args),
        "SREM" => cmd_srem(store, args),
        "SMEMBERS" => cmd_smembers(store, args),
        "SISMEMBER" => cmd_sismember(store, args),
        "SMISMEMBER" => cmd_smismember(store, args),
        "SCARD" => cmd_scard(store, args),
        "SPOP" => cmd_spop(store, args),
        "SRANDMEMBER" => cmd_srandmember(store, args),
        "SMOVE" => cmd_smove(store, args),
        "SDIFF" => cmd_setop(store, args, SetOp::Diff),
        "SDIFFSTORE" => cmd_setop_store(store, args, SetOp::Diff),
        "SINTER" => cmd_setop(store, args, SetOp::Inter),
        "SINTERSTORE" => cmd_setop_store(store, args, SetOp::Inter),
        "SINTERCARD" => cmd_sintercard(store, args),
        "SUNION" => cmd_setop(store, args, SetOp::Union),
        "SUNIONSTORE" => cmd_setop_store(store, args, SetOp::Union),
        "SSCAN" => cmd_sscan(store, args),
        "SORT" => crate::kv_extra::cmd_sort(store, args, false),
        "SORT_RO" => crate::kv_extra::cmd_sort(store, args, true),
        "DBSIZE" => Ok(RespValue::Integer(live_keys(store)?.len() as i64)),
        "MEMORY" => cmd_memory(store, args),
        "FLUSHDB" | "FLUSHALL" => { store.flush_db()?; Ok(simple("OK")) }
        other => crate::kv_extra::execute_extra(store, other, args),
    }
}


use std::sync::atomic::{AtomicBool, Ordering};
static LFU_POLICY: AtomicBool = AtomicBool::new(false);
pub fn set_lfu_policy(enabled: bool) {
    LFU_POLICY.store(enabled, Ordering::Relaxed);
}

type RawKeySet = HashSet<(u32, Vec<u8>)>;
fn raw_keys() -> &'static Mutex<RawKeySet> {
    static K: OnceLock<Mutex<RawKeySet>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(HashSet::new()))
}
fn is_raw_key(db: u32, key: &[u8]) -> bool {
    raw_keys().lock().unwrap_or_else(|e| e.into_inner()).contains(&(db, key.to_vec()))
}
fn mark_raw_key(db: u32, key: &[u8]) {
    raw_keys().lock().unwrap_or_else(|e| e.into_inner()).insert((db, key.to_vec()));
}
fn clear_raw_key(db: u32, key: &[u8]) {
    raw_keys().lock().unwrap_or_else(|e| e.into_inner()).remove(&(db, key.to_vec()));
}
type ListpackexKeySet = HashSet<(u32, Vec<u8>)>;
fn listpackex_keys() -> &'static Mutex<ListpackexKeySet> {
    static K: OnceLock<Mutex<ListpackexKeySet>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(HashSet::new()))
}
fn mark_listpackex(db: u32, key: &[u8]) {
    listpackex_keys().lock().unwrap_or_else(|e| e.into_inner()).insert((db, key.to_vec()));
}
fn clear_listpackex(db: u32, key: &[u8]) {
    listpackex_keys().lock().unwrap_or_else(|e| e.into_inner()).remove(&(db, key.to_vec()));
}
fn is_listpackex(db: u32, key: &[u8]) -> bool {
    listpackex_keys().lock().unwrap_or_else(|e| e.into_inner()).contains(&(db, key.to_vec()))
}

// -- keyspace --------------------------------------------------------------
fn cmd_del(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let db = store.db();
    let ops: Vec<KvRawOp> = args.iter().map(|key| KvRawOp::Del { db, key: key.clone() }).collect();
    let out = store.apply_raw(&ops)?;
    for key in args { clear_raw_key(db, key); clear_listpackex(db, key); }
    Ok(RespValue::Integer(out.into_iter().filter(|b| *b).count() as i64))
}
fn cmd_exists(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let mut n = 0i64;
    for key in args {
        if live_entry(store, key)?.is_some() { n += 1; }
    }
    Ok(RespValue::Integer(n))
}
fn cmd_type(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    match load(store, &args[0])? {
        None => Ok(simple("none")),
        Some((v, _)) => Ok(simple(type_name(&v))),
    }
}
fn cmd_ttl(store: &mut dyn KvStore, args: &[Vec<u8>], ms: bool) -> SqlResult<RespValue> {
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(-2)) };
    let Some(exp) = e.expire_at_ms else { return Ok(RespValue::Integer(-1)) };
    let remain = (exp - now_ms()).max(0);
    Ok(RespValue::Integer(if ms { remain } else { (remain + 500) / 1000 }))
}
fn cmd_expire(store: &mut dyn KvStore, args: &[Vec<u8>], ms_unit: bool, absolute: bool) -> SqlResult<RespValue> {
    let n = parse_i64(&args[1])?;
    let (mut nx, mut xx, mut gt, mut lt) = (false, false, false, false);
    for a in args.iter().skip(2) {
        match upper(a).as_str() {
            "NX" => nx = true,
            "XX" => xx = true,
            "GT" => gt = true,
            "LT" => lt = true,
            _ => return Err(error(format!("ERR Unsupported option {}", String::from_utf8_lossy(a)))),
        }
    }
    if nx && (xx || gt || lt) {
        return Err(error("ERR NX and XX, GT or LT options at the same time are not compatible"));
    }
    if gt && lt {
        return Err(error("ERR GT and LT options at the same time are not compatible"));
    }
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(0)) };
    let now = now_ms();
    let when = if absolute {
        if ms_unit { n } else { n.checked_mul(1000).ok_or_else(not_int)? }
    } else if ms_unit {
        now.checked_add(n).ok_or_else(not_int)?
    } else {
        now.checked_add(n.checked_mul(1000).ok_or_else(not_int)?).ok_or_else(not_int)?
    };
    let cur = e.expire_at_ms;
    let ok = (!nx || cur.is_none())
        && (!xx || cur.is_some())
        && (!gt || cur.is_some_and(|c| when > c))
        && (!lt || cur.is_none_or(|c| when < c));
    if !ok { return Ok(RespValue::Integer(0)); }
    if when <= now { store.del_raw(&args[0])?; } else { store.set_raw(&args[0], e.value, Some(when))?; }
    Ok(RespValue::Integer(1))
}

fn cmd_expiretime(store: &mut dyn KvStore, args: &[Vec<u8>], ms: bool) -> SqlResult<RespValue> {
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(-2)) };
    let Some(exp) = e.expire_at_ms else { return Ok(RespValue::Integer(-1)) };
    Ok(RespValue::Integer(if ms { exp } else { (exp + 999) / 1000 }))
}
fn cmd_persist(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(0)) };
    if e.expire_at_ms.is_none() { return Ok(RespValue::Integer(0)); }
    store.set_raw(&args[0], e.value, None)?;
    Ok(RespValue::Integer(1))
}
fn cmd_touch(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let mut n = 0i64;
    for k in args { if live_entry(store, k)?.is_some() { n += 1; } }
    Ok(RespValue::Integer(n))
}
fn cmd_keys(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let keys = live_keys(store)?;
    Ok(RespValue::Array(Some(keys.into_iter().filter(|k| glob_match(&args[0], k)).map(bulk).collect())))
}
fn cmd_scan(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cursor = parse_cursor(&args[0])?;
    let mut pattern: Option<Vec<u8>> = None;
    let mut count = 10usize;
    let mut ty: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "MATCH" => { if i + 1 >= args.len() { return Err(syntax()); } pattern = Some(args[i + 1].clone()); i += 2; }
            "COUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let n = parse_i64(&args[i + 1])?;
                if n < 1 { return Err(syntax()); }
                count = n as usize;
                i += 2;
            }
            "TYPE" => { if i + 1 >= args.len() { return Err(syntax()); } ty = Some(String::from_utf8_lossy(&args[i + 1]).to_ascii_lowercase()); i += 2; }
            _ => return Err(syntax()),
        }
    }
    let (next, page) = store.scan_raw(cursor, count)?;
    let now = now_ms();
    let mut out = Vec::new();
    for (k, e) in page {
        if e.expire_at_ms.is_some_and(|t| t <= now) {
            store.del_raw(&k)?;
            continue;
        }
        if let Some(p) = &pattern { if !glob_match(p, &k) { continue; } }
        if let Some(t) = &ty {
            let Some((v, _)) = load(store, &k)? else { continue; };
            if type_name(&v) != t { continue; }
        }
        out.push(bulk(k));
    }
    Ok(RespValue::Array(Some(vec![bulk(next.to_string()), RespValue::Array(Some(out))])))
}
fn cmd_randomkey(store: &mut dyn KvStore) -> SqlResult<RespValue> {
    let keys = live_keys(store)?;
    if keys.is_empty() { return Ok(RespValue::Bulk(None)); }
    Ok(bulk(&keys[rand_index(keys.len())]))
}
fn cmd_rename(store: &mut dyn KvStore, args: &[Vec<u8>], nx: bool) -> SqlResult<RespValue> {
    let Some(e) = live_entry(store, &args[0])? else { return Err(error("ERR no such key")); };
    if args[0] == args[1] { return Ok(if nx { RespValue::Integer(0) } else { simple("OK") }); }
    if nx && live_entry(store, &args[1])?.is_some() { return Ok(RespValue::Integer(0)); }
    let db = store.db();
    store.apply_raw(&[
        KvRawOp::Put { db, key: args[1].clone(), value: e.value, expire_at_ms: e.expire_at_ms },
        KvRawOp::Del { db, key: args[0].clone() },
    ])?;
    Ok(if nx { RespValue::Integer(1) } else { simple("OK") })
}
fn live_entry_in(store: &mut dyn KvStore, db: u32, key: &[u8]) -> SqlResult<Option<KvEntry>> {
    let Some(e) = store.get_in(db, key)? else { return Ok(None) };
    if e.expire_at_ms.is_some_and(|t| t <= now_ms()) {
        store.del_in(db, key)?;
        return Ok(None);
    }
    Ok(Some(e))
}
fn cmd_copy(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let db = store.db();
    let mut target = db;
    let mut replace = false;
    let mut i = 2usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "REPLACE" => { replace = true; i += 1; }
            "DB" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let v = parse_i64(&args[i + 1])?;
                if !(0..16).contains(&v) { return Err(error("ERR DB index is out of range")); }
                target = v as u32;
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    if args[0] == args[1] && target == db { return Err(error("ERR source and destination objects are the same")); }
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    if !replace && live_entry_in(store, target, &args[1])?.is_some() { return Ok(RespValue::Integer(0)); }
    store.apply_raw(&[KvRawOp::Put { db: target, key: args[1].clone(), value: e.value, expire_at_ms: e.expire_at_ms }])?;
    Ok(RespValue::Integer(1))
}
fn cmd_move(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let target = parse_i64(&args[1])?;
    if !(0..16).contains(&target) { return Err(error("ERR DB index is out of range")); }
    let target = target as u32;
    if target == store.db() { return Err(error("ERR source and destination objects are the same")); }
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    if live_entry_in(store, target, &args[0])?.is_some() { return Ok(RespValue::Integer(0)); }
    let cur = store.db();
    store.apply_raw(&[
        KvRawOp::Put { db: target, key: args[0].clone(), value: e.value, expire_at_ms: e.expire_at_ms },
        KvRawOp::Del { db: cur, key: args[0].clone() },
    ])?;
    Ok(RespValue::Integer(1))
}
fn cmd_swapdb(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let a = parse_i64(&args[0]).map_err(|_| error("ERR invalid first DB index"))?;
    let b = parse_i64(&args[1]).map_err(|_| error("ERR invalid second DB index"))?;
    if !(0..16).contains(&a) || !(0..16).contains(&b) {
        return Err(error("ERR DB index is out of range"));
    }
    store.swap_db(a as u32, b as u32)?;
    Ok(simple("OK"))
}
const DUMP_MAGIC: &[u8] = b"YASQLDUMP1";
const RDB_VERSION: u16 = 12;
const RDB_DUMP_VERSION: u16 = 10;

fn rdb_crc_reflect(mut data: u64, len: u32) -> u64 {
    data = ((data >> 1) & 0x5555555555555555) | ((data & 0x5555555555555555) << 1);
    data = ((data >> 2) & 0x3333333333333333) | ((data & 0x3333333333333333) << 2);
    data = ((data >> 4) & 0x0F0F0F0F0F0F0F0F) | ((data & 0x0F0F0F0F0F0F0F0F) << 4);
    data = data.swap_bytes();
    data >> (64 - len)
}
fn rdb_crc64(data: &[u8]) -> u64 {
    const POLY: u64 = 0xad93d23594c935a9;
    let mut crc = 0u64;
    for &c in data {
        let mut i = 0x01u16;
        while i & 0xff != 0 {
            let bit = crc & 0x8000000000000000 != 0;
            let b = if c as u16 & i != 0 { !bit } else { bit };
            crc <<= 1;
            if b { crc ^= POLY; }
            i <<= 1;
        }
    }
    rdb_crc_reflect(crc, 64)
}
fn rdb_write_len(out: &mut Vec<u8>, len: usize) {
    if len < 64 { out.push(len as u8); }
    else if len < 16384 { out.push(0x40 | ((len >> 8) as u8 & 0x3f)); out.push((len & 0xff) as u8); }
    else if len <= u32::MAX as usize { out.push(0x80); out.extend_from_slice(&(len as u32).to_be_bytes()); }
    else { out.push(0x81); out.extend_from_slice(&(len as u64).to_be_bytes()); }
}
fn rdb_write_str(out: &mut Vec<u8>, data: &[u8]) {
    rdb_write_len(out, data.len());
    out.extend_from_slice(data);
}
struct LpWriter { body: Vec<u8>, n: u16 }
impl LpWriter {
    fn new() -> Self { LpWriter { body: Vec::new(), n: 0 } }
    fn push_raw(&mut self, enc: &[u8]) {
        self.body.extend_from_slice(enc);
        let l = enc.len() as u64;
        if l <= 127 { self.body.push(l as u8); }
        else if l < 16383 { self.body.push((l >> 7) as u8); self.body.push(((l & 127) as u8) | 128); }
        else if l < 2097151 { self.body.push((l >> 14) as u8); self.body.push((((l >> 7) & 127) as u8) | 128); self.body.push(((l & 127) as u8) | 128); }
        else if l < 268435455 { self.body.push((l >> 21) as u8); self.body.push((((l >> 14) & 127) as u8) | 128); self.body.push((((l >> 7) & 127) as u8) | 128); self.body.push(((l & 127) as u8) | 128); }
        else { self.body.push((l >> 28) as u8); self.body.push((((l >> 21) & 127) as u8) | 128); self.body.push((((l >> 14) & 127) as u8) | 128); self.body.push((((l >> 7) & 127) as u8) | 128); self.body.push(((l & 127) as u8) | 128); }
        self.n = self.n.wrapping_add(1);
    }
    fn int(&mut self, v: i64) {
        let mut enc = Vec::new();
        if (0..=127).contains(&v) { enc.push(v as u8); }
        else if v >= i16::MIN as i64 && v <= i16::MAX as i64 { enc.push(0xF1); enc.extend_from_slice(&(v as i16).to_le_bytes()); }
        else if v >= i32::MIN as i64 && v <= i32::MAX as i64 { enc.push(0xF3); enc.extend_from_slice(&(v as i32).to_le_bytes()); }
        else { enc.push(0xF4); enc.extend_from_slice(&v.to_le_bytes()); }
        self.push_raw(&enc);
    }
    fn string(&mut self, b: &[u8]) {
        let mut enc = Vec::new();
        if b.len() <= 63 { enc.push(0x80 | b.len() as u8); }
        else if b.len() < 4096 { enc.push(0xE0 | ((b.len() >> 8) as u8)); enc.push((b.len() & 0xff) as u8); }
        else { enc.push(0xF0); enc.extend_from_slice(&(b.len() as u32).to_le_bytes()); }
        enc.extend_from_slice(b);
        self.push_raw(&enc);
    }
    fn finish(self) -> Vec<u8> {
        let total = 6 + self.body.len() + 1;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&self.n.to_le_bytes());
        out.extend_from_slice(&self.body);
        out.push(0xFF);
        out
    }
}
fn encode_stream_listpack(entries: &[StreamEntry]) -> Option<Vec<u8>> {
    let first = entries.first()?;
    let master_fields: Vec<&[u8]> = first.fields.iter().map(|(f, _)| f.as_slice()).collect();
    let nf_master = master_fields.len();
    let mut w = LpWriter::new();
    w.int(entries.len() as i64);
    w.int(0);
    w.int(nf_master as i64);
    for f in &master_fields { w.string(f); }
    w.int(0);
    for e in entries {
        let same = e.fields.len() == nf_master && e.fields.iter().zip(master_fields.iter()).all(|((f, _), mf)| f.as_slice() == *mf);
        let flags: i64 = if same { 2 } else { 0 };
        w.int(flags);
        w.int(e.id.0.wrapping_sub(first.id.0) as i64);
        w.int(e.id.1.wrapping_sub(first.id.1) as i64);
        let nf = e.fields.len();
        if !same { w.int(nf as i64); }
        for (f, v) in &e.fields {
            if !same { w.string(f); }
            w.string(v);
        }
        let lp_count = if same { nf + 3 } else { nf * 2 + 4 };
        w.int(lp_count as i64);
    }
    Some(w.finish())
}
fn lp_i64(b: &[u8]) -> Option<i64> { std::str::from_utf8(b).ok()?.parse::<i64>().ok() }
fn rdb_len_usize(data: &[u8], pos: &mut usize) -> Option<usize> {
    let (n, enc) = rdb_read_len(data, pos)?;
    if enc { return None; }
    Some(n)
}
fn rdb_len_u64(data: &[u8], pos: &mut usize) -> Option<u64> {
    rdb_len_usize(data, pos).map(|n| n as u64)
}
fn rdb_encode(v: &KvValue) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    match v {
        KvValue::Str(s) => { out.push(0); rdb_write_str(&mut out, s); }
        KvValue::List(l) => {
            out.push(1); rdb_write_len(&mut out, l.len());
            for e in l { rdb_write_str(&mut out, e); }
        }
        KvValue::Set(s) => {
            out.push(2); rdb_write_len(&mut out, s.len());
            for e in s { rdb_write_str(&mut out, e); }
        }
        KvValue::ZSet(z) => {
            out.push(3); rdb_write_len(&mut out, z.len());
            for (m, sc) in z {
                rdb_write_str(&mut out, m);
                let text = if sc.is_nan() { "nan".to_string() } else if *sc == f64::INFINITY { "inf".into() } else if *sc == f64::NEG_INFINITY { "-inf".into() } else { fmt_rdb_double(*sc) };
                rdb_write_len(&mut out, text.len());
                out.extend_from_slice(text.as_bytes());
            }
        }
        KvValue::Hash(h) => {
            out.push(4); rdb_write_len(&mut out, h.len());
            for f in h { rdb_write_str(&mut out, &f.field); rdb_write_str(&mut out, &f.value); }
        }
        KvValue::Stream(st) => {
            out.push(21);
            let node_count = usize::from(!st.entries.is_empty());
            rdb_write_len(&mut out, node_count);
            if let Some(first) = st.entries.first() {
                let mut nodekey = [0u8; 16];
                nodekey[..8].copy_from_slice(&first.id.0.to_be_bytes());
                nodekey[8..].copy_from_slice(&first.id.1.to_be_bytes());
                rdb_write_str(&mut out, &nodekey);
                let lp = encode_stream_listpack(&st.entries)?;
                rdb_write_str(&mut out, &lp);
            }
            rdb_write_len(&mut out, st.entries.len());
            rdb_write_len(&mut out, st.last_id.0 as usize);
            rdb_write_len(&mut out, st.last_id.1 as usize);
            let first_id = st.entries.first().map(|e| e.id).unwrap_or((0, 0));
            rdb_write_len(&mut out, first_id.0 as usize);
            rdb_write_len(&mut out, first_id.1 as usize);
            rdb_write_len(&mut out, st.max_deleted_entry_id.0 as usize);
            rdb_write_len(&mut out, st.max_deleted_entry_id.1 as usize);
            rdb_write_len(&mut out, st.entries_added as usize);
            rdb_write_len(&mut out, st.groups.len());
            for g in &st.groups {
                rdb_write_str(&mut out, &g.name);
                rdb_write_len(&mut out, g.last_id.0 as usize);
                rdb_write_len(&mut out, g.last_id.1 as usize);
                rdb_write_len(&mut out, g.entries_read.unwrap_or(u64::MAX) as usize);
                rdb_write_len(&mut out, g.pending.len());
                for p in &g.pending {
                    out.extend_from_slice(&p.id.0.to_be_bytes());
                    out.extend_from_slice(&p.id.1.to_be_bytes());
                    out.extend_from_slice(&(p.delivery_time_ms as i64).to_le_bytes());
                    rdb_write_len(&mut out, p.delivery_count as usize);
                }
                rdb_write_len(&mut out, g.consumers.len());
                for c in &g.consumers {
                    rdb_write_str(&mut out, &c.name);
                    out.extend_from_slice(&(c.seen_time_ms as i64).to_le_bytes());
                    let active = c.active_time_ms.unwrap_or(c.seen_time_ms);
                    out.extend_from_slice(&(active as i64).to_le_bytes());
                    let mine: Vec<&PendingEntry> = g.pending.iter().filter(|p| p.consumer == c.name).collect();
                    rdb_write_len(&mut out, mine.len());
                    for p in mine {
                        out.extend_from_slice(&p.id.0.to_be_bytes());
                        out.extend_from_slice(&p.id.1.to_be_bytes());
                    }
                }
            }
        }
        _ => return None,
    }
    Some(out)
}
fn redis_dump_encoded(encoded: &[u8]) -> Option<Vec<u8>> {
    let v = decode_value(encoded).ok()?;
    let mut out = rdb_encode(&v)?;
    out.extend_from_slice(&RDB_DUMP_VERSION.to_le_bytes());
    let crc = rdb_crc64(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Some(out)
}
fn fmt_rdb_double(v: f64) -> String { format!("{}", v) }
fn rdb_read_len(data: &[u8], pos: &mut usize) -> Option<(usize, bool)> {
    let b = *data.get(*pos)?;
    *pos += 1;
    if b & 0xc0 == 0xc0 { return Some(((b & 0x3f) as usize, true)); }
    match b >> 6 {
        0 => Some(((b & 0x3f) as usize, false)),
        1 => { let b2 = *data.get(*pos)?; *pos += 1; Some(((((b & 0x3f) as usize) << 8) | b2 as usize, false)) }
        2 => {
            if b == 0x80 {
                let a: [u8; 4] = data.get(*pos..*pos + 4)?.try_into().ok()?;
                *pos += 4;
                Some((u32::from_be_bytes(a) as usize, false))
            } else if b == 0x81 {
                let a: [u8; 8] = data.get(*pos..*pos + 8)?.try_into().ok()?;
                *pos += 8;
                Some((u64::from_be_bytes(a) as usize, false))
            } else { None }
        }
        _ => None,
    }
}
fn lzf_decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut i = 0usize;
    while i < input.len() {
        let ctrl = input[i] as usize;
        i += 1;
        if ctrl < 32 {
            let len = ctrl + 1;
            if i + len > input.len() { return None; }
            out.extend_from_slice(&input[i..i + len]);
            i += len;
        } else {
            let mut len = ctrl >> 5;
            let mut ref_off = (ctrl & 0x1f) << 8;
            if len == 7 {
                len += *input.get(i)? as usize;
                i += 1;
            }
            ref_off += *input.get(i)? as usize;
            i += 1;
            let ref_pos = out.len().checked_sub(ref_off + 1)?;
            let len = len + 2;
            for k in 0..len {
                let b = *out.get(ref_pos + k)?;
                out.push(b);
            }
        }
        if out.len() > expected { return None; }
    }
    if out.len() != expected { return None; }
    Some(out)
}
fn rdb_read_str(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let (len, enc) = rdb_read_len(data, pos)?;
    if !enc {
        let end = pos.checked_add(len)?;
        if end > data.len() { return None; }
        let out = data[*pos..end].to_vec();
        *pos = end;
        Some(out)
    } else {
        match len {
            0 => { let b = *data.get(*pos)? as i8; *pos += 1; Some(b.to_string().into_bytes()) }
            1 => { let a=[*data.get(*pos)?,*data.get(*pos+1)?]; *pos+=2; Some(i16::from_le_bytes(a).to_string().into_bytes()) }
            2 => { let a:[u8;4] = data.get(*pos..*pos+4)?.try_into().ok()?; *pos+=4; Some(i32::from_le_bytes(a).to_string().into_bytes()) }
            3 => {
                let (clen, enc2) = rdb_read_len(data, pos)?;
                if enc2 { return None; }
                let (ulen, enc3) = rdb_read_len(data, pos)?;
                if enc3 { return None; }
                let end = pos.checked_add(clen)?;
                if end > data.len() { return None; }
                let comp = &data[*pos..end];
                *pos = end;
                lzf_decompress(comp, ulen)
            }
            _ => None,
        }
    }
}
fn rdb_read_f64_text(data: &[u8], pos: &mut usize) -> Option<f64> {
    let b = *data.get(*pos)?; *pos += 1;
    if b == 253 { return Some(f64::NAN); }
    if b == 254 { return Some(f64::INFINITY); }
    if b == 255 { return Some(f64::NEG_INFINITY); }
    let end = pos.checked_add(b as usize)?;
    if end > data.len() { return None; }
    let s = std::str::from_utf8(&data[*pos..end]).ok()?;
    *pos = end;
    s.parse::<f64>().ok()
}
fn listpack_decode(data: &[u8]) -> Option<Vec<Vec<u8>>> {
    if data.len() < 7 { return None; }
    let total = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    if total != data.len() { return None; }
    let mut pos = 6usize;
    let mut out = Vec::new();
    while pos < data.len() {
        let b = data[pos];
        if b == 0xFF { break; }
        let start = pos;
        let val: Vec<u8>;
        if b & 0x80 == 0 {
            val = ((b & 0x7f) as i64).to_string().into_bytes();
            pos += 1;
        } else if b & 0xC0 == 0x80 {
            let len = (b & 0x3f) as usize;
            pos += 1;
            let end = pos.checked_add(len)?;
            if end > data.len() { return None; }
            val = data[pos..end].to_vec();
            pos = end;
        } else if b & 0xE0 == 0xC0 {
            let raw = (((b & 0x1f) as u16) << 8) | *data.get(pos + 1)? as u16;
            let v = if raw & 0x1000 != 0 { (raw as i32) - (1 << 13) } else { raw as i32 };
            val = v.to_string().into_bytes();
            pos += 2;
        } else if b & 0xF0 == 0xE0 {
            let len = (((b & 0x0f) as usize) << 8) | *data.get(pos + 1)? as usize;
            pos += 2;
            let end = pos.checked_add(len)?;
            if end > data.len() { return None; }
            val = data[pos..end].to_vec();
            pos = end;
        } else {
            match b {
                0xF0 => {
                    let len = u32::from_le_bytes(data.get(pos + 1..pos + 5)?.try_into().ok()?) as usize;
                    pos += 5;
                    let end = pos.checked_add(len)?;
                    if end > data.len() { return None; }
                    val = data[pos..end].to_vec();
                    pos = end;
                }
                0xF1 => { let v = i16::from_le_bytes(data.get(pos + 1..pos + 3)?.try_into().ok()?); val = v.to_string().into_bytes(); pos += 3; }
                0xF2 => {
                    let a = data.get(pos + 1..pos + 4)?;
                    let mut raw = ((a[0] as u32) | ((a[1] as u32) << 8) | ((a[2] as u32) << 16)) as i32;
                    if raw & 0x800000 != 0 { raw |= !0xFFFFFF; }
                    val = raw.to_string().into_bytes(); pos += 4;
                }
                0xF3 => { let v = i32::from_le_bytes(data.get(pos + 1..pos + 5)?.try_into().ok()?); val = v.to_string().into_bytes(); pos += 5; }
                0xF4 => { let v = i64::from_le_bytes(data.get(pos + 1..pos + 9)?.try_into().ok()?); val = v.to_string().into_bytes(); pos += 9; }
                _ => return None,
            }
        }
        let entry_len = pos - start;
        let bl = if entry_len <= 127 { 1 } else if entry_len < 16383 { 2 } else if entry_len < 2097151 { 3 } else if entry_len < 268435455 { 4 } else { 5 };
        if pos + bl > data.len() { return None; }
        pos += bl;
        out.push(val);
    }
    Some(out)
}
fn rdb_decode_object(data: &[u8], pos: &mut usize) -> Option<KvValue> {
    let ty = *data.get(*pos)?; *pos += 1;
    match ty {
        0 => Some(KvValue::Str(rdb_read_str(data, pos)?)),
        1 => {
            let (n, enc) = rdb_read_len(data, pos)?; if enc { return None; }
            let mut l = Vec::with_capacity(n.min(1024));
            for _ in 0..n { l.push(rdb_read_str(data, pos)?); }
            Some(KvValue::List(l))
        }
        2 => {
            let (n, enc) = rdb_read_len(data, pos)?; if enc { return None; }
            let mut s = Vec::with_capacity(n.min(1024));
            for _ in 0..n { s.push(rdb_read_str(data, pos)?); }
            Some(KvValue::Set(s))
        }
        3 | 5 => {
            let (n, enc) = rdb_read_len(data, pos)?; if enc { return None; }
            let mut z = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                let m = rdb_read_str(data, pos)?;
                let sc = if ty == 5 {
                    let a: [u8; 8] = data.get(*pos..*pos + 8)?.try_into().ok()?;
                    *pos += 8;
                    f64::from_le_bytes(a)
                } else { rdb_read_f64_text(data, pos)? };
                z.push((m, sc));
            }
            z.sort_by(|a,b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            Some(KvValue::ZSet(z))
        }
        4 => {
            let (n, enc) = rdb_read_len(data, pos)?; if enc { return None; }
            let mut h = Vec::with_capacity(n.min(1024));
            for _ in 0..n { let f = rdb_read_str(data, pos)?; let v = rdb_read_str(data, pos)?; h.push(HashField { field: f, value: v, expire_at_ms: None }); }
            Some(KvValue::Hash(h))
        }
        16 => {
            let raw = rdb_read_str(data, pos)?;
            let els = listpack_decode(&raw)?;
            if !els.len().is_multiple_of(2) { return None; }
            let mut h = Vec::with_capacity(els.len() / 2);
            for p in els.as_chunks::<2>().0 { h.push(HashField { field: p[0].clone(), value: p[1].clone(), expire_at_ms: None }); }
            Some(KvValue::Hash(h))
        }
        17 => {
            let raw = rdb_read_str(data, pos)?;
            let els = listpack_decode(&raw)?;
            if !els.len().is_multiple_of(2) { return None; }
            let mut z = Vec::with_capacity(els.len() / 2);
            for p in els.as_chunks::<2>().0 {
                let sc = std::str::from_utf8(&p[1]).ok()?.parse::<f64>().ok()?;
                z.push((p[0].clone(), sc));
            }
            z.sort_by(|a,b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            Some(KvValue::ZSet(z))
        }
        20 => {
            let raw = rdb_read_str(data, pos)?;
            Some(KvValue::Set(listpack_decode(&raw)?))
        }
        18 => {
            let (n, enc) = rdb_read_len(data, pos)?; if enc { return None; }
            let mut l = Vec::new();
            for _ in 0..n {
                let (container, enc) = rdb_read_len(data, pos)?; if enc { return None; }
                let raw = rdb_read_str(data, pos)?;
                if container == 1 { l.push(raw); }
                else if container == 2 { l.extend(listpack_decode(&raw)?); }
                else { return None; }
            }
            Some(KvValue::List(l))
        }
        11 => {
            let raw = rdb_read_str(data, pos)?;
            if raw.len() < 8 { return None; }
            let enc = u32::from_le_bytes(raw[0..4].try_into().ok()?);
            let n = u32::from_le_bytes(raw[4..8].try_into().ok()?) as usize;
            let w = enc as usize;
            if !matches!(w, 2|4|8) || raw.len() < 8 + n * w { return None; }
            let mut s = Vec::with_capacity(n);
            for i in 0..n {
                let p = 8 + i * w;
                let v: i64 = match w { 2 => i16::from_le_bytes(raw[p..p+2].try_into().ok()?) as i64, 4 => i32::from_le_bytes(raw[p..p+4].try_into().ok()?) as i64, _ => i64::from_le_bytes(raw[p..p+8].try_into().ok()?) };
                s.push(v.to_string().into_bytes());
            }
            Some(KvValue::Set(s))
        }
        15 | 19 | 21 => {
            let nodes = rdb_len_usize(data, pos)?;
            let mut entries: Vec<StreamEntry> = Vec::new();
            for _ in 0..nodes {
                let nk = rdb_read_str(data, pos)?;
                if nk.len() != 16 { return None; }
                let master_ms = u64::from_be_bytes(nk[0..8].try_into().ok()?);
                let master_seq = u64::from_be_bytes(nk[8..16].try_into().ok()?);
                let raw = rdb_read_str(data, pos)?;
                let els = listpack_decode(&raw)?;
                if els.len() < 4 { return None; }
                let master_n = lp_i64(els.get(2)?)?;
                if master_n < 0 { return None; }
                let master_n = master_n as usize;
                if els.len() < 4 + master_n { return None; }
                let master_fields = &els[3..3 + master_n];
                let mut i = 4 + master_n;
                while i < els.len() {
                    let flags = lp_i64(els.get(i)?)?;
                    let dms = lp_i64(els.get(i + 1)?)?;
                    let dseq = lp_i64(els.get(i + 2)?)?;
                    i += 3;
                    let same = flags & 2 != 0;
                    let nf = if same { master_n } else {
                        let v = lp_i64(els.get(i)?)?;
                        if v < 0 { return None; }
                        i += 1;
                        v as usize
                    };
                    let mut fields = Vec::with_capacity(nf);
                    let mut mf_iter = master_fields.iter();
                    for _ in 0..nf {
                        let f = if same {
                            mf_iter.next()?.clone()
                        } else {
                            let x = els.get(i)?.clone();
                            i += 1;
                            x
                        };
                        let v = els.get(i)?.clone(); i += 1;
                        fields.push((f, v));
                    }
                    let _lp_count = lp_i64(els.get(i)?)?;
                    i += 1;
                    if flags & 1 == 0 {
                        entries.push(StreamEntry {
                            id: (master_ms.wrapping_add(dms as u64), master_seq.wrapping_add(dseq as u64)),
                            fields,
                        });
                    }
                }
            }
            entries.sort_by_key(|e| e.id);
            let _length = rdb_len_usize(data, pos)?;
            let last_id = (rdb_len_u64(data, pos)?, rdb_len_u64(data, pos)?);
            let (first_id, max_deleted_entry_id, entries_added) = if ty >= 19 {
                let first_id = (rdb_len_u64(data, pos)?, rdb_len_u64(data, pos)?);
                let max_deleted = (rdb_len_u64(data, pos)?, rdb_len_u64(data, pos)?);
                let added = rdb_len_u64(data, pos)?;
                (first_id, max_deleted, added)
            } else {
                ((0, 0), (0, 0), entries.len() as u64)
            };
            let _ = first_id;
            let ng = rdb_len_usize(data, pos)?;
            let mut groups = Vec::new();
            for _ in 0..ng {
                let name = rdb_read_str(data, pos)?;
                let gid_ms = rdb_len_u64(data, pos)?;
                let gid_seq = rdb_len_u64(data, pos)?;
                let entries_read = if ty >= 19 {
                    let off = rdb_len_u64(data, pos)?;
                    if off == u64::MAX { None } else { Some(off) }
                } else { None };
                let pel_n = rdb_len_usize(data, pos)?;
                let mut pel: Vec<((u64,u64), u64, u64)> = Vec::new();
                for _ in 0..pel_n {
                    let idb = data.get(*pos..*pos + 16)?; *pos += 16;
                    let id = (u64::from_be_bytes(idb[0..8].try_into().ok()?), u64::from_be_bytes(idb[8..16].try_into().ok()?));
                    let tbytes: [u8;8] = data.get(*pos..*pos + 8)?.try_into().ok()?; *pos += 8;
                    let t = i64::from_le_bytes(tbytes) as u64;
                    let dc = rdb_len_u64(data, pos)?;
                    pel.push((id, t, dc));
                }
                let nc = rdb_len_usize(data, pos)?;
                let mut consumers = Vec::new();
                let mut owner: Vec<((u64,u64), Vec<u8>)> = Vec::new();
                for _ in 0..nc {
                    let cname = rdb_read_str(data, pos)?;
                    let seen_b: [u8;8] = data.get(*pos..*pos + 8)?.try_into().ok()?; *pos += 8;
                    let seen = i64::from_le_bytes(seen_b) as u64;
                    let active = if ty >= 21 {
                        let ab: [u8;8] = data.get(*pos..*pos + 8)?.try_into().ok()?; *pos += 8;
                        Some(i64::from_le_bytes(ab) as u64)
                    } else { Some(seen) };
                    let cp_n = rdb_len_usize(data, pos)?;
                    for _ in 0..cp_n {
                        let idb = data.get(*pos..*pos + 16)?; *pos += 16;
                        let id = (u64::from_be_bytes(idb[0..8].try_into().ok()?), u64::from_be_bytes(idb[8..16].try_into().ok()?));
                        owner.push((id, cname.clone()));
                    }
                    consumers.push(StreamConsumer { name: cname, seen_time_ms: seen, active_time_ms: active });
                }
                let mut pending = Vec::new();
                for (id, t, dc) in pel {
                    let cons = owner.iter().find(|(i, _)| *i == id).map(|(_, n)| n.clone()).unwrap_or_default();
                    pending.push(PendingEntry { id, consumer: cons, delivery_time_ms: t, delivery_count: dc });
                }
                groups.push(StreamGroup { name, last_id: (gid_ms, gid_seq), entries_read, consumers, pending });
            }
            Some(KvValue::Stream(StreamData { entries, last_id, entries_added, max_deleted_entry_id, groups }))
        }
        _ => None,
    }
}
fn redis_restore_encoded(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 10 { return Err("ERR DUMP payload version or checksum are wrong".into()); }
    let body = &data[..data.len()-8];
    let crc = u64::from_le_bytes(data[data.len()-8..].try_into().map_err(|_| "ERR DUMP payload version or checksum are wrong")?);
    if rdb_crc64(body) != crc { return Err("ERR DUMP payload version or checksum are wrong".into()); }
    let ver = u16::from_le_bytes(body[body.len()-2..].try_into().map_err(|_| "ERR DUMP payload version or checksum are wrong")?);
    if ver == 0 || ver > RDB_VERSION { return Err("ERR DUMP payload version or checksum are wrong".into()); }
    let obj = &body[..body.len()-2];
    let mut pos = 0usize;
    let v = rdb_decode_object(obj, &mut pos).ok_or_else(|| "ERR DUMP payload version or checksum are wrong".to_string())?;
    if pos != obj.len() { return Err("ERR DUMP payload version or checksum are wrong".into()); }
    Ok(encode_value(&v))
}
fn cmd_dump(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Bulk(None)); };
    if let Some(dump) = redis_dump_encoded(&e.value) {
        return Ok(RespValue::Bulk(Some(dump)));
    }
    let mut out = DUMP_MAGIC.to_vec();
    out.extend_from_slice(&(e.value.len() as u64).to_le_bytes());
    out.extend_from_slice(&e.value);
    Ok(RespValue::Bulk(Some(out)))
}
fn cmd_restore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let ttl = parse_i64(&args[1])?;
    if ttl < 0 { return Err(error("ERR Invalid TTL value, must be >= 0")); }
    let mut replace = false;
    let mut absttl = false;
    let mut seen_meta = false;
    let mut i = 3usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "REPLACE" => { replace = true; i += 1; }
            "ABSTTL" => { absttl = true; i += 1; }
            "IDLETIME" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                if seen_meta { return Err(syntax()); }
                let v = parse_i64(&args[i + 1]).map_err(|_| error("ERR value is not an integer or out of range"))?;
                if v < 0 { return Err(error("ERR Invalid IDLETIME value, must be >= 0")); }
                seen_meta = true;
                i += 2;
            }
            "FREQ" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                if seen_meta { return Err(syntax()); }
                let v = parse_i64(&args[i + 1]).map_err(|_| error("ERR value is not an integer or out of range"))?;
                if !(0..=255).contains(&v) { return Err(error("ERR Invalid FREQ value, must be >= 0 and <= 255")); }
                seen_meta = true;
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    if !replace && live_entry(store, &args[0])?.is_some() {
        return Err(error("BUSYKEY Target key name already exists."));
    }
    let data = &args[2];
    let raw = if data.starts_with(DUMP_MAGIC) {
        if data.len() < DUMP_MAGIC.len() + 8 { return Err(error("ERR DUMP payload version or checksum are wrong")); }
        let p = DUMP_MAGIC.len();
        let len = u64::from_le_bytes(data[p..p + 8].try_into().unwrap()) as usize;
        if p + 8 + len != data.len() { return Err(error("ERR DUMP payload version or checksum are wrong")); }
        let r = data[p + 8..].to_vec();
        decode_value(&r)?;
        r
    } else {
        redis_restore_encoded(data).map_err(error)?
    };
    let exp = if ttl == 0 { None } else if absttl { Some(ttl) } else { Some(now_ms().saturating_add(ttl)) };
    store.set_raw(&args[0], raw, exp)?;
    clear_raw_key(store.db(), &args[0]);
    Ok(simple("OK"))
}
fn cmd_object(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let sub = upper(&args[0]);
    match sub.as_str() {
        "HELP" => Ok(RespValue::Array(Some(vec![RespValue::Simple("OBJECT <subcommand> [<arg> [value] [opt] ...]. Subcommands are:".into()),RespValue::Simple("ENCODING <key>".into()),RespValue::Simple("    Return the kind of internal representation used in order to store the value".into()),RespValue::Simple("    associated with a <key>.".into()),RespValue::Simple("FREQ <key>".into()),RespValue::Simple("    Return the access frequency index of the <key>. The returned integer is".into()),RespValue::Simple("    proportional to the logarithm of the recent access frequency of the key.".into()),RespValue::Simple("IDLETIME <key>".into()),RespValue::Simple("    Return the idle time of the <key>, that is the approximated number of".into()),RespValue::Simple("    seconds elapsed since the last access to the key.".into()),RespValue::Simple("REFCOUNT <key>".into()),RespValue::Simple("    Return the number of references of the value associated with the specified".into()),RespValue::Simple("    <key>.".into()),RespValue::Simple("HELP".into()),RespValue::Simple("    Print this help.".into()),]))),
        "ENCODING" | "REFCOUNT" | "IDLETIME" | "FREQ" => {
            if args.len() != 2 { return Err(error("ERR wrong number of arguments for 'object|encoding' command")); }
            let db = store.db();
            let Some((v, _)) = load(store, &args[1])? else { return Ok(RespValue::Bulk(None)); };
            match sub.as_str() {
                "ENCODING" => Ok(bulk(match &v {
                    KvValue::Str(s) => {
                        if is_raw_key(db, &args[1]) { "raw" }
                        else if let Ok(text) = std::str::from_utf8(s) {
                            let is_int = text.parse::<i64>().ok().is_some_and(|n| text == n.to_string());
                            if is_int { "int" } else if s.len() <= 44 { "embstr" } else { "raw" }
                        } else { "raw" }
                    }
                    KvValue::Hll(s) => {
                        let text = std::str::from_utf8(s).ok();
                        let is_int = text.and_then(|t| t.parse::<i64>().ok())
                            .is_some_and(|n| text == Some(n.to_string().as_str()));
                        if is_int { "int" } else if text.is_none() || s.len() > 44 { "raw" } else { "embstr" }
                    }
                    KvValue::Hash(h) => if h.iter().any(|f| f.expire_at_ms.is_some()) || is_listpackex(db, &args[1]) { "listpackex" } else { "listpack" },
                    KvValue::Set(s) => {
                        let all_ints = !s.is_empty() && s.iter().all(|m| {
                            let Ok(t) = std::str::from_utf8(m) else { return false; };
                            t.parse::<i64>().ok().is_some_and(|n| t == n.to_string())
                        });
                        if all_ints { "intset" } else { "listpack" }
                    }
                    KvValue::List(_) => "listpack",
                    KvValue::ZSet(_) => "listpack",
                    KvValue::Stream(_) => "stream",
                })),
                "REFCOUNT" => {
                    let shared = match &v {
                        KvValue::Str(s) => std::str::from_utf8(s).ok()
                            .is_some_and(|t| t.parse::<i64>().ok()
                                .is_some_and(|n| (0..10000).contains(&n) && t == n.to_string())),
                        _ => false,
                    };
                    Ok(RespValue::Integer(if shared { 2147483647 } else { 1 }))
                }
                "IDLETIME" => Ok(RespValue::Integer(key_idle_seconds(db, &args[1]).unwrap_or(0))),
                "FREQ" => {
                    if !LFU_POLICY.load(Ordering::Relaxed) {
                        return Err(error("ERR An LFU maxmemory policy is not selected, access frequency not tracked. Please note that when switching between policies at runtime LRU and LFU data will take some time to adjust."));
                    }
                    Ok(RespValue::Integer(0))
                }
                _ => Ok(RespValue::Integer(0)),
            }
        }
        _ => Err(error(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try OBJECT HELP.", sub))),
    }
}

// -- strings ---------------------------------------------------------------
fn cmd_get(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(match get_string(store, &args[0])? { Some((s, _)) => bulk(s), None => RespValue::Bulk(None) })
}
fn cmd_set(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let key = &args[0];
    let value = args[1].clone();
    let (mut nx, mut xx, mut get_old, mut keepttl) = (false, false, false, false);
    let mut expire_at: Option<i64> = None;
    let mut expiry_seen = false;
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "NX" => { nx = true; i += 1; }
            "XX" => { xx = true; i += 1; }
            "GET" => { get_old = true; i += 1; }
            "KEEPTTL" => { keepttl = true; expiry_seen = true; i += 1; }
            o @ ("EX" | "PX" | "EXAT" | "PXAT") => {
                if expiry_seen { return Err(syntax()); }
                expiry_seen = true;
                if i + 1 >= args.len() { return Err(syntax()); }
                let n = parse_i64(&args[i + 1])?;
                if n <= 0 { return Err(error("ERR invalid expire time in 'set' command")); }
                let now = now_ms();
                expire_at = Some(match o {
                    "EX" => now.saturating_add(n.saturating_mul(1000)),
                    "PX" => now.saturating_add(n),
                    "EXAT" => n.saturating_mul(1000),
                    _ => n,
                });
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    if nx && xx { return Err(syntax()); }
    if keepttl && expire_at.is_some() { return Err(syntax()); }
    let old = live_entry(store, key)?;
    let old_reply = if get_old {
        match old.as_ref() {
            Some(e) => match decode_value(&e.value)? {
                KvValue::Str(s) => bulk(s),
                _ => return Err(wrongtype()),
            },
            None => RespValue::Bulk(None),
        }
    } else { simple("OK") };
    let exists = old.is_some();
    if (nx && exists) || (xx && !exists) {
        return Ok(if get_old { old_reply } else { RespValue::Bulk(None) });
    }
    let exp = if keepttl { old.as_ref().and_then(|e| e.expire_at_ms) } else { expire_at };
    store.set_raw(key, encode_value(&KvValue::Str(value)), exp)?;
    clear_raw_key(store.db(), key);
    Ok(old_reply)
}
fn cmd_setnx(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if live_entry(store, &args[0])?.is_some() { return Ok(RespValue::Integer(0)); }
    store.set_raw(&args[0], encode_value(&KvValue::Str(args[1].clone())), None)?;
    clear_raw_key(store.db(), &args[0]);
    Ok(RespValue::Integer(1))
}
fn cmd_setex(store: &mut dyn KvStore, args: &[Vec<u8>], ms: bool) -> SqlResult<RespValue> {
    let n = parse_i64(&args[1])?;
    if n <= 0 {
        let cmd = if ms { "psetex" } else { "setex" };
        return Err(error(format!("ERR invalid expire time in '{}' command", cmd)));
    }
    let exp = now_ms().saturating_add(if ms { n } else { n.saturating_mul(1000) });
    store.set_raw(&args[0], encode_value(&KvValue::Str(args[2].clone())), Some(exp))?;
    clear_raw_key(store.db(), &args[0]);
    Ok(simple("OK"))
}
fn cmd_getset(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let old = match get_string(store, &args[0])? {
        Some((s, _)) => RespValue::Bulk(Some(s)),
        None => RespValue::Bulk(None),
    };
    store.set_raw(&args[0], encode_value(&KvValue::Str(args[1].clone())), None)?;
    Ok(old)
}
fn cmd_getdel(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let v = match get_string(store, &args[0])? {
        Some((s, _)) => RespValue::Bulk(Some(s)),
        None => return Ok(RespValue::Bulk(None)),
    };
    store.del_raw(&args[0])?;
    Ok(v)
}
fn cmd_getex(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    // Validate option syntax/conflicts before touching the key, but defer
    // numeric expiry parsing/positivity until the key exists (Redis behavior).
    let mut opt: Option<(u8, Option<Vec<u8>>)> = None;
    let mut i = 1;
    while i < args.len() {
        if opt.is_some() {
            return Err(syntax());
        }
        match upper(&args[i]).as_str() {
            "PERSIST" => { opt = Some((0, None)); i += 1; }
            o @ ("EX" | "PX" | "EXAT" | "PXAT") => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let kind = match o { "EX" => 1, "PX" => 2, "EXAT" => 3, _ => 4 };
                opt = Some((kind, Some(args[i + 1].clone())));
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    let Some(e) = live_entry(store, &args[0])? else { return Ok(RespValue::Bulk(None)) };
    let KvValue::Str(s) = decode_value(&e.value)? else { return Err(wrongtype()); };
    if let Some((kind, raw)) = opt {
        if kind == 0 {
            if e.expire_at_ms.is_some() { store.set_raw(&args[0], e.value, None)?; }
        } else {
            let n = parse_i64(raw.as_deref().unwrap_or(b""))?;
            if n <= 0 { return Err(error("ERR invalid expire time in 'getex' command")); }
            let now = now_ms();
            let when = match kind {
                1 => now.saturating_add(n.saturating_mul(1000)),
                2 => now.saturating_add(n),
                3 => n.saturating_mul(1000),
                _ => n,
            };
            if when <= now { store.del_raw(&args[0])?; } else { store.set_raw(&args[0], e.value, Some(when))?; }
        }
    }
    Ok(RespValue::Bulk(Some(s)))
}

fn cmd_append(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cur = get_string(store, &args[0])?;
    let exp = cur.as_ref().and_then(|(_, e)| *e);
    let mut s = cur.map(|(s, _)| s).unwrap_or_default();
    s.extend_from_slice(&args[1]);
    let len = s.len() as i64;
    store.set_raw(&args[0], encode_value(&KvValue::Str(s)), exp)?;
    mark_raw_key(store.db(), &args[0]);
    Ok(RespValue::Integer(len))
}
fn cmd_strlen(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(get_string(store, &args[0])?.map(|(s, _)| s.len() as i64).unwrap_or(0)))
}
fn cmd_getrange(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let start = parse_i64(&args[1])?;
    let end = parse_i64(&args[2])?;
    let s = match get_string(store, &args[0])? { Some((s, _)) => s, None => return Ok(bulk("")) };
    if start < 0 && end < 0 && start > end { return Ok(bulk("")); }
    let len = s.len() as i64;
    let mut a = if start < 0 { len + start } else { start };
    let mut b = if end < 0 { len + end } else { end };
    if a < 0 { a = 0; }
    if b >= len { b = len - 1; }
    if b < 0 { b = 0; }
    if a > b || a >= len || len == 0 { return Ok(bulk("")); }
    Ok(RespValue::Bulk(Some(s[a as usize..=b as usize].to_vec())))
}
fn cmd_setrange(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let off = parse_i64(&args[1])?;
    if off < 0 { return Err(error("ERR offset is out of range")); }
    let off = off as usize;
    if off + args[2].len() > 512 * 1024 * 1024 { return Err(error("ERR string exceeds maximum allowed size (proto-max-bulk-len)")); }
    let cur = get_string(store, &args[0])?;
    let exp = cur.as_ref().and_then(|(_, e)| *e);
    let mut s = cur.map(|(s, _)| s).unwrap_or_default();
    if args[2].is_empty() { return Ok(RespValue::Integer(s.len() as i64)); }
    if s.len() < off + args[2].len() { s.resize(off + args[2].len(), 0); }
    s[off..off + args[2].len()].copy_from_slice(&args[2]);
    let n = s.len() as i64;
    store.set_raw(&args[0], encode_value(&KvValue::Str(s)), exp)?;
    mark_raw_key(store.db(), &args[0]);
    Ok(RespValue::Integer(n))
}
fn cmd_mget(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let mut out = Vec::new();
    for k in args {
        let r = match load(store, k)? {
            Some((KvValue::Str(s), _)) => RespValue::Bulk(Some(s)),
            _ => RespValue::Bulk(None),
        };
        out.push(r);
    }
    Ok(RespValue::Array(Some(out)))
}
fn cmd_mset(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 2 || !args.len().is_multiple_of(2) { return Err(error("ERR wrong number of arguments for 'mset' command")); }
    let db = store.db();
    let mut ops = Vec::with_capacity(args.len() / 2);
    let mut i = 0;
    while i < args.len() {
        ops.push(KvRawOp::Put { db, key: args[i].clone(), value: encode_value(&KvValue::Str(args[i + 1].clone())), expire_at_ms: None });
        i += 2;
    }
    store.apply_raw(&ops)?;
    Ok(simple("OK"))
}
fn cmd_msetnx(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 2 || !args.len().is_multiple_of(2) { return Err(error("ERR wrong number of arguments for 'msetnx' command")); }
    for i in (0..args.len()).step_by(2) {
        if live_entry(store, &args[i])?.is_some() { return Ok(RespValue::Integer(0)); }
    }
    cmd_mset(store, args)?;
    Ok(RespValue::Integer(1))
}

fn incrby_impl(store: &mut dyn KvStore, key: &[u8], delta: i64) -> SqlResult<RespValue> {
    let cur = get_string(store, key)?;
    let exp = cur.as_ref().and_then(|(_, e)| *e);
    let old = match cur { None => 0i64, Some((s, _)) => parse_i64(&s)? };
    let new = old.checked_add(delta).ok_or_else(|| error("ERR increment or decrement would overflow"))?;
    store.set_raw(key, encode_value(&KvValue::Str(new.to_string().into_bytes())), exp)?;
    Ok(RespValue::Integer(new))
}
fn cmd_incrby_arg(store: &mut dyn KvStore, args: &[Vec<u8>], sign: i64) -> SqlResult<RespValue> {
    let delta = parse_i64(&args[1])?;
    let d = delta.checked_mul(sign).ok_or_else(|| error("ERR decrement would overflow"))?;
    incrby_impl(store, &args[0], d)
}
fn parse_hex_float_str(s: &str) -> Option<f64> {
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') { (true, r) }
        else if let Some(r) = s.strip_prefix('+') { (false, r) } else { (false, s) };
    let body = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))?;
    let (mant, pexp) = match body.find(['p', 'P']) {
        Some(pos) => (&body[..pos], body[pos + 1..].parse::<i32>().ok()?),
        None => (body, 0),
    };
    if mant.is_empty() { return None; }
    let mut val = 0.0f64;
    let mut frac = 0i32;
    let mut dot = false;
    let mut any = false;
    for ch in mant.chars() {
        if ch == '.' { if dot { return None; } dot = true; continue; }
        let d = ch.to_digit(16)? as f64;
        any = true;
        val = val * 16.0 + d;
        if dot { frac += 1; }
    }
    if !any { return None; }
    let mut v = val * 16.0f64.powi(-frac) * 2.0f64.powi(pexp);
    if neg { v = -v; }
    Some(v)
}
fn parse_float_input(b: &[u8]) -> SqlResult<f64> {
    let s = std::str::from_utf8(b).map_err(|_| error("ERR value is not a valid float"))?;
    let t = s.strip_prefix('-').or_else(|| s.strip_prefix('+')).unwrap_or(s);
    let is_hex = t.starts_with("0x") || t.starts_with("0X");
    let v = if is_hex {
        parse_hex_float_str(s).ok_or_else(|| error("ERR value is not a valid float"))?
    } else {
        s.parse::<f64>().map_err(|_| error("ERR value is not a valid float"))?
    };
    if v.is_nan() { return Err(error("ERR value is not a valid float")); }
    Ok(v)
}
fn parse_float_arg(b: &[u8]) -> SqlResult<f64> {
    let v = parse_float_input(b)?;
    if !v.is_finite() { return Err(error("ERR value is NaN or Infinity")); }
    Ok(v)
}
#[derive(Clone)]
struct Big2(Vec<u32>);
impl Big2 {
    fn from_u64(v: u64) -> Self { let mut out = vec![v as u32, (v >> 32) as u32]; while out.last() == Some(&0) && out.len() > 1 { out.pop(); } Big2(out) }
    fn from_digits(ds: &[u8]) -> Self { let mut v = Big2(vec![0]); for &d in ds { if d.is_ascii_digit() { v.mul_add10((d - b'0') as u32); } } v }
    fn trim(&mut self) { while self.0.len() > 1 && *self.0.last().unwrap() == 0 { self.0.pop(); } }
    fn is_zero(&self) -> bool { self.0.iter().all(|x| *x == 0) }
    fn mul_add10(&mut self, d: u32) { let mut carry = d as u64; for x in &mut self.0 { let t = *x as u64 * 10 + carry; *x = t as u32; carry = t >> 32; } if carry > 0 { self.0.push(carry as u32); } }
    fn mul_add16(&mut self, d: u32) { let mut carry = d as u64; for x in &mut self.0 { let t = *x as u64 * 16 + carry; *x = t as u32; carry = t >> 32; } if carry > 0 { self.0.push(carry as u32); } }
    fn mul10(&mut self) { self.mul_add10(0); }
    fn bit_len(&self) -> usize { let mut i = self.0.len(); while i > 0 && self.0[i-1] == 0 { i -= 1; } if i == 0 { 0 } else { (i-1)*32 + (32 - self.0[i-1].leading_zeros() as usize) } }
    fn bit(&self, i: usize) -> bool { let w = i / 32; w < self.0.len() && ((self.0[w] >> (i % 32)) & 1) != 0 }
    fn any_below(&self, bits: usize) -> bool {
        if bits == 0 { return false; }
        let w = bits / 32;
        let r = bits % 32;
        if self.0.iter().take(w.min(self.0.len())).any(|&x| x != 0) { return true; }
        w < self.0.len() && r > 0 && (self.0[w] & ((1u32 << r) - 1)) != 0
    }
    fn shr(&self, k: usize) -> Self { let w = k / 32; let r = k % 32; let mut out = Vec::new(); let mut i = w; while i < self.0.len() { let lo = self.0[i] >> r; let hi = if r > 0 && i + 1 < self.0.len() { self.0[i+1] << (32 - r) } else { 0 }; out.push(lo | hi); i += 1; } if out.is_empty() { out.push(0); } let mut b = Big2(out); b.trim(); b }
    fn shl(&self, k: usize) -> Self { let w = k / 32; let r = k % 32; let mut out = vec![0u32; w]; let mut carry = 0u32; for &x in &self.0 { if r == 0 { out.push(x); } else { out.push((x << r) | carry); carry = x >> (32 - r); } } if r > 0 && carry != 0 { out.push(carry); } let mut b = Big2(out); b.trim(); b }
    fn inc(&mut self) { let mut c = 1u64; for x in &mut self.0 { let t = *x as u64 + c; *x = t as u32; c = t >> 32; if c == 0 { break; } } if c > 0 { self.0.push(c as u32); } }
    fn to_dec(&self) -> String { let mut t = self.clone(); t.trim(); if t.is_zero() { return "0".into(); } let mut parts = Vec::new(); while !t.is_zero() { let mut rem = 0u64; let mut q = vec![0u32; t.0.len()]; for i in (0..t.0.len()).rev() { let cur = (rem << 32) + t.0[i] as u64; q[i] = (cur / 1_000_000_000) as u32; rem = cur % 1_000_000_000; } t = Big2(q); t.trim(); parts.push(format!("{:09}", rem)); } let raw = parts.pop().unwrap_or_else(|| "0".into()); let mut s = raw.trim_start_matches('0').to_string(); if s.is_empty() { s.push('0'); } while let Some(p) = parts.pop() { s.push_str(&p); } s }
    fn to_u64(&self) -> u64 { let lo = self.0.first().copied().unwrap_or(0) as u64; let hi = self.0.get(1).copied().unwrap_or(0) as u64; lo | (hi << 32) }
    fn div_mod_u64(&self, d: u64) -> (Big2, u64) {
        let mut q = vec![0u32; self.0.len()];
        let mut rem = 0u64;
        for i in (0..self.0.len()).rev() {
            let cur = ((rem as u128) << 32) | self.0[i] as u128;
            q[i] = (cur / d as u128) as u32;
            rem = (cur % d as u128) as u64;
        }
        let mut b = Big2(q); b.trim(); (b, rem)
    }
    fn shr_round(&self, k: usize) -> Self {
        if k == 0 { return self.clone(); }
        let mut q = self.shr(k);
        let half_bit = self.bit(k - 1);
        let lower = self.any_below(k - 1);
        if half_bit && (lower || (q.0.first().copied().unwrap_or(0) & 1) == 1) { q.inc(); }
        q
    }
}
#[derive(Clone)]
struct Ext { neg: bool, m: u64, exp: i32 }
fn ext_zero() -> Ext { Ext { neg: false, m: 0, exp: 0 } }
fn ext_from_big2(mut b: Big2, bin_exp: i64, neg: bool) -> Option<Ext> {
    b.trim();
    if b.is_zero() { return Some(ext_zero()); }
    let bl = b.bit_len();
    if bl > 17000 { return None; }
    let (m, exp) = if bl >= 64 {
        let shift = bl - 64;
        let mut m = 0u64;
        for i in 0..64 { if b.bit(shift + i) { m |= 1u64 << i; } }
        let half = b.bit(shift - 1);
        let lower = b.any_below(shift - 1);
        let mut exp = bin_exp + shift as i64;
        if half && (lower || (m & 1) == 1) {
            let (m2, o) = m.overflowing_add(1);
            if o { m = 1u64 << 63; exp += 1; } else { m = m2; }
        }
        (m, exp)
    } else {
        let v = b.to_u64();
        let sh = (64 - bl) as i64;
        (v << sh, bin_exp - sh)
    };
    if !(-17000..=17000).contains(&exp) { return None; }
    if m == 0 { return Some(ext_zero()); }
    Some(Ext { neg, m, exp: exp as i32 })
}
fn parse_hex_ext(raw: &str, neg: bool) -> Option<Ext> {
    let (mant, pexp) = match raw.find(['p', 'P']) {
        Some(pos) => (&raw[..pos], raw[pos + 1..].parse::<i32>().ok()?),
        None => (raw, 0),
    };
    if mant.is_empty() { return None; }
    let mut digits: Vec<u32> = Vec::new();
    let mut frac = 0i64;
    let mut dot = false;
    for ch in mant.chars() {
        if ch == '.' { if dot { return None; } dot = true; continue; }
        if ch == '_' { return None; }
        let d = ch.to_digit(16)?;
        digits.push(d);
        if dot { frac += 1; }
    }
    if digits.is_empty() { return None; }
    let first = match digits.iter().position(|&d| d != 0) {
        Some(p) => p,
        None => return Some(ext_zero()),
    };
    let mut b = Big2(vec![0]);
    for &d in &digits[first..] { b.mul_add16(d); }
    let bexp = pexp as i64 - 4 * frac;
    ext_from_big2(b, bexp, neg)
}
fn parse_ext_exact(s: &str) -> Option<Ext> {
    if s.is_empty() || s.trim() != s { return None; }
    let mut raw = s;
    let neg = raw.starts_with('-');
    if raw.starts_with('+') || raw.starts_with('-') { raw = &raw[1..]; }
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return parse_hex_ext(hex, neg);
    }
    let (mant, sexp) = match raw.find(['e', 'E']) {
        Some(pos) => (&raw[..pos], raw[pos+1..].parse::<i32>().ok()?),
        None => (raw, 0),
    };
    let mut digits = String::new();
    let mut frac = 0i32;
    let mut seen_dot = false;
    for ch in mant.chars() {
        if ch == '.' { if seen_dot { return None; } seen_dot = true; continue; }
        if !ch.is_ascii_digit() { return None; }
        digits.push(ch);
        if seen_dot { frac += 1; }
    }
    if digits.is_empty() { return None; }
    let exp10 = sexp as i64 - frac as i64;
    if !(-27..=4932).contains(&exp10) { return None; }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() { return Some(ext_zero()); }
    if exp10 < 0 {
        let k = (-exp10) as usize;
        let mut d5: u64 = 1;
        for _ in 0..k { d5 = d5.checked_mul(5)?; }
        let n = Big2::from_digits(trimmed.as_bytes());
        let d_bits = 64 - d5.leading_zeros() as usize;
        let n_bits = n.bit_len();
        if n_bits == 0 { return Some(ext_zero()); }
        if n_bits > 20000 { return None; }
        let mut sh = 64 + d_bits as i64 - n_bits as i64;
        if sh < 0 { return None; }
        let mut tries = 0;
        loop {
            let a = n.shl(sh as usize);
            let (q, rem) = a.div_mod_u64(d5);
            let qb = q.bit_len();
            if qb > 64 { sh -= 1; if sh < 0 { return None; } }
            else if qb < 64 { sh += 1; }
            else {
                let mut m = q.to_u64();
                let twice = (rem as u128) * 2;
                let dd = d5 as u128;
                if twice > dd || (twice == dd && (m & 1) == 1) {
                    let (m2, overflow) = m.overflowing_add(1);
                    if overflow {
                        return Some(Ext { neg, m: 1u64 << 63, exp: -((k as i64) + sh - 1) as i32 });
                    }
                    m = m2;
                }
                return Some(Ext { neg, m, exp: -((k as i64) + sh) as i32 });
            }
            tries += 1;
            if tries > 6 { return None; }
        }
    }
    let mut b = Big2::from_digits(trimmed.as_bytes());
    for _ in 0..exp10 { b.mul10(); }
    ext_from_big2(b, 0, neg)
}

fn add_ext(a: &Ext, b: &Ext) -> Ext {
    if a.m == 0 { return b.clone(); }
    if b.m == 0 { return a.clone(); }
    if a.neg != b.neg {
        let (big, small) = if (a.m as u128) << 1 >= (b.m as u128) << 1 && (a.exp > b.exp || (a.exp == b.exp && a.m >= b.m)) { (a.clone(), b.clone()) } else { (b.clone(), a.clone()) };
        if big.exp - small.exp >= 64 { return big; }
        let diff = (big.exp - small.exp) as u32;
        let sm = ((small.m as u128) + (1u128 << (diff - 1))) >> diff;
        if (big.m as u128) <= sm { return ext_zero(); }
        let mut m = ((big.m as u128) - sm) as u64;
        let mut exp = big.exp;
        while m & (1u64 << 63) == 0 && m != 0 { m <<= 1; exp -= 1; }
        return Ext { neg: big.neg, m, exp };
    }
    let (hi, lo) = if a.exp >= b.exp { (a.clone(), b.clone()) } else { (b.clone(), a.clone()) };
    if hi.exp - lo.exp >= 64 { return hi; }
    let diff = (hi.exp - lo.exp) as u32;
    let sm: u128 = if diff == 0 { lo.m as u128 } else if diff < 64 {
        let dm = 1u128 << diff;
        let rem = (lo.m as u128) & (dm - 1);
        let half = dm >> 1;
        let mut q = (lo.m as u128) >> diff;
        if rem > half || (rem == half && (q & 1) == 1) { q += 1; }
        q
    } else { 0 };
    let sum = hi.m as u128 + sm;
    let mut exp = hi.exp;
    let m;
    if sum >= (1u128 << 64) {
        let mut q = (sum >> 1) as u64;
        if (sum & 1) != 0 && (q & 1) != 0 { q += 1; }
        m = q;
        exp += 1;
    } else { m = sum as u64; }
    Ext { neg: hi.neg, m, exp }
}
fn format_ext(e: &Ext) -> String {
    if e.m == 0 { return "0".into(); }
    let sign = if e.neg { "-" } else { "" };
    if e.exp >= 0 {
        let b = Big2::from_u64(e.m).shl(e.exp as usize);
        return format!("{}{}", sign, b.to_dec());
    }
    let k = (-e.exp) as usize;
    let mut b = Big2::from_u64(e.m);
    for _ in 0..17 { b.mul10(); }
    let q = b.shr_round(k);
    if q.is_zero() { return "0".into(); }
    let mut ds = q.to_dec();
    while ds.len() <= 17 { ds.insert(0, '0'); }
    let split = ds.len() - 17;
    let intpart = &ds[..split];
    let frac = ds[split..].trim_end_matches('0');
    if frac.is_empty() { format!("{}{}", sign, intpart) } else { format!("{}{}.{}", sign, intpart, frac) }
}
fn try_ext_incr(old: &[u8], delta: &[u8]) -> Option<String> {
    let os = std::str::from_utf8(old).ok()?;
    let ds = std::str::from_utf8(delta).ok()?;
    if os.trim().eq_ignore_ascii_case("inf") || os.trim().eq_ignore_ascii_case("-inf") || ds.trim().eq_ignore_ascii_case("inf") || ds.trim().eq_ignore_ascii_case("-inf") { return None; }
    let a = parse_ext_exact(os)?;
    let b = parse_ext_exact(ds)?;
    let c = add_ext(&a, &b);
    Some(format_ext(&c))
}
fn cmd_incrbyfloat(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let delta = parse_float_input(&args[1])?;
    let cur = get_string(store, &args[0])?;
    let exp = cur.as_ref().and_then(|(_, e)| *e);
    let old_bytes = cur.as_ref().map(|(s, _)| s.clone()).unwrap_or_else(|| b"0".to_vec());
    if let Some(text) = try_ext_incr(&old_bytes, &args[1]) {
        store.set_raw(&args[0], encode_value(&KvValue::Str(text.clone().into_bytes())), exp)?;
        return Ok(bulk(text));
    }
    let old = match cur { None => 0.0, Some((s, _)) => parse_float_input(&s)? };
    let new = old + delta;
    if !new.is_finite() { return Err(error("ERR increment would produce NaN or Infinity")); }
    let text = fmt_f64(new);
    store.set_raw(&args[0], encode_value(&KvValue::Str(text.clone().into_bytes())), exp)?;
    Ok(bulk(text))
}
fn parse_bit_offset(b: &[u8]) -> SqlResult<i64> {
    let n = parse_i64(b).map_err(|_| error("ERR bit offset is not an integer or out of range"))?;
    if !(0..=(1i64 << 32) - 1).contains(&n) {
        return Err(error("ERR bit offset is not an integer or out of range"));
    }
    Ok(n)
}
fn cmd_getbit(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let off = parse_bit_offset(&args[1])?;
    let s = get_string(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    let byte = (off / 8) as usize;
    let bit = (off % 8) as u32;
    Ok(RespValue::Integer(if byte < s.len() { ((s[byte] >> (7 - bit)) & 1) as i64 } else { 0 }))
}
fn cmd_setbit(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let off = parse_bit_offset(&args[1])?;
    let bit = parse_i64(&args[2]).map_err(|_| error("ERR bit is not an integer or out of range"))?;
    if bit != 0 && bit != 1 { return Err(error("ERR bit is not an integer or out of range")); }
    let off = off as usize;
    let byte = off / 8;
    if byte >= 512 * 1024 * 1024 { return Err(error("ERR bit offset is not an integer or out of range")); }
    let exp = live_entry_exp(store, &args[0])?;
    let mut s = get_string(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    if s.len() <= byte { s.resize(byte + 1, 0); }
    let shift = 7 - (off % 8) as u32;
    let old = (s[byte] >> shift) & 1;
    if bit == 1 { s[byte] |= 1 << shift; } else { s[byte] &= !(1 << shift); }
    store.set_raw(&args[0], encode_value(&KvValue::Str(s)), exp)?;
    Ok(RespValue::Integer(old as i64))
}

fn cmd_bitcount(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() != 1 && args.len() != 3 && args.len() != 4 {
        return Err(syntax());
    }
    let s = get_string(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    if args.len() == 1 {
        return Ok(RespValue::Integer(s.iter().map(|b| b.count_ones() as i64).sum()));
    }
    let bit_mode = if args.len() == 4 {
        match upper(&args[3]).as_str() {
            "BIT" => true,
            "BYTE" => false,
            _ => return Err(syntax()),
        }
    } else { false };
    let total = if bit_mode { s.len() * 8 } else { s.len() };
    let st = parse_i64(&args[1])?;
    let en = parse_i64(&args[2])?;
    let mut a = if st < 0 { total as i64 + st } else { st };
    let mut b = if en < 0 { total as i64 + en } else { en };
    if a < 0 { a = 0; }
    if b >= total as i64 { b = total as i64 - 1; }
    if a > b || a >= total as i64 || b < 0 { return Ok(RespValue::Integer(0)); }
    let mut count = 0i64;
    for idx in a as usize..=(b as usize) {
        if bit_mode {
            if (s[idx / 8] >> (7 - (idx % 8))) & 1 == 1 { count += 1; }
        } else {
            count += s[idx].count_ones() as i64;
        }
    }
    Ok(RespValue::Integer(count))
}

fn cmd_bitpos(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let bit = parse_i64(&args[1])?;
    if bit != 0 && bit != 1 { return Err(error("ERR The bit argument must be 1 or 0.")); }
    let Some((s, _)) = get_string(store, &args[0])? else {
        return Ok(RespValue::Integer(if bit == 1 { -1 } else { 0 }));
    };
    if s.is_empty() {
        return Ok(RespValue::Integer(-1));
    }
    let bit_mode = args.len() >= 5 && eqi(&args[4], "BIT");
    if args.len() >= 5 && !bit_mode && !eqi(&args[4], "BYTE") { return Err(syntax()); }
    let total = if bit_mode { s.len() * 8 } else { s.len() };
    let mut start = if let Some(a) = args.get(2) { let v = parse_i64(a)?; if v < 0 { total as i64 + v } else { v } } else { 0 };
    let end_given = args.get(3).is_some();
    let mut end = if let Some(a) = args.get(3) { let v = parse_i64(a)?; if v < 0 { total as i64 + v } else { v } } else { total as i64 - 1 };
    if start < 0 { start = 0; }
    if end >= total as i64 { end = total as i64 - 1; }
    if args.len() > 5 { return Err(syntax()); }
    if start > end || end < 0 { return Ok(RespValue::Integer(-1)); }
    let (bs, be) = if bit_mode { (start as usize, (end + 1) as usize) } else { (start as usize * 8, (end as usize + 1) * 8) };
    for idx in bs..be {
        let v = (s[idx / 8] >> (7 - (idx % 8))) & 1;
        if v as i64 == bit { return Ok(RespValue::Integer(idx as i64)); }
    }
    if bit == 0 && !end_given { return Ok(RespValue::Integer((s.len() * 8) as i64)); }
    Ok(RespValue::Integer(-1))
}
fn cmd_bitop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let op = upper(&args[0]);
    let dest = args[1].clone();
    let keys = &args[2..];
    if op == "NOT" && keys.len() != 1 { return Err(error("ERR BITOP NOT must be called with a single source key.")); }
    if keys.is_empty() { return Err(syntax()); }
    let mut srcs = Vec::new();
    for k in keys {
        srcs.push(match load(store, k)? { None => Vec::new(), Some((KvValue::Str(s), _)) => s, Some(_) => return Err(wrongtype()) });
    }
    if op == "NOT" {
        let mut out = srcs[0].clone();
        for b in &mut out { *b = !*b; }
        if out.is_empty() { store.del_raw(&dest)?; } else { store.set_raw(&dest, encode_value(&KvValue::Str(out.clone())), None)?; }
        return Ok(RespValue::Integer(out.len() as i64));
    }
    let maxlen = srcs.iter().map(|s| s.len()).max().unwrap_or(0);
    let mut out = vec![0u8; maxlen];
    for (i, dst) in out.iter_mut().enumerate() {
        let mut acc = if op == "AND" { 0xff } else { 0 };
        for s in &srcs {
            let v = *s.get(i).unwrap_or(&0);
            match op.as_str() {
                "AND" => acc &= v,
                "OR" => acc |= v,
                "XOR" => acc ^= v,
                _ => return Err(syntax()),
            }
        }
        *dst = acc;
    }
    if out.is_empty() { store.del_raw(&dest)?; } else { store.set_raw(&dest, encode_value(&KvValue::Str(out.clone())), None)?; }
    Ok(RespValue::Integer(out.len() as i64))
}
fn cmd_bitfield(store: &mut dyn KvStore, args: &[Vec<u8>], read_only: bool) -> SqlResult<RespValue> {
    let mut s = get_string(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    let exp = live_entry_exp(store, &args[0])?;
    let mut out = Vec::new();
    let mut i = 1;
    let mut dirty = false;
    let mut overflow = "WRAP".to_string();
    while i < args.len() {
        let op = upper(&args[i]);
        i += 1;
        if read_only && op != "GET" {
            return Err(error("ERR BITFIELD_RO only supports the GET subcommand"));
        }
        if op == "OVERFLOW" {
            if i >= args.len() { return Err(syntax()); }
            overflow = upper(&args[i]);
            if !matches!(overflow.as_str(), "WRAP" | "SAT" | "FAIL") { return Err(syntax()); }
            i += 1;
            continue;
        }
        if i + 1 >= args.len() { return Err(syntax()); }
        let ty = String::from_utf8_lossy(&args[i]).to_string();
        let offset_arg = String::from_utf8_lossy(&args[i + 1]).to_string();
        i += 2;
        let signed = match ty.as_bytes().first() {
            Some(b'i') => true,
            Some(b'u') => false,
            _ => return Err(error("ERR Invalid bitfield type. Use something like i16 u8. Note that u64 is not supported but i64 is.")),
        };
        let width: u32 = ty[1..].parse().map_err(|_| error("ERR Invalid bitfield type. Use something like i16 u8. Note that u64 is not supported but i64 is."))?;
        if width == 0 || width > 64 || (!signed && width == 64) {
            return Err(error("ERR Invalid bitfield type. Use something like i16 u8. Note that u64 is not supported but i64 is."));
        }
        let offset = if let Some(rest) = offset_arg.strip_prefix('#') {
            let n = rest.parse::<i64>().map_err(|_| error("ERR bit offset is not an integer or out of range"))?;
            if n < 0 { return Err(error("ERR bit offset is not an integer or out of range")); }
            n as usize * width as usize
        } else {
            let n = parse_i64(offset_arg.as_bytes())?;
            if n < 0 { return Err(error("ERR bit offset is not an integer or out of range")); }
            n as usize
        };
        let read_bits = |s: &[u8]| -> u64 {
            let mut v = 0u64;
            for k in 0..width as usize {
                let idx = offset + k;
                let b = if idx / 8 < s.len() { (s[idx / 8] >> (7 - (idx % 8))) & 1 } else { 0 };
                v = (v << 1) | b as u64;
            }
            v
        };
        let write_bits = |s: &mut Vec<u8>, val: u64| {
            let need = (offset + width as usize).div_ceil(8);
            if s.len() < need { s.resize(need, 0); }
            for k in 0..width as usize {
                let idx = offset + k;
                let shift = 7 - (idx % 8);
                let bit = ((val >> (width as usize - 1 - k)) & 1) as u8;
                if bit == 1 { s[idx / 8] |= 1 << shift; } else { s[idx / 8] &= !(1 << shift); }
            }
        };
        let as_signed = |raw: u64| -> i64 {
            if signed && width < 64 && (raw & (1u64 << (width - 1))) != 0 {
                (raw | (!0u64 << width)) as i64
            } else { raw as i64 }
        };
        let min: i128 = if signed { -(1i128 << (width - 1)) } else { 0 };
        let max: i128 = if signed { (1i128 << (width - 1)) - 1 } else { (1i128 << width) - 1 };
        let mask: u64 = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
        let convert = |v: i128| -> Option<u64> {
            if v >= min && v <= max { Some((v as u64) & mask) }
            else {
                match overflow.as_str() {
                    "FAIL" => None,
                    "SAT" => Some(if v < min { (min as i64) as u64 & mask } else { (max as i64) as u64 & mask }),
                    _ => Some((v as u64) & mask),
                }
            }
        };
        match op.as_str() {
            "GET" => out.push(RespValue::Integer(as_signed(read_bits(&s)))),
            "SET" => {
                if i >= args.len() { return Err(syntax()); }
                let val = parse_i64(&args[i])?;
                i += 1;
                if let Some(raw) = convert(val as i128) {
                    let old = as_signed(read_bits(&s));
                    write_bits(&mut s, raw);
                    dirty = true;
                    out.push(RespValue::Integer(old));
                } else {
                    out.push(RespValue::Null);
                }
            }
            "INCRBY" => {
                if i >= args.len() { return Err(syntax()); }
                let delta = parse_i64(&args[i])?;
                i += 1;
                let old = as_signed(read_bits(&s));
                let new = old as i128 + delta as i128;
                if let Some(raw) = convert(new) {
                    write_bits(&mut s, raw);
                    dirty = true;
                    out.push(RespValue::Integer(as_signed(raw)));
                } else {
                    out.push(RespValue::Null);
                }
            }
            _ => return Err(syntax()),
        }
    }
    if dirty { store.set_raw(&args[0], encode_value(&KvValue::Str(s)), exp)?; }
    Ok(RespValue::Array(Some(out)))
}

fn cmd_lcs(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let mut want_idx = false;
    let mut want_len = false;
    let mut with_match_len = false;
    let mut min_match = 0usize;
    let mut i = 2usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "IDX" => { want_idx = true; i += 1; }
            "LEN" => { want_len = true; i += 1; }
            "WITHMATCHLEN" => { with_match_len = true; i += 1; }
            "MINMATCHLEN" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let n = parse_i64(&args[i + 1])?;
                min_match = if n < 0 { 0 } else { n as usize };
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    if want_len && want_idx {
        return Err(error("ERR If you want both the length and indexes, please just use IDX."));
    }
    let a = get_string(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    let b = get_string(store, &args[1])?.map(|(s, _)| s).unwrap_or_default();
    let (alen, blen) = (a.len(), b.len());
    let mut dp = vec![vec![0u32; blen + 1]; alen + 1];
    for x in 1..=alen {
        for y in 1..=blen {
            dp[x][y] = if a[x - 1] == b[y - 1] { dp[x - 1][y - 1] + 1 }
                else { let l1 = dp[x - 1][y]; let l2 = dp[x][y - 1]; if l1 > l2 { l1 } else { l2 } };
        }
    }
    let len = dp[alen][blen];
    if want_len { return Ok(RespValue::Integer(len as i64)); }
    let mut result = vec![0u8; len as usize];
    let mut idx = len as usize;
    let (mut arange_start, mut arange_end, mut brange_start, mut brange_end) = (alen, 0usize, 0usize, 0usize);
    let mut matches: Vec<RespValue> = Vec::new();
    let (mut x, mut y) = (alen, blen);
    while x > 0 && y > 0 {
        let mut emit = false;
        if a[x - 1] == b[y - 1] {
            idx -= 1; result[idx] = a[x - 1];
            if arange_start == alen {
                arange_start = x - 1; arange_end = x - 1;
                brange_start = y - 1; brange_end = y - 1;
            } else if arange_start == x && brange_start == y {
                arange_start -= 1; brange_start -= 1;
            } else {
                emit = true;
            }
            if arange_start == 0 || brange_start == 0 { emit = true; }
            x -= 1; y -= 1;
        } else {
            if dp[x - 1][y] > dp[x][y - 1] { x -= 1; } else { y -= 1; }
            if arange_start != alen { emit = true; }
        }
        if emit {
            let match_len = arange_end - arange_start + 1;
            if (min_match == 0 || match_len >= min_match) && want_idx {
                let mut item = vec![
                    RespValue::Array(Some(vec![RespValue::Integer(arange_start as i64), RespValue::Integer(arange_end as i64)])),
                    RespValue::Array(Some(vec![RespValue::Integer(brange_start as i64), RespValue::Integer(brange_end as i64)])),
                ];
                if with_match_len { item.push(RespValue::Integer(match_len as i64)); }
                matches.push(RespValue::Array(Some(item)));
            }
            arange_start = alen;
        }
    }
    if want_idx {
        Ok(RespValue::Map(vec![
            (bulk("matches"), RespValue::Array(Some(matches))),
            (bulk("len"), RespValue::Integer(len as i64)),
        ]))
    } else {
        Ok(RespValue::Bulk(Some(result)))
    }
}

// -- hashes ----------------------------------------------------------------
fn cmd_hset(store: &mut dyn KvStore, args: &[Vec<u8>], is_hmset: bool) -> SqlResult<RespValue> {
    if args.len() < 3 || !(args.len() - 1).is_multiple_of(2) { return Err(error("ERR wrong number of arguments for 'hset' command")); }
    let (mut h, exp) = load_hash(store, &args[0])?.unwrap_or((Vec::new(), live_entry_exp(store, &args[0])?));
    let mut added = 0i64;
    let mut i = 1;
    while i < args.len() {
        if let Some(f) = h.iter_mut().find(|f| f.field == args[i]) {
            f.value = args[i + 1].clone();
            f.expire_at_ms = None;
        } else {
            h.push(HashField { field: args[i].clone(), value: args[i + 1].clone(), expire_at_ms: None });
            added += 1;
        }
        i += 2;
    }
    save(store, &args[0], &KvValue::Hash(h), exp)?;
    Ok(if is_hmset { simple("OK") } else { RespValue::Integer(added) })
}
fn cmd_hsetnx(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut h, exp) = load_hash(store, &args[0])?.unwrap_or((Vec::new(), live_entry_exp(store, &args[0])?));
    if h.iter().any(|f| f.field == args[1]) { return Ok(RespValue::Integer(0)); }
    h.push(HashField { field: args[1].clone(), value: args[2].clone(), expire_at_ms: None });
    save(store, &args[0], &KvValue::Hash(h), exp)?;
    Ok(RespValue::Integer(1))
}
fn cmd_hget(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(match load_hash(store, &args[0])? {
        Some((h, _)) => get_hash_field(&h, &args[1]).map(bulk).unwrap_or(RespValue::Bulk(None)),
        None => RespValue::Bulk(None),
    })
}
fn cmd_hmget(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let h = load_hash(store, &args[0])?.map(|(h, _)| h).unwrap_or_default();
    Ok(RespValue::Array(Some(args[1..].iter().map(|f| get_hash_field(&h, f).map(bulk).unwrap_or(RespValue::Bulk(None))).collect())))
}
fn cmd_hgetall(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let h = load_hash(store, &args[0])?.map(|(h, _)| h).unwrap_or_default();
    let out = h.into_iter().map(|f| (bulk(f.field), bulk(f.value))).collect();
    Ok(RespValue::Map(out))
}
fn cmd_hdel(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some((mut h, exp)) = load_hash(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = h.len();
    h.retain(|f| !args[1..].iter().any(|x| x == &f.field));
    let removed = (before - h.len()) as i64;
    save_nonempty(store, &args[0], &KvValue::Hash(h), exp, false)?;
    Ok(RespValue::Integer(removed))
}
fn cmd_hexists(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(load_hash(store, &args[0])?.is_some_and(|(h, _)| h.iter().any(|f| f.field == args[1])) as i64))
}
fn cmd_hlen(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(load_hash(store, &args[0])?.map(|(h, _)| h.len() as i64).unwrap_or(0)))
}
fn cmd_hkeys(store: &mut dyn KvStore, args: &[Vec<u8>], keys: bool) -> SqlResult<RespValue> {
    let h = load_hash(store, &args[0])?.map(|(h, _)| h).unwrap_or_default();
    Ok(RespValue::Array(Some(h.into_iter().map(|f| bulk(if keys { f.field } else { f.value })).collect())))
}
fn cmd_hincrby(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let delta = parse_i64(&args[2])?;
    let (mut h, exp) = load_hash(store, &args[0])?.unwrap_or((Vec::new(), live_entry_exp(store, &args[0])?));
    let old = match h.iter().find(|f| f.field == args[1]) {
        Some(f) => parse_i64(&f.value).map_err(|_| error("ERR hash value is not an integer"))?,
        None => 0,
    };
    let new = old.checked_add(delta).ok_or_else(|| error("ERR increment or decrement would overflow"))?;
    let val = new.to_string().into_bytes();
    if let Some(f) = h.iter_mut().find(|f| f.field == args[1]) { f.value = val; f.expire_at_ms = None; }
    else { h.push(HashField { field: args[1].clone(), value: val, expire_at_ms: None }); }
    save(store, &args[0], &KvValue::Hash(h), exp)?;
    Ok(RespValue::Integer(new))
}
fn cmd_hincrbyfloat(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut h, exp) = load_hash(store, &args[0])?.unwrap_or((Vec::new(), live_entry_exp(store, &args[0])?));
    let old_bytes = h.iter().find(|f| f.field == args[1]).map(|f| f.value.clone()).unwrap_or_else(|| b"0".to_vec());
    if let Some(text) = try_ext_incr(&old_bytes, &args[2]) {
        let val = text.clone().into_bytes();
        if let Some(f) = h.iter_mut().find(|f| f.field == args[1]) { f.value = val; f.expire_at_ms = None; }
        else { h.push(HashField { field: args[1].clone(), value: val, expire_at_ms: None }); }
        save(store, &args[0], &KvValue::Hash(h), exp)?;
        return Ok(bulk(text));
    }
    let delta = parse_float_arg(&args[2])?;
    let old = match h.iter().find(|f| f.field == args[1]) {
        Some(f) => parse_float_input(&f.value).map_err(|_| error("ERR hash value is not a float"))?,
        None => 0.0,
    };
    let new = old + delta;
    if !new.is_finite() { return Err(error("ERR increment would produce NaN or Infinity")); }
    let text = fmt_f64(new);
    let val = text.clone().into_bytes();
    if let Some(f) = h.iter_mut().find(|f| f.field == args[1]) { f.value = val; f.expire_at_ms = None; }
    else { h.push(HashField { field: args[1].clone(), value: val, expire_at_ms: None }); }
    save(store, &args[0], &KvValue::Hash(h), exp)?;
    Ok(bulk(text))
}
fn cmd_hstrlen(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(load_hash(store, &args[0])?.and_then(|(h, _)| get_hash_field(&h, &args[1])).map(|v| v.len() as i64).unwrap_or(0)))
}
fn cmd_hrandfield(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let h = load_hash(store, &args[0])?.map(|(h, _)| h).unwrap_or_default();
    if args.len() > 3 || (args.len() == 3 && !eqi(&args[2], "WITHVALUES")) { return Err(syntax()); }
    let with_values = args.get(2).is_some_and(|a| eqi(a, "WITHVALUES"));
    let Some(count_b) = args.get(1) else {
        if h.is_empty() { return Ok(RespValue::Bulk(None)); }
        return Ok(bulk(&h[rand_index(h.len())].field));
    };
    let n = parse_i64(count_b)?;
    if n == 0 || h.is_empty() { return Ok(RespValue::Array(Some(vec![]))); }
    let mut chosen: Vec<&HashField> = Vec::new();
    if n > 0 {
        for i in rand_unique_indices(h.len(), n as usize) { chosen.push(&h[i]); }
    } else {
        let cnt = n.unsigned_abs() as usize;
        for _ in 0..cnt { chosen.push(&h[rand_index(h.len())]); }
    }
    if with_values {
        let pairs = chosen.into_iter().map(|f| (f.field.clone(), f.value.clone())).collect();
        return Ok(RespValue::FieldPairs(pairs));
    }
    Ok(RespValue::Array(Some(chosen.into_iter().map(|f| bulk(&f.field)).collect())))
}
fn cmd_hscan(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cursor = parse_cursor(&args[1])? as usize;
    let mut pattern: Option<Vec<u8>> = None;
    let mut count_raw = 10i64;
    let mut novalues = false;
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "MATCH" => { if i + 1 >= args.len() { return Err(syntax()); } pattern = Some(args[i + 1].clone()); i += 2; }
            "COUNT" => { if i + 1 >= args.len() { return Err(syntax()); } count_raw = parse_i64(&args[i + 1])?; i += 2; }
            "NOVALUES" => { novalues = true; i += 1; }
            _ => return Err(syntax()),
        }
    }
    let h = load_hash(store, &args[0])?.map(|(h, _)| h).unwrap_or_default();
    if count_raw <= 0 { return Err(syntax()); }
    let count = count_raw as usize;
    if cursor >= h.len() { return Ok(RespValue::Array(Some(vec![bulk("0"), RespValue::Array(Some(vec![]))]))); }
    let end = (cursor + count).min(h.len());
    let next = if end < h.len() { end.to_string() } else { "0".to_string() };
    let mut out = Vec::new();
    for f in &h[cursor..end] {
        if let Some(p) = &pattern { if !glob_match(p, &f.field) { continue; } }
        out.push(bulk(&f.field));
        if !novalues { out.push(bulk(&f.value)); }
    }
    Ok(RespValue::Array(Some(vec![bulk(next), RespValue::Array(Some(out))])))
}
fn mandatory_fields_error() -> MysqlError {
    error("ERR Mandatory argument FIELDS is missing or not at the right position")
}
fn numfields_mismatch() -> MysqlError {
    error("ERR The `numfields` parameter must match the number of arguments")
}
fn parse_fields_clause(args: &[Vec<u8>], start: usize) -> SqlResult<Vec<Vec<u8>>> {
    if start >= args.len() || !eqi(&args[start], "FIELDS") || start + 2 > args.len() {
        return Err(mandatory_fields_error());
    }
    let n = parse_i64(&args[start + 1])?;
    if n < 1 { return Err(error("ERR Parameter `numfields` should be greater than 0")); }
    if start + 2 + n as usize != args.len() { return Err(numfields_mismatch()); }
    Ok(args[start + 2..].to_vec())
}

fn parse_expire_value(now: i64, _kind: &str, n: i64, ms: bool, absolute: bool) -> i64 {
    if absolute {
        if ms { n } else { n.saturating_mul(1000) }
    } else if ms { now.saturating_add(n) } else { now.saturating_add(n.saturating_mul(1000)) }
}
fn cmd_hexpire(store: &mut dyn KvStore, args: &[Vec<u8>], ms: bool, absolute: bool) -> SqlResult<RespValue> {
    if args.len() < 3 { return Err(syntax()); }
    let time = parse_i64(&args[1])?;
    if time < 0 { return Err(error("ERR invalid expire time, must be >= 0")); }
    let mut cond: Option<String> = None;
    let mut i = 2;
    if i < args.len() && !eqi(&args[i], "FIELDS") {
        let o = upper(&args[i]);
        if matches!(o.as_str(), "NX" | "XX" | "GT" | "LT") {
            cond = Some(o);
            i += 1;
        } else {
            return Err(mandatory_fields_error());
        }
    }
    let fields = parse_fields_clause(args, i)?;
    let Some((mut h, exp)) = load_hash(store, &args[0])? else {
        return Ok(RespValue::Array(Some(fields.iter().map(|_| RespValue::Integer(-2)).collect())));
    };
    let now = now_ms();
    let when = parse_expire_value(now, "", time, ms, absolute);
    let mut out = Vec::new();
    for f in &fields {
        match h.iter_mut().find(|x| x.field == *f) {
            None => out.push(RespValue::Integer(-2)),
            Some(x) => {
                let ok = match cond.as_deref() {
                    None => true,
                    Some("NX") => x.expire_at_ms.is_none(),
                    Some("XX") => x.expire_at_ms.is_some(),
                    Some("GT") => x.expire_at_ms.is_some_and(|c| when > c),
                    Some("LT") => x.expire_at_ms.is_none_or(|c| when < c),
                    _ => false,
                };
                if !ok { out.push(RespValue::Integer(0)); }
                else if when <= now {
                    x.expire_at_ms = Some(0);
                    out.push(RespValue::Integer(2));
                } else {
                    x.expire_at_ms = Some(when);
                    out.push(RespValue::Integer(1));
                }
            }
        }
    }
    let h = pruning_hash(h);
    if h.is_empty() { store.del_raw(&args[0])?; } else { save(store, &args[0], &KvValue::Hash(h), exp)?; }
    Ok(RespValue::Array(Some(out)))
}
fn cmd_httl(store: &mut dyn KvStore, args: &[Vec<u8>], ms: bool, absolute: bool) -> SqlResult<RespValue> {
    let fields = parse_fields_clause(args, 1)?;
    let Some((h, _)) = load_hash(store, &args[0])? else {
        return Ok(RespValue::Array(Some(fields.iter().map(|_| RespValue::Integer(-2)).collect())));
    };
    let now = now_ms();
    Ok(RespValue::Array(Some(fields.iter().map(|f| match h.iter().find(|x| x.field == *f) {
        None => RespValue::Integer(-2),
        Some(x) => match x.expire_at_ms {
            None => RespValue::Integer(-1),
            Some(e) => {
                if absolute { RespValue::Integer(if ms { e } else { e / 1000 }) }
                else if ms { RespValue::Integer((e - now).max(0)) }
                else { RespValue::Integer(((e - now).max(0) + 500) / 1000) }
            }
        },
    }).collect())))
}
fn cmd_hpersist(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let fields = parse_fields_clause(args, 1)?;
    let Some((mut h, exp)) = load_hash(store, &args[0])? else {
        return Ok(RespValue::Array(Some(fields.iter().map(|_| RespValue::Integer(-2)).collect())));
    };
    let mut out = Vec::new();
    for f in &fields {
        out.push(match h.iter_mut().find(|x| x.field == *f) {
            None => RespValue::Integer(-2),
            Some(x) => if x.expire_at_ms.take().is_some() { RespValue::Integer(1) } else { RespValue::Integer(-1) },
        });
    }
    save(store, &args[0], &KvValue::Hash(h), exp)?;
    Ok(RespValue::Array(Some(out)))
}
fn cmd_hgetdel(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let fields = parse_fields_clause(args, 1)?;
    let Some((mut h, exp)) = load_hash(store, &args[0])? else {
        return Ok(RespValue::Array(Some(fields.iter().map(|_| RespValue::Bulk(None)).collect())));
    };
    let mut out = Vec::new();
    for f in &fields {
        if let Some(pos) = h.iter().position(|x| x.field == *f) {
            out.push(RespValue::Bulk(Some(h.remove(pos).value)));
        } else { out.push(RespValue::Bulk(None)); }
    }
    save_nonempty(store, &args[0], &KvValue::Hash(h), exp, false)?;
    Ok(RespValue::Array(Some(out)))
}

fn cmd_hgetex(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 3 { return Err(syntax()); }
    let mut exp: Option<Option<i64>> = None;
    let mut i = 1usize;
    if i < args.len() && !eqi(&args[i], "FIELDS") {
        match upper(&args[i]).as_str() {
            "PERSIST" => { exp = Some(None); i += 1; }
            o @ ("EX" | "PX" | "EXAT" | "PXAT") => {
                if i + 1 >= args.len() { return Err(mandatory_fields_error()); }
                let n = parse_i64(&args[i + 1])?;
                if n < 0 { return Err(error("ERR invalid expire time, must be >= 0")); }
                let now = now_ms();
                let ms = o == "PX" || o == "PXAT";
                let absolute = o == "EXAT" || o == "PXAT";
                exp = Some(Some(parse_expire_value(now, o, n, ms, absolute)));
                i += 2;
            }
            _ => return Err(mandatory_fields_error()),
        }
    }
    if i >= args.len() || !eqi(&args[i], "FIELDS") || i + 2 > args.len() {
        return Err(mandatory_fields_error());
    }
    let nf = parse_i64(&args[i + 1])?;
    if nf < 1 { return Err(error("ERR Number of fields must be a positive integer")); }
    if i + 2 + nf as usize != args.len() { return Err(numfields_mismatch()); }
    let fields = args[i + 2..].to_vec();
    let Some((mut h, key_exp)) = load_hash(store, &args[0])? else {
        return Ok(RespValue::Array(Some(fields.iter().map(|_| RespValue::Bulk(None)).collect())));
    };
    let mut out = Vec::with_capacity(fields.len());
    for f in &fields {
        let value = h.iter().find(|x| x.field == *f).map(|x| x.value.clone());
        out.push(match value { Some(v) => RespValue::Bulk(Some(v)), None => RespValue::Bulk(None) });
        if let Some(new_exp) = &exp {
            if let Some(x) = h.iter_mut().find(|x| x.field == *f) {
                x.expire_at_ms = *new_exp;
            }
        }
    }
    if exp.is_some() {
        let h = pruning_hash(h);
        if h.is_empty() { store.del_raw(&args[0])?; }
        else { save(store, &args[0], &KvValue::Hash(h), key_exp)?; }
    }
    Ok(RespValue::Array(Some(out)))
}
fn cmd_hsetex(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 5 { return Err(syntax()); }
    let (mut fnx, mut fxx, mut keepttl) = (false, false, false);
    let mut exp_kind: Option<String> = None;
    let mut exp: Option<i64> = None;
    let mut i = 1usize;
    while i < args.len() && !eqi(&args[i], "FIELDS") {
        match upper(&args[i]).as_str() {
            "FNX" => { if fxx { return Err(error("ERR Only one of FXX or FNX arguments can be specified")); } fnx = true; i += 1; }
            "FXX" => { if fnx { return Err(error("ERR Only one of FXX or FNX arguments can be specified")); } fxx = true; i += 1; }
            "KEEPTTL" => {
                if exp_kind.is_some() { return Err(error("ERR Only one of EX, PX, EXAT, PXAT or KEEPTTL arguments can be specified")); }
                exp_kind = Some("KEEPTTL".into()); keepttl = true; i += 1;
            }
            o @ ("EX" | "PX" | "EXAT" | "PXAT") => {
                if exp_kind.is_some() { return Err(error("ERR Only one of EX, PX, EXAT, PXAT or KEEPTTL arguments can be specified")); }
                if i + 1 >= args.len() { return Err(error("ERR unknown argument: FIELDS".to_string())); }
                let n = parse_i64(&args[i + 1])?;
                if n < 0 { return Err(error("ERR invalid expire time, must be >= 0")); }
                let now = now_ms();
                let ms = o == "PX" || o == "PXAT";
                let absolute = o == "EXAT" || o == "PXAT";
                exp = Some(parse_expire_value(now, o, n, ms, absolute));
                exp_kind = Some(o.to_string());
                i += 2;
            }
            _ => return Err(error(format!("ERR unknown argument: {}", String::from_utf8_lossy(&args[i])))),
        }
    }
    if i >= args.len() || !eqi(&args[i], "FIELDS") || i + 2 > args.len() {
        return Err(mandatory_fields_error());
    }
    let nfields = parse_i64(&args[i + 1]).map_err(|_| error("ERR invalid number of fields"))?;
    if nfields < 1 { return Err(error("ERR invalid number of fields")); }
    let need = nfields as usize * 2;
    if args.len() != i + 2 + need {
        return Err(error("ERR wrong number of arguments for 'hsetex' command"));
    }
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = args[i + 2..].as_chunks::<2>().0.iter().map(|p| (p[0].clone(), p[1].clone())).collect();
    let loaded = load_hash(store, &args[0])?;
    if loaded.is_none() && fxx { return Ok(RespValue::Integer(0)); }
    let (mut h, key_exp) = match loaded { Some(x) => x, None => (Vec::new(), live_entry_exp(store, &args[0])?) };
    if fnx || fxx {
        let mut found = 0usize;
        for (name, _) in &pairs {
            if h.iter().any(|x| x.field == *name) { found += 1; }
        }
        let all_exist = found == pairs.len();
        let none_exist = found == 0;
        if (fnx && !none_exist) || (fxx && !all_exist) {
            return Ok(RespValue::Integer(0));
        }
    }
    let now = now_ms();
    for (field, value) in pairs {
        if let Some(x) = h.iter_mut().find(|x| x.field == field) {
            x.value = value;
            if let Some(when) = exp {
                x.expire_at_ms = Some(when);
            } else if !keepttl {
                x.expire_at_ms = None;
            }
        } else {
            h.push(HashField { field, value, expire_at_ms: exp });
        }
    }
    let h = if exp.is_some_and(|w| w <= now) { pruning_hash(h) } else { h };
    if h.is_empty() { store.del_raw(&args[0])?; }
    else { save(store, &args[0], &KvValue::Hash(h), key_exp)?; }
    Ok(RespValue::Integer(1))
}

// -- lists -----------------------------------------------------------------
fn cmd_push(store: &mut dyn KvStore, args: &[Vec<u8>], left: bool, only_exists: bool) -> SqlResult<RespValue> {
    let cur = get_list(store, &args[0])?;
    if only_exists && cur.is_none() { return Ok(RespValue::Integer(0)); }
    let (mut l, exp) = match cur {
        Some(x) => x,
        None => (Vec::new(), live_entry_exp(store, &args[0])?),
    };
    for v in &args[1..] {
        if left { l.insert(0, v.clone()); } else { l.push(v.clone()); }
    }
    let len = l.len() as i64;
    save(store, &args[0], &KvValue::List(l), exp)?;
    Ok(RespValue::Integer(len))
}
fn cmd_pop(store: &mut dyn KvStore, args: &[Vec<u8>], left: bool) -> SqlResult<RespValue> {
    if args.len() > 2 {
        return Err(error(format!("ERR wrong number of arguments for '{}' command", if left { "lpop" } else { "rpop" })));
    }
    let count = args.get(1).map(|a| parse_i64(a).map_err(|_| error("ERR value is out of range, must be positive"))).transpose()?;
    if let Some(c) = count { if c < 0 { return Err(error("ERR value is out of range, must be positive")); } }
    let has_count = args.get(1).is_some();
    let Some((mut l, exp)) = get_list(store, &args[0])? else {
        return Ok(if has_count { RespValue::Array(None) } else { RespValue::Bulk(None) });
    };
    if l.is_empty() {
        store.del_raw(&args[0])?;
        return Ok(if has_count { RespValue::Array(None) } else { RespValue::Bulk(None) });
    }
    match count {
        None => {
            let v = if left { l.remove(0) } else { l.pop().unwrap() };
            save_nonempty(store, &args[0], &KvValue::List(l), exp, false)?;
            Ok(bulk(v))
        }
        Some(c) => {
            let take = (c as usize).min(l.len());
            let mut out = Vec::new();
            for _ in 0..take {
                out.push(bulk(if left { l.remove(0) } else { l.pop().unwrap() }));
            }
            save_nonempty(store, &args[0], &KvValue::List(l), exp, false)?;
            Ok(RespValue::Array(Some(out)))
        }
    }
}
fn cmd_llen(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(get_list(store, &args[0])?.map(|(l, _)| l.len() as i64).unwrap_or(0)))
}
fn norm_idx(i: i64, len: usize) -> i64 {
    if i < 0 { len as i64 + i } else { i }
}
fn cmd_lrange(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some((l, _)) = get_list(store, &args[0])? else { return Ok(RespValue::Array(Some(vec![]))); };
    let len = l.len() as i64;
    let mut s = norm_idx(start, l.len());
    let mut e = norm_idx(stop, l.len());
    if s < 0 { s = 0; }
    if e >= len { e = len - 1; }
    if s > e || s >= len || e < 0 { return Ok(RespValue::Array(Some(vec![]))); }
    Ok(RespValue::Array(Some(l[s as usize..=e as usize].iter().map(bulk).collect())))
}
fn cmd_lindex(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let idx = parse_i64(&args[1])?;
    let Some((l, _)) = get_list(store, &args[0])? else { return Ok(RespValue::Bulk(None)); };
    let i = norm_idx(idx, l.len());
    if i < 0 || i >= l.len() as i64 { Ok(RespValue::Bulk(None)) } else { Ok(bulk(&l[i as usize])) }
}
fn cmd_lset(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let idx = parse_i64(&args[1])?;
    let Some((mut l, exp)) = get_list(store, &args[0])? else { return Err(error("ERR no such key")); };
    let i = norm_idx(idx, l.len());
    if i < 0 || i >= l.len() as i64 { return Err(error("ERR index out of range")); }
    l[i as usize] = args[2].clone();
    save(store, &args[0], &KvValue::List(l), exp)?;
    Ok(simple("OK"))
}
fn cmd_lrem(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cnt = parse_i64(&args[1])?;
    let Some((mut l, exp)) = get_list(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let mut removed = 0i64;
    if cnt >= 0 {
        let mut i = 0;
        while i < l.len() && (cnt == 0 || removed < cnt) {
            if l[i] == args[2] { l.remove(i); removed += 1; } else { i += 1; }
        }
    } else {
        let mut i = l.len();
        while i > 0 && removed < -cnt {
            i -= 1;
            if l[i] == args[2] { l.remove(i); removed += 1; }
        }
    }
    save_nonempty(store, &args[0], &KvValue::List(l), exp, false)?;
    Ok(RespValue::Integer(removed))
}
fn cmd_ltrim(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some((l, exp)) = get_list(store, &args[0])? else { return Ok(simple("OK")); };
    let len = l.len() as i64;
    let mut s = norm_idx(start, l.len());
    let mut e = norm_idx(stop, l.len());
    if s < 0 { s = 0; }
    if e >= len { e = len - 1; }
    if s > e || s >= len || e < 0 {
        store.del_raw(&args[0])?;
    } else {
        save(store, &args[0], &KvValue::List(l[s as usize..=e as usize].to_vec()), exp)?;
    }
    Ok(simple("OK"))
}
fn cmd_linsert(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let dir = upper(&args[1]);
    if dir != "BEFORE" && dir != "AFTER" { return Err(syntax()); }
    let Some((mut l, exp)) = get_list(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let Some(pos) = l.iter().position(|x| x == &args[2]) else { return Ok(RespValue::Integer(-1)); };
    l.insert(if dir == "BEFORE" { pos } else { pos + 1 }, args[3].clone());
    let n = l.len() as i64;
    save(store, &args[0], &KvValue::List(l), exp)?;
    Ok(RespValue::Integer(n))
}
fn cmd_lpos(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut rank, mut count, mut maxlen) = (1i64, None::<usize>, 0usize);
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "RANK" => { if i + 1 >= args.len() { return Err(syntax()); } rank = parse_i64(&args[i + 1])?; if rank == 0 { return Err(error("ERR RANK can't be zero: use 1 to start from the first match, 2 from the second ... or use negative to start from the end of the list")); } i += 2; }
            "COUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let c = parse_i64(&args[i + 1])?;
                if c < 0 { return Err(error("ERR COUNT can't be negative")); }
                count = Some(c as usize);
                i += 2;
            }
            "MAXLEN" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let m = parse_i64(&args[i + 1])?;
                if m < 0 { return Err(error("ERR MAXLEN can't be negative")); }
                maxlen = m as usize;
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    let Some((l, _)) = get_list(store, &args[0])? else {
        return Ok(if count.is_some() { RespValue::Array(Some(vec![])) } else { RespValue::Bulk(None) });
    };
    let mut found = Vec::new();
    let limit = if maxlen == 0 { l.len() } else { maxlen.min(l.len()) };
    if rank > 0 {
        let mut skip = rank - 1;
        for (idx, v) in l.iter().enumerate().take(limit) {
            if v == &args[1] {
                if skip > 0 { skip -= 1; continue; }
                found.push(idx as i64);
                if count.is_none() { break; }
                if let Some(c) = count { if c > 0 && found.len() >= c { break; } }
            }
        }
    } else {
        let mut skip = -rank - 1;
        for (idx, v) in l.iter().enumerate().rev().take(limit) {
            if v == &args[1] {
                if skip > 0 { skip -= 1; continue; }
                found.push(idx as i64);
                if count.is_none() { break; }
                if let Some(c) = count { if c > 0 && found.len() >= c { break; } }
            }
        }
    }
    match count {
        None => Ok(found.first().map(|i| RespValue::Integer(*i)).unwrap_or(RespValue::Bulk(None))),
        Some(c) => {
            if c > 0 { found.truncate(c); }
            Ok(RespValue::Array(Some(found.into_iter().map(RespValue::Integer).collect())))
        }
    }
}
fn list_pop(l: &mut Vec<Vec<u8>>, left: bool) -> Option<Vec<u8>> {
    if l.is_empty() { return None; }
    Some(if left { l.remove(0) } else { l.pop().unwrap() })
}
fn cmd_lmove(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let from_left = match upper(&args[2]).as_str() { "LEFT" => true, "RIGHT" => false, _ => return Err(syntax()) };
    let to_left = match upper(&args[3]).as_str() { "LEFT" => true, "RIGHT" => false, _ => return Err(syntax()) };
    lmove_impl(store, &args[0], &args[1], from_left, to_left)
}
fn cmd_rpoplpush(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    lmove_impl(store, &args[0], &args[1], false, true)
}
fn lmove_impl(store: &mut dyn KvStore, src: &[u8], dst: &[u8], from_left: bool, to_left: bool) -> SqlResult<RespValue> {
    let Some((mut sl, sexp)) = get_list(store, src)? else { return Ok(RespValue::Bulk(None)); };
    let Some(v) = list_pop(sl.as_mut(), from_left) else { return Ok(RespValue::Bulk(None)); };
    if src == dst {
        if to_left { sl.insert(0, v.clone()); } else { sl.push(v.clone()); }
        save(store, src, &KvValue::List(sl), sexp)?;
        return Ok(bulk(v));
    }
    let (mut dl, dexp) = match get_list(store, dst)? { Some(x) => x, None => (Vec::new(), live_entry_exp(store, dst)?) };
    if to_left { dl.insert(0, v.clone()); } else { dl.push(v.clone()); }
    let db = store.db();
    let mut ops = vec![KvRawOp::Put { db, key: dst.to_vec(), value: encode_value(&KvValue::List(dl)), expire_at_ms: dexp }];
    if sl.is_empty() { ops.push(KvRawOp::Del { db, key: src.to_vec() }); }
    else { ops.push(KvRawOp::Put { db, key: src.to_vec(), value: encode_value(&KvValue::List(sl)), expire_at_ms: sexp }); }
    store.apply_raw(&ops)?;
    Ok(bulk(v))
}
fn cmd_lmpop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let numkeys = parse_i64(&args[0])?;
    if numkeys <= 0 { return Err(error("ERR numkeys should be greater than 0")); }
    let n = numkeys as usize;
    let keys = args.get(1..1 + n).ok_or_else(syntax)?;
    let mut i = 1 + n;
    if i >= args.len() { return Err(syntax()); }
    let left = match upper(&args[i]).as_str() { "LEFT" => true, "RIGHT" => false, _ => return Err(syntax()) };
    i += 1;
    let mut count = 1usize;
    if i < args.len() {
        if !eqi(&args[i], "COUNT") || i + 1 >= args.len() { return Err(syntax()); }
        let c = parse_i64(&args[i + 1]).map_err(|_| error("ERR count should be greater than 0"))?;
        if c <= 0 { return Err(error("ERR count should be greater than 0")); }
        count = c as usize;
    }
    for k in keys {
        let Some((mut l, exp)) = get_list(store, k)? else { continue; };
        if l.is_empty() { continue; }
        let take = count.min(l.len());
        let mut out = Vec::new();
        for _ in 0..take { if let Some(v) = list_pop(&mut l, left) { out.push(bulk(v)); } }
        save_nonempty(store, k, &KvValue::List(l), exp, false)?;
        return Ok(RespValue::Array(Some(vec![bulk(k), RespValue::Array(Some(out))])));
    }
    Ok(RespValue::Array(None))
}

fn cmd_bpop(store: &mut dyn KvStore, args: &[Vec<u8>], left: bool) -> SqlResult<RespValue> {
    if args.len() < 2 { return Err(syntax()); }
    let timeout = parse_f64(&args[args.len() - 1])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    for key in &args[..args.len() - 1] {
        let Some((mut l, exp)) = get_list(store, key)? else { continue; };
        if l.is_empty() { continue; }
        let v = if left { l.remove(0) } else { l.pop().unwrap() };
        save_nonempty(store, key, &KvValue::List(l), exp, false)?;
        return Ok(RespValue::Array(Some(vec![bulk(key), bulk(v)])));
    }
    Ok(RespValue::Array(None))
}
fn cmd_blmove(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() != 5 { return Err(syntax()); }
    let timeout = parse_f64(&args[4])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    let from_left = match upper(&args[2]).as_str() { "LEFT" => true, "RIGHT" => false, _ => return Err(syntax()) };
    let to_left = match upper(&args[3]).as_str() { "LEFT" => true, "RIGHT" => false, _ => return Err(syntax()) };
    lmove_impl(store, &args[0], &args[1], from_left, to_left)
}
fn cmd_brpoplpush(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() != 3 { return Err(syntax()); }
    let timeout = parse_f64(&args[2])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    lmove_impl(store, &args[0], &args[1], false, true)
}
fn cmd_blmpop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 4 { return Err(syntax()); }
    let timeout = parse_f64(&args[0])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    cmd_lmpop(store, &args[1..])
}

// -- sets ------------------------------------------------------------------
fn cmd_sadd(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut s, exp) = match get_set(store, &args[0])? {
        Some(x) => x,
        None => (Vec::new(), live_entry_exp(store, &args[0])?),
    };
    let mut added = 0i64;
    for m in &args[1..] {
        if !find_bytes(&s, m) { s.push(m.clone()); added += 1; }
    }
    save(store, &args[0], &KvValue::Set(s), exp)?;
    Ok(RespValue::Integer(added))
}
fn cmd_srem(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some((mut s, exp)) = get_set(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = s.len();
    s.retain(|m| !args[1..].iter().any(|x| x == m));
    let n = (before - s.len()) as i64;
    save_nonempty(store, &args[0], &KvValue::Set(s), exp, false)?;
    Ok(RespValue::Integer(n))
}
fn cmd_smembers(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let s = get_set(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    Ok(RespValue::Set(s.into_iter().map(bulk).collect()))
}
fn cmd_sismember(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let s = get_set(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    Ok(RespValue::Integer(find_bytes(&s, &args[1]) as i64))
}
fn cmd_smismember(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let s = get_set(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    Ok(RespValue::Array(Some(args[1..].iter().map(|m| RespValue::Integer(find_bytes(&s, m) as i64)).collect())))
}
fn cmd_scard(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(get_set(store, &args[0])?.map(|(s, _)| s.len() as i64).unwrap_or(0)))
}
fn cmd_spop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() > 2 { return Err(syntax()); }
    let count = args.get(1).map(|a| parse_i64(a).map_err(|_| error("ERR value is out of range, must be positive"))).transpose()?;
    if let Some(c) = count { if c < 0 { return Err(error("ERR value is out of range, must be positive")); } }
    let Some((mut s, exp)) = get_set(store, &args[0])? else {
        return Ok(if count.is_some() { RespValue::Set(Vec::new()) } else { RespValue::Bulk(None) });
    };
    if s.is_empty() {
        store.del_raw(&args[0])?;
        return Ok(if count.is_some() { RespValue::Set(Vec::new()) } else { RespValue::Bulk(None) });
    }
    match count {
        None => {
            let m = s.remove(rand_index(s.len()));
            save_nonempty(store, &args[0], &KvValue::Set(s), exp, false)?;
            Ok(bulk(m))
        }
        Some(c) => {
            let take = (c as usize).min(s.len());
            let mut out = Vec::with_capacity(take);
            for _ in 0..take {
                let i = rand_index(s.len());
                out.push(bulk(s.remove(i)));
            }
            save_nonempty(store, &args[0], &KvValue::Set(s), exp, false)?;
            Ok(RespValue::Set(out))
        }
    }
}
fn cmd_srandmember(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() > 2 { return Err(syntax()); }
    let s = get_set(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    let count = args.get(1).map(|a| parse_i64(a)).transpose()?;
    match count {
        None => {
            if s.is_empty() { Ok(RespValue::Bulk(None)) } else { Ok(bulk(&s[rand_index(s.len())])) }
        }
        Some(c) => {
            if c == 0 || s.is_empty() { return Ok(RespValue::Array(Some(vec![]))); }
            let mut out = Vec::new();
            if c > 0 {
                for i in rand_unique_indices(s.len(), c as usize) { out.push(bulk(&s[i])); }
            } else {
                for _ in 0..c.unsigned_abs() as usize { out.push(bulk(&s[rand_index(s.len())])); }
            }
            Ok(RespValue::Array(Some(out)))
        }
    }
}
fn cmd_smove(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args[0] == args[1] { return Ok(RespValue::Integer(live_entry(store, &args[0])?.and_then(|_| get_set(store, &args[0]).ok().flatten()).is_some_and(|(s, _)| find_bytes(&s, &args[2])) as i64)); }
    let Some((mut sm, sexp)) = get_set(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let Some(pos) = sm.iter().position(|x| x == &args[2]) else { return Ok(RespValue::Integer(0)); };
    let (mut dm, dexp) = match get_set(store, &args[1])? { Some(x) => x, None => (Vec::new(), live_entry_exp(store, &args[1])?) };
    sm.remove(pos);
    if !find_bytes(&dm, &args[2]) { dm.push(args[2].clone()); }
    let db = store.db();
    let mut ops = vec![KvRawOp::Put { db, key: args[1].clone(), value: encode_value(&KvValue::Set(dm)), expire_at_ms: dexp }];
    if sm.is_empty() { ops.push(KvRawOp::Del { db, key: args[0].clone() }); }
    else { ops.push(KvRawOp::Put { db, key: args[0].clone(), value: encode_value(&KvValue::Set(sm)), expire_at_ms: sexp }); }
    store.apply_raw(&ops)?;
    Ok(RespValue::Integer(1))
}
#[derive(Clone, Copy)]
enum SetOp { Diff, Inter, Union }
fn compute_setop(store: &mut dyn KvStore, keys: &[Vec<u8>], op: SetOp) -> SqlResult<Vec<Vec<u8>>> {
    let mut sets = Vec::new();
    for k in keys { sets.push(get_set(store, k)?.map(|(s, _)| s).unwrap_or_default()); }
    if sets.is_empty() { return Ok(Vec::new()); }
    let mut out = sets[0].clone();
    match op {
        SetOp::Diff => { for s in &sets[1..] { out.retain(|m| !find_bytes(s, m)); } }
        SetOp::Inter => { for s in &sets[1..] { out.retain(|m| find_bytes(s, m)); } }
        SetOp::Union => {
            for s in &sets[1..] { for m in s { if !find_bytes(&out, m) { out.push(m.clone()); } } }
        }
    }
    Ok(out)
}
fn cmd_setop(store: &mut dyn KvStore, args: &[Vec<u8>], op: SetOp) -> SqlResult<RespValue> {
    let out = compute_setop(store, args, op)?;
    Ok(RespValue::Set(out.into_iter().map(bulk).collect()))
}
fn cmd_setop_store(store: &mut dyn KvStore, args: &[Vec<u8>], op: SetOp) -> SqlResult<RespValue> {
    let dest = &args[0];
    let out = compute_setop(store, &args[1..], op)?;
    let n = out.len() as i64;
    if out.is_empty() { store.del_raw(dest)?; } else { save(store, dest, &KvValue::Set(out), None)?; }
    Ok(RespValue::Integer(n))
}
fn cmd_sintercard(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let n = parse_i64(&args[0])?;
    if n <= 0 { return Err(error("ERR numkeys should be greater than 0")); }
    let keys = args.get(1..1 + n as usize).ok_or_else(syntax)?;
    let mut limit = 0usize;
    let mut i = 1 + n as usize;
    while i < args.len() {
        if eqi(&args[i], "LIMIT") && i + 1 < args.len() {
            let l = parse_i64(&args[i + 1])?;
            if l < 0 { return Err(error("ERR LIMIT can't be negative")); }
            limit = l as usize;
            i += 2;
        } else { return Err(syntax()); }
    }
    let out = compute_setop(store, keys, SetOp::Inter)?;
    Ok(RespValue::Integer(if limit > 0 { out.len().min(limit) as i64 } else { out.len() as i64 }))
}
fn cmd_sscan(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cursor = parse_cursor(&args[1])? as usize;
    let mut pattern: Option<Vec<u8>> = None;
    let mut count_raw = 10i64;
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "MATCH" => { if i + 1 >= args.len() { return Err(syntax()); } pattern = Some(args[i + 1].clone()); i += 2; }
            "COUNT" => { if i + 1 >= args.len() { return Err(syntax()); } count_raw = parse_i64(&args[i + 1])?; i += 2; }
            "NOVALUES" => return Err(error("ERR NOVALUES option can only be used in HSCAN")),
            _ => return Err(syntax()),
        }
    }
    let s = get_set(store, &args[0])?.map(|(s, _)| s).unwrap_or_default();
    if count_raw <= 0 { return Err(syntax()); }
    let count = count_raw as usize;
    if cursor >= s.len() { return Ok(RespValue::Array(Some(vec![bulk("0"), RespValue::Array(Some(vec![]))]))); }
    let end = (cursor + count).min(s.len());
    let next = if end < s.len() { end.to_string() } else { "0".to_string() };
    let out = s[cursor..end].iter().filter(|m| pattern.as_ref().is_none_or(|p| glob_match(p, m))).map(bulk).collect();
    Ok(RespValue::Array(Some(vec![bulk(next), RespValue::Array(Some(out))])))
}

fn cmd_memory(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let sub = upper(args.first().map(|a| a.as_slice()).unwrap_or(b""));
    match sub.as_str() {
        "USAGE" => {
            if args.len() < 2 { return Err(error("ERR wrong number of arguments for 'memory|usage' command")); }
            if args.len() != 2 {
                if args.len() != 4 || !eqi(&args[2], "SAMPLES") { return Err(syntax()); }
                let n = parse_i64(&args[3])?;
                if n < 0 { return Err(syntax()); }
            }
            match live_entry(store, &args[1])? {
                Some(e) => Ok(RespValue::Integer((e.value.len() + args[1].len() + 64) as i64)),
                None => Ok(RespValue::Null),
            }
        }
        "STATS" => Ok(RespValue::Array(Some(vec![bulk("keys.count"), RespValue::Integer(live_keys(store)?.len() as i64)]))),
        "DOCTOR" => Ok(RespValue::Verbatim("txt".into(), b"Sam, I detected a few issues in this Redis instance memory implants:\n * yasql memory statistics are approximate\n".to_vec())),
        "MALLOC-STATS" => Ok(bulk("yasql allocator statistics\n")),
        "PURGE" => Ok(simple("OK")),
        "HELP" => Ok(RespValue::Array(Some(vec![bulk("MEMORY USAGE|STATS|DOCTOR|PURGE|MALLOC-STATS|HELP")]))),
        _ => Err(error(format!("ERR Unknown subcommand '{}'", sub))),
    }
}
