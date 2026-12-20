//! Redis KV IR commands and VM execution over the storage-layer KV backend.
//! Data-command semantics live in `kv_data`; this module owns the IR command
//! envelope, metadata arity validation and binary value codec.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use yasql_core::types::{MysqlError, SqlResult};

use crate::compiler::IrOp;

#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    /// RESP3 verbatim string (format, payload; encoded as bulk under RESP2).
    Verbatim(String, Vec<u8>),
    Array(Option<Vec<RespValue>>),
    ScorePairs(Vec<(Vec<u8>, f64)>),
    /// RESP2 array of [member, bulk score] pairs / RESP3 [member, double] pairs.
    NestedScorePairs(Vec<(Vec<u8>, f64)>),
    FieldPairs(Vec<(Vec<u8>, Vec<u8>)>),
    Map(Vec<(RespValue, RespValue)>),
    /// RESP3 map / RESP2 array of two-element arrays (stream read replies).
    PairMap(Vec<(RespValue, RespValue)>),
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
    Data,
    Quit,
    Eval,
    EvalSha,
    ScriptLoad,
    ScriptExists,
    ScriptFlush,
    ScriptKill,
    ScriptDebug,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KvCommand {
    Data { name: String, args: Vec<Vec<u8>> },
    Quit,
    Eval { script: Vec<u8>, keys: Vec<Vec<u8>>, args: Vec<Vec<u8>>, read_only: bool },
    EvalSha { sha: String, keys: Vec<Vec<u8>>, args: Vec<Vec<u8>>, read_only: bool },
    ScriptLoad(Vec<u8>),
    ScriptExists(Vec<String>),
    ScriptFlush,
    ScriptKill,
    ScriptDebug(Vec<u8>),
}

pub type KvScanResult = (u64, Vec<(Vec<u8>, KvEntry)>);

#[derive(Debug, Clone, PartialEq)]
pub struct KvEntry {
    pub value: Vec<u8>,
    pub expire_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HashField {
    pub field: Vec<u8>,
    pub value: Vec<u8>,
    pub expire_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamEntry {
    pub id: (u64, u64),
    pub fields: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingEntry {
    pub id: (u64, u64),
    pub consumer: Vec<u8>,
    pub delivery_time_ms: u64,
    pub delivery_count: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamConsumer {
    pub name: Vec<u8>,
    pub seen_time_ms: u64,
    pub active_time_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamGroup {
    pub name: Vec<u8>,
    pub last_id: (u64, u64),
    pub entries_read: Option<u64>,
    pub consumers: Vec<StreamConsumer>,
    pub pending: Vec<PendingEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamData {
    pub entries: Vec<StreamEntry>,
    pub last_id: (u64, u64),
    pub entries_added: u64,
    pub max_deleted_entry_id: (u64, u64),
    pub groups: Vec<StreamGroup>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KvValue {
    Str(Vec<u8>),
    Hash(Vec<HashField>),
    Set(Vec<Vec<u8>>),
    List(Vec<Vec<u8>>),
    ZSet(Vec<(Vec<u8>, f64)>),
    Stream(StreamData),
    Hll(Vec<u8>),
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub enum KvRawOp {
    Put { db: u32, key: Vec<u8>, value: Vec<u8>, expire_at_ms: Option<i64> },
    Del { db: u32, key: Vec<u8> },
}

/// Raw byte-oriented backend contract implemented by the Redis protocol server
/// over `yasql-storage-api`'s generic KV interface.
pub trait KvStore {
    fn get_raw(&mut self, key: &[u8]) -> SqlResult<Option<KvEntry>>;
    fn set_raw(&mut self, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()>;
    fn del_raw(&mut self, key: &[u8]) -> SqlResult<bool>;
    fn scan_raw(&mut self, cursor: u64, count: usize) -> SqlResult<KvScanResult>;
    fn flush_db(&mut self) -> SqlResult<()>;
    fn db(&self) -> u32 { 0 }
    /// Switch the current namespace for subsequent reads/writes (SELECT).
    fn select_db(&mut self, _db: u32) {}
    fn get_in(&mut self, db: u32, key: &[u8]) -> SqlResult<Option<KvEntry>> {
        if db == self.db() || db == 0 { self.get_raw(key) } else { Err(MysqlError::new(1105, "HY000", "ERR DB index is out of range")) }
    }
    fn set_in(&mut self, db: u32, key: &[u8], value: Vec<u8>, exp: Option<i64>) -> SqlResult<()> {
        if db == self.db() || db == 0 { self.set_raw(key, value, exp) } else { Err(MysqlError::new(1105, "HY000", "ERR DB index is out of range")) }
    }
    fn del_in(&mut self, db: u32, key: &[u8]) -> SqlResult<bool> {
        if db == self.db() || db == 0 { self.del_raw(key) } else { Err(MysqlError::new(1105, "HY000", "ERR DB index is out of range")) }
    }
    fn apply_raw(&mut self, ops: &[KvRawOp]) -> SqlResult<Vec<bool>> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                KvRawOp::Put { db, key, value, expire_at_ms } => {
                    self.set_in(*db, key, value.clone(), *expire_at_ms)?;
                    out.push(true);
                }
                KvRawOp::Del { db, key } => out.push(self.del_in(*db, key)?),
            }
        }
        Ok(out)
    }
    fn swap_db(&mut self, a: u32, b: u32) -> SqlResult<()> {
        let _ = (a, b);
        Err(MysqlError::new(1105, "HY000", "ERR SWAPDB requires storage namespaces"))
    }
}

fn utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn parse_i64_arg(bytes: &[u8]) -> Result<i64, String> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| "ERR value is not an integer or out of range".to_string())
}

struct Meta {
    arities: HashMap<&'static str, i32>,
    containers: HashSet<&'static str>,
}

static META_TSV: &str = include_str!("../../../tests/redis/commands_8.0.tsv");
static META: OnceLock<Meta> = OnceLock::new();

fn meta() -> &'static Meta {
    META.get_or_init(|| {
        let mut arities = HashMap::new();
        let mut containers = HashSet::new();
        for line in META_TSV.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let Some(name) = cols.next() else { continue };
            let Some(arity) = cols.next().and_then(|s| s.parse::<i32>().ok()) else { continue };
            arities.insert(name, arity);
            if let Some((top, _)) = name.split_once('|') {
                containers.insert(top);
            }
        }
        Meta { arities, containers }
    })
}

fn arity_ok(arity: i32, argc: usize) -> bool {
    if arity > 0 {
        argc == arity as usize
    } else if arity < 0 {
        argc >= (-arity) as usize
    } else {
        true
    }
}

fn validate_meta(args: &[Vec<u8>]) -> Result<(String, i32), String> {
    if args.is_empty() {
        return Err("ERR empty command".to_string());
    }
    let orig = utf8(&args[0]);
    let top = orig.to_ascii_uppercase();
    let m = meta();
    let Some(&top_arity) = m.arities.get(top.as_str()) else {
        return Err(format!("ERR unknown command '{}'", orig));
    };
    let (full, arity) = if args.len() >= 2 && m.containers.contains(top.as_str()) {
        let sub = utf8(&args[1]).to_ascii_uppercase();
        let full = format!("{}|{}", top, sub);
        if let Some(&a) = m.arities.get(full.as_str()) {
            (full, a)
        } else if arity_ok(top_arity, args.len()) {
            return Err(format!(
                "ERR unknown subcommand '{}'. Try {} HELP.",
                utf8(&args[1]),
                top
            ));
        } else {
            (top, top_arity)
        }
    } else {
        (top, top_arity)
    };
    if !arity_ok(arity, args.len()) {
        return Err(format!(
            "ERR wrong number of arguments for '{}' command",
            full.to_ascii_lowercase()
        ));
    }
    Ok((full, arity))
}

fn parse_eval_args(
    args: &[Vec<u8>],
    name: &str,
    is_sha: bool,
    read_only: bool,
) -> Result<KvCommand, String> {
    let numkeys = parse_i64_arg(&args[2])?;
    if numkeys < 0 {
        return Err("ERR Number of keys can't be negative".to_string());
    }
    let n = numkeys as usize;
    if args.len() < 3 + n {
        return Err("ERR Number of keys can't be greater than number of args".to_string());
    }
    let _ = name;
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
    let sub = utf8(&args[1]).to_ascii_uppercase();
    match sub.as_str() {
        "LOAD" => Ok(KvCommand::ScriptLoad(args[2].clone())),
        "EXISTS" => Ok(KvCommand::ScriptExists(args[2..].iter().map(|a| utf8(a)).collect())),
        "FLUSH" => {
            if args.len() == 3
                && !matches!(utf8(&args[2]).to_ascii_uppercase().as_str(), "ASYNC" | "SYNC")
            {
                return Err("ERR SCRIPT FLUSH only support SYNC|ASYNC option".to_string());
            }
            Ok(KvCommand::ScriptFlush)
        }
        "KILL" => Ok(KvCommand::ScriptKill),
        "DEBUG" => {
            let mode = utf8(&args[2]).to_ascii_uppercase();
            if !matches!(mode.as_str(), "YES" | "NO" | "SYNC") {
                return Err("ERR Use SCRIPT DEBUG YES/SYNC/NO".to_string());
            }
            Ok(KvCommand::ScriptDebug(args[2].clone()))
        }
        _ => Err(format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try SCRIPT HELP.",
            sub
        )),
    }
}

impl KvCommand {
    pub fn from_args(args: &[Vec<u8>]) -> Result<KvCommand, String> {
        // Redis script commands have custom numeric option errors; arity is
        // still checked first against the Redis 8.0 metadata table.
        let (full, _arity) = validate_meta(args)?;
        let name = full.split('|').next().unwrap_or("").to_string();
        match name.as_str() {
            "QUIT" => Ok(KvCommand::Quit),
            "EVAL" => parse_eval_args(args, "eval", false, false),
            "EVAL_RO" => parse_eval_args(args, "eval_ro", false, true),
            "EVALSHA" => parse_eval_args(args, "evalsha", true, false),
            "EVALSHA_RO" => parse_eval_args(args, "evalsha_ro", true, true),
            "SCRIPT" => parse_script_args(args),
            _ => Ok(KvCommand::Data {
                name: name.to_ascii_uppercase(),
                args: args[1..].to_vec(),
            }),
        }
    }

    pub fn opcode(&self) -> KvOpcode {
        match self {
            KvCommand::Data { .. } => KvOpcode::Data,
            KvCommand::Quit => KvOpcode::Quit,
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
            KvCommand::Data { args, .. } => 1 + args.len(),
            KvCommand::Quit => 1,
            KvCommand::Eval { keys, args, .. } | KvCommand::EvalSha { keys, args, .. } => {
                3 + keys.len() + args.len()
            }
            KvCommand::ScriptLoad(_) | KvCommand::ScriptDebug(_) => 3,
            KvCommand::ScriptExists(s) => 2 + s.len(),
            KvCommand::ScriptFlush | KvCommand::ScriptKill => 1,
        }
    }

    pub fn shape_key(&self) -> String {
        match self {
            KvCommand::Data { name, args } => { let _ = name; format!("data:{}", args.len()) }
            other => format!("{:?}:{}", other.opcode(), other.arity()),
        }
    }
}

fn put_u32(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}
fn get_u32(data: &[u8], pos: &mut usize) -> Result<usize, MysqlError> {
    if *pos + 4 > data.len() {
        return Err(corrupt());
    }
    let mut a = [0u8; 4];
    a.copy_from_slice(&data[*pos..*pos + 4]);
    *pos += 4;
    Ok(u32::from_le_bytes(a) as usize)
}
fn put_u64(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_le_bytes());
}
fn get_u64(data: &[u8], pos: &mut usize) -> Result<u64, MysqlError> {
    if *pos + 8 > data.len() {
        return Err(corrupt());
    }
    let mut a = [0u8; 8];
    a.copy_from_slice(&data[*pos..*pos + 8]);
    *pos += 8;
    Ok(u64::from_le_bytes(a))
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
    let b = data[*pos..*pos + len].to_vec();
    *pos += len;
    Ok(b)
}
fn put_opt_exp(out: &mut Vec<u8>, exp: Option<i64>) {
    match exp {
        Some(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        None => out.push(0),
    }
}
fn get_opt_exp(data: &[u8], pos: &mut usize) -> Result<Option<i64>, MysqlError> {
    if *pos >= data.len() {
        return Err(corrupt());
    }
    let tag = data[*pos];
    *pos += 1;
    if tag == 0 {
        Ok(None)
    } else if *pos + 8 > data.len() {
        Err(corrupt())
    } else {
        let mut a = [0u8; 8];
        a.copy_from_slice(&data[*pos..*pos + 8]);
        *pos += 8;
        Ok(Some(i64::from_le_bytes(a)))
    }
}
fn put_id(out: &mut Vec<u8>, id: (u64, u64)) {
    put_u64(out, id.0);
    put_u64(out, id.1);
}
fn get_id(data: &[u8], pos: &mut usize) -> Result<(u64, u64), MysqlError> {
    Ok((get_u64(data, pos)?, get_u64(data, pos)?))
}
fn corrupt() -> MysqlError {
    MysqlError::new(1105, "HY000", "ERR corrupted kv value")
}

pub fn encode_value(v: &KvValue) -> Vec<u8> {
    let mut out = Vec::new();
    match v {
        KvValue::Str(s) => {
            out.push(0);
            put_bytes(&mut out, s);
        }
        KvValue::Hash(h) => {
            out.push(1);
            put_u32(&mut out, h.len());
            for f in h {
                put_bytes(&mut out, &f.field);
                put_bytes(&mut out, &f.value);
                put_opt_exp(&mut out, f.expire_at_ms);
            }
        }
        KvValue::Set(s) => {
            out.push(2);
            put_u32(&mut out, s.len());
            for m in s {
                put_bytes(&mut out, m);
            }
        }
        KvValue::List(l) => {
            out.push(3);
            put_u32(&mut out, l.len());
            for m in l {
                put_bytes(&mut out, m);
            }
        }
        KvValue::ZSet(z) => {
            out.push(4);
            put_u32(&mut out, z.len());
            for (m, score) in z {
                put_bytes(&mut out, m);
                out.extend_from_slice(&score.to_bits().to_le_bytes());
            }
        }
        KvValue::Stream(s) => {
            out.push(5);
            put_id(&mut out, s.last_id);
            put_u64(&mut out, s.entries_added);
            put_id(&mut out, s.max_deleted_entry_id);
            put_u32(&mut out, s.entries.len());
            for e in &s.entries {
                put_id(&mut out, e.id);
                put_u32(&mut out, e.fields.len());
                for (f, v) in &e.fields {
                    put_bytes(&mut out, f);
                    put_bytes(&mut out, v);
                }
            }
            put_u32(&mut out, s.groups.len());
            for g in &s.groups {
                put_bytes(&mut out, &g.name);
                put_id(&mut out, g.last_id);
                put_opt_exp(&mut out, g.entries_read.map(|n| n as i64));
                put_u32(&mut out, g.consumers.len());
                for c in &g.consumers {
                    put_bytes(&mut out, &c.name);
                    put_u64(&mut out, c.seen_time_ms);
                    put_u64(&mut out, c.active_time_ms.unwrap_or(u64::MAX));
                }
                put_u32(&mut out, g.pending.len());
                for p in &g.pending {
                    put_id(&mut out, p.id);
                    put_bytes(&mut out, &p.consumer);
                    put_u64(&mut out, p.delivery_time_ms);
                    put_u64(&mut out, p.delivery_count);
                }
            }
        }
        KvValue::Hll(h) => {
            out.push(6);
            put_bytes(&mut out, h);
        }
    }
    out
}

pub fn decode_value(data: &[u8]) -> SqlResult<KvValue> {
    if data.is_empty() {
        return Err(corrupt());
    }
    let tag = data[0];
    let mut pos = 1usize;
    match tag {
        0 => Ok(KvValue::Str(get_bytes(data, &mut pos)?)),
        1 => {
            let n = get_u32(data, &mut pos)?;
            if n > 10_000_000 {
                return Err(corrupt());
            }
            let mut h = Vec::with_capacity(n);
            for _ in 0..n {
                h.push(HashField {
                    field: get_bytes(data, &mut pos)?,
                    value: get_bytes(data, &mut pos)?,
                    expire_at_ms: get_opt_exp(data, &mut pos)?,
                });
            }
            Ok(KvValue::Hash(h))
        }
        2 => {
            let n = get_u32(data, &mut pos)?;
            let mut s = Vec::with_capacity(n);
            for _ in 0..n {
                s.push(get_bytes(data, &mut pos)?);
            }
            Ok(KvValue::Set(s))
        }
        3 => {
            let n = get_u32(data, &mut pos)?;
            let mut l = Vec::with_capacity(n);
            for _ in 0..n {
                l.push(get_bytes(data, &mut pos)?);
            }
            Ok(KvValue::List(l))
        }
        4 => {
            let n = get_u32(data, &mut pos)?;
            let mut z = Vec::with_capacity(n);
            for _ in 0..n {
                let m = get_bytes(data, &mut pos)?;
                if pos + 8 > data.len() {
                    return Err(corrupt());
                }
                let mut a = [0u8; 8];
                a.copy_from_slice(&data[pos..pos + 8]);
                pos += 8;
                z.push((m, f64::from_bits(u64::from_le_bytes(a))));
            }
            Ok(KvValue::ZSet(z))
        }
        5 => {
            let last_id = get_id(data, &mut pos)?;
            let entries_added = get_u64(data, &mut pos)?;
            let max_deleted_entry_id = get_id(data, &mut pos)?;
            let n = get_u32(data, &mut pos)?;
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let id = get_id(data, &mut pos)?;
                let nf = get_u32(data, &mut pos)?;
                let mut fields = Vec::with_capacity(nf);
                for _ in 0..nf {
                    fields.push((get_bytes(data, &mut pos)?, get_bytes(data, &mut pos)?));
                }
                entries.push(StreamEntry { id, fields });
            }
            let ng = get_u32(data, &mut pos)?;
            let mut groups = Vec::with_capacity(ng);
            for _ in 0..ng {
                let name = get_bytes(data, &mut pos)?;
                let gid = get_id(data, &mut pos)?;
                let entries_read = get_opt_exp(data, &mut pos)?.map(|n| n as u64);
                let nc = get_u32(data, &mut pos)?;
                let mut consumers = Vec::with_capacity(nc);
                for _ in 0..nc {
                    let name = get_bytes(data, &mut pos)?;
                    let seen_time_ms = get_u64(data, &mut pos)?;
                    let active = get_u64(data, &mut pos)?;
                    consumers.push(StreamConsumer {
                        name,
                        seen_time_ms,
                        active_time_ms: if active == u64::MAX { None } else { Some(active) },
                    });
                }
                let np = get_u32(data, &mut pos)?;
                let mut pending = Vec::with_capacity(np);
                for _ in 0..np {
                    pending.push(PendingEntry {
                        id: get_id(data, &mut pos)?,
                        consumer: get_bytes(data, &mut pos)?,
                        delivery_time_ms: get_u64(data, &mut pos)?,
                        delivery_count: get_u64(data, &mut pos)?,
                    });
                }
                groups.push(StreamGroup { name, last_id: gid, entries_read, consumers, pending });
            }
            Ok(KvValue::Stream(StreamData { entries, last_id, entries_added, max_deleted_entry_id, groups }))
        }
        6 => Ok(KvValue::Hll(get_bytes(data, &mut pos)?)),
        _ => Err(corrupt()),
    }
}

pub fn execute_kv(store: &mut dyn KvStore, cmd: &KvCommand) -> SqlResult<RespValue> {
    match cmd {
        KvCommand::Data { name, args } => crate::kv_data::execute_data(store, name, args),
        KvCommand::Quit => Ok(RespValue::ok()),
        KvCommand::ScriptLoad(_)
        | KvCommand::ScriptExists(_)
        | KvCommand::ScriptFlush
        | KvCommand::ScriptKill
        | KvCommand::ScriptDebug(_)
        | KvCommand::Eval { .. }
        | KvCommand::EvalSha { .. } => Err(MysqlError::new(
            1105,
            "HY000",
            "ERR script commands must be executed through the Redis script runtime",
        )),
    }
}

pub fn compile_kv_op(cmd: &KvCommand) -> IrOp {
    IrOp::Kv(cmd.opcode(), cmd.arity())
}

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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_value_codec_roundtrips_all_types() {
        let values = vec![
            KvValue::Str(vec![0, 1, 255]),
            KvValue::Hash(vec![
                HashField { field: b"f".to_vec(), value: b"v".to_vec(), expire_at_ms: Some(123) },
                HashField { field: b"g".to_vec(), value: b"w".to_vec(), expire_at_ms: None },
            ]),
            KvValue::Set(vec![b"a".to_vec(), b"b".to_vec()]),
            KvValue::List(vec![b"l1".to_vec(), vec![0, 9]]),
            KvValue::ZSet(vec![(b"m".to_vec(), 1.5), (b"n".to_vec(), f64::INFINITY)]),
            KvValue::Hll(vec![1, 2, 3, 4]),
            KvValue::Stream(StreamData {
                entries: vec![StreamEntry { id: (1, 2), fields: vec![(b"f".to_vec(), b"v".to_vec())] }],
                last_id: (1, 2),
                entries_added: 1,
                max_deleted_entry_id: (0, 0),
                groups: vec![StreamGroup {
                    name: b"g".to_vec(),
                    last_id: (1, 2),
                    entries_read: Some(1),
                    consumers: vec![StreamConsumer { name: b"c".to_vec(), seen_time_ms: 7, active_time_ms: None }],
                    pending: vec![PendingEntry { id: (1, 2), consumer: b"c".to_vec(), delivery_time_ms: 8, delivery_count: 2 }],
                }],
            }),
        ];
        for v in values {
            let enc = encode_value(&v);
            assert_eq!(decode_value(&enc).unwrap(), v);
        }
        assert!(decode_value(&[]).is_err());
    }
}
