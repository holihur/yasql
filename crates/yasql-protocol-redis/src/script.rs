//! Redis Lua scripting support (EVAL/EVALSHA/SCRIPT) backed by mlua (Lua 5.1).
//!
//! Scripts can call Redis commands via `redis.call`/`redis.pcall`; nested
//! commands are executed through the `yasql-ir` KV VM just like top-level
//! commands.

use std::sync::Arc;

use mlua::{Lua, LuaOptions, MultiValue, StdLib, Table, Value as LuaValue};
use yasql_ir::{IrRuntime, KvCommand, RespValue};
use yasql_storage_api::Storage;

use crate::server::StorageKvStore;

const FORBIDDEN_IN_SCRIPT: &[&str] = &[
    "EVAL", "EVAL_RO", "EVALSHA", "EVALSHA_RO", "SCRIPT", "FUNCTION", "FCALL", "FCALL_RO",
    "MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH", "SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE",
    "UNSUBSCRIBE", "PUNSUBSCRIBE", "SUNSUBSCRIBE", "PUBLISH", "MONITOR", "SHUTDOWN", "QUIT",
    "AUTH", "CLIENT", "COMMAND", "CONFIG", "DEBUG", "SAVE", "BGSAVE", "BGREWRITEAOF",
    "REPLICAOF", "SLAVEOF", "SYNC", "PSYNC", "WAIT", "WAITAOF", "MODULE", "ACL", "RESET",
    "HELLO", "INFO", "SLOWLOG", "LATENCY", "CLUSTER", "READONLY", "MIGRATE", "MOVE",
    "SWAPDB", "SELECT", "BLPOP", "BRPOP", "BLMOVE", "BRPOPLPUSH", "BLMPOP", "BZPOPMIN",
    "BZPOPMAX", "BZMPOP",
];

const WRITE_COMMANDS: &[&str] = &[
    "SET", "DEL", "UNLINK", "EXPIRE", "PEXPIRE", "EXPIREAT", "PEXPIREAT", "INCR", "DECR",
    "INCRBY", "DECRBY", "INCRBYFLOAT", "HSET", "HDEL", "HINCRBY", "HINCRBYFLOAT", "SADD",
    "SREM", "LPUSH", "RPUSH", "LPOP", "RPOP", "LSET", "LREM", "LTRIM", "FLUSHDB", "FLUSHALL",
];

fn error_msg(msg: impl Into<String>) -> String {
    let raw = msg.into();
    let first = raw
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('-');
    if first.starts_with("ERR")
        || first == "WRONGTYPE"
        || first == "NOSCRIPT"
        || first == "NOAUTH"
        || first == "NOTBUSY"
        || first == "BUSY"
        || first == "EXECABORT"
        || first == "CROSSSLOT"
    {
        raw
    } else {
        format!("ERR {}", raw)
    }
}

fn lua_arg_bytes(v: &LuaValue) -> Result<Vec<u8>, String> {
    match v {
        LuaValue::String(s) => Ok(s.as_bytes().to_vec()),
        LuaValue::Integer(i) => Ok(i.to_string().into_bytes()),
        LuaValue::Number(n) => Ok(n.to_string().into_bytes()),
        _ => Err("ERR Lua redis lib command arguments must be strings or integers".into()),
    }
}

fn lua_to_resp(v: &LuaValue) -> Result<RespValue, String> {
    match v {
        LuaValue::Nil => Ok(RespValue::Bulk(None)),
        LuaValue::Boolean(true) => Ok(RespValue::Integer(1)),
        LuaValue::Boolean(false) => Ok(RespValue::Bulk(None)),
        LuaValue::Integer(n) => Ok(RespValue::Integer(*n)),
        LuaValue::Number(n) => Ok(RespValue::Integer(*n as i64)),
        LuaValue::String(s) => Ok(RespValue::Bulk(Some(s.as_bytes().to_vec()))),
        LuaValue::Table(t) => {
            if let Ok(LuaValue::String(err)) = t.raw_get::<LuaValue>("err") {
                return Ok(RespValue::Error(String::from_utf8_lossy(&err.as_bytes()).into_owned()));
            }
            if let Ok(LuaValue::String(ok)) = t.raw_get::<LuaValue>("ok") {
                return Ok(RespValue::Simple(String::from_utf8_lossy(&ok.as_bytes()).into_owned()));
            }
            let len = t.raw_len();
            let mut items = Vec::with_capacity(len);
            for i in 1..=len {
                let val: LuaValue = t
                    .raw_get(i)
                    .map_err(|e| format!("ERR failed to convert script result: {}", e))?;
                if matches!(val, LuaValue::Nil) {
                    break;
                }
                items.push(lua_to_resp(&val)?);
            }
            Ok(RespValue::Array(Some(items)))
        }
        LuaValue::Function(_) => Err("ERR Lua script attempted to return a function".into()),
        LuaValue::Thread(_) => Err("ERR Lua script attempted to return a thread".into()),
        LuaValue::UserData(_) | LuaValue::LightUserData(_) => {
            Err("ERR Lua script attempted to return an unsupported value".into())
        }
        _ => Err("ERR Lua script attempted to return an unsupported value".into()),
    }
}

fn resp_to_lua(lua: &Lua, reply: &RespValue) -> mlua::Result<LuaValue> {
    Ok(match reply {
        RespValue::Simple(s) => {
            let t = lua.create_table()?;
            t.set("ok", lua.create_string(s.as_bytes())?)?;
            LuaValue::Table(t)
        }
        RespValue::Error(e) => {
            let t = lua.create_table()?;
            t.set("err", lua.create_string(e.as_bytes())?)?;
            LuaValue::Table(t)
        }
        RespValue::Integer(n) => LuaValue::Integer(*n),
        RespValue::Bulk(Some(b)) => LuaValue::String(lua.create_string(b)?),
        RespValue::Bulk(None) | RespValue::Array(None) | RespValue::Null => LuaValue::Boolean(false),
        RespValue::Array(Some(items)) | RespValue::Set(items) | RespValue::Push(items) => {
            let t = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                t.set(i + 1, resp_to_lua(lua, item)?)?;
            }
            LuaValue::Table(t)
        }
        RespValue::Map(pairs) => {
            let t = lua.create_table_with_capacity(0, pairs.len())?;
            for (k, v) in pairs {
                match resp_to_lua(lua, k)? {
                    LuaValue::String(s) => t.set(s, resp_to_lua(lua, v)?)?,
                    LuaValue::Integer(i) => t.set(i, resp_to_lua(lua, v)?)?,
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "ERR unsupported RESP3 map key for Lua conversion".into(),
                        ))
                    }
                }
            }
            LuaValue::Table(t)
        }
        RespValue::Bool(b) => LuaValue::Boolean(*b),
        RespValue::Double(n) => LuaValue::Number(*n),
        RespValue::BigNumber(s) => LuaValue::String(lua.create_string(s)?),
    })
}

fn error_table(lua: &Lua, msg: &str) -> mlua::Result<LuaValue> {
    let t = lua.create_table()?;
    t.set("err", lua.create_string(msg.as_bytes())?)?;
    Ok(LuaValue::Table(t))
}

fn call_redis(
    runtime: &IrRuntime,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    argv: &[Vec<u8>],
    read_only: bool,
) -> Result<RespValue, String> {
    if argv.is_empty() {
        return Err("ERR Please specify at least one argument for this redis lib call".into());
    }
    let name = String::from_utf8_lossy(&argv[0]).to_ascii_uppercase();
    if FORBIDDEN_IN_SCRIPT.contains(&name.as_str()) {
        return Err(format!("ERR This Redis command is not allowed from script: {}", name));
    }
    if read_only && WRITE_COMMANDS.contains(&name.as_str()) {
        return Err(format!("ERR Write commands are not allowed in read-only script: {}", name));
    }
    let cmd = KvCommand::from_args(argv)?;
    let mut store = StorageKvStore::new(storage.clone(), namespace)
        .map_err(|e| format!("ERR storage: {}", e.msg))?;
    match runtime.execute_kv(&mut store, cmd) {
        Ok(RespValue::Error(e)) => Err(error_msg(e)),
        Ok(v) => Ok(v),
        Err(e) => Err(error_msg(e.msg)),
    }
}


fn lua_to_json(v: &LuaValue, null: &Table) -> mlua::Result<serde_json::Value> {
    Ok(match v {
        LuaValue::Nil => serde_json::Value::Null,
        LuaValue::Boolean(b) => serde_json::Value::Bool(*b),
        LuaValue::Integer(i) => serde_json::Value::Number((*i).into()),
        LuaValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .ok_or_else(|| mlua::Error::RuntimeError("ERR Cannot serialise number: must not be NaN or Inf".into()))?,
        LuaValue::String(s) => serde_json::Value::String(String::from_utf8_lossy(&s.as_bytes()).into_owned()),
        LuaValue::Table(t) if t.to_pointer() == null.to_pointer() => serde_json::Value::Null,
        LuaValue::Table(t) => {
            let len = t.raw_len();
            if len > 0 {
                let mut a = Vec::with_capacity(len);
                for i in 1..=len {
                    let x: LuaValue = t.raw_get(i)?;
                    a.push(lua_to_json(&x, null)?);
                }
                serde_json::Value::Array(a)
            } else {
                let mut map = serde_json::Map::new();
                for pair in t.pairs::<LuaValue, LuaValue>() {
                    let (k, val) = pair?;
                    let key = match k {
                        LuaValue::String(s) => String::from_utf8_lossy(&s.as_bytes()).into_owned(),
                        LuaValue::Integer(i) => i.to_string(),
                        LuaValue::Number(n) => n.to_string(),
                        _ => return Err(mlua::Error::RuntimeError("ERR Cannot serialise table key".into())),
                    };
                    map.insert(key, lua_to_json(&val, null)?);
                }
                serde_json::Value::Object(map)
            }
        }
        _ => return Err(mlua::Error::RuntimeError("ERR Cannot serialise Lua value".into())),
    })
}

fn json_to_lua(lua: &Lua, v: &serde_json::Value, null: &Table) -> mlua::Result<LuaValue> {
    Ok(match v {
        serde_json::Value::Null => LuaValue::Table(null.clone()),
        serde_json::Value::Bool(b) => LuaValue::Boolean(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() { LuaValue::Integer(i) } else { LuaValue::Number(n.as_f64().unwrap_or(0.0)) }
        }
        serde_json::Value::String(s) => LuaValue::String(lua.create_string(s)?),
        serde_json::Value::Array(a) => {
            let t = lua.create_table_with_capacity(a.len(), 0)?;
            for (i, x) in a.iter().enumerate() { t.set(i + 1, json_to_lua(lua, x, null)?)?; }
            LuaValue::Table(t)
        }
        serde_json::Value::Object(m) => {
            let t = lua.create_table_with_capacity(0, m.len())?;
            for (k, x) in m { t.set(lua.create_string(k)?, json_to_lua(lua, x, null)?)?; }
            LuaValue::Table(t)
        }
    })
}

fn lua_u32(v: &LuaValue) -> mlua::Result<u32> {
    match v {
        LuaValue::Integer(i) => Ok(*i as u32),
        LuaValue::Number(n) => Ok(*n as i64 as u32),
        LuaValue::String(s) => String::from_utf8_lossy(&s.as_bytes()).parse::<i64>().map(|i| i as u32)
            .map_err(|_| mlua::Error::RuntimeError("ERR number has no integer representation".into())),
        _ => Err(mlua::Error::RuntimeError("ERR number has no integer representation".into())),
    }
}

fn eval_lua(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    script: &[u8],
    keys: &[Vec<u8>],
    args: &[Vec<u8>],
    read_only: bool,
) -> RespValue {
    let lua = match Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default()) {
        Ok(l) => l,
        Err(e) => return RespValue::Error(format!("ERR Lua runtime initialization failed: {}", e)),
    };
    // Redis Lua sandbox: remove filesystem/OS/module APIs.
    let globals = lua.globals();
    for name in ["os", "io", "package", "debug", "dofile", "loadfile", "require"] {
        let _ = globals.set(name, LuaValue::Nil);
    }
    let keys_tbl = match lua.create_table() {
        Ok(t) => t,
        Err(e) => return RespValue::Error(format!("ERR {}", e)),
    };
    for (i, key) in keys.iter().enumerate() {
        match lua.create_string(key).and_then(|s| keys_tbl.set(i + 1, s)) {
            Ok(()) => {}
            Err(e) => return RespValue::Error(format!("ERR {}", e)),
        }
    }
    let argv_tbl = match lua.create_table() {
        Ok(t) => t,
        Err(e) => return RespValue::Error(format!("ERR {}", e)),
    };
    for (i, arg) in args.iter().enumerate() {
        match lua.create_string(arg).and_then(|s| argv_tbl.set(i + 1, s)) {
            Ok(()) => {}
            Err(e) => return RespValue::Error(format!("ERR {}", e)),
        }
    }
    let _ = globals.set("KEYS", keys_tbl);
    let _ = globals.set("ARGV", argv_tbl);

    let make_call = |pcall: bool| {
        let rt = runtime.clone();
        let st = storage.clone();
        lua.create_function(move |lua, args: MultiValue| -> mlua::Result<LuaValue> {
            let mut argv = Vec::with_capacity(args.len());
            for a in args {
                match lua_arg_bytes(&a) {
                    Ok(b) => argv.push(b),
                    Err(msg) => {
                        if pcall {
                            return error_table(lua, &msg);
                        }
                        return Err(mlua::Error::RuntimeError(msg));
                    }
                }
            }
            match call_redis(&rt, &st, namespace, &argv, read_only) {
                Ok(reply) => resp_to_lua(lua, &reply),
                Err(msg) => {
                    if pcall {
                        error_table(lua, &msg)
                    } else {
                        Err(mlua::Error::RuntimeError(msg))
                    }
                }
            }
        })
    };
    let call_fn = match make_call(false) {
        Ok(f) => f,
        Err(e) => return RespValue::Error(format!("ERR {}", e)),
    };
    let pcall_fn = match make_call(true) {
        Ok(f) => f,
        Err(e) => return RespValue::Error(format!("ERR {}", e)),
    };
    let redis_tbl: Table = match lua.create_table() {
        Ok(t) => t,
        Err(e) => return RespValue::Error(format!("ERR {}", e)),
    };
    let _ = redis_tbl.set("call", call_fn);
    let _ = redis_tbl.set("pcall", pcall_fn);
    let _ = redis_tbl.set("LOG_DEBUG", 0);
    let _ = redis_tbl.set("LOG_VERBOSE", 1);
    let _ = redis_tbl.set("LOG_NOTICE", 2);
    let _ = redis_tbl.set("LOG_WARNING", 3);
    let error_reply = lua.create_function(|lua, val: MultiValue| {
        let first = val.into_iter().next().unwrap_or(LuaValue::Nil);
        let bytes = lua_arg_bytes(&first).map_err(mlua::Error::RuntimeError)?;
        error_table(lua, &String::from_utf8_lossy(&bytes))
    });
    let status_reply = lua.create_function(|lua, val: MultiValue| {
        let first = val.into_iter().next().unwrap_or(LuaValue::Nil);
        let bytes = lua_arg_bytes(&first).map_err(mlua::Error::RuntimeError)?;
        let t = lua.create_table()?;
        t.set("ok", lua.create_string(&bytes)?)?;
        Ok(LuaValue::Table(t))
    });
    let sha1hex = lua.create_function(|lua, val: MultiValue| {
        let first = val.into_iter().next().unwrap_or(LuaValue::Nil);
        let bytes = lua_arg_bytes(&first).map_err(mlua::Error::RuntimeError)?;
        lua.create_string(yasql_ir::sha1_hex(&bytes))
    });
    let log_fn = lua.create_function(|_, _args: MultiValue| Ok(()));
    let setresp = lua.create_function(|_, _args: MultiValue| Ok(()));
    if let Ok(f) = error_reply {
        let _ = redis_tbl.set("error_reply", f);
    }
    if let Ok(f) = status_reply {
        let _ = redis_tbl.set("status_reply", f);
    }
    if let Ok(f) = sha1hex {
        let _ = redis_tbl.set("sha1hex", f);
    }
    if let Ok(f) = log_fn {
        let _ = redis_tbl.set("log", f);
    }
    if let Ok(f) = setresp {
        let _ = redis_tbl.set("setresp", f);
    }
    let _ = globals.set("redis", redis_tbl);

    // cjson library (Redis scripting compatibility subset).
    let null_tbl = lua.create_table().ok();
    if let Some(null_tbl) = null_tbl {
        let cjson = lua.create_table().ok();
        if let Some(cjson) = cjson {
            let _ = cjson.set("null", null_tbl.clone());
            let null_enc = null_tbl.clone();
            let enc = lua.create_function(move |lua, val: LuaValue| {
                let _ = lua;
                let j = lua_to_json(&val, &null_enc)?;
                lua.create_string(serde_json::to_string(&j).unwrap_or_else(|_| "null".into()))
            });
            let null_dec = null_tbl.clone();
            let dec = lua.create_function(move |lua, s: mlua::String| {
                let j: serde_json::Value = serde_json::from_slice(&s.as_bytes())
                    .map_err(|_| mlua::Error::RuntimeError("ERR Expected value but found invalid token".into()))?;
                json_to_lua(lua, &j, &null_dec)
            });
            if let Ok(f) = enc { let _ = cjson.set("encode", f); }
            if let Ok(f) = dec { let _ = cjson.set("decode", f); }
            let _ = globals.set("cjson", cjson);
        }
    }

    // Lua BitOp compatible `bit` library (32-bit operations).
    if let Ok(bit) = lua.create_table() {
        let band = lua.create_function(|_, args: MultiValue| {
            let mut acc = 0xffff_ffffu32;
            for a in args { acc &= lua_u32(&a)?; }
            Ok(LuaValue::Integer(acc as i32 as i64))
        });
        let bor = lua.create_function(|_, args: MultiValue| {
            let mut acc = 0u32;
            for a in args { acc |= lua_u32(&a)?; }
            Ok(LuaValue::Integer(acc as i32 as i64))
        });
        let bxor = lua.create_function(|_, args: MultiValue| {
            let mut acc = 0u32;
            for a in args { acc ^= lua_u32(&a)?; }
            Ok(LuaValue::Integer(acc as i32 as i64))
        });
        let bnot = lua.create_function(|_, a: LuaValue| Ok(LuaValue::Integer((!lua_u32(&a)?) as i32 as i64)));
        let lshift = lua.create_function(|_, (a, b): (LuaValue, LuaValue)| {
            let n = lua_u32(&b)? & 31;
            Ok(LuaValue::Integer((lua_u32(&a)? << n) as i32 as i64))
        });
        let rshift = lua.create_function(|_, (a, b): (LuaValue, LuaValue)| {
            let n = lua_u32(&b)? & 31;
            Ok(LuaValue::Integer((lua_u32(&a)? >> n) as i32 as i64))
        });
        let arshift = lua.create_function(|_, (a, b): (LuaValue, LuaValue)| {
            let n = lua_u32(&b)? & 31;
            Ok(LuaValue::Integer(((lua_u32(&a)? as i32) >> n) as i64))
        });
        let tobit = lua.create_function(|_, a: LuaValue| Ok(LuaValue::Integer(lua_u32(&a)? as i32 as i64)));
        let tohex = lua.create_function(|lua, (a, n): (LuaValue, Option<LuaValue>)| {
            let v = lua_u32(&a)?;
            let digits = n.map(|x| lua_u32(&x).unwrap_or(8)).unwrap_or(8) as usize;
            let digits = digits.clamp(1, 8);
            let s = format!("{:0width$x}", v, width = digits);
            let bytes = s.as_bytes();
            lua.create_string(&bytes[bytes.len().saturating_sub(digits)..])
        });
        for (name, f) in [
            ("band", band), ("bor", bor), ("bxor", bxor), ("bnot", bnot), ("lshift", lshift),
            ("rshift", rshift), ("arshift", arshift), ("tobit", tobit), ("tohex", tohex),
        ] {
            if let Ok(f) = f { let _ = bit.set(name, f); }
        }
        let _ = globals.set("bit", bit);
    }

    let source = String::from_utf8_lossy(script);
    let result = lua.load(source.as_ref()).set_name("@user_script").eval::<LuaValue>();
    match result {
        Ok(value) => match lua_to_resp(&value) {
            Ok(reply) => reply,
            Err(msg) => RespValue::Error(error_msg(msg)),
        },
        Err(e) => {
            let msg = e.to_string();
            RespValue::Error(error_msg(format!("{} script: {}", msg, yasql_ir::sha1_hex(script))))
        }
    }
}

pub fn execute_script_command(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    cmd: &KvCommand,
) -> RespValue {
    match cmd {
        KvCommand::ScriptLoad(script) => {
            let sha = runtime.script_load(script);
            RespValue::Bulk(Some(sha.into_bytes()))
        }
        KvCommand::ScriptExists(shas) => {
            let items = shas
                .iter()
                .map(|sha| RespValue::Integer(runtime.script_exists(sha) as i64))
                .collect();
            RespValue::Array(Some(items))
        }
        KvCommand::ScriptFlush => {
            runtime.script_flush();
            RespValue::ok()
        }
        KvCommand::ScriptKill => {
            RespValue::Error("NOTBUSY No scripts in execution right now.".into())
        }
        KvCommand::ScriptDebug(_) => RespValue::ok(),
        KvCommand::Eval { script, keys, args, read_only } => {
            runtime.script_load(script);
            eval_lua(runtime, storage, namespace, script, keys, args, *read_only)
        }
        KvCommand::EvalSha { sha, keys, args, read_only } => {
            match runtime.script_get(sha) {
                Some(script) => eval_lua(runtime, storage, namespace, &script, keys, args, *read_only),
                None => RespValue::Error("NOSCRIPT No matching script. Please use EVAL.".into()),
            }
        }
        _ => RespValue::Error("ERR not a script command".into()),
    }
}
