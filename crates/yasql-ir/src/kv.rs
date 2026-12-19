//! Redis KV IR commands and VM execution over the storage-layer KV backend.

use std::time::{SystemTime, UNIX_EPOCH};
use yasql_core::types::{MysqlError, SqlResult};

use crate::compiler::IrOp;

#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<RespValue>>),
    Map(Vec<(RespValue, RespValue)>),
    Set(Vec<RespValue>),
    Bool(bool),
    Double(f64),
    Null,
    Push(Vec<RespValue>),
    BigNumber(String),
}

impl RespValue {
    pub fn ok() -> RespValue {
        RespValue::Simple("OK".to_string())
    }

    pub fn err(msg: impl Into<String>) -> RespValue {
        RespValue::Error(msg.into())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvOpcode {
    Ping, Echo, Auth, Select, Quit, Command, Client, Info,
    Set, Get, Del, Exists, Ttl, Expire, Incr, Decr,
    HSet, HGet, HDel, HGetAll,
    SAdd, SMembers, SRem,
    LPush, RPush, LPop, RPop, LRange,
    Type, Keys, Scan, DbSize, FlushDb,
    Eval, EvalSha, ScriptLoad, ScriptExists, ScriptFlush, ScriptKill, ScriptDebug,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KvCommand {
    Ping(Option<Vec<u8>>),
    Echo(Vec<u8>),
    Auth(Option<Vec<u8>>),
    Select(u64),
    Quit,
    Command,
    Client,
    Info,
    Set { key: String, value: Vec<u8>, ex_ms: Option<i64>, nx: bool, xx: bool },
    Get(String),
    Del(Vec<String>),
    Exists(Vec<String>),
    Ttl(String),
    Expire { key: String, seconds: i64 },
    Incr(String),
    Decr(String),
    HSet { key: String, pairs: Vec<(Vec<u8>, Vec<u8>)> },
    HGet { key: String, field: Vec<u8> },
    HDel { key: String, fields: Vec<Vec<u8>> },
    HGetAll(String),
    SAdd { key: String, members: Vec<Vec<u8>> },
    SMembers(String),
    SRem { key: String, members: Vec<Vec<u8>> },
    LPush { key: String, vals: Vec<Vec<u8>> },
    RPush { key: String, vals: Vec<Vec<u8>> },
    LPop(String),
    RPop(String),
    LRange { key: String, start: i64, stop: i64 },
    Type(String),
    Keys(String),
    Scan { cursor: u64, pattern: Option<String>, count: usize },
    DbSize,
    FlushDb,
    Eval { script: Vec<u8>, keys: Vec<Vec<u8>>, args: Vec<Vec<u8>>, read_only: bool },
    EvalSha { sha: String, keys: Vec<Vec<u8>>, args: Vec<Vec<u8>>, read_only: bool },
    ScriptLoad(Vec<u8>),
    ScriptExists(Vec<String>),
    ScriptFlush,
    ScriptKill,
    ScriptDebug(Vec<u8>),
}

fn utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn need(args: &[Vec<u8>], n: usize, cmd: &str) -> Result<(), String> {
    if args.len() < n {
        Err(format!("ERR wrong number of arguments for '{}' command", cmd.to_ascii_lowercase()))
    } else {
        Ok(())
    }
}

fn parse_i64_arg(bytes: &[u8]) -> Result<i64, String> {
    utf8(bytes).trim().parse::<i64>().map_err(|_| "ERR value is not an integer or out of range".to_string())
}

fn parse_eval_args(
    args: &[Vec<u8>],
    name: &str,
    is_sha: bool,
    read_only: bool,
) -> Result<KvCommand, String> {
    if args.len() < 3 {
        return Err(format!("ERR wrong number of arguments for '{}' command", name));
    }
    let numkeys = parse_i64_arg(&args[2])?;
    if numkeys < 0 {
        return Err("ERR Number of keys can't be negative".to_string());
    }
    let n = numkeys as usize;
    if args.len() < 3 + n {
        return Err("ERR Number of keys can't be greater than number of args".to_string());
    }
    let keys = args[3..3 + n].to_vec();
    let script_args = args[3 + n..].to_vec();
    if is_sha {
        Ok(KvCommand::EvalSha {
            sha: utf8(&args[1]).to_ascii_lowercase(),
            keys,
            args: script_args,
            read_only,
        })
    } else {
        Ok(KvCommand::Eval {
            script: args[1].clone(),
            keys,
            args: script_args,
            read_only,
        })
    }
}

fn parse_script_args(args: &[Vec<u8>]) -> Result<KvCommand, String> {
    if args.len() < 2 {
        return Err("ERR wrong number of arguments for 'script' command".to_string());
    }
    let sub = utf8(&args[1]).to_ascii_uppercase();
    match sub.as_str() {
        "LOAD" => {
            if args.len() != 3 {
                return Err("ERR wrong number of arguments for 'script|load' command".to_string());
            }
            Ok(KvCommand::ScriptLoad(args[2].clone()))
        }
        "EXISTS" => {
            if args.len() < 3 {
                return Err("ERR wrong number of arguments for 'script|exists' command".to_string());
            }
            Ok(KvCommand::ScriptExists(args[2..].iter().map(|a| utf8(a)).collect()))
        }
        "FLUSH" => {
            if args.len() > 3
                || (args.len() == 3
                    && !matches!(utf8(&args[2]).to_ascii_uppercase().as_str(), "ASYNC" | "SYNC"))
            {
                return Err("ERR SCRIPT FLUSH only support SYNC|ASYNC option".to_string());
            }
            Ok(KvCommand::ScriptFlush)
        }
        "KILL" => {
            if args.len() != 2 {
                return Err("ERR wrong number of arguments for 'script|kill' command".to_string());
            }
            Ok(KvCommand::ScriptKill)
        }
        "DEBUG" => {
            if args.len() != 3 {
                return Err("ERR wrong number of arguments for 'script|debug' command".to_string());
            }
            let mode = utf8(&args[2]).to_ascii_uppercase();
            if !matches!(mode.as_str(), "YES" | "NO" | "SYNC") {
                return Err("ERR SCRIPT DEBUG must be YES, NO or SYNC".to_string());
            }
            Ok(KvCommand::ScriptDebug(args[2].clone()))
        }
        "HELP" => Err("ERR unknown subcommand 'HELP'. Try SCRIPT HELP.".to_string()),
        other => Err(format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try SCRIPT HELP.",
            other
        )),
    }
}

impl KvCommand {
    pub fn from_args(args: &[Vec<u8>]) -> Result<KvCommand, String> {
        if args.is_empty() {
            return Err("ERR empty command".to_string());
        }
        let name = utf8(&args[0]).to_ascii_uppercase();
        match name.as_str() {
            "PING" => {
                if args.len() > 2 { return Err("ERR wrong number of arguments for 'ping' command".into()); }
                Ok(KvCommand::Ping(args.get(1).cloned()))
            }
            "ECHO" => { need(args, 2, "echo")?; Ok(KvCommand::Echo(args[1].clone())) }
            "AUTH" => {
                if args.len() > 3 { return Err("ERR wrong number of arguments for 'auth' command".into()); }
                Ok(KvCommand::Auth(args.last().cloned()))
            }
            "SELECT" => { need(args, 2, "select")?; let n = parse_i64_arg(&args[1])?; Ok(KvCommand::Select(n.max(0) as u64)) }
            "QUIT" => Ok(KvCommand::Quit),
            "COMMAND" => Ok(KvCommand::Command),
            "CLIENT" => Ok(KvCommand::Client),
            "INFO" => Ok(KvCommand::Info),
            "SET" => {
                need(args, 3, "set")?;
                let key = utf8(&args[1]);
                let value = args[2].clone();
                let mut ex_ms = None;
                let mut nx = false;
                let mut xx = false;
                let mut i = 3usize;
                while i < args.len() {
                    let opt = utf8(&args[i]).to_ascii_uppercase();
                    match opt.as_str() {
                        "NX" => { nx = true; i += 1; }
                        "XX" => { xx = true; i += 1; }
                        "EX" | "PX" => {
                            need(args, i + 2, "set")?;
                            let n = parse_i64_arg(&args[i+1])?;
                            if n <= 0 { return Err("ERR invalid expire time in 'set' command".into()); }
                            ex_ms = Some(if opt == "EX" { n.checked_mul(1000) } else { Some(n) }.ok_or_else(|| "ERR invalid expire time in 'set' command".to_string())?);
                            i += 2;
                        }
                        _ => return Err("ERR syntax error".into()),
                    }
                }
                if nx && xx { return Err("ERR syntax error".into()); }
                Ok(KvCommand::Set { key, value, ex_ms, nx, xx })
            }
            "GET" => { need(args, 2, "get")?; Ok(KvCommand::Get(utf8(&args[1]))) }
            "DEL" => { need(args, 2, "del")?; Ok(KvCommand::Del(args[1..].iter().map(|a| utf8(a)).collect())) }
            "EXISTS" => { need(args, 2, "exists")?; Ok(KvCommand::Exists(args[1..].iter().map(|a| utf8(a)).collect())) }
            "TTL" => { need(args, 2, "ttl")?; Ok(KvCommand::Ttl(utf8(&args[1]))) }
            "EXPIRE" => { need(args, 3, "expire")?; Ok(KvCommand::Expire { key: utf8(&args[1]), seconds: parse_i64_arg(&args[2])? }) }
            "INCR" => { need(args, 2, "incr")?; Ok(KvCommand::Incr(utf8(&args[1]))) }
            "DECR" => { need(args, 2, "decr")?; Ok(KvCommand::Decr(utf8(&args[1]))) }
            "HSET" => {
                need(args, 4, "hset")?;
                if !(args.len() - 2).is_multiple_of(2) { return Err("ERR wrong number of arguments for 'hset' command".into()); }
                let mut pairs = Vec::new();
                let mut i = 2usize;
                while i + 1 < args.len() {
                    pairs.push((args[i].clone(), args[i+1].clone()));
                    i += 2;
                }
                Ok(KvCommand::HSet { key: utf8(&args[1]), pairs })
            }
            "HGET" => { need(args, 3, "hget")?; Ok(KvCommand::HGet { key: utf8(&args[1]), field: args[2].clone() }) }
            "HDEL" => { need(args, 3, "hdel")?; Ok(KvCommand::HDel { key: utf8(&args[1]), fields: args[2..].to_vec() }) }
            "HGETALL" => { need(args, 2, "hgetall")?; Ok(KvCommand::HGetAll(utf8(&args[1]))) }
            "SADD" => { need(args, 3, "sadd")?; Ok(KvCommand::SAdd { key: utf8(&args[1]), members: args[2..].to_vec() }) }
            "SMEMBERS" => { need(args, 2, "smembers")?; Ok(KvCommand::SMembers(utf8(&args[1]))) }
            "SREM" => { need(args, 3, "srem")?; Ok(KvCommand::SRem { key: utf8(&args[1]), members: args[2..].to_vec() }) }
            "LPUSH" => { need(args, 3, "lpush")?; Ok(KvCommand::LPush { key: utf8(&args[1]), vals: args[2..].to_vec() }) }
            "RPUSH" => { need(args, 3, "rpush")?; Ok(KvCommand::RPush { key: utf8(&args[1]), vals: args[2..].to_vec() }) }
            "LPOP" => { need(args, 2, "lpop")?; Ok(KvCommand::LPop(utf8(&args[1]))) }
            "RPOP" => { need(args, 2, "rpop")?; Ok(KvCommand::RPop(utf8(&args[1]))) }
            "LRANGE" => { need(args, 4, "lrange")?; Ok(KvCommand::LRange { key: utf8(&args[1]), start: parse_i64_arg(&args[2])?, stop: parse_i64_arg(&args[3])? }) }
            "TYPE" => { need(args, 2, "type")?; Ok(KvCommand::Type(utf8(&args[1]))) }
            "KEYS" => { need(args, 2, "keys")?; Ok(KvCommand::Keys(utf8(&args[1]))) }
            "SCAN" => {
                need(args, 2, "scan")?;
                let cursor = utf8(&args[1]).parse::<u64>().unwrap_or(0);
                let mut pattern = None;
                let mut count = 10usize;
                let mut i = 2usize;
                while i < args.len() {
                    let opt = utf8(&args[i]).to_ascii_uppercase();
                    match opt.as_str() {
                        "MATCH" => { need(args, i + 2, "scan")?; pattern = Some(utf8(&args[i+1])); i += 2; }
                        "COUNT" => { need(args, i + 2, "scan")?; count = utf8(&args[i+1]).parse::<usize>().unwrap_or(10).max(1); i += 2; }
                        _ => return Err("ERR syntax error".into()),
                    }
                }
                Ok(KvCommand::Scan { cursor, pattern, count })
            }
            "EVAL" => parse_eval_args(args, "eval", false, false),
            "EVAL_RO" => parse_eval_args(args, "eval_ro", false, true),
            "EVALSHA" => parse_eval_args(args, "evalsha", true, false),
            "EVALSHA_RO" => parse_eval_args(args, "evalsha_ro", true, true),
            "SCRIPT" => parse_script_args(args),
            "DBSIZE" => Ok(KvCommand::DbSize),
            "FLUSHDB" | "FLUSHALL" => Ok(KvCommand::FlushDb),
            _ => Err(format!("ERR unknown command '{}'", utf8(&args[0]))),
        }
    }

    pub fn opcode(&self) -> KvOpcode {
        match self {
            KvCommand::Ping(_) => KvOpcode::Ping,
            KvCommand::Echo(_) => KvOpcode::Echo,
            KvCommand::Auth(_) => KvOpcode::Auth,
            KvCommand::Select(_) => KvOpcode::Select,
            KvCommand::Quit => KvOpcode::Quit,
            KvCommand::Command => KvOpcode::Command,
            KvCommand::Client => KvOpcode::Client,
            KvCommand::Info => KvOpcode::Info,
            KvCommand::Set { .. } => KvOpcode::Set,
            KvCommand::Get(_) => KvOpcode::Get,
            KvCommand::Del(_) => KvOpcode::Del,
            KvCommand::Exists(_) => KvOpcode::Exists,
            KvCommand::Ttl(_) => KvOpcode::Ttl,
            KvCommand::Expire { .. } => KvOpcode::Expire,
            KvCommand::Incr(_) => KvOpcode::Incr,
            KvCommand::Decr(_) => KvOpcode::Decr,
            KvCommand::HSet { .. } => KvOpcode::HSet,
            KvCommand::HGet { .. } => KvOpcode::HGet,
            KvCommand::HDel { .. } => KvOpcode::HDel,
            KvCommand::HGetAll(_) => KvOpcode::HGetAll,
            KvCommand::SAdd { .. } => KvOpcode::SAdd,
            KvCommand::SMembers(_) => KvOpcode::SMembers,
            KvCommand::SRem { .. } => KvOpcode::SRem,
            KvCommand::LPush { .. } | KvCommand::RPush { .. } => KvOpcode::LPush,
            KvCommand::LPop(_) => KvOpcode::LPop,
            KvCommand::RPop(_) => KvOpcode::RPop,
            KvCommand::LRange { .. } => KvOpcode::LRange,
            KvCommand::Type(_) => KvOpcode::Type,
            KvCommand::Keys(_) => KvOpcode::Keys,
            KvCommand::Scan { .. } => KvOpcode::Scan,
            KvCommand::DbSize => KvOpcode::DbSize,
            KvCommand::FlushDb => KvOpcode::FlushDb,
            KvCommand::Eval { .. } | KvCommand::EvalSha { .. } => KvOpcode::Eval,
            KvCommand::ScriptLoad(_) => KvOpcode::ScriptLoad,
            KvCommand::ScriptExists(_) => KvOpcode::ScriptExists,
            KvCommand::ScriptFlush => KvOpcode::ScriptFlush,
            KvCommand::ScriptKill => KvOpcode::ScriptKill,
            KvCommand::ScriptDebug(_) => KvOpcode::ScriptDebug,
        }
    }

    pub fn arity(&self) -> usize {
        match self {
            KvCommand::Ping(a) => if a.is_some() { 2 } else { 1 },
            KvCommand::Echo(_) | KvCommand::Auth(_) | KvCommand::Select(_) => 2,
            KvCommand::Quit | KvCommand::Command | KvCommand::Client | KvCommand::Info | KvCommand::DbSize | KvCommand::FlushDb => 1,
            KvCommand::Set { nx, xx, ex_ms, .. } => 3 + usize::from(*nx) + usize::from(*xx) + if ex_ms.is_some() { 2 } else { 0 },
            KvCommand::Get(_) | KvCommand::Ttl(_) | KvCommand::Incr(_) | KvCommand::Decr(_) | KvCommand::HGetAll(_) | KvCommand::SMembers(_) | KvCommand::LPop(_) | KvCommand::RPop(_) | KvCommand::Type(_) | KvCommand::Keys(_) => 2,
            KvCommand::Del(v) | KvCommand::Exists(v) => 1 + v.len(),
            KvCommand::Expire { .. } => 3,
            KvCommand::HGet { .. } => 3,
            KvCommand::HDel { fields, .. } => 2 + fields.len(),
            KvCommand::HSet { pairs, .. } => 2 + pairs.len() * 2,
            KvCommand::SAdd { members, .. } | KvCommand::SRem { members, .. } => 2 + members.len(),
            KvCommand::LPush { vals, .. } | KvCommand::RPush { vals, .. } => 2 + vals.len(),
            KvCommand::LRange { .. } => 4,
            KvCommand::Scan { .. } => 2,
            KvCommand::Eval { keys, args, .. } | KvCommand::EvalSha { keys, args, .. } => {
                3 + keys.len() + args.len()
            }
            KvCommand::ScriptLoad(_) => 3,
            KvCommand::ScriptExists(s) => 2 + s.len(),
            KvCommand::ScriptFlush | KvCommand::ScriptKill => 1,
            KvCommand::ScriptDebug(_) => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KvEntry {
    pub value: Vec<u8>,
    pub expire_at_ms: Option<i64>,
}

/// Storage-layer KV backend contract (implemented by the server over Storage).
pub trait KvStore {
    fn get_entry(&mut self, key: &str) -> SqlResult<Option<KvEntry>>;
    fn set_entry(&mut self, key: &str, value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()>;
    fn del_key(&mut self, key: &str) -> SqlResult<bool>;
    fn list_keys(&mut self) -> SqlResult<Vec<String>>;
    fn flush_db(&mut self) -> SqlResult<()>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum KvValue {
    Str(Vec<u8>),
    Hash(Vec<(Vec<u8>, Vec<u8>)>),
    Set(Vec<Vec<u8>>),
    List(Vec<Vec<u8>>),
}

fn put_u32(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

fn get_u32(data: &[u8], pos: &mut usize) -> Result<usize, MysqlError> {
    if *pos + 4 > data.len() {
        return Err(corrupt());
    }
    let mut arr = [0u8; 4];
    arr.copy_from_slice(&data[*pos..*pos+4]);
    *pos += 4;
    Ok(u32::from_le_bytes(arr) as usize)
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len());
    out.extend_from_slice(b);
}

fn get_bytes(data: &[u8], pos: &mut usize) -> Result<Vec<u8>, MysqlError> {
    let len = get_u32(data, pos)?;
    if *pos + len > data.len() {
        return Err(corrupt());
    }
    let b = data[*pos..*pos+len].to_vec();
    *pos += len;
    Ok(b)
}

fn corrupt() -> MysqlError {
    MysqlError::new(1105, "HY000", "ERR corrupted kv value")
}

pub fn encode_value(v: &KvValue) -> Vec<u8> {
    let mut out = Vec::new();
    match v {
        KvValue::Str(s) => { out.push(0); put_bytes(&mut out, s); }
        KvValue::Hash(h) => {
            out.push(1); put_u32(&mut out, h.len());
            for (f, val) in h { put_bytes(&mut out, f); put_bytes(&mut out, val); }
        }
        KvValue::Set(s) => {
            out.push(2); put_u32(&mut out, s.len());
            for m in s { put_bytes(&mut out, m); }
        }
        KvValue::List(l) => {
            out.push(3); put_u32(&mut out, l.len());
            for m in l { put_bytes(&mut out, m); }
        }
    }
    out
}

pub fn decode_value(data: &[u8]) -> SqlResult<KvValue> {
    if data.is_empty() { return Err(corrupt()); }
    let tag = data[0];
    let mut pos = 1usize;
    match tag {
        0 => Ok(KvValue::Str(get_bytes(data, &mut pos)?)),
        1 => {
            let n = get_u32(data, &mut pos)?;
            if n > 1_000_000 { return Err(corrupt()); }
            let mut h = Vec::with_capacity(n);
            for _ in 0..n { h.push((get_bytes(data, &mut pos)?, get_bytes(data, &mut pos)?)); }
            Ok(KvValue::Hash(h))
        }
        2 => {
            let n = get_u32(data, &mut pos)?;
            if n > 1_000_000 { return Err(corrupt()); }
            let mut s = Vec::with_capacity(n);
            for _ in 0..n { s.push(get_bytes(data, &mut pos)?); }
            Ok(KvValue::Set(s))
        }
        3 => {
            let n = get_u32(data, &mut pos)?;
            if n > 1_000_000 { return Err(corrupt()); }
            let mut l = Vec::with_capacity(n);
            for _ in 0..n { l.push(get_bytes(data, &mut pos)?); }
            Ok(KvValue::List(l))
        }
        _ => Err(corrupt()),
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn wrongtype() -> MysqlError {
    MysqlError::new(1105, "HY000", "WRONGTYPE Operation against a key holding the wrong kind of value")
}

fn load_entry(store: &mut dyn KvStore, key: &str) -> SqlResult<Option<KvEntry>> {
    let Some(entry) = store.get_entry(key)? else { return Ok(None) };
    if let Some(exp) = entry.expire_at_ms {
        if exp <= now_ms() {
            store.del_key(key)?;
            return Ok(None);
        }
    }
    Ok(Some(entry))
}

fn load_value(store: &mut dyn KvStore, key: &str) -> SqlResult<Option<KvValue>> {
    match load_entry(store, key)? {
        Some(e) => Ok(Some(decode_value(&e.value)?)),
        None => Ok(None),
    }
}

fn save_value(store: &mut dyn KvStore, key: &str, value: &KvValue, expire_at_ms: Option<i64>) -> SqlResult<()> {
    store.set_entry(key, encode_value(value), expire_at_ms)
}

fn bulk(v: Vec<u8>) -> RespValue { RespValue::Bulk(Some(v)) }

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() { return t.is_empty(); }
        match p[0] {
            b'*' => {
                if p.len() == 1 { return true; }
                for i in 0..=t.len() {
                    if go(&p[1..], &t[i..]) { return true; }
                }
                false
            }
            b'?' => !t.is_empty() && go(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && go(&p[1..], &t[1..]),
        }
    }
    go(pattern, text)
}

fn filter_keys(store: &mut dyn KvStore, pattern: Option<&str>) -> SqlResult<Vec<String>> {
    let mut keys = Vec::new();
    for k in store.list_keys()? {
        if load_entry(store, &k)?.is_some() {
            let ok = pattern.map(|p| glob_match(p.as_bytes(), k.as_bytes())).unwrap_or(true);
            if ok { keys.push(k); }
        }
    }
    keys.sort();
    Ok(keys)
}

/// Execute a compiled KV command against the storage-backed KV backend.
pub fn execute_kv(store: &mut dyn KvStore, cmd: &KvCommand) -> SqlResult<RespValue> {
    match cmd {
        KvCommand::Ping(arg) => Ok(match arg {
            None => RespValue::Simple("PONG".into()),
            Some(m) => bulk(m.clone()),
        }),
        KvCommand::Echo(m) => Ok(bulk(m.clone())),
        KvCommand::Auth(_) => Ok(RespValue::ok()),
        KvCommand::Select(_) => Ok(RespValue::ok()),
        KvCommand::Quit => Ok(RespValue::ok()),
        KvCommand::Command => Ok(RespValue::Array(Some(vec![]))),
        KvCommand::Client => Ok(RespValue::ok()),
        KvCommand::Info => Ok(bulk(b"# Server\r\nredis_version:7.0.0-yasql\r\n".to_vec())),
        KvCommand::Set { key, value, ex_ms, nx, xx } => {
            let existing = load_entry(store, key)?;
            if (*nx && existing.is_some()) || (*xx && existing.is_none()) {
                return Ok(RespValue::Bulk(None));
            }
            let expire_at = ex_ms.map(|ms| now_ms().saturating_add(ms));
            save_value(store, key, &KvValue::Str(value.clone()), expire_at)?;
            Ok(RespValue::ok())
        }
        KvCommand::Get(key) => match load_value(store, key)? {
            None => Ok(RespValue::Bulk(None)),
            Some(KvValue::Str(v)) => Ok(bulk(v)),
            Some(_) => Err(wrongtype()),
        },
        KvCommand::Del(keys) => {
            let mut n = 0i64;
            for k in keys { if load_entry(store, k)?.is_some() && store.del_key(k)? { n += 1; } }
            Ok(RespValue::Integer(n))
        }
        KvCommand::Exists(keys) => {
            let mut n = 0i64;
            for k in keys { if load_entry(store, k)?.is_some() { n += 1; } }
            Ok(RespValue::Integer(n))
        }
        KvCommand::Ttl(key) => match load_entry(store, key)? {
            None => Ok(RespValue::Integer(-2)),
            Some(e) => match e.expire_at_ms {
                None => Ok(RespValue::Integer(-1)),
                Some(exp) => {
                    let remain = (exp - now_ms()).max(0) / 1000;
                    Ok(RespValue::Integer(remain))
                }
            },
        },
        KvCommand::Expire { key, seconds } => {
            let Some(e) = load_entry(store, key)? else { return Ok(RespValue::Integer(0)); };
            if *seconds <= 0 {
                store.del_key(key)?;
            } else {
                let exp = now_ms().saturating_add(seconds.saturating_mul(1000));
                store.set_entry(key, e.value, Some(exp))?;
            }
            Ok(RespValue::Integer(1))
        }
        KvCommand::Incr(key) | KvCommand::Decr(key) => {
            let dec = matches!(cmd, KvCommand::Decr(_));
            let existing = load_entry(store, key)?;
            let (old, expire_at) = match existing {
                Some(e) => match decode_value(&e.value)? {
                    KvValue::Str(v) => {
                        let s = String::from_utf8(v).map_err(|_| MysqlError::new(1105, "HY000", "ERR value is not an integer or out of range"))?;
                        let n = s.trim().parse::<i64>().map_err(|_| MysqlError::new(1105, "HY000", "ERR value is not an integer or out of range"))?;
                        (n, e.expire_at_ms)
                    }
                    _ => return Err(wrongtype()),
                },
                None => (0, None),
            };
            let delta = if dec { -1 } else { 1 };
            let new_val = old.checked_add(delta).ok_or_else(|| MysqlError::new(1105, "HY000", "ERR increment or decrement would overflow"))?;
            save_value(store, key, &KvValue::Str(new_val.to_string().into_bytes()), expire_at)?;
            Ok(RespValue::Integer(new_val))
        }
        KvCommand::HSet { key, pairs } => {
            let entry = load_entry(store, key)?;
            let expire_at = entry.as_ref().and_then(|e| e.expire_at_ms);
            let mut hash = match entry {
                Some(e) => match decode_value(&e.value)? {
                    KvValue::Hash(h) => h,
                    _ => return Err(wrongtype()),
                },
                None => Vec::new(),
            };
            let mut added = 0i64;
            for (f, v) in pairs {
                if let Some((_, old)) = hash.iter_mut().find(|(k, _)| k == f) {
                    *old = v.clone();
                } else {
                    hash.push((f.clone(), v.clone()));
                    added += 1;
                }
            }
            save_value(store, key, &KvValue::Hash(hash), expire_at)?;
            Ok(RespValue::Integer(added))
        }
        KvCommand::HGet { key, field } => match load_value(store, key)? {
            None => Ok(RespValue::Bulk(None)),
            Some(KvValue::Hash(h)) => Ok(h.into_iter().find(|(f, _)| f == field).map(|(_, v)| bulk(v)).unwrap_or(RespValue::Bulk(None))),
            Some(_) => Err(wrongtype()),
        },
        KvCommand::HDel { key, fields } => {
            let entry = load_entry(store, key)?;
            let Some(e) = entry else { return Ok(RespValue::Integer(0)); };
            let expire_at = e.expire_at_ms;
            let mut hash = match decode_value(&e.value)? {
                KvValue::Hash(h) => h,
                _ => return Err(wrongtype()),
            };
            let before = hash.len();
            hash.retain(|(f, _)| !fields.contains(f));
            let removed = (before - hash.len()) as i64;
            if hash.is_empty() { store.del_key(key)?; } else { save_value(store, key, &KvValue::Hash(hash), expire_at)?; }
            Ok(RespValue::Integer(removed))
        }
        KvCommand::HGetAll(key) => match load_value(store, key)? {
            None => Ok(RespValue::Array(Some(vec![]))),
            Some(KvValue::Hash(h)) => {
                let mut out = Vec::with_capacity(h.len() * 2);
                for (f, v) in h { out.push(bulk(f)); out.push(bulk(v)); }
                Ok(RespValue::Array(Some(out)))
            }
            Some(_) => Err(wrongtype()),
        },
        KvCommand::SAdd { key, members } => {
            let entry = load_entry(store, key)?;
            let expire_at = entry.as_ref().and_then(|e| e.expire_at_ms);
            let mut set = match entry {
                Some(e) => match decode_value(&e.value)? { KvValue::Set(s) => s, _ => return Err(wrongtype()) },
                None => Vec::new(),
            };
            let mut added = 0i64;
            for m in members {
                if !set.contains(m) { set.push(m.clone()); added += 1; }
            }
            save_value(store, key, &KvValue::Set(set), expire_at)?;
            Ok(RespValue::Integer(added))
        }
        KvCommand::SMembers(key) => match load_value(store, key)? {
            None => Ok(RespValue::Array(Some(vec![]))),
            Some(KvValue::Set(s)) => Ok(RespValue::Array(Some(s.into_iter().map(bulk).collect()))),
            Some(_) => Err(wrongtype()),
        },
        KvCommand::SRem { key, members } => {
            let entry = load_entry(store, key)?;
            let Some(e) = entry else { return Ok(RespValue::Integer(0)); };
            let expire_at = e.expire_at_ms;
            let mut set = match decode_value(&e.value)? { KvValue::Set(s) => s, _ => return Err(wrongtype()) };
            let before = set.len();
            set.retain(|m| !members.contains(m));
            let removed = (before - set.len()) as i64;
            if set.is_empty() { store.del_key(key)?; } else { save_value(store, key, &KvValue::Set(set), expire_at)?; }
            Ok(RespValue::Integer(removed))
        }
        KvCommand::LPush { key, vals } | KvCommand::RPush { key, vals } => {
            let is_left = matches!(cmd, KvCommand::LPush { .. });
            let entry = load_entry(store, key)?;
            let expire_at = entry.as_ref().and_then(|e| e.expire_at_ms);
            let mut list = match entry {
                Some(e) => match decode_value(&e.value)? { KvValue::List(l) => l, _ => return Err(wrongtype()) },
                None => Vec::new(),
            };
            if is_left {
                for v in vals { list.insert(0, v.clone()); }
            } else {
                for v in vals { list.push(v.clone()); }
            }
            let len = list.len() as i64;
            save_value(store, key, &KvValue::List(list), expire_at)?;
            Ok(RespValue::Integer(len))
        }
        KvCommand::LPop(key) | KvCommand::RPop(key) => {
            let is_left = matches!(cmd, KvCommand::LPop(_));
            let entry = load_entry(store, key)?;
            let Some(e) = entry else { return Ok(RespValue::Bulk(None)); };
            let expire_at = e.expire_at_ms;
            let mut list = match decode_value(&e.value)? { KvValue::List(l) => l, _ => return Err(wrongtype()) };
            if list.is_empty() { store.del_key(key)?; return Ok(RespValue::Bulk(None)); }
            let item = if is_left { list.remove(0) } else { list.pop().unwrap() };
            if list.is_empty() { store.del_key(key)?; } else { save_value(store, key, &KvValue::List(list), expire_at)?; }
            Ok(bulk(item))
        }
        KvCommand::LRange { key, start, stop } => match load_value(store, key)? {
            None => Ok(RespValue::Array(Some(vec![]))),
            Some(KvValue::List(list)) => {
                let len = list.len() as i64;
                let norm = |idx: i64| -> i64 { if idx < 0 { len + idx } else { idx } };
                let mut s = norm(*start);
                let mut e = norm(*stop);
                if s < 0 { s = 0; }
                if e >= len { e = len - 1; }
                if s > e || s >= len || e < 0 {
                    return Ok(RespValue::Array(Some(vec![])));
                }
                let items = list[s as usize..=e as usize].iter().cloned().map(bulk).collect();
                Ok(RespValue::Array(Some(items)))
            }
            Some(_) => Err(wrongtype()),
        },
        KvCommand::Type(key) => match load_value(store, key)? {
            None => Ok(RespValue::Simple("none".into())),
            Some(KvValue::Str(_)) => Ok(RespValue::Simple("string".into())),
            Some(KvValue::Hash(_)) => Ok(RespValue::Simple("hash".into())),
            Some(KvValue::Set(_)) => Ok(RespValue::Simple("set".into())),
            Some(KvValue::List(_)) => Ok(RespValue::Simple("list".into())),
        },
        KvCommand::Keys(pattern) => {
            let keys = filter_keys(store, Some(pattern))?;
            Ok(RespValue::Array(Some(keys.into_iter().map(|k| bulk(k.into_bytes())).collect())))
        }
        KvCommand::Scan { cursor: _, pattern, count } => {
            let mut keys = filter_keys(store, pattern.as_deref())?;
            keys.truncate((*count).max(1));
            Ok(RespValue::Array(Some(vec![
                bulk(b"0".to_vec()),
                RespValue::Array(Some(keys.into_iter().map(|k| bulk(k.into_bytes())).collect())),
            ])))
        }
        KvCommand::DbSize => {
            let keys = filter_keys(store, None)?;
            Ok(RespValue::Integer(keys.len() as i64))
        }
        KvCommand::FlushDb => {
            store.flush_db()?;
            Ok(RespValue::ok())
        }
        KvCommand::Eval { .. }
        | KvCommand::EvalSha { .. }
        | KvCommand::ScriptLoad(_)
        | KvCommand::ScriptExists(_)
        | KvCommand::ScriptFlush
        | KvCommand::ScriptKill
        | KvCommand::ScriptDebug(_) => Err(MysqlError::new(
            1105,
            "HY000",
            "ERR script commands must be executed through the Redis script runtime",
        )),
    }
}

/// Convert an IR KV command opcode into a validated compiled-operation tag.
pub fn compile_kv_op(cmd: &KvCommand) -> IrOp {
    IrOp::Kv(cmd.opcode(), cmd.arity())
}


/// Execute a KV command only if it matches the compiled-plan opcode.
pub fn execute_kv_with_opcode(
    store: &mut dyn KvStore,
    cmd: &KvCommand,
    expected: KvOpcode,
) -> SqlResult<RespValue> {
    if cmd.opcode() != expected {
        return Err(MysqlError::new(1105, "HY000", "ir: kv opcode mismatch with compiled plan"));
    }
    execute_kv(store, cmd)
}
