//! Redis Lua scripting support (EVAL/EVALSHA/SCRIPT) backed by mlua (Lua 5.1).
//!
//! Scripts can call Redis commands via `redis.call`/`redis.pcall`; nested
//! commands are executed through the `yasql-ir` KV VM just like top-level
//! commands.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use mlua::{AnyUserData, Lua, LuaOptions, MultiValue, StdLib, Table, Value as LuaValue};
use yasql_ir::{IrRuntime, KvCommand, RespValue};
use yasql_storage_api::{KvStorage, Storage};

use crate::server::StorageKvStore;

fn truthy(v: &LuaValue) -> bool {
    !matches!(v, LuaValue::Nil | LuaValue::Boolean(false))
}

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
        || first == "BUSYGROUP"
        || first == "NOGROUP"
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

fn lua_array_items(t: &Table) -> Result<Vec<RespValue>, String> {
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
    Ok(items)
}

fn lua_to_resp(v: &LuaValue) -> Result<RespValue, String> {
    match v {
        LuaValue::Nil => Ok(RespValue::Bulk(None)),
        LuaValue::Boolean(true) => Ok(RespValue::Integer(1)),
        LuaValue::Boolean(false) => Ok(RespValue::Bulk(None)),
        LuaValue::Integer(n) => Ok(RespValue::Integer(*n)),
        LuaValue::Number(n) => {
            let i = if n.is_finite() && *n >= -9223372036854775808.0 && *n < 9223372036854775808.0 {
                *n as i64
            } else {
                i64::MIN
            };
            Ok(RespValue::Integer(i))
        }
        LuaValue::String(s) => Ok(RespValue::Bulk(Some(s.as_bytes().to_vec()))),
        LuaValue::Table(t) => {
            if let Ok(LuaValue::String(err)) = t.raw_get::<LuaValue>("err") {
                return Ok(RespValue::Error(String::from_utf8_lossy(&err.as_bytes()).into_owned()));
            }
            if let Ok(LuaValue::String(ok)) = t.raw_get::<LuaValue>("ok") {
                return Ok(RespValue::Simple(String::from_utf8_lossy(&ok.as_bytes()).into_owned()));
            }
            if let Some(mt) = t.metatable() {
                if mt.raw_get::<bool>("__yasql_double").unwrap_or(false) {
                    let d: LuaValue = t.raw_get("double").unwrap_or(LuaValue::Nil);
                    return match d {
                        LuaValue::Number(n) => Ok(RespValue::Double(n)),
                        LuaValue::Integer(i) => Ok(RespValue::Double(i as f64)),
                        _ => Err("ERR invalid double reply from Lua".into()),
                    };
                }
                if mt.raw_get::<bool>("__yasql_set").unwrap_or(false) {
                    return lua_array_items(t).map(RespValue::Set);
                }
                if mt.raw_get::<bool>("__yasql_map").unwrap_or(false) {
                    let inner: LuaValue = t.raw_get("map").unwrap_or(LuaValue::Nil);
                    if let LuaValue::Table(src) = inner {
                        let mut pairs = Vec::new();
                        for pair in src.pairs::<LuaValue, LuaValue>() {
                            let (k, v) = pair.map_err(|e| format!("ERR failed to convert map: {}", e))?;
                            pairs.push((lua_to_resp(&k)?, lua_to_resp(&v)?));
                        }
                        return Ok(RespValue::Map(pairs));
                    }
                }
                if mt.raw_get::<bool>("__yasql_pair").unwrap_or(false) {
                    let k: LuaValue = t.raw_get(1).map_err(|e| format!("ERR failed to convert pair: {}", e))?;
                    let v: LuaValue = t.raw_get(2).map_err(|e| format!("ERR failed to convert pair: {}", e))?;
                    let second = match v {
                        LuaValue::Number(n) => RespValue::Double(n),
                        _ => lua_to_resp(&v)?,
                    };
                    return Ok(RespValue::Array(Some(vec![lua_to_resp(&k)?, second])));
                }
            }
            if let Ok(LuaValue::Number(n)) = t.raw_get::<LuaValue>("double") {
                return Ok(RespValue::Double(n));
            }
            if let Ok(LuaValue::Integer(i)) = t.raw_get::<LuaValue>("double") {
                return Ok(RespValue::Double(i as f64));
            }
            if let Ok(LuaValue::String(s)) = t.raw_get::<LuaValue>("big_number") {
                return Ok(RespValue::BigNumber(String::from_utf8_lossy(&s.as_bytes()).into_owned()));
            }
            if let Ok(LuaValue::Integer(i)) = t.raw_get::<LuaValue>("big_number") {
                return Ok(RespValue::BigNumber(i.to_string()));
            }
            if let Ok(LuaValue::Table(vt)) = t.raw_get::<LuaValue>("verbatim_string") {
                let fmt = match vt.raw_get::<LuaValue>("format") {
                    Ok(LuaValue::String(s)) => String::from_utf8_lossy(&s.as_bytes()).into_owned(),
                    _ => "txt".into(),
                };
                if let Ok(LuaValue::String(s)) = vt.raw_get::<LuaValue>("string") {
                    return Ok(RespValue::Verbatim(fmt, s.as_bytes().to_vec()));
                }
            }
            if let Ok(LuaValue::Table(st)) = t.raw_get::<LuaValue>("set") {
                let mut items = Vec::new();
                for pair in st.pairs::<LuaValue, LuaValue>() {
                    let (k, _v) = pair.map_err(|e| format!("ERR failed to convert set: {}", e))?;
                    items.push(lua_to_resp(&k)?);
                }
                return Ok(RespValue::Set(items));
            }
            if let Ok(LuaValue::Table(mtbl)) = t.raw_get::<LuaValue>("map") {
                let mut pairs = Vec::new();
                for pair in mtbl.pairs::<LuaValue, LuaValue>() {
                    let (k, v) = pair.map_err(|e| format!("ERR failed to convert map: {}", e))?;
                    pairs.push((lua_to_resp(&k)?, lua_to_resp(&v)?));
                }
                return Ok(RespValue::Map(pairs));
            }
            Ok(RespValue::Array(Some(lua_array_items(t)?)))
        }
        LuaValue::Function(_) => Err("ERR Lua script attempted to return a function".into()),
        LuaValue::Thread(_) => Err("ERR Lua script attempted to return a thread".into()),
        LuaValue::UserData(ud) if ud.is::<CJsonNull>() => Ok(RespValue::Null),
        LuaValue::UserData(_) | LuaValue::LightUserData(_) => {
            Err("ERR Lua script attempted to return an unsupported value".into())
        }
        _ => Err("ERR Lua script attempted to return an unsupported value".into()),
    }
}

fn score_string(n: f64) -> String {
    crate::resp::format_double(n)
}
fn double_to_lua(lua: &Lua, n: f64, mode: i64) -> mlua::Result<LuaValue> {
    if mode >= 3 {
        let t = lua.create_table_with_capacity(0, 1)?;
        t.set("double", n)?;
        let mt = lua.create_table()?;
        mt.set("__yasql_double", true)?;
        t.set_metatable(Some(mt))?;
        Ok(LuaValue::Table(t))
    } else {
        Ok(LuaValue::String(lua.create_string(crate::resp::format_double(n))?))
    }
}

fn resp_to_lua(lua: &Lua, reply: &RespValue, mode: i64) -> mlua::Result<LuaValue> {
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
        RespValue::Bulk(Some(b)) | RespValue::Verbatim(_, b) => LuaValue::String(lua.create_string(b)?),
        RespValue::Bulk(None) | RespValue::Array(None) | RespValue::Null => LuaValue::Boolean(false),
        RespValue::FieldPairs(items) => {
            if mode >= 3 {
                let t = lua.create_table_with_capacity(items.len(), 0)?;
                for (i, (f, v)) in items.iter().enumerate() {
                    let pair = lua.create_table_with_capacity(2, 0)?;
                    pair.set(1, lua.create_string(f)?)?;
                    pair.set(2, lua.create_string(v)?)?;
                    t.set(i + 1, pair)?;
                }
                LuaValue::Table(t)
            } else {
                let t = lua.create_table_with_capacity(items.len() * 2, 0)?;
                for (i, (f, v)) in items.iter().enumerate() {
                    t.set(i * 2 + 1, lua.create_string(f)?)?;
                    t.set(i * 2 + 2, lua.create_string(v)?)?;
                }
                LuaValue::Table(t)
            }
        }
        RespValue::NestedScorePairs(items) => {
            let t = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, (m, sc)) in items.iter().enumerate() {
                let pair = lua.create_table_with_capacity(2, 0)?;
                pair.set(1, lua.create_string(m)?)?;
                pair.set(2, double_to_lua(lua, *sc, mode)?)?;
                if mode >= 3 {
                    let mt = lua.create_table()?;
                    mt.set("__yasql_pair", true)?;
                    pair.set_metatable(Some(mt))?;
                }
                t.set(i + 1, pair)?;
            }
            LuaValue::Table(t)
        }
        RespValue::ScorePairs(items) => {
            if mode >= 3 {
                let t = lua.create_table_with_capacity(items.len(), 0)?;
                for (i, (m, sc)) in items.iter().enumerate() {
                    let pair = lua.create_table_with_capacity(2, 0)?;
                    pair.set(1, lua.create_string(m)?)?;
                    pair.set(2, double_to_lua(lua, *sc, mode)?)?;
                    let mt = lua.create_table()?;
                    mt.set("__yasql_pair", true)?;
                    pair.set_metatable(Some(mt))?;
                    t.set(i + 1, pair)?;
                }
                LuaValue::Table(t)
            } else {
                let t = lua.create_table_with_capacity(items.len() * 2, 0)?;
                for (i, (m, sc)) in items.iter().enumerate() {
                    t.set(i * 2 + 1, lua.create_string(m)?)?;
                    t.set(i * 2 + 2, lua.create_string(score_string(*sc))?)?;
                }
                LuaValue::Table(t)
            }
        }
        RespValue::Array(Some(items)) | RespValue::Push(items) => {
            let t = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                t.set(i + 1, resp_to_lua(lua, item, mode)?)?;
            }
            LuaValue::Table(t)
        }
        RespValue::Set(items) => {
            let t = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                t.set(i + 1, resp_to_lua(lua, item, mode)?)?;
            }
            if mode >= 3 {
                let mt = lua.create_table()?;
                mt.set("__yasql_set", true)?;
                t.set_metatable(Some(mt))?;
            }
            LuaValue::Table(t)
        }
        RespValue::PairMap(pairs) => {
            if mode >= 3 {
                let t = lua.create_table_with_capacity(0, pairs.len())?;
                for (k, v) in pairs {
                    let kv = resp_to_lua(lua, k, mode)?;
                    let vv = resp_to_lua(lua, v, mode)?;
                    match kv {
                        LuaValue::String(s) => t.set(s, vv)?,
                        LuaValue::Integer(i) => t.set(i, vv)?,
                        LuaValue::Number(n) => t.set(n, vv)?,
                        _ => return Err(mlua::Error::RuntimeError(
                            "ERR unsupported RESP3 map key for Lua conversion".into(),
                        )),
                    }
                }
                let mt = lua.create_table()?;
                mt.set("__yasql_map", true)?;
                t.set_metatable(Some(mt))?;
                LuaValue::Table(t)
            } else {
                let t = lua.create_table_with_capacity(pairs.len(), 0)?;
                for (i, (k, v)) in pairs.iter().enumerate() {
                    let pair = lua.create_table_with_capacity(2, 0)?;
                    pair.set(1, resp_to_lua(lua, k, mode)?)?;
                    pair.set(2, resp_to_lua(lua, v, mode)?)?;
                    t.set(i + 1, pair)?;
                }
                LuaValue::Table(t)
            }
        }
        RespValue::Map(pairs) => {
            if mode >= 3 {
                let inner = lua.create_table_with_capacity(0, pairs.len())?;
                for (k, v) in pairs {
                    let kv = resp_to_lua(lua, k, mode)?;
                    let vv = resp_to_lua(lua, v, mode)?;
                    match kv {
                        LuaValue::String(s) => inner.set(s, vv)?,
                        LuaValue::Integer(i) => inner.set(i, vv)?,
                        LuaValue::Number(n) => inner.set(n, vv)?,
                        _ => return Err(mlua::Error::RuntimeError(
                            "ERR unsupported RESP3 map key for Lua conversion".into(),
                        )),
                    }
                }
                let t = lua.create_table_with_capacity(0, 1)?;
                t.set("map", inner)?;
                let mt = lua.create_table()?;
                mt.set("__yasql_map", true)?;
                t.set_metatable(Some(mt))?;
                LuaValue::Table(t)
            } else {
                let t = lua.create_table_with_capacity(pairs.len() * 2, 0)?;
                for (i, (k, v)) in pairs.iter().enumerate() {
                    t.set(i * 2 + 1, resp_to_lua(lua, k, mode)?)?;
                    t.set(i * 2 + 2, resp_to_lua(lua, v, mode)?)?;
                }
                LuaValue::Table(t)
            }
        }
        RespValue::Bool(b) => LuaValue::Boolean(*b),
        RespValue::Double(n) => double_to_lua(lua, *n, mode)?,
        RespValue::BigNumber(s) => LuaValue::String(lua.create_string(s)?),
    })
}

fn error_table(lua: &Lua, msg: &str) -> mlua::Result<LuaValue> {
    let t = lua.create_table()?;
    t.set("err", lua.create_string(msg.as_bytes())?)?;
    Ok(LuaValue::Table(t))
}

fn call_redis(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: &Cell<u32>,
    argv: &[Vec<u8>],
    read_only: bool,
) -> Result<RespValue, String> {
    if argv.is_empty() {
        return Err("ERR Please specify at least one argument for this redis lib call".into());
    }
    let resolved = crate::commands::resolve_command(argv)
        .map_err(|_| "ERR Unknown Redis command called from script".to_string())?;
    if crate::commands::validate_arity(resolved.spec, argv.len()).is_err() {
        return Err("ERR Wrong number of args calling Redis command from script".into());
    }
    let flags = resolved.spec.flag_list();
    if flags.contains(&"noscript") {
        return Err("ERR This Redis command is not allowed from script".into());
    }
    if read_only && (flags.contains(&"write") || matches!(resolved.top, "PUBLISH" | "SPUBLISH")) {
        return Err("ERR Write commands are not allowed from read-only scripts.".into());
    }
    let top = resolved.top;
    if top == "PUBSUB" {
        if argv.len() < 2 { return Err("ERR wrong number of arguments for 'pubsub' command".into()); }
        let sub = String::from_utf8_lossy(&argv[1]).to_ascii_uppercase();
        let hub = crate::pubsub::global();
        return match sub.as_str() {
            "CHANNELS" | "SHARDCHANNELS" => {
                if argv.len() > 3 { return Err("ERR wrong number of arguments for 'pubsub|channels' command".into()); }
                let pat = argv.get(2).map(|a| a.as_slice());
                Ok(hub.channels(pat, sub == "SHARDCHANNELS", false))
            }
            "NUMSUB" | "SHARDNUMSUB" => Ok(hub.numsub(&argv[2..], sub == "SHARDNUMSUB")),
            "NUMPAT" => {
                if argv.len() != 2 { return Err("ERR wrong number of arguments for 'pubsub|numpat' command".into()); }
                Ok(RespValue::Integer(hub.numpat()))
            }
            _ => Err(format!("ERR Unknown PUBSUB subcommand or wrong number of arguments for '{}'", String::from_utf8_lossy(&argv[1]))),
        };
    }
    if top == "SELECT" {
        let db = argv.get(1).and_then(|a| std::str::from_utf8(a).ok()).and_then(|s| s.parse::<i64>().ok())
            .ok_or_else(|| "ERR value is not an integer or out of range".to_string())?;
        if !(0..16).contains(&db) {
            return Err("ERR DB index is out of range".into());
        }
        namespace.set(db as u32);
        return Ok(RespValue::Simple("OK".into()));
    }
    if matches!(top, "PUBLISH" | "SPUBLISH") {
        if argv.len() != 3 {
            return Err("ERR Wrong number of args calling Redis command from script".into());
        }
        let n = crate::pubsub::global().publish(&argv[1], &argv[2], top == "SPUBLISH");
        return Ok(RespValue::Integer(n));
    }
    let cfg = crate::server::RedisConfig { password: String::new(), ir_runtime: runtime.clone() };
    let mut state = crate::commands::ConnState::new(0, "", String::new(), String::new());
    if let Some(reply) = crate::commands::handle_framework(argv, &resolved, &mut state, &cfg, storage) {
        return Ok(reply);
    }
    let cmd = KvCommand::from_args(argv).map_err(error_msg)?;
    let mut store = StorageKvStore::new(storage.clone(), namespace.get())
        .map_err(|e| error_msg(format!("ERR storage: {}", e.msg)))?;
    match runtime.execute_kv(&mut store, cmd) {
        Ok(RespValue::Error(e)) => Err(error_msg(e)),
        Ok(v) => Ok(v),
        Err(e) => Err(error_msg(e.msg)),
    }
}


#[derive(Clone, Copy)]
struct CJsonNull;
impl mlua::UserData for CJsonNull {}

fn lua_to_json(v: &LuaValue) -> mlua::Result<serde_json::Value> {
    Ok(match v {
        LuaValue::Nil => serde_json::Value::Null,
        LuaValue::Boolean(b) => serde_json::Value::Bool(*b),
        LuaValue::Integer(i) => serde_json::Value::Number((*i).into()),
        LuaValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .ok_or_else(|| mlua::Error::RuntimeError("ERR Cannot serialise number: must not be NaN or Inf".into()))?,
        LuaValue::Function(_) => return Err(mlua::Error::RuntimeError("ERR Cannot serialise function: type not supported".into())),
        LuaValue::String(s) => serde_json::Value::String(String::from_utf8_lossy(&s.as_bytes()).into_owned()),
        LuaValue::UserData(ud) if ud.is::<CJsonNull>() => serde_json::Value::Null,
        LuaValue::UserData(_) => return Err(mlua::Error::RuntimeError("ERR Cannot serialise userdata: type not supported".into())),
        LuaValue::Table(t) => {
            let len = t.raw_len();
            if len > 0 {
                let mut a = Vec::with_capacity(len);
                for i in 1..=len {
                    let x: LuaValue = t.raw_get(i)?;
                    a.push(lua_to_json(&x)?);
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
                        LuaValue::UserData(_) => return Err(mlua::Error::RuntimeError("ERR Cannot serialise userdata: table key must be a number or string".into())),
                        _ => return Err(mlua::Error::RuntimeError("ERR Cannot serialise table key: must be a number or string".into())),
                    };
                    map.insert(key, lua_to_json(&val)?);
                }
                serde_json::Value::Object(map)
            }
        }
        _ => return Err(mlua::Error::RuntimeError("ERR Cannot serialise Lua value: type not supported".into())),
    })
}

fn cjson_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        if let Some(f) = n.as_f64() { if f == 0.0 && f.is_sign_negative() { return "-0".into(); } }
        return i.to_string();
    }
    if let Some(u) = n.as_u64() { return u.to_string(); }
    let f = n.as_f64().unwrap_or(0.0);
    if f == 0.0 { return if f.is_sign_negative() { "-0".into() } else { "0".into() }; }
    let abs = f.abs();
    if (1e-4..1e14).contains(&abs) {
        return format!("{}", f);
    }
    let s = format!("{:e}", f);
    if let Some((m, e)) = s.split_once('e') {
        let ei: i32 = e.parse().unwrap_or(0);
        if ei < 0 { format!("{}e-{:02}", m, -ei) } else { format!("{}e+{:02}", m, ei) }
    } else { s }
}
fn cjson_encode(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => cjson_number(n),
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
        serde_json::Value::Array(a) => format!("[{}]", a.iter().map(cjson_encode).collect::<Vec<_>>().join(",")),
        serde_json::Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()), cjson_encode(v))).collect::<Vec<_>>().join(",")),
    }
}

fn json_to_lua(lua: &Lua, v: &serde_json::Value, null: &AnyUserData) -> mlua::Result<LuaValue> {
    Ok(match v {
        serde_json::Value::Null => LuaValue::UserData(null.clone()),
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


fn mp_write_int(n: i64, out: &mut Vec<u8>) {
    if n >= 0 {
        let u = n as u64;
        if u <= 0x7f { out.push(u as u8); }
        else if u <= 0xff { out.push(0xcc); out.push(u as u8); }
        else if u <= 0xffff { out.push(0xcd); out.extend_from_slice(&(u as u16).to_be_bytes()); }
        else if u <= 0xffff_ffff { out.push(0xce); out.extend_from_slice(&(u as u32).to_be_bytes()); }
        else { out.push(0xcf); out.extend_from_slice(&u.to_be_bytes()); }
    } else if n >= -32 { out.push((n as i8) as u8); }
    else if n >= i8::MIN as i64 { out.push(0xd0); out.push(n as i8 as u8); }
    else if n >= i16::MIN as i64 { out.push(0xd1); out.extend_from_slice(&(n as i16).to_be_bytes()); }
    else if n >= i32::MIN as i64 { out.push(0xd2); out.extend_from_slice(&(n as i32).to_be_bytes()); }
    else { out.push(0xd3); out.extend_from_slice(&n.to_be_bytes()); }
}

fn mp_encode(v: &LuaValue, out: &mut Vec<u8>, depth: usize) -> mlua::Result<()> {
    if depth > 128 { return Err(mlua::Error::RuntimeError("ERR cmsgpack nesting too deep".into())); }
    match v {
        LuaValue::Nil => out.push(0xc0),
        LuaValue::Boolean(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        LuaValue::Integer(i) => mp_write_int(*i, out),
        LuaValue::Number(n) => {
            if n.is_finite() && n.fract() == 0.0 && *n >= i64::MIN as f64 && *n < 9223372036854775808.0 {
                mp_write_int(*n as i64, out);
            } else {
                out.push(0xcb);
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
        LuaValue::String(s) => {
            let b = s.as_bytes();
            let len = b.len();
            if len <= 31 { out.push(0xa0 | len as u8); }
            else if len <= 0xff { out.push(0xd9); out.push(len as u8); }
            else if len <= 0xffff { out.push(0xda); out.extend_from_slice(&(len as u16).to_be_bytes()); }
            else { out.push(0xdb); out.extend_from_slice(&(len as u32).to_be_bytes()); }
            out.extend_from_slice(&b);
        }
        LuaValue::Table(t) => {
            let pairs: Vec<(LuaValue, LuaValue)> = t.pairs::<LuaValue, LuaValue>().filter_map(|r| r.ok()).collect();
            let is_arr = pairs.iter().enumerate().all(|(i, (k, _))| matches!(k, LuaValue::Integer(n) if *n == (i + 1) as i64 || matches!(k, LuaValue::Number(n) if *n == (i + 1) as f64)));
            let len = pairs.len();
            if is_arr {
                if len <= 15 { out.push(0x90 | len as u8); }
                else if len <= 0xffff { out.push(0xdc); out.extend_from_slice(&(len as u16).to_be_bytes()); }
                else { out.push(0xdd); out.extend_from_slice(&(len as u32).to_be_bytes()); }
                let mut sorted = pairs;
                sorted.sort_by_key(|(k, _)| match k { LuaValue::Integer(i) => *i, LuaValue::Number(n) => *n as i64, _ => 0 });
                for (_, val) in sorted { mp_encode(&val, out, depth + 1)?; }
            } else {
                if len <= 15 { out.push(0x80 | len as u8); }
                else if len <= 0xffff { out.push(0xde); out.extend_from_slice(&(len as u16).to_be_bytes()); }
                else { out.push(0xdf); out.extend_from_slice(&(len as u32).to_be_bytes()); }
                for (k, val) in pairs { mp_encode(&k, out, depth + 1)?; mp_encode(&val, out, depth + 1)?; }
            }
        }
        _ => return Err(mlua::Error::RuntimeError("ERR cmsgpack cannot pack this type".into())),
    }
    Ok(())
}
fn mp_take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> mlua::Result<&'a [u8]> {
    if *pos + n > data.len() { return Err(mlua::Error::RuntimeError("ERR cmsgpack truncated input".into())); }
    let s = &data[*pos..*pos + n]; *pos += n; Ok(s)
}
fn mp_decode(lua: &Lua, data: &[u8], pos: &mut usize, depth: usize) -> mlua::Result<LuaValue> {
    if depth > 128 { return Err(mlua::Error::RuntimeError("ERR cmsgpack nesting too deep".into())); }
    let tag = mp_take(data, pos, 1)?[0];
    Ok(match tag {
        0x00..=0x7f => LuaValue::Integer(tag as i64),
        0xe0..=0xff => LuaValue::Integer((tag as i8) as i64),
        0xc0 => LuaValue::Nil,
        0xc2 => LuaValue::Boolean(false),
        0xc3 => LuaValue::Boolean(true),
        0xca => { let b = mp_take(data, pos, 4)?; LuaValue::Number(f32::from_be_bytes([b[0],b[1],b[2],b[3]]) as f64) }
        0xcb => { let b = mp_take(data, pos, 8)?; LuaValue::Number(f64::from_be_bytes(b.try_into().unwrap())) }
        0xcc => LuaValue::Integer(mp_take(data, pos, 1)?[0] as i64),
        0xcd => { let b = mp_take(data, pos, 2)?; LuaValue::Integer(u16::from_be_bytes([b[0],b[1]]) as i64) }
        0xce => { let b = mp_take(data, pos, 4)?; LuaValue::Integer(u32::from_be_bytes(b.try_into().unwrap()) as i64) }
        0xcf => { let b = mp_take(data, pos, 8)?; LuaValue::Integer(u64::from_be_bytes(b.try_into().unwrap()) as i64) }
        0xd0 => LuaValue::Integer(mp_take(data, pos, 1)?[0] as i8 as i64),
        0xd1 => { let b = mp_take(data, pos, 2)?; LuaValue::Integer(i16::from_be_bytes(b.try_into().unwrap()) as i64) }
        0xd2 => { let b = mp_take(data, pos, 4)?; LuaValue::Integer(i32::from_be_bytes(b.try_into().unwrap()) as i64) }
        0xd3 => { let b = mp_take(data, pos, 8)?; LuaValue::Integer(i64::from_be_bytes(b.try_into().unwrap())) }
        0xa0..=0xbf => { let n = (tag & 0x1f) as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xd9 => { let n = mp_take(data, pos, 1)?[0] as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xda => { let b = mp_take(data, pos, 2)?; let n = u16::from_be_bytes(b.try_into().unwrap()) as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xdb => { let b = mp_take(data, pos, 4)?; let n = u32::from_be_bytes(b.try_into().unwrap()) as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xc4 => { let n = mp_take(data, pos, 1)?[0] as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xc5 => { let b = mp_take(data, pos, 2)?; let n = u16::from_be_bytes(b.try_into().unwrap()) as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0xc6 => { let b = mp_take(data, pos, 4)?; let n = u32::from_be_bytes(b.try_into().unwrap()) as usize; LuaValue::String(lua.create_string(mp_take(data, pos, n)?)?) }
        0x90..=0x9f => {
            let n = (tag & 0x0f) as usize;
            let t = lua.create_table_with_capacity(n, 0)?;
            for i in 1..=n { t.set(i, mp_decode(lua, data, pos, depth + 1)?)?; }
            LuaValue::Table(t)
        }
        0xdc | 0xdd => {
            let n = if tag == 0xdc { let b = mp_take(data, pos, 2)?; u16::from_be_bytes(b.try_into().unwrap()) as usize }
                else { let b = mp_take(data, pos, 4)?; u32::from_be_bytes(b.try_into().unwrap()) as usize };
            let t = lua.create_table_with_capacity(n, 0)?;
            for i in 1..=n { t.set(i, mp_decode(lua, data, pos, depth + 1)?)?; }
            LuaValue::Table(t)
        }
        0x80..=0x8f => {
            let n = (tag & 0x0f) as usize;
            let t = lua.create_table_with_capacity(0, n)?;
            for _ in 0..n { let k = mp_decode(lua, data, pos, depth + 1)?; let v = mp_decode(lua, data, pos, depth + 1)?; t.set(k, v)?; }
            LuaValue::Table(t)
        }
        0xde | 0xdf => {
            let n = if tag == 0xde { let b = mp_take(data, pos, 2)?; u16::from_be_bytes(b.try_into().unwrap()) as usize }
                else { let b = mp_take(data, pos, 4)?; u32::from_be_bytes(b.try_into().unwrap()) as usize };
            let t = lua.create_table_with_capacity(0, n)?;
            for _ in 0..n { let k = mp_decode(lua, data, pos, depth + 1)?; let v = mp_decode(lua, data, pos, depth + 1)?; t.set(k, v)?; }
            LuaValue::Table(t)
        }
        _ => return Err(mlua::Error::RuntimeError("ERR cmsgpack unsupported type".into())),
    })
}
type StructItems = Vec<(char, usize)>;
fn parse_struct_fmt(fmt: &str) -> Result<(bool, bool, StructItems), String> {
    let mut big = false;
    let mut little = true;
    let mut i = 0usize;
    let bytes = fmt.as_bytes();
    let mut items = Vec::new();
    while i < bytes.len() {
        match bytes[i] as char {
            '>' => { big = true; little = false; i += 1; }
            '<' => { big = false; little = true; i += 1; }
            '=' | '!' => { i += 1; }
            c if c == 'x' => { i += 1; let mut n = String::new(); while i < bytes.len() && (bytes[i] as char).is_ascii_digit() { n.push(bytes[i] as char); i += 1; } let w = n.parse().unwrap_or(1); items.push((c, w)); }
            c if c.is_ascii_alphabetic() => {
                i += 1;
                let mut n = String::new();
                while i < bytes.len() && (bytes[i] as char).is_ascii_digit() { n.push(bytes[i] as char); i += 1; }
                let default = match c { 'b'|'B'|'c' => 1, 'h'|'H' => 2, 'i'|'I'|'l'|'L'|'f' => 4, 'q'|'Q'|'d' => 8, 's' => 1, _ => return Err(format!("ERR invalid struct format '{}'", c)) };
                let width = if n.is_empty() { default } else { n.parse::<usize>().map_err(|_| "ERR invalid struct format width")? };
                items.push((c, width));
            }
            c if c.is_ascii_digit() => { i += 1; }
            _ => return Err("ERR invalid struct format".into()),
        }
    }
    let big = if little { false } else { big };
    Ok((big, little, items))
}
fn struct_pack(args: &[LuaValue]) -> Result<Vec<u8>, String> {
    if args.is_empty() { return Err("ERR struct.pack requires format".into()); }
    let fmt = match &args[0] { LuaValue::String(s) => String::from_utf8_lossy(&s.as_bytes()).into_owned(), _ => return Err("ERR struct format must be string".into()) };
    let (big, _little, items) = parse_struct_fmt(&fmt)?;
    let mut out = Vec::new();
    let mut ai = 1usize;
    for (c, width) in items {
        if c == 'x' { out.extend(std::iter::repeat_n(0u8, width)); continue; }
        let val = args.get(ai).ok_or_else(|| "ERR struct.pack missing argument".to_string())?;
        ai += 1;
        let as_i64 = || -> Result<i64, String> {
            match val { LuaValue::Integer(i) => Ok(*i), LuaValue::Number(n) => Ok(*n as i64), _ => Err("ERR struct expects number".into()) }
        };
        match c {
            'b'|'B'|'h'|'H'|'i'|'I'|'l'|'L'|'q'|'Q' => {
                let v = as_i64()? as u64;
                let mut b = v.to_be_bytes().to_vec();
                if width <= 8 { b = b[8 - width..].to_vec(); } else { b.resize(width, 0); }
                if !big { b.reverse(); }
                out.extend_from_slice(&b);
            }
            'f'|'d' => {
                let n = match val { LuaValue::Integer(i) => *i as f64, LuaValue::Number(n) => *n, _ => return Err("ERR struct expects number".into()) };
                if c == 'f' && width == 4 {
                    let mut b = (n as f32).to_be_bytes().to_vec(); if !big { b.reverse(); } out.extend_from_slice(&b);
                } else {
                    let mut b = n.to_be_bytes().to_vec(); if !big { b.reverse(); } out.extend_from_slice(&b);
                }
            }
            'c' => {
                let mut b = match val { LuaValue::String(s) => s.as_bytes().to_vec(), _ => return Err("ERR struct expects string".into()) };
                if b.len() > width { b.truncate(width); } else { b.resize(width, 0); }
                out.extend_from_slice(&b);
            }
            's' => {
                let s = match val { LuaValue::String(s) => s.as_bytes().to_vec(), _ => return Err("ERR struct expects string".into()) };
                let mut len = s.len().to_be_bytes().to_vec();
                let w = width.clamp(1, 8);
                len = len[8 - w..].to_vec();
                if !big { len.reverse(); }
                out.extend_from_slice(&len); out.extend_from_slice(&s);
            }
            _ => return Err("ERR unsupported struct format".into()),
        }
    }
    Ok(out)
}
fn struct_unpack(lua: &Lua, fmt: &str, data: &[u8]) -> Result<Vec<LuaValue>, String> {
    let (big, _, items) = parse_struct_fmt(fmt)?;
    let mut pos = 0usize;
    let mut out = Vec::new();
    for (c, width) in items {
        if c == 'x' { if pos + width > data.len() { return Err("ERR struct buffer too short".into()); } pos += width; continue; }
        match c {
            'b'|'B'|'h'|'H'|'i'|'I'|'l'|'L'|'q'|'Q' => {
                if pos + width > data.len() { return Err("ERR struct buffer too short".into()); }
                let raw = &data[pos..pos + width];
                pos += width;
                if width <= 8 {
                    let mut v = 0u64;
                    if big {
                        for &x in raw { v = (v << 8) | x as u64; }
                    } else {
                        for &x in raw.iter().rev() { v = (v << 8) | x as u64; }
                    }
                    if c.is_ascii_lowercase() && width < 8 {
                        let msb = if big { raw[0] } else { raw[width - 1] };
                        if msb & 0x80 != 0 { v |= u64::MAX << (width * 8); }
                    }
                    out.push(LuaValue::Integer(v as i64));
                } else { return Err("ERR struct width too large".into()); }
            }
            'f'|'d' => {
                if pos + width > data.len() { return Err("ERR struct buffer too short".into()); }
                let mut b = data[pos..pos + width].to_vec(); pos += width; if !big { b.reverse(); }
                let n = if c == 'f' && width == 4 { f32::from_be_bytes(b.try_into().unwrap()) as f64 } else { f64::from_be_bytes(b.try_into().unwrap()) };
                out.push(LuaValue::Number(n));
            }
            'c' => {
                if pos + width > data.len() { return Err("ERR struct buffer too short".into()); }
                out.push(LuaValue::String(lua.create_string(&data[pos..pos + width]).map_err(|e| e.to_string())?));
                pos += width;
            }
            _ => return Err("ERR unsupported struct format".into()),
        }
    }
    Ok(out)
}

fn script_error(e: &mlua::Error, ident: &str, is_function: bool) -> RespValue {
    let raw = e.to_string();
    let clean = raw.strip_prefix("runtime error: ").unwrap_or(&raw);
    let clean = clean.split("\nstack traceback:").next().unwrap_or(clean).trim();
    let kind = if is_function { "user_function" } else { "user_script" };
    let line = raw
        .split("user_script:").nth(1)
        .or_else(|| raw.split("user_function:").nth(1))
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter(|s| !s.is_empty())
        .unwrap_or("1");
    if let Some(pos) = clean.find("\x01TBLERR\x01") {
        let msg = clean[pos + 8..].lines().next().unwrap_or("").trim();
        return RespValue::Error(format!("{} script: {}, on @{}:{}.", msg, ident, kind, line));
    }
    let located_lua = clean.starts_with("ERR Cannot serialise") || clean.starts_with("ERR bad argument") || clean.starts_with("ERR Expected ");
    let already = ["ERR ", "WRONGTYPE ", "NOSCRIPT ", "NOTBUSY ", "NOPERM ", "NOAUTH ", "BUSY ", "OOM ", "CROSSSLOT "]
        .iter().any(|prefix| clean.starts_with(prefix));
    let msg = if located_lua {
        let rest = clean.strip_prefix("ERR ").unwrap_or(clean);
        format!("{}:{}: {}", kind, line, rest)
    } else if already || clean.starts_with("user_script:") || clean.starts_with("user_function:") {
        clean.to_string()
    } else {
        format!("{}:{}: {}", kind, line, clean)
    };
    let msg = if msg.starts_with("ERR ") || msg.starts_with("WRONGTYPE ") || msg.starts_with("NOSCRIPT ")
        || msg.starts_with("NOTBUSY ") || msg.starts_with("NOPERM ") || msg.starts_with("NOAUTH ")
        || msg.starts_with("BUSY ") || msg.starts_with("OOM ") || msg.starts_with("CROSSSLOT ")
    {
        msg
    } else { format!("ERR {}", msg) };
    RespValue::Error(format!("{} script: {}, on @{}:{}.", msg, ident, kind, line))
}

#[allow(clippy::too_many_arguments)]
fn eval_lua(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    script: &[u8],
    keys: &[Vec<u8>],
    args: &[Vec<u8>],
    read_only: bool,
    function_name: Option<&str>,
) -> RespValue {
    let lua = match Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default()) {
        Ok(l) => l,
        Err(e) => return RespValue::Error(format!("ERR Lua runtime initialization failed: {}", e)),
    };
    // Redis Lua sandbox: restricted os table, hide process/filesystem and print/module.
    let globals = lua.globals();
    for name in ["io", "package", "debug", "dofile", "loadfile", "require", "module", "print"] {
        let _ = globals.set(name, LuaValue::Nil);
    }
    if let Ok(os_tbl) = lua.create_table() {
        let clock_start = Instant::now();
        if let Ok(clock) = lua.create_function(move |_, _args: MultiValue| Ok(LuaValue::Number(clock_start.elapsed().as_secs_f64()))) {
            let _ = os_tbl.set("clock", clock);
        }
        let _ = globals.set("os", os_tbl);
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

    let resp_mode = Rc::new(Cell::new(2i64));
    let ns_cell = Rc::new(Cell::new(namespace));
    let make_call = |pcall: bool| {
        let rt = runtime.clone();
        let st = storage.clone();
        let mode_cell = resp_mode.clone();
        let ns = ns_cell.clone();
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
            match call_redis(&rt, &st, &ns, &argv, read_only) {
                Ok(reply) => resp_to_lua(lua, &reply, mode_cell.get()),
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
    let _ = redis_tbl.set("REPL_NONE", 0);
    let _ = redis_tbl.set("REPL_AOF", 1);
    let _ = redis_tbl.set("REPL_REPLICA", 2);
    let _ = redis_tbl.set("REPL_SLAVE", 2);
    let _ = redis_tbl.set("REPL_ALL", 3);
    let _ = redis_tbl.set("REDIS_VERSION", "8.0.0");
    let _ = redis_tbl.set("REDIS_VERSION_NUM", 524288);
    if let Ok(f) = lua.create_function(|_, _args: MultiValue| Ok(LuaValue::Nil)) {
        let _ = redis_tbl.set("breakpoint", f);
    }
    if let Ok(f) = lua.create_function(|_, _args: MultiValue| Ok(LuaValue::Nil)) {
        let _ = redis_tbl.set("debug", f);
    }
    let acl_check = lua.create_function(|_, args: MultiValue| -> mlua::Result<LuaValue> {
        let vals: Vec<LuaValue> = args.into_iter().collect();
        if vals.is_empty() {
            return Err(mlua::Error::RuntimeError(
                "ERR Please specify at least one argument for this redis lib call".into(),
            ));
        }
        let mut argv = Vec::with_capacity(vals.len());
        for v in &vals {
            match lua_arg_bytes(v) {
                Ok(b) => argv.push(b),
                Err(msg) => return Err(mlua::Error::RuntimeError(msg)),
            }
        }
        if crate::commands::resolve_command(&argv).is_err() {
            return Err(mlua::Error::RuntimeError(
                "ERR Invalid command passed to redis.acl_check_cmd()".into(),
            ));
        }
        Ok(LuaValue::Boolean(true))
    });
    if let Ok(f) = acl_check { let _ = redis_tbl.set("acl_check_cmd", f); }
    let _ = redis_tbl.set("LOG_DEBUG", 0);
    let _ = redis_tbl.set("LOG_VERBOSE", 1);
    let _ = redis_tbl.set("LOG_NOTICE", 2);
    let _ = redis_tbl.set("LOG_WARNING", 3);
    let error_reply = lua.create_function(|lua, val: MultiValue| {
        let first = val.into_iter().next().unwrap_or(LuaValue::Nil);
        let bytes = lua_arg_bytes(&first).map_err(mlua::Error::RuntimeError)?;
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let msg = if raw.contains(' ') { raw } else { format!("ERR {}", raw) };
        error_table(lua, &msg)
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
        let bytes = match &first {
            LuaValue::Nil => Vec::new(),
            _ => lua_arg_bytes(&first).map_err(mlua::Error::RuntimeError)?,
        };
        lua.create_string(yasql_ir::sha1_hex(&bytes))
    });
    let log_fn = lua.create_function(|_, _args: MultiValue| Ok(()));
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
    let mut registered: Option<Table> = None;
    if function_name.is_some() {
        if let Ok(reg_tbl) = lua.create_table() {
            let reg_handle = reg_tbl.clone();
            if let Ok(reg_fn) = lua.create_function(move |_, args: MultiValue| -> mlua::Result<()> {
                let vals: Vec<LuaValue> = args.into_iter().collect();
                let (name, cb): (LuaValue, LuaValue) = match vals.as_slice() {
                    [LuaValue::String(s), LuaValue::Function(f)] => (LuaValue::String(s.clone()), LuaValue::Function(f.clone())),
                    [LuaValue::String(_)] => return Err(mlua::Error::RuntimeError(
                        "ERR calling redis.register_function with a single argument is only applicable to Lua table (representing named arguments).".into(),
                    )),
                    [LuaValue::Table(t)] => {
                        let name: LuaValue = t.raw_get("function_name")?;
                        let cb: LuaValue = t.raw_get("callback")?;
                        (name, cb)
                    }
                    _ => return Err(mlua::Error::RuntimeError(
                        "ERR wrong number of arguments to redis.register_function".into(),
                    )),
                };
                if !matches!(cb, LuaValue::Function(_)) {
                    return Err(mlua::Error::RuntimeError("ERR callback must be a function".into()));
                }
                reg_handle.set(name, cb)?;
                Ok(())
            }) {
                let _ = redis_tbl.set("register_function", reg_fn);
            }
            registered = Some(reg_tbl);
        }
    }
    let set_repl = lua.create_function(|_, val: LuaValue| {
        let n = match val { LuaValue::Integer(i) => i, LuaValue::Number(n) => n as i64, _ => return Ok(LuaValue::Nil) };
        if !(0..=3).contains(&n) { return Err(mlua::Error::RuntimeError("ERR repl flags out of range".into())); }
        Ok(LuaValue::Nil)
    });
    let repl_commands = lua.create_function(|_, _args: MultiValue| Ok(LuaValue::Boolean(true)));
    if let Ok(f) = set_repl { let _ = redis_tbl.set("set_repl", f); }
    if let Ok(f) = repl_commands { let _ = redis_tbl.set("replicate_commands", f); }
    let setresp_mode = resp_mode.clone();
    let setresp_fn = lua.create_function(move |_, args: MultiValue| {
        let first = args.into_iter().next().unwrap_or(LuaValue::Nil);
        match first {
            LuaValue::Integer(2) | LuaValue::Integer(3) => {
                setresp_mode.set(match first { LuaValue::Integer(v) => v, _ => 2 });
                Ok(LuaValue::Nil)
            }
            _ => Err(mlua::Error::RuntimeError("ERR RESP version must be 2 or 3.".into())),
        }
    });
    if let Ok(f) = setresp_fn { let _ = redis_tbl.set("setresp", f); }
    let log_real = lua.create_function(|_, args: MultiValue| {
        let mut vals = args.into_iter();
        let Some(_lvl) = vals.next() else { return Err(mlua::Error::RuntimeError("ERR redis.log requires level and message".into())); };
        let Some(msg) = vals.next() else { return Err(mlua::Error::RuntimeError("ERR redis.log requires level and message".into())); };
        let _ = lua_arg_bytes(&msg).map_err(mlua::Error::RuntimeError)?;
        Ok(())
    });
    if let Ok(f) = log_real { let _ = redis_tbl.set("log", f); }
    let _ = globals.set("redis", redis_tbl);

    // cjson library (Redis scripting compatibility subset).
    let null_ud = lua.create_userdata(CJsonNull).ok();
    if let Some(null_ud) = null_ud {
        let cjson = lua.create_table().ok();
        if let Some(cjson) = cjson {
            let _ = cjson.set("null", LuaValue::UserData(null_ud.clone()));
            let enc = lua.create_function(move |lua, vals: MultiValue| {
                let mut it = vals.into_iter();
                let Some(val) = it.next() else {
                    return Err(mlua::Error::RuntimeError("ERR bad argument #1 to 'encode' (expected 1 argument)".into()));
                };
                let j = lua_to_json(&val)?;
                lua.create_string(cjson_encode(&j))
            });
            let null_dec = null_ud.clone();
            let dec = lua.create_function(move |lua, s: mlua::String| {
                let raw_bytes = s.as_bytes();
                let trimmed = std::str::from_utf8(&raw_bytes).map(str::trim).unwrap_or("");
                let j: serde_json::Value = match serde_json::from_slice(&s.as_bytes()) {
                    Ok(j) => j,
                    Err(e) => {
                        let raw = e.to_string();
                        if raw.contains("number out of range") {
                            if let Ok(v) = trimmed.trim_start_matches('-').parse::<f64>() {
                                if v.is_infinite() {
                                    return Ok(LuaValue::Integer(i64::MIN));
                                }
                            }
                        }
                        let mut col = e.column().max(1);
                        if raw.contains("EOF while parsing an object") { col += 1; }
                        let msg = if raw.contains("key must be a string") {
                            format!("Expected object key string but found invalid token at character {}", col)
                        } else if raw.contains("EOF while parsing a value") {
                            "Expected value but found T_END at character 1".to_string()
                        } else if raw.contains("EOF while parsing an object") {
                            format!("Expected object key string but found T_END at character {}", col)
                        } else if raw.contains("trailing comma") {
                            format!("Expected value but found T_ARR_END at character {}", e.column().max(1))
                        } else {
                            format!("Expected value but found invalid token at character {}", col)
                        };
                        return Err(mlua::Error::RuntimeError(format!("ERR {}", msg)));
                    }
                };
                json_to_lua(lua, &j, &null_dec)
            });
            if let Ok(f) = enc { let _ = cjson.set("encode", f); }
            if let Ok(f) = dec { let _ = cjson.set("decode", f); }
            let _ = cjson.set("_NAME", "cjson");
            let _ = cjson.set("_VERSION", "2.1.0");
            let dec_inv = Rc::new(Cell::new(false));
            let enc_inv = Rc::new(Cell::new(false));
            let dec_depth = Rc::new(Cell::new(1000i64));
            let enc_depth = Rc::new(Cell::new(1000i64));
            let enc_prec = Rc::new(Cell::new(14i64));
            let enc_sparse = Rc::new(Cell::new(false));
            let dec_inv2 = dec_inv.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                if let Some(v) = args.into_iter().next() {
                    if !matches!(v, LuaValue::Nil) { dec_inv2.set(truthy(&v)); }
                }
                Ok(LuaValue::Boolean(dec_inv2.get()))
            }) { let _ = cjson.set("decode_invalid_numbers", f); }
            let enc_inv2 = enc_inv.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                let mut it = args.into_iter();
                let Some(v) = it.next() else { return Ok(LuaValue::Boolean(enc_inv2.get())); };
                if !matches!(v, LuaValue::Nil) { enc_inv2.set(truthy(&v)); }
                Ok(LuaValue::Boolean(enc_inv2.get()))
            }) { let _ = cjson.set("encode_invalid_numbers", f); }
            let dec_depth2 = dec_depth.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                if let Some(v) = args.into_iter().next() {
                    match v {
                        LuaValue::Integer(n) if (1..=i32::MAX as i64).contains(&n) => dec_depth2.set(n),
                        _ => return Err(mlua::Error::RuntimeError("bad argument #1 to 'decode_max_depth' (expected integer between 1 and 2147483647)".into())),
                    }
                }
                Ok(LuaValue::Integer(dec_depth2.get()))
            }) { let _ = cjson.set("decode_max_depth", f); }
            let enc_depth2 = enc_depth.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                if let Some(v) = args.into_iter().next() {
                    match v {
                        LuaValue::Integer(n) if (1..=i32::MAX as i64).contains(&n) => enc_depth2.set(n),
                        _ => return Err(mlua::Error::RuntimeError("bad argument #1 to 'encode_max_depth' (expected integer between 1 and 2147483647)".into())),
                    }
                }
                Ok(LuaValue::Integer(enc_depth2.get()))
            }) { let _ = cjson.set("encode_max_depth", f); }
            let enc_prec2 = enc_prec.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                if let Some(v) = args.into_iter().next() {
                    match v {
                        LuaValue::Integer(n) if (1..=14).contains(&n) => enc_prec2.set(n),
                        _ => return Err(mlua::Error::RuntimeError("bad argument #1 to 'encode_number_precision' (expected integer between 1 and 14)".into())),
                    }
                }
                Ok(LuaValue::Integer(enc_prec2.get()))
            }) { let _ = cjson.set("encode_number_precision", f); }
            let enc_sparse2 = enc_sparse.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                let mut it = args.into_iter();
                let Some(v) = it.next() else { return Ok(LuaValue::Boolean(enc_sparse2.get())); };
                if !matches!(v, LuaValue::Nil) { enc_sparse2.set(truthy(&v)); }
                Ok(LuaValue::Boolean(enc_sparse2.get()))
            }) { let _ = cjson.set("encode_sparse_array", f); }
            let keep_buf = Rc::new(Cell::new(true));
            let keep_buf2 = keep_buf.clone();
            if let Ok(f) = lua.create_function(move |_, args: MultiValue| {
                let mut it = args.into_iter();
                let Some(v) = it.next() else { return Ok(LuaValue::Boolean(keep_buf2.get())); };
                if !matches!(v, LuaValue::Nil) { keep_buf2.set(truthy(&v)); }
                Ok(LuaValue::Boolean(keep_buf2.get()))
            }) { let _ = cjson.set("encode_keep_buffer", f); }
            if let Ok(f) = lua.create_function(|lua, _args: MultiValue| {
                let cj: Table = lua.globals().get("cjson")?;
                let t = lua.create_table()?;
                for name in ["encode", "decode"] {
                    if let Ok(v) = cj.raw_get::<LuaValue>(name) { t.set(name, v)?; }
                }
                Ok(LuaValue::Table(t))
            }) { let _ = cjson.set("new", f); }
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
        let bswap = lua.create_function(|_, a: LuaValue| Ok(LuaValue::Integer(lua_u32(&a)?.swap_bytes() as i32 as i64)));
        let rol = lua.create_function(|_, (a, b): (LuaValue, LuaValue)| {
            let n = lua_u32(&b)? & 31;
            Ok(LuaValue::Integer(lua_u32(&a)?.rotate_left(n) as i32 as i64))
        });
        let ror = lua.create_function(|_, (a, b): (LuaValue, LuaValue)| {
            let n = lua_u32(&b)? & 31;
            Ok(LuaValue::Integer(lua_u32(&a)?.rotate_right(n) as i32 as i64))
        });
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
            ("bswap", bswap), ("rol", rol), ("ror", ror),
        ] {
            if let Ok(f) = f { let _ = bit.set(name, f); }
        }
        let _ = globals.set("bit", bit);
    }

    if let Ok(mp) = lua.create_table() {
        if let Ok(pack) = lua.create_function(|lua, args: MultiValue| {
            let mut out = Vec::new();
            for v in args { mp_encode(&v, &mut out, 0)?; }
            lua.create_string(&out)
        }) { let _ = mp.set("pack", pack); }
        if let Ok(unpack) = lua.create_function(|lua, s: mlua::String| {
            let data = s.as_bytes().to_vec();
            let mut pos = 0usize;
            let mut vals = Vec::new();
            while pos < data.len() { vals.push(mp_decode(lua, &data, &mut pos, 0)?); }
            Ok(MultiValue::from(vals))
        }) { let _ = mp.set("unpack", unpack); }
        let _ = globals.set("cmsgpack", mp);
    }
    if let Ok(st) = lua.create_table() {
        if let Ok(pack) = lua.create_function(|lua, args: MultiValue| {
            let vals: Vec<LuaValue> = args.into_iter().collect();
            let bytes = struct_pack(&vals).map_err(mlua::Error::RuntimeError)?;
            lua.create_string(&bytes)
        }) { let _ = st.set("pack", pack); }
        if let Ok(unpack) = lua.create_function(|lua, (fmt, s): (mlua::String, mlua::String)| {
            let f = String::from_utf8_lossy(&fmt.as_bytes()).into_owned();
            let data = s.as_bytes().to_vec();
            let vals = struct_unpack(lua, &f, &data).map_err(mlua::Error::RuntimeError)?;
            Ok(MultiValue::from(vals))
        }) { let _ = st.set("unpack", unpack); }
        if let Ok(size) = lua.create_function(|_, fmt: mlua::String| {
            let f = String::from_utf8_lossy(&fmt.as_bytes()).into_owned();
            let (_, _, items) = parse_struct_fmt(&f).map_err(mlua::Error::RuntimeError)?;
            let n: usize = items.iter().map(|(c, w)| if *c == 's' { *w + 4 } else { *w }).sum();
            Ok(LuaValue::Integer(n as i64))
        }) { let _ = st.set("size", size); }
        let _ = globals.set("struct", st);
    }

    // Preserve Redis table error values ({err="..."}) across the mlua boundary.
    if let Ok(orig_error) = globals.get::<mlua::Function>("error") {
        if let Ok(custom_error) = lua.create_function(move |_, args: MultiValue| -> mlua::Result<()> {
            if let Some(LuaValue::Table(t)) = args.front() {
                if let Ok(LuaValue::String(s)) = t.raw_get::<LuaValue>("err") {
                    let msg = String::from_utf8_lossy(&s.as_bytes()).into_owned();
                    return Err(mlua::Error::RuntimeError(format!("\x01TBLERR\x01{}", msg)));
                }
            }
            orig_error.call::<()>(args)
        }) {
            let _ = globals.set("error", custom_error);
        }
    }

    // Normalize errors crossing the Rust callback boundary: Lua's stock
    // pcall otherwise sees mlua's error userdata instead of Redis' string
    // error objects.
    let _ = lua
        .load(
            "local rawpcall = pcall\n\
             function pcall(f, ...)\n\
               local r = { rawpcall(f, ...) }\n\
               if not r[1] and type(r[2]) ~= 'string' then\n\
                 local s = tostring(r[2])\n\
                 s = s:gsub('^runtime error: ', '')\n\
                 s = s:gsub('\\nstack traceback:.*$', '')\n\
                 r[2] = s\n\
               end\n\
               return unpack(r)\n\
             end",
        )
        .set_name("@pcall_wrapper")
        .exec();
    if let Ok(mt) = lua.create_table() {
        if let Ok(ro) = lua.create_function(|_, _args: MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::RuntimeError("Attempt to modify a readonly table".into()))
        }) {
            let _ = mt.set("__newindex", ro);
        }
        if let Ok(missing) = lua.create_function(|_, (_tbl, key): (LuaValue, LuaValue)| -> mlua::Result<LuaValue> {
            let name = match key {
                LuaValue::String(s) => String::from_utf8_lossy(&s.as_bytes()).into_owned(),
                _ => "?".into(),
            };
            Err(mlua::Error::RuntimeError(format!(
                "Script attempted to access nonexistent global variable '{}'", name
            )))
        }) {
            let _ = mt.set("__index", missing);
            let _ = globals.set_metatable(Some(mt));
        }
    }
    let source_raw = String::from_utf8_lossy(script);
    let source = if source_raw.starts_with("#!") {
        match source_raw.find('\n') { Some(pos) => format!("\n{}", &source_raw[pos + 1..]), None => String::new() }
    } else { source_raw.into_owned() };
    let source = source.as_str();
    if let Some(fname) = function_name {
        if let Err(e) = lua.load(source).set_name("@user_function").exec() {
            return script_error(&e, fname, true);
        }
        let Some(reg) = registered else { return RespValue::Error("ERR Function not found".into()); };
        let cb: LuaValue = reg.raw_get(fname).unwrap_or(LuaValue::Nil);
        let LuaValue::Function(cb) = cb else { return RespValue::Error("ERR Function not found".into()); };
        let kt = match lua.create_table() { Ok(t) => t, Err(e) => return RespValue::Error(format!("ERR {}", e)) };
        for (i, k) in keys.iter().enumerate() { if let Ok(v) = lua.create_string(k) { let _ = kt.set(i + 1, v); } }
        let at = match lua.create_table() { Ok(t) => t, Err(e) => return RespValue::Error(format!("ERR {}", e)) };
        for (i, a) in args.iter().enumerate() { if let Ok(v) = lua.create_string(a) { let _ = at.set(i + 1, v); } }
        return match cb.call::<LuaValue>((kt, at)) {
            Ok(value) => match lua_to_resp(&value) {
                Ok(reply) => reply,
                Err(msg) => RespValue::Error(error_msg(msg)),
            },
            Err(e) => script_error(&e, fname, true),
        };
    }
    let chunk = match lua.load(source).set_name("@user_script").into_function() {
        Ok(f) => f,
        Err(e) => {
            let raw = e.to_string();
            let clean = raw.strip_prefix("syntax error: ").unwrap_or(&raw);
            return RespValue::Error(format!("ERR Error compiling script (new function): {}", clean));
        }
    };
    match chunk.call::<LuaValue>(()) {
        Ok(value) => match lua_to_resp(&value) {
            Ok(reply) => reply,
            Err(msg) => RespValue::Error(error_msg(msg)),
        },
        Err(e) => script_error(&e, &yasql_ir::sha1_hex(script), false),
    }
}

fn compile_check(script: &[u8]) -> Result<(), String> {
    let lua = Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default()).map_err(|e| e.to_string())?;
    let src = String::from_utf8_lossy(script);
    lua.load(src.as_ref())
        .set_name("@user_script")
        .into_function()
        .map(|_| ())
        .map_err(|e| {
            let s = e.to_string();
            s.strip_prefix("syntax error: ").unwrap_or(&s).to_string()
        })
}

pub fn execute_script_command(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    cmd: &KvCommand,
) -> RespValue {
    match cmd {
        KvCommand::ScriptLoad(script) => {
            if let Err(e) = compile_check(script) {
                return RespValue::Error(format!("ERR Error compiling script (new function): {}", e));
            }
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
            eval_lua(runtime, storage, namespace, script, keys, args, *read_only, None)
        }
        KvCommand::EvalSha { sha, keys, args, read_only } => {
            match runtime.script_get(sha) {
                Some(script) => eval_lua(runtime, storage, namespace, &script, keys, args, *read_only, None),
                None => RespValue::Error("NOSCRIPT No matching script. Please use EVAL.".into()),
            }
        }
        _ => RespValue::Error("ERR not a script command".into()),
    }
}


#[derive(Debug, Clone)]
struct FunctionDef {
    name: String,
    description: Option<Vec<u8>>,
    flags: Vec<String>,
}

#[derive(Default)]
struct FunctionStore {
    libs: HashMap<String, (Vec<u8>, Vec<FunctionDef>)>,
    funcs: HashMap<String, String>,
}
const FUNCTION_RDB_VERSION: u16 = 12;
fn f_crc_reflect(mut data: u64, len: u32) -> u64 {
    data = ((data >> 1) & 0x5555555555555555) | ((data & 0x5555555555555555) << 1);
    data = ((data >> 2) & 0x3333333333333333) | ((data & 0x3333333333333333) << 2);
    data = ((data >> 4) & 0x0F0F0F0F0F0F0F0F) | ((data & 0x0F0F0F0F0F0F0F0F) << 4);
    data = data.swap_bytes();
    data >> (64 - len)
}
fn f_crc64(data: &[u8]) -> u64 {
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
    f_crc_reflect(crc, 64)
}
fn f_write_len(out: &mut Vec<u8>, len: usize) {
    if len < 64 { out.push(len as u8); }
    else if len < 16384 { out.push(0x40 | ((len >> 8) as u8 & 0x3f)); out.push((len & 0xff) as u8); }
    else if len <= u32::MAX as usize { out.push(0x80); out.extend_from_slice(&(len as u32).to_be_bytes()); }
    else { out.push(0x81); out.extend_from_slice(&(len as u64).to_be_bytes()); }
}
fn f_write_str(out: &mut Vec<u8>, data: &[u8]) { f_write_len(out, data.len()); out.extend_from_slice(data); }
fn f_lzf_decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut i = 0usize;
    while i < input.len() {
        let ctrl = input[i] as usize; i += 1;
        if ctrl < 32 {
            let len = ctrl + 1;
            if i + len > input.len() { return None; }
            out.extend_from_slice(&input[i..i + len]); i += len;
        } else {
            let mut len = ctrl >> 5;
            let mut ref_off = (ctrl & 0x1f) << 8;
            if len == 7 { len += *input.get(i)? as usize; i += 1; }
            ref_off += *input.get(i)? as usize; i += 1;
            let ref_pos = out.len().checked_sub(ref_off + 1)?;
            for k in 0..len + 2 { let b = *out.get(ref_pos + k)?; out.push(b); }
        }
        if out.len() > expected { return None; }
    }
    if out.len() != expected { return None; }
    Some(out)
}
fn f_read_len(data: &[u8], pos: &mut usize) -> Option<(usize, bool)> {
    let b = *data.get(*pos)?; *pos += 1;
    if b & 0xc0 == 0xc0 { return Some(((b & 0x3f) as usize, true)); }
    match b >> 6 {
        0 => Some(((b & 0x3f) as usize, false)),
        1 => { let b2 = *data.get(*pos)?; *pos += 1; Some(((((b & 0x3f) as usize) << 8) | b2 as usize, false)) }
        2 => {
            if b == 0x80 { let a: [u8;4] = data.get(*pos..*pos+4)?.try_into().ok()?; *pos += 4; Some((u32::from_be_bytes(a) as usize, false)) }
            else if b == 0x81 { let a: [u8;8] = data.get(*pos..*pos+8)?.try_into().ok()?; *pos += 8; Some((u64::from_be_bytes(a) as usize, false)) }
            else { None }
        }
        _ => None,
    }
}
fn f_read_str(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let (len, enc) = f_read_len(data, pos)?;
    if !enc {
        let end = pos.checked_add(len)?;
        if end > data.len() { return None; }
        let out = data[*pos..end].to_vec(); *pos = end; Some(out)
    } else {
        match len {
            0 => { let b = *data.get(*pos)? as i8; *pos += 1; Some(b.to_string().into_bytes()) }
            1 => { let a = [*data.get(*pos)?, *data.get(*pos+1)?]; *pos += 2; Some(i16::from_le_bytes(a).to_string().into_bytes()) }
            2 => { let a: [u8;4] = data.get(*pos..*pos+4)?.try_into().ok()?; *pos += 4; Some(i32::from_le_bytes(a).to_string().into_bytes()) }
            3 => {
                let (clen, e2) = f_read_len(data, pos)?; if e2 { return None; }
                let (ulen, e3) = f_read_len(data, pos)?; if e3 { return None; }
                let end = pos.checked_add(clen)?; if end > data.len() { return None; }
                let comp = &data[*pos..end]; *pos = end; f_lzf_decompress(comp, ulen)
            }
            _ => None,
        }
    }
}
fn function_store() -> &'static Mutex<FunctionStore> {
    static S: OnceLock<Mutex<FunctionStore>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(FunctionStore::default()))
}
fn parse_library_metadata(code: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(code);
    let first = text.lines().next().unwrap_or("");
    let Some(rest) = first.strip_prefix("#!") else { return Err("Missing library metadata".into()); };
    let mut toks = rest.split_whitespace();
    let engine = toks.next().unwrap_or("");
    if !engine.eq_ignore_ascii_case("lua") {
        return Err(format!("Engine '{}' not found", engine));
    }
    let mut name = None;
    for tok in toks {
        if let Some(n) = tok.strip_prefix("name=") {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                name = Some(n.to_string());
            } else {
                return Err(format!("Invalid metadata value given: {}", tok));
            }
        } else if name.is_some() {
            return Err(format!("Invalid metadata value given: {}", tok));
        } else {
            return Err("Invalid library metadata".into());
        }
    }
    name.ok_or_else(|| "Library name was not given".into())
}

fn strip_shebang(code: &[u8]) -> String {
    let text = String::from_utf8_lossy(code);
    if text.starts_with("#!") {
        if let Some(pos) = text.find('\n') { return format!("\n{}", &text[pos + 1..]); }
        return String::new();
    }
    text.into_owned()
}
fn discover_functions(code: &[u8]) -> Result<Vec<FunctionDef>, String> {
    let lua = Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default()).map_err(|e| e.to_string())?;
    let globals = lua.globals();
    for n in ["os", "io", "package", "debug", "dofile", "loadfile", "require"] { let _ = globals.set(n, LuaValue::Nil); }
    let defs: Rc<RefCell<Vec<FunctionDef>>> = Rc::new(RefCell::new(Vec::new()));
    let defs_reg = defs.clone();
    let reg_fn = lua.create_function(move |_, args: MultiValue| -> mlua::Result<()> {
        let vals: Vec<LuaValue> = args.into_iter().collect();
        match vals.as_slice() {
            [LuaValue::String(s), LuaValue::Function(_)] => {
                defs_reg.borrow_mut().push(FunctionDef {
                    name: String::from_utf8_lossy(&s.as_bytes()).into_owned(),
                    description: None,
                    flags: Vec::new(),
                });
            }
            [LuaValue::String(_)] => {
                return Err(mlua::Error::RuntimeError(
                    "ERR calling redis.register_function with a single argument is only applicable to Lua table (representing named arguments).".into(),
                ));
            }
            [LuaValue::Table(t)] => {
                let name: LuaValue = t.raw_get("function_name")?;
                let cb: LuaValue = t.raw_get("callback")?;
                if !matches!(cb, LuaValue::Function(_)) {
                    return Err(mlua::Error::RuntimeError("ERR callback must be a function".into()));
                }
                let name = match name {
                    LuaValue::String(s) => String::from_utf8_lossy(&s.as_bytes()).into_owned(),
                    _ => return Err(mlua::Error::RuntimeError("ERR function_name must be a string".into())),
                };
                let description = match t.raw_get::<LuaValue>("description") {
                    Ok(LuaValue::String(s)) => Some(s.as_bytes().to_vec()),
                    _ => None,
                };
                let mut flags = Vec::new();
                if let Ok(LuaValue::Table(ft)) = t.raw_get::<LuaValue>("flags") {
                    for i in 1..=ft.raw_len() {
                        if let Ok(LuaValue::String(s)) = ft.raw_get::<LuaValue>(i) {
                            let f = String::from_utf8_lossy(&s.as_bytes()).to_ascii_lowercase();
                            if !matches!(f.as_str(), "no-writes" | "allow-oom" | "allow-stale" | "no-cluster") {
                                return Err(mlua::Error::RuntimeError("ERR unknown flag given".into()));
                            }
                            flags.push(f);
                        }
                    }
                }
                defs_reg.borrow_mut().push(FunctionDef { name, description, flags });
            }
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "ERR wrong number of arguments to redis.register_function".into(),
                ));
            }
        }
        Ok(())
    }).map_err(|e| e.to_string())?;
    let redis = lua.create_table().map_err(|e| e.to_string())?;
    let _ = redis.set("register_function", reg_fn);
    let _ = globals.set("redis", redis);
    let src = strip_shebang(code);
    lua.load(src.as_str()).set_name("@user_function").exec().map_err(|e| {
        let raw = e.to_string();
        if raw.starts_with("syntax error:") {
            format!("SYNTAX:{}", raw.strip_prefix("syntax error: ").unwrap_or(&raw))
        } else {
            let clean = raw.strip_prefix("runtime error: ").unwrap_or(&raw);
            let clean = clean.split("\nstack traceback:").next().unwrap_or(clean).trim();
            let msg = if clean.starts_with("ERR ") { clean.to_string() } else { format!("ERR {}", clean) };
            format!("REG:{}", msg)
        }
    })?;
    let out = defs.borrow().clone();
    if out.is_empty() { return Err("ERR No functions registered".into()); }
    Ok(out)
}

fn load_library_into_store(
    st: &mut FunctionStore,
    lib: &str,
    code: &[u8],
    replace: bool,
) -> Result<(), String> {
    let defs = discover_functions(code).map_err(|e| {
        if let Some(pos) = e.find("REG:") {
            let rest = &e[pos + 4..];
            let rest = rest.lines().next().unwrap_or(rest).trim();
            format!("ERR Error registering functions: {}", rest)
        } else if let Some(pos) = e.find("SYNTAX:") {
            let rest = &e[pos + 7..];
            let rest = rest.lines().next().unwrap_or(rest).trim();
            format!("ERR Error compiling function: {}", rest)
        } else {
            let clean = e.strip_prefix("runtime error: ").unwrap_or(&e);
            let clean = clean.split("\nstack traceback:").next().unwrap_or(clean).trim();
            if clean.contains("No functions registered") {
                "ERR No functions registered".to_string()
            } else {
                format!("ERR Error compiling function: {}", clean)
            }
        }
    })?;
    if st.libs.contains_key(lib) && !replace {
        return Err(format!("ERR Library '{}' already exists", lib));
    }
    for d in &defs {
        if let Some(owner) = st.funcs.get(&d.name) {
            if !(replace && owner == lib) {
                return Err(format!("ERR Function {} already exists", d.name));
            }
        }
    }
    if let Some((_, old_defs)) = st.libs.remove(lib) {
        for d in old_defs {
            st.funcs.remove(&d.name);
        }
    }
    for d in &defs {
        st.funcs.insert(d.name.clone(), lib.to_string());
    }
    st.libs.insert(lib.to_string(), (code.to_vec(), defs));
    Ok(())
}

const FUNCTION_NS: u32 = u32::MAX;
fn hydrate_functions(storage: &Arc<dyn Storage>) {
    let Ok(rows) = storage.kv_all(FUNCTION_NS) else { return; };
    let mut st = function_store().lock().unwrap_or_else(|e| e.into_inner());
    for r in rows {
        let lib = String::from_utf8_lossy(&r.key).into_owned();
        if st.libs.contains_key(&lib) { continue; }
        let _ = load_library_into_store(&mut st, &lib, &r.entry.value, false);
    }
}
fn persist_library(storage: &Arc<dyn Storage>, lib: &str, code: &[u8]) {
    let _ = storage.kv_set(FUNCTION_NS, lib.as_bytes(), code, None);
}
fn remove_library(storage: &Arc<dyn Storage>, lib: &str) {
    let _ = storage.kv_delete(FUNCTION_NS, lib.as_bytes());
}

pub fn handle_function(
    _runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    _namespace: u32,
    args: &[Vec<u8>],
    resolved: &crate::commands::Resolved,
) -> RespValue {
    use crate::commands::glob_match;
    hydrate_functions(storage);
    let sub = resolved.sub.unwrap_or("");
    match sub {
        "LOAD" => {
            let (replace, code) = if args.len() == 3 {
                (false, &args[2])
            } else if args.len() >= 4 {
                if !args[2].eq_ignore_ascii_case(b"REPLACE") {
                    return RespValue::Error(format!(
                        "ERR Unknown option given: {}",
                        String::from_utf8_lossy(&args[2])
                    ));
                }
                if args.len() != 4 {
                    return RespValue::Error("ERR wrong number of arguments for 'function|load' command".into());
                }
                (true, &args[3])
            } else {
                return RespValue::Error("ERR wrong number of arguments for 'function|load' command".into());
            };
            let lib = match parse_library_metadata(code) {
                Ok(l) => l,
                Err(e) => return RespValue::Error(format!("ERR {}", e)),
            };
            let res = {
                let mut st = function_store().lock().unwrap_or_else(|e| e.into_inner());
                load_library_into_store(&mut st, &lib, code, replace)
            };
            match res {
                Ok(()) => { persist_library(storage, &lib, code); RespValue::Bulk(Some(lib.into_bytes())) }
                Err(e) => RespValue::Error(e),
            }
        }
        "LIST" => {
            let mut pattern: Option<Vec<u8>> = None;
            let mut withcode = false;
            let mut i = 2;
            while i < args.len() {
                match String::from_utf8_lossy(&args[i]).to_ascii_uppercase().as_str() {
                    "LIBRARYNAME" => {
                        if i + 1 >= args.len() { return RespValue::Error("ERR syntax error".into()); }
                        pattern = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "WITHCODE" => { withcode = true; i += 1; }
                    _ => return RespValue::Error(format!("ERR Unknown argument {}", String::from_utf8_lossy(&args[i]))),
                }
            }
            let st = function_store().lock().unwrap_or_else(|e| e.into_inner());
            let mut keys: Vec<&String> = st.libs.keys().filter(|k| pattern.as_ref().is_none_or(|p| glob_match(p, k.as_bytes()))).collect();
            keys.sort();
            let mut out = Vec::new();
            for k in keys {
                let (code, defs) = &st.libs[k];
                let funcs: Vec<RespValue> = defs.iter().map(|d| RespValue::Map(vec![
                    (RespValue::Bulk(Some(b"name".to_vec())), RespValue::Bulk(Some(d.name.clone().into_bytes()))),
                    (RespValue::Bulk(Some(b"description".to_vec())), d.description.as_ref().map(|x| RespValue::Bulk(Some(x.clone()))).unwrap_or(RespValue::Bulk(None))),
                    (RespValue::Bulk(Some(b"flags".to_vec())), RespValue::Set(d.flags.iter().map(|f| RespValue::Simple(f.clone())).collect())),
                ])).collect();
                let mut entry = vec![
                    (RespValue::Bulk(Some(b"library_name".to_vec())), RespValue::Bulk(Some(k.clone().into_bytes()))),
                    (RespValue::Bulk(Some(b"engine".to_vec())), RespValue::Bulk(Some(b"LUA".to_vec()))),
                    (RespValue::Bulk(Some(b"functions".to_vec())), RespValue::Array(Some(funcs))),
                ];
                if withcode {
                    entry.push((RespValue::Bulk(Some(b"library_code".to_vec())), RespValue::Bulk(Some(code.clone()))));
                }
                out.push(RespValue::Map(entry));
            }
            RespValue::Array(Some(out))
        }
        "DELETE" => {
            if args.len() != 3 { return RespValue::Error("ERR wrong number of arguments for 'function|delete' command".into()); }
            let lib = String::from_utf8_lossy(&args[2]).into_owned();
            let removed = {
                let mut st = function_store().lock().unwrap_or_else(|e| e.into_inner());
                if let Some((_, defs)) = st.libs.remove(&lib) {
                    for d in defs { st.funcs.remove(&d.name); }
                    true
                } else { false }
            };
            if !removed { return RespValue::Error("ERR Library not found".into()); }
            remove_library(storage, &lib);
            crate::resp::RespValue::ok()
        }
        "FLUSH" => {
            if args.len() > 3 || (args.len() == 3 && !matches!(String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str(), "SYNC" | "ASYNC")) {
                return RespValue::Error("ERR FUNCTION FLUSH only supports SYNC|ASYNC option".into());
            }
            {
                let mut st = function_store().lock().unwrap_or_else(|e| e.into_inner());
                st.libs.clear();
                st.funcs.clear();
            }
            let _ = storage.kv_flush(FUNCTION_NS);
            crate::resp::RespValue::ok()
        }
        "STATS" => {
            let st = function_store().lock().unwrap_or_else(|e| e.into_inner());
            let engines = RespValue::Map(vec![
                (RespValue::Bulk(Some(b"LUA".to_vec())), RespValue::Map(vec![
                    (RespValue::Bulk(Some(b"libraries_count".to_vec())), RespValue::Integer(st.libs.len() as i64)),
                    (RespValue::Bulk(Some(b"functions_count".to_vec())), RespValue::Integer(st.funcs.len() as i64)),
                ])),
            ]);
            RespValue::Map(vec![
                (RespValue::Bulk(Some(b"running_script".to_vec())), RespValue::Bulk(None)),
                (RespValue::Bulk(Some(b"engines".to_vec())), engines),
            ])
        }
        "DUMP" => {
            let st = function_store().lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            let mut keys: Vec<&String> = st.libs.keys().collect();
            keys.sort();
            for k in keys {
                let (code, _) = &st.libs[k];
                out.push(0xF5);
                f_write_str(&mut out, code);
            }
            out.extend_from_slice(&FUNCTION_RDB_VERSION.to_le_bytes());
            let crc = f_crc64(&out);
            out.extend_from_slice(&crc.to_le_bytes());
            RespValue::Bulk(Some(out))
        }
        "RESTORE" => {
            if args.len() < 3 || args.len() > 4 {
                return RespValue::Error("ERR wrong number of arguments for 'function|restore' command".into());
            }
            let data = &args[2];
            let policy = if args.len() == 4 {
                let p = String::from_utf8_lossy(&args[3]).to_ascii_uppercase();
                if !matches!(p.as_str(), "FLUSH" | "APPEND" | "REPLACE") {
                    return RespValue::Error("ERR Wrong restore policy given, value should be either FLUSH, APPEND or REPLACE.".into());
                }
                p
            } else { "APPEND".to_string() };
            let mut loaded: Vec<(String, Vec<u8>)> = Vec::new();
            if data.starts_with(b"YASQLFUNC1\n") {
                let mut pos = b"YASQLFUNC1\n".len();
                while pos < data.len() {
                    let nl = match data[pos..].iter().position(|b| *b == b'\n') { Some(i) => pos + i, None => break };
                    let lib = String::from_utf8_lossy(&data[pos..nl]).into_owned();
                    pos = nl + 1;
                    if pos + 8 > data.len() { break; }
                    let len = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()) as usize;
                    pos += 8;
                    if pos + len > data.len() { break; }
                    let code = data[pos..pos + len].to_vec();
                    pos += len;
                    loaded.push((lib, code));
                }
            } else {
                if data.len() < 10 { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); }
                let body = &data[..data.len() - 8];
                let crc = u64::from_le_bytes(data[data.len() - 8..].try_into().unwrap());
                if f_crc64(body) != crc { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); }
                if body.len() < 2 { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); }
                let ver = u16::from_le_bytes(body[body.len() - 2..].try_into().unwrap());
                if ver == 0 || ver > FUNCTION_RDB_VERSION { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); }
                let obj = &body[..body.len() - 2];
                let mut pos = 0usize;
                while pos < obj.len() {
                    if obj[pos] != 0xF5 { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); }
                    pos += 1;
                    let Some(code) = f_read_str(obj, &mut pos) else { return RespValue::Error("ERR DUMP payload version or checksum are wrong".into()); };
                    let lib = match parse_library_metadata(&code) {
                        Ok(l) => l,
                        Err(e) => return RespValue::Error(format!("ERR {}", e)),
                    };
                    loaded.push((lib, code));
                }
            }
            {
                let mut st = function_store().lock().unwrap_or_else(|e| e.into_inner());
                if policy == "FLUSH" {
                    st.libs.clear();
                    st.funcs.clear();
                    let _ = storage.kv_flush(FUNCTION_NS);
                }
                let replace = policy == "REPLACE";
                for (lib, code) in &loaded {
                    if let Err(e) = load_library_into_store(&mut st, lib, code, replace) {
                        return RespValue::Error(e);
                    }
                }
            }
            for (lib, code) in &loaded { persist_library(storage, lib, code); }
            crate::resp::RespValue::ok()
        }
        "KILL" => RespValue::Error("NOTBUSY No scripts in execution right now.".into()),
        "HELP" => crate::commands::help_reply("function|help"),
        _ => RespValue::Error(format!("ERR Unknown subcommand '{}'", sub)),
    }
}

pub fn handle_fcall(
    runtime: &Arc<IrRuntime>,
    storage: &Arc<dyn Storage>,
    namespace: u32,
    args: &[Vec<u8>],
) -> RespValue {
    hydrate_functions(storage);
    let name = args.get(1).map(|a| String::from_utf8_lossy(a).into_owned()).unwrap_or_default();
    let (code, flags) = {
        let st = function_store().lock().unwrap_or_else(|e| e.into_inner());
        let Some(lib) = st.funcs.get(&name).cloned() else {
            return RespValue::Error("ERR Function not found".into());
        };
        let Some((code, defs)) = st.libs.get(&lib) else {
            return RespValue::Error("ERR Function not found".into());
        };
        let Some(def) = defs.iter().find(|d| d.name == name) else {
            return RespValue::Error("ERR Function not found".into());
        };
        (code.clone(), def.flags.clone())
    };
    if args.len() < 3 { return RespValue::Error("ERR wrong number of arguments for 'fcall' command".into()); }
    let is_ro = args[0].eq_ignore_ascii_case(b"FCALL_RO");
    let has_no_writes = flags.iter().any(|f| f.eq_ignore_ascii_case("no-writes"));
    let raw = String::from_utf8_lossy(&args[2]).into_owned();
    let numkeys = match raw.parse::<i64>() {
        Ok(n) if n < 0 => return RespValue::Error("ERR Number of keys can't be negative".into()),
        Ok(n) if !raw.starts_with('+') && (raw.len() <= 1 || !raw.starts_with('0')) && !raw.starts_with("-0") => n as usize,
        _ => return RespValue::Error("ERR Bad number of keys provided".into()),
    };
    if args.len() < 3 + numkeys { return RespValue::Error("ERR Number of keys can't be greater than number of args".into()); }
    if is_ro && !has_no_writes {
        return RespValue::Error("ERR Can not execute a script with write flag using *_ro command.".into());
    }
    let read_only = is_ro || has_no_writes;
    let keys = args[3..3 + numkeys].to_vec();
    let fargs = args[3 + numkeys..].to_vec();
    eval_lua(runtime, storage, namespace, &code, &keys, &fargs, read_only, Some(&name))
}
