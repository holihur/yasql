//! Redis 8.0 command metadata registry, arity/error handling and
//! connection/framework commands (HELLO, CLIENT, COMMAND, INFO, ...).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use yasql_ir::RespValue;
use yasql_storage_api::{KvStorage, Storage};

use crate::server::RedisConfig;

const COMMANDS_JSON: &str = include_str!("../../../tests/redis/commands_8.0_full.json");
const HELP_JSON: &str = include_str!("../../../tests/redis/help_8.0.json");

pub fn help_reply(key: &str) -> RespValue {
    static HELP: OnceLock<HashMap<String, RespValue>> = OnceLock::new();
    let map = HELP.get_or_init(|| {
        let root: serde_json::Value = serde_json::from_str(HELP_JSON).unwrap_or(serde_json::Value::Null);
        let mut out = HashMap::new();
        if let Some(obj) = root.as_object() {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let items: Vec<RespValue> = arr.iter().map(|x| RespValue::Simple(
                        x.as_str().unwrap_or("").to_string()
                    )).collect();
                    out.insert(k.to_ascii_lowercase(), RespValue::Array(Some(items)));
                }
            }
        }
        out
    });
    map.get(&key.to_ascii_lowercase()).cloned()
        .unwrap_or_else(|| RespValue::Array(Some(Vec::new())))
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub arity: i32,
    pub flags: &'static str,
    pub group: &'static str,
    pub acl: &'static str,
    pub first_key: i32,
    pub last_key: i32,
    pub step: i32,
    pub summary: &'static str,
    pub since: &'static str,
    pub complexity: &'static str,
}

impl CommandSpec {
    pub fn flag_list(&self) -> Vec<&'static str> {
        split_list(self.flags)
    }
    pub fn acl_list(&self) -> Vec<&'static str> {
        split_list(self.acl)
    }
}

fn split_list(s: &'static str) -> Vec<&'static str> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split(',').filter(|x| !x.is_empty()).collect()
    }
}

pub struct Registry {
    pub specs: Vec<CommandSpec>,
    by_name: HashMap<String, usize>,
    subcommands: HashMap<String, Vec<String>>,
    pub top_indices: Vec<usize>,
    pub command_reply: RespValue,
    pub docs_all: RespValue,
    pub docs_map: HashMap<String, RespValue>,
    pub list_reply: RespValue,
    pub list_names: Vec<String>,
    pub info_map: HashMap<String, RespValue>,
    pub acl_cats_reply: RespValue,
    pub acl_cat_map: HashMap<String, RespValue>,
}

impl Registry {
    pub fn lookup(&self, name: &str) -> Option<CommandSpec> {
        let key = name.to_ascii_uppercase();
        self.by_name.get(key.as_str()).map(|&i| self.specs[i])
    }
    pub fn has_subcommands(&self, top: &str) -> bool {
        self.subcommands.contains_key(top)
    }
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

pub fn registry() -> &'static Registry {
    REGISTRY.get_or_init(build_registry)
}

fn json_to_resp(v: &serde_json::Value) -> RespValue {
    let Some(arr) = v.as_array() else { return RespValue::Null };
    let tag = arr.first().and_then(|x| x.as_str()).unwrap_or("");
    let val = arr.get(1).unwrap_or(&serde_json::Value::Null);
    match tag {
        "+" => RespValue::Simple(val.as_str().unwrap_or("").to_string()),
        "-" => RespValue::Error(val.as_str().unwrap_or("").to_string()),
        ":" => RespValue::Integer(val.as_i64().unwrap_or(0)),
        "$" => {
            if val.is_null() { RespValue::Bulk(None) } else {
                RespValue::Bulk(Some(val.as_str().unwrap_or("").as_bytes().to_vec()))
            }
        }
        "*" => {
            if val.is_null() { RespValue::Array(None) } else {
                RespValue::Array(Some(val.as_array().map(|a| a.iter().map(json_to_resp).collect()).unwrap_or_default()))
            }
        }
        "~" => RespValue::Set(val.as_array().map(|a| a.iter().map(json_to_resp).collect()).unwrap_or_default()),
        "%" => {
            let mut pairs = Vec::new();
            if let Some(list) = val.as_array() {
                for p in list {
                    if let Some(pair) = p.as_array() {
                        if pair.len() >= 2 { pairs.push((json_to_resp(&pair[0]), json_to_resp(&pair[1]))); }
                    }
                }
            }
            RespValue::Map(pairs)
        }
        "," => RespValue::Double(val.as_f64().unwrap_or(0.0)),
        "#" => RespValue::Bool(val.as_bool().unwrap_or(false)),
        "_" => RespValue::Null,
        _ => RespValue::Null,
    }
}

fn resp_text(v: &RespValue) -> String {
    match v {
        RespValue::Bulk(Some(b)) => String::from_utf8_lossy(b).into_owned(),
        RespValue::Simple(s) => s.clone(),
        RespValue::Integer(i) => i.to_string(),
        _ => String::new(),
    }
}

fn resp_int(v: &RespValue) -> i64 {
    match v { RespValue::Integer(i) => *i, _ => 0 }
}

fn resp_simple_list(v: &RespValue) -> Vec<String> {
    let items: &[RespValue] = match v {
        RespValue::Set(items) | RespValue::Array(Some(items)) => items.as_slice(),
        _ => &[],
    };
    items.iter().filter_map(|x| match x {
        RespValue::Simple(s) => Some(s.clone()),
        RespValue::Bulk(Some(b)) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }).collect()
}

fn meta_map_get<'a>(m: &'a RespValue, key: &str) -> Option<&'a RespValue> {
    if let RespValue::Map(pairs) = m {
        pairs.iter().find(|(k, _)| resp_text(k).eq_ignore_ascii_case(key)).map(|(_, v)| v)
    } else { None }
}

fn collect_specs(reg: &mut Registry, entries: &[RespValue]) {
    for entry in entries {
        let RespValue::Array(Some(f)) = entry else { continue };
        let Some(name_b) = f.first() else { continue };
        let name_lower = resp_text(name_b).to_ascii_lowercase();
        let name_upper = name_lower.to_ascii_uppercase();
        let flags = resp_simple_list(f.get(2).unwrap_or(&RespValue::Null)).join(",");
        let acl = resp_simple_list(f.get(6).unwrap_or(&RespValue::Null)).join(",");
        let idx = reg.specs.len();
        let name_static: &'static str = Box::leak(name_upper.into_boxed_str());
        let flags_static: &'static str = Box::leak(flags.into_boxed_str());
        let acl_static: &'static str = Box::leak(acl.into_boxed_str());
        reg.specs.push(CommandSpec {
            name: name_static,
            arity: resp_int(f.get(1).unwrap_or(&RespValue::Null)) as i32,
            flags: flags_static,
            group: "",
            acl: acl_static,
            first_key: resp_int(f.get(3).unwrap_or(&RespValue::Null)) as i32,
            last_key: resp_int(f.get(4).unwrap_or(&RespValue::Null)) as i32,
            step: resp_int(f.get(5).unwrap_or(&RespValue::Null)) as i32,
            summary: "",
            since: "",
            complexity: "",
        });
        reg.by_name.insert(name_static.to_string(), idx);
        reg.info_map.insert(name_lower, entry.clone());
        if !name_static.contains('|') { reg.top_indices.push(idx); }
        if let Some(RespValue::Set(items) | RespValue::Array(Some(items))) = f.get(9) {
            collect_specs(reg, items);
        }
    }
}

fn build_registry() -> Registry {
    let meta: serde_json::Value = serde_json::from_str(COMMANDS_JSON).expect("embedded Redis 8 metadata JSON");
    let command_reply = json_to_resp(&meta["command"]);
    let docs_all = json_to_resp(&meta["command_docs_all"]);
    let list_reply = json_to_resp(&meta["command_list"]);
    let acl_cats_reply = json_to_resp(&meta["acl_cats"]);
    let mut docs_map = HashMap::new();
    if let Some(obj) = meta["command_docs"].as_object() {
        for (k, v) in obj { docs_map.insert(k.to_ascii_lowercase(), json_to_resp(v)); }
    }
    let mut acl_cat_map = HashMap::new();
    if let Some(obj) = meta["acl_cat_map"].as_object() {
        for (k, v) in obj { acl_cat_map.insert(k.to_ascii_lowercase(), json_to_resp(v)); }
    }
    let mut reg = Registry {
        specs: Vec::new(), by_name: HashMap::new(), subcommands: HashMap::new(),
        top_indices: Vec::new(), command_reply: command_reply.clone(), docs_all: docs_all.clone(),
        docs_map, list_reply: list_reply.clone(), list_names: Vec::new(), info_map: HashMap::new(),
        acl_cats_reply, acl_cat_map,
    };
    if let RespValue::Array(Some(entries)) = &command_reply { collect_specs(&mut reg, entries); }
    if let RespValue::Array(Some(items)) = &list_reply {
        for item in items {
            if let RespValue::Bulk(Some(b)) = item { reg.list_names.push(String::from_utf8_lossy(b).to_ascii_lowercase()); }
        }
    }
    for spec in &reg.specs {
        if let Some((top, sub)) = spec.name.split_once('|') {
            reg.subcommands.entry(top.to_string()).or_default().push(sub.to_string());
        }
    }
    reg
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub spec: CommandSpec,
    pub top: &'static str,
    pub sub: Option<&'static str>,
    pub display_lower: String,
}

pub fn resolve_command(args: &[Vec<u8>]) -> Result<Resolved, RespValue> {
    let orig = String::from_utf8_lossy(&args[0]);
    let top = orig.to_ascii_uppercase();
    let reg = registry();
    let Some(&top_idx) = reg.by_name.get(top.as_str()) else {
        let mut hint = String::new();
        for a in args.iter().skip(1).take(8) {
            hint.push_str(&format!("'{}' ", String::from_utf8_lossy(a)));
        }
        return Err(RespValue::Error(format!(
            "ERR unknown command '{}', with args beginning with: {}",
            orig, hint
        )));
    };
    if args.len() >= 2 && reg.has_subcommands(top.as_str()) {
        let sub_orig = String::from_utf8_lossy(&args[1]);
        let sub_upper = sub_orig.to_ascii_uppercase();
        let full = format!("{}|{}", top, sub_upper);
        if let Some(&idx) = reg.by_name.get(full.as_str()) {
            let spec = reg.specs[idx];
            return Ok(Resolved {
                spec,
                top: spec.name.split_once('|').map(|(t, _)| t).unwrap_or(spec.name),
                sub: spec.name.split_once('|').map(|(_, s)| s),
                display_lower: spec.name.to_ascii_lowercase(),
            });
        }
        // Containers reject unknown subcommands only after arity validation
        // for a bare container call (`CLIENT` -> wrong number of arguments).
        let top_spec = reg.specs[top_idx];
        if args.len() >= 2 && validate_arity(top_spec, args.len()).is_ok() {
            return Err(RespValue::Error(format!(
                "ERR unknown subcommand '{}'. Try {} HELP.",
                sub_orig, top
            )));
        }
    }
    let spec = reg.specs[top_idx];
    Ok(Resolved {
        spec,
        top: spec.name,
        sub: None,
        display_lower: spec.name.to_ascii_lowercase(),
    })
}

pub fn validate_arity(spec: CommandSpec, argc: usize) -> Result<(), RespValue> {
    let ok = if spec.arity > 0 {
        argc == spec.arity as usize
    } else if spec.arity < 0 {
        argc >= (-spec.arity) as usize
    } else {
        true
    };
    if ok {
        Ok(())
    } else {
        Err(RespValue::Error(format!(
            "ERR wrong number of arguments for '{}' command",
            spec.name.to_ascii_lowercase()
        )))
    }
}

pub struct WatchEntry {
    pub db: u32,
    pub key: Vec<u8>,
    pub snapshot: Option<(Vec<u8>, Option<i64>)>,
    pub version: crate::watch::WatchVersion,
}

pub struct ConnState {
    pub id: u64,
    pub proto: u8,
    pub db: u32,
    pub name: Option<Vec<u8>>,
    pub lib_name: Option<String>,
    pub lib_ver: Option<String>,
    pub authenticated: bool,
    pub user: String,
    pub tracking: bool,
    pub tracking_mode: u8,
    pub tracking_bcast: bool,
    pub tracking_noloop: bool,
    pub tracked_keys: HashSet<Vec<u8>>,
    pub tracking_redirect: i64,
    pub tracking_prefixes: Vec<Vec<u8>>,
    pub tracking_caching: Option<bool>,
    pub reply_mode: u8,
    pub suppress_current_reply: bool,
    pub skip_next_reply: bool,
    pub no_evict: bool,
    pub no_touch: bool,
    pub created: Instant,
    pub last_cmd: String,
    pub last_interaction: Instant,
    pub addr: String,
    pub laddr: String,
    pub multi: Option<Vec<Vec<Vec<u8>>>>,
    pub multi_error: bool,
    pub watch: Vec<WatchEntry>,
}

impl ConnState {
    pub fn new(id: u64, password: &str, addr: String, laddr: String) -> ConnState {
        let now = Instant::now();
        ConnState {
            id,
            proto: 2,
            db: 0,
            name: None,
            lib_name: None,
            lib_ver: None,
            authenticated: password.is_empty(),
            user: "default".to_string(),
            tracking: false,
            tracking_mode: 0,
            tracking_bcast: false,
            tracking_noloop: false,
            tracked_keys: HashSet::new(),
            tracking_redirect: -1,
            tracking_prefixes: Vec::new(),
            tracking_caching: None,
            reply_mode: 0,
            suppress_current_reply: false,
            skip_next_reply: false,
            no_evict: false,
            no_touch: false,
            created: now,
            last_cmd: String::new(),
            last_interaction: now,
            addr,
            laddr,
            multi: None,
            multi_error: false,
            watch: Vec::new(),
        }
    }
}

fn bulk_str(s: impl AsRef<[u8]>) -> RespValue {
    RespValue::Bulk(Some(s.as_ref().to_vec()))
}
fn simple(s: impl Into<String>) -> RespValue {
    RespValue::Simple(s.into())
}
fn err(s: impl Into<String>) -> RespValue {
    RespValue::Error(s.into())
}

fn parse_i64_arg(bytes: &[u8]) -> Result<i64, RespValue> {
    let s = std::str::from_utf8(bytes).map_err(|_| err("ERR value is not an integer or out of range"))?;
    let b = s.as_bytes();
    if b.is_empty() { return Err(err("ERR value is not an integer or out of range")); }
    let (neg, digits) = if b[0] == b'-' { (true, &b[1..]) } else { (false, b) };
    if digits.is_empty() || !digits.iter().all(|c| c.is_ascii_digit()) {
        return Err(err("ERR value is not an integer or out of range"));
    }
    if digits.len() > 1 && digits[0] == b'0' {
        return Err(err("ERR value is not an integer or out of range"));
    }
    let v: i64 = s.parse().map_err(|_| err("ERR value is not an integer or out of range"))?;
    if neg && v == 0 { return Err(err("ERR value is not an integer or out of range")); }
    Ok(v)
}

#[derive(Debug, Clone, Default)]
struct AclSelector {
    commands: String,
    keys: String,
    channels: String,
}

#[derive(Debug, Clone)]
struct AclUser {
    enabled: bool,
    nopass: bool,
    sanitize_payload: bool,
    passwords: Vec<String>,
    commands: String,
    keys: String,
    channels: String,
    selectors: Vec<AclSelector>,
}

impl AclUser {
    fn new() -> AclUser {
        AclUser {
            enabled: false,
            nopass: false,
            sanitize_payload: true,
            passwords: Vec::new(),
            commands: "-@all".to_string(),
            keys: String::new(),
            channels: String::new(),
            selectors: Vec::new(),
        }
    }
}

fn acl_users() -> &'static std::sync::Mutex<HashMap<String, AclUser>> {
    static USERS: OnceLock<std::sync::Mutex<HashMap<String, AclUser>>> = OnceLock::new();
    USERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn acl_get_user(name: &str) -> Option<AclUser> {
    if name.eq_ignore_ascii_case("default") {
        return Some(AclUser {
            enabled: true,
            nopass: true,
            sanitize_payload: true,
            passwords: Vec::new(),
            commands: "+@all".to_string(),
            keys: "~*".to_string(),
            channels: "&*".to_string(),
            selectors: Vec::new(),
        });
    }
    acl_users()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .cloned()
}

fn authenticate(state: &mut ConnState, config_pass: &str, username: Option<&[u8]>, pass: &[u8]) -> Result<(), RespValue> {
    let user_name = username
        .map(|u| String::from_utf8_lossy(u).into_owned())
        .unwrap_or_else(|| "default".to_string());
    if user_name == "default" && username.is_some() {
        if let Some(user) = acl_get_user("default") {
            if user.enabled && user.nopass {
                state.authenticated = true;
                state.user = "default".to_string();
                return Ok(());
            }
        }
    }
    if user_name != "default" {
        let Some(user) = acl_get_user(&user_name) else {
            return Err(err("WRONGPASS invalid username-password pair or user is disabled."));
        };
        if !user.enabled {
            return Err(err("WRONGPASS invalid username-password pair or user is disabled."));
        }
        let hash = yasql_ir::sha256_hex(pass);
        let ok = user.nopass || user.passwords.iter().any(|p| p.eq_ignore_ascii_case(&hash));
        if ok {
            state.authenticated = true;
            state.user = user_name;
            return Ok(());
        }
        return Err(err("WRONGPASS invalid username-password pair or user is disabled."));
    }
    if config_pass.is_empty() {
        return Err(err(
            "ERR AUTH <password> called without any password configured for the default user. Are you sure your configuration is correct?",
        ));
    }
    if pass == config_pass.as_bytes() {
        state.authenticated = true;
        state.user = user_name;
        Ok(())
    } else {
        Err(err("WRONGPASS invalid username-password pair or user is disabled."))
    }
}

fn hello_reply(state: &ConnState) -> RespValue {
    RespValue::Map(vec![
        (bulk_str("server"), bulk_str("redis")),
        (bulk_str("version"), bulk_str("8.0.0")),
        (bulk_str("proto"), RespValue::Integer(state.proto as i64)),
        (bulk_str("id"), RespValue::Integer(state.id as i64)),
        (bulk_str("mode"), bulk_str("standalone")),
        (bulk_str("role"), bulk_str("master")),
        (bulk_str("modules"), RespValue::Array(Some(Vec::new()))),
    ])
}

fn handle_hello(args: &[Vec<u8>], state: &mut ConnState, cfg: &RedisConfig) -> RespValue {
    if !state.authenticated && cfg.password.is_empty() {
        state.authenticated = true;
    }
    let mut i = 1usize;
    if i < args.len() {
        let proto = match parse_i64_arg(&args[i]) {
            Ok(p) => p,
            Err(_) => return err("ERR Protocol version is not an integer or out of range"),
        };
        if proto != 2 && proto != 3 {
            return err("NOPROTO unsupported protocol version");
        }
        i += 1;
        let mut auth: Option<(Option<Vec<u8>>, Vec<u8>)> = None;
        let mut setname: Option<Vec<u8>> = None;
        while i < args.len() {
            let raw_opt = String::from_utf8_lossy(&args[i]).into_owned();
            let opt = raw_opt.to_ascii_uppercase();
            match opt.as_str() {
                "AUTH" => {
                    if i + 2 >= args.len() {
                        return err("ERR Syntax error in HELLO option 'AUTH'");
                    }
                    auth = Some((Some(args[i + 1].clone()), args[i + 2].clone()));
                    i += 3;
                }
                "SETNAME" => {
                    if i + 1 >= args.len() {
                        return err("ERR Syntax error in HELLO option 'SETNAME'");
                    }
                    setname = Some(args[i + 1].clone());
                    i += 2;
                }
                _ => return err(format!("ERR Syntax error in HELLO option '{}'", raw_opt)),
            }
        }
        if !state.authenticated && auth.is_none() && !cfg.password.is_empty() {
            return err("NOAUTH HELLO must be called with the client already authenticated, otherwise the HELLO <proto> AUTH <user> <pass> option can be used to authenticate the client and select the RESP protocol version at the same time");
        }
        if let Some((user, pass)) = auth {
            if let Err(e) = authenticate(state, &cfg.password, user.as_deref(), &pass) {
                return e;
            }
        }
        if let Some(name) = setname {
            if name.contains(&b' ') || name.contains(&b'\n') || name.contains(&b'\r') {
                return err("ERR Client names cannot contain spaces, newlines or special characters.");
            }
            state.name = if name.is_empty() { None } else { Some(name) };
        }
        state.proto = proto as u8;
    }
    hello_reply(state)
}

pub(crate) fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            b'*' => {
                if p.len() == 1 {
                    return true;
                }
                (0..=t.len()).any(|i| go(&p[1..], &t[i..]))
            }
            b'?' => !t.is_empty() && go(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0].eq_ignore_ascii_case(&c) && go(&p[1..], &t[1..]),
        }
    }
    go(pattern, text)
}

struct ClientReg {
    line: String,
    stream: Option<Arc<Mutex<TcpStream>>>,
    proto: u8,
    tracking: bool,
    bcast: bool,
    noloop: bool,
    prefixes: Vec<Vec<u8>>,
    tracked_keys: HashSet<Vec<u8>>,
    redirect: i64,
    user: String,
    addr: String,
    laddr: String,
    created: Instant,
}
fn clients() -> &'static Mutex<HashMap<u64, ClientReg>> {
    static CLIENTS: OnceLock<Mutex<HashMap<u64, ClientReg>>> = OnceLock::new();
    CLIENTS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn client_reg(state: &ConnState, stream: Option<Arc<Mutex<TcpStream>>>) -> ClientReg {
    ClientReg {
        line: client_line(state),
        stream,
        proto: state.proto,
        tracking: state.tracking,
        bcast: state.tracking_bcast,
        noloop: state.tracking_noloop,
        prefixes: state.tracking_prefixes.clone(),
        tracked_keys: state.tracked_keys.clone(),
        redirect: state.tracking_redirect,
        user: state.user.clone(),
        addr: state.addr.clone(),
        laddr: state.laddr.clone(),
        created: state.created,
    }
}
pub fn client_opened(state: &ConnState, stream: Option<Arc<Mutex<TcpStream>>>) {
    clients().lock().unwrap_or_else(|e| e.into_inner())
        .insert(state.id, client_reg(state, stream));
}
pub fn client_sync(state: &ConnState) {
    if let Some(e) = clients().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&state.id) {
        e.line = client_line(state);
        e.proto = state.proto;
        e.tracking = state.tracking;
        e.bcast = state.tracking_bcast;
        e.noloop = state.tracking_noloop;
        e.prefixes = state.tracking_prefixes.clone();
        e.tracked_keys = state.tracked_keys.clone();
        e.redirect = state.tracking_redirect;
        e.user = state.user.clone();
        e.addr = state.addr.clone();
        e.laddr = state.laddr.clone();
    }
}
pub fn client_closed(id: u64) {
    clients().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}
fn client_exists(id: u64) -> bool {
    clients().lock().unwrap_or_else(|e| e.into_inner()).contains_key(&id)
}
fn client_kill(id: u64) -> bool {
    let reg = {
        let mut reg = clients().lock().unwrap_or_else(|e| e.into_inner());
        reg.remove(&id)
    };
    let Some(reg) = reg else { return false; };
    if let Some(stream) = reg.stream {
        if let Ok(s) = stream.lock() { let _ = s.shutdown(Shutdown::Both); }
    }
    true
}
fn command_keys_for(args: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut wrapped = Vec::with_capacity(args.len() + 2);
    wrapped.push(b"COMMAND".to_vec());
    wrapped.push(b"GETKEYS".to_vec());
    wrapped.extend_from_slice(args);
    match command_get_keys(&wrapped, false) {
        RespValue::Array(Some(items)) => items.into_iter().filter_map(|x| match x { RespValue::Bulk(Some(b)) => Some(b), _ => None }).collect(),
        _ => Vec::new(),
    }
}
pub fn touch_command_keys(db: u32, args: &[Vec<u8>]) {
    if args.len() >= 2 && args[0].eq_ignore_ascii_case(b"OBJECT")
        && (args[1].eq_ignore_ascii_case(b"IDLETIME") || args[1].eq_ignore_ascii_case(b"FREQ"))
    {
        return;
    }
    for k in command_keys_for(args) { yasql_ir::touch_key(db, &k); }
}
pub fn track_read_command(state: &mut ConnState, resolved: &Resolved, args: &[Vec<u8>]) {
    if !state.tracking || state.tracking_bcast { return; }
    let flags = resolved.spec.flag_list();
    if !flags.iter().any(|f| f.eq_ignore_ascii_case("readonly")) { return; }
    let allowed = match state.tracking_mode {
        1 => state.tracking_caching == Some(true),
        2 => state.tracking_caching != Some(false),
        _ => true,
    };
    if !allowed { return; }
    let mut changed = false;
    for k in command_keys_for(args) {
        if state.tracked_keys.insert(k) { changed = true; }
    }
    if changed { client_sync(state); }
}
type TrackingDelivery = (Arc<Mutex<TcpStream>>, u8, Vec<Vec<u8>>);
pub fn notify_tracking(modifier_id: u64, args: &[Vec<u8>]) {
    let keys = command_keys_for(args);
    let top = args.first().map(|a| String::from_utf8_lossy(a).to_ascii_uppercase()).unwrap_or_default();
    if keys.is_empty() {
        if top == "FLUSHDB" || top == "FLUSHALL" {
            let mut deliveries: Vec<(Arc<Mutex<TcpStream>>, u8)> = Vec::new();
            let mut reg = clients().lock().unwrap_or_else(|e| e.into_inner());
            for (id, c) in reg.iter_mut() {
                if !c.tracking { continue; }
                c.tracked_keys.clear();
                if !c.bcast { continue; }
                if c.noloop && modifier_id == *id { continue; }
                if c.proto < 3 { continue; }
                if let Some(stream) = &c.stream { deliveries.push((stream.clone(), c.proto)); }
            }
            drop(reg);
            for (stream, proto) in deliveries {
                let msg = RespValue::Push(vec![
                    RespValue::Bulk(Some(b"invalidate".to_vec())),
                    RespValue::Null,
                ]);
                let mut out = Vec::new();
                crate::resp::encode_reply_proto(&msg, proto, &mut out);
                if let Ok(mut s) = stream.lock() { let _ = s.write_all(&out); let _ = s.flush(); }
            }
        }
        return;
    }
    let mut deliveries: Vec<TrackingDelivery> = Vec::new();
    {
        let mut reg = clients().lock().unwrap_or_else(|e| e.into_inner());
        for (id, c) in reg.iter_mut() {
            if !c.tracking { continue; }
            let mut matched: Vec<Vec<u8>> = Vec::new();
            if c.bcast {
                for k in &keys {
                    if c.prefixes.is_empty() || c.prefixes.iter().any(|p| k.starts_with(p.as_slice())) {
                        matched.push(k.clone());
                    }
                }
            } else {
                for k in &keys {
                    if c.tracked_keys.remove(k) { matched.push(k.clone()); }
                }
            }
            if matched.is_empty() { continue; }
            if c.noloop && *id == modifier_id { continue; }
            if c.proto < 3 { continue; }
            if let Some(stream) = &c.stream {
                deliveries.push((stream.clone(), c.proto, matched));
            }
        }
    }
    for (stream, proto, matched) in deliveries {
        let msg = RespValue::Push(vec![
            RespValue::Bulk(Some(b"invalidate".to_vec())),
            RespValue::Array(Some(matched.into_iter().map(|k| RespValue::Bulk(Some(k))).collect())),
        ]);
        let mut out = Vec::new();
        crate::resp::encode_reply_proto(&msg, proto, &mut out);
        if let Ok(mut s) = stream.lock() {
            let _ = s.write_all(&out);
            let _ = s.flush();
        }
    }
}
fn pause_state() -> &'static Mutex<Option<(Instant, bool)>> {
    static PAUSE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    PAUSE.get_or_init(|| Mutex::new(None))
}
pub fn set_pause_ms(ms: u64, all: bool) {
    *pause_state().lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now() + Duration::from_millis(ms), all));
}
pub fn clear_pause() {
    *pause_state().lock().unwrap_or_else(|e| e.into_inner()) = None;
}
pub fn wait_if_paused(is_write: bool) {
    loop {
        let cur = *pause_state().lock().unwrap_or_else(|e| e.into_inner());
        let Some((until, all)) = cur else { return; };
        if !(all || is_write) { return; }
        let now = Instant::now();
        if now >= until {
            let mut g = pause_state().lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*g, Some((u, _)) if u <= Instant::now()) { *g = None; }
            return;
        }
        std::thread::sleep((until - now).min(Duration::from_millis(10)));
    }
}

struct SlowEntry { id: u64, ts: i64, dur: i64, argv: Vec<Vec<u8>>, addr: String, name: Vec<u8> }
fn slowlog_state() -> &'static Mutex<(u64, VecDeque<SlowEntry>)> {
    static LOG: OnceLock<Mutex<(u64, VecDeque<SlowEntry>)>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new((0, VecDeque::new())))
}
pub fn slowlog_record(dur: i64, argv: &[Vec<u8>], addr: &str, name: Option<&[u8]>) {
    let threshold = crate::config::get("slowlog-log-slower-than").and_then(|s| s.parse::<i64>().ok()).unwrap_or(10_000);
    if threshold < 0 || dur < threshold { return; }
    let maxlen = crate::config::get("slowlog-max-len").and_then(|s| s.parse::<usize>().ok()).unwrap_or(128).max(1);
    let mut st = slowlog_state().lock().unwrap_or_else(|e| e.into_inner());
    st.0 += 1;
    let id = st.0;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    st.1.push_front(SlowEntry { id, ts, dur, argv: argv.to_vec(), addr: addr.to_string(), name: name.unwrap_or(b"").to_vec() });
    while st.1.len() > maxlen { st.1.pop_back(); }
}

fn client_line(state: &ConnState) -> String {
    let name = state.name.as_ref().map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default();
    format!(
        "id={} addr={} laddr={} fd=-1 name={} age={} idle={} flags=N db={} sub=0 psub=0 ssub=0 multi=-1 watch={} qbuf=0 qbuf-free=0 argv-mem=0 multi-mem=0 rbs=16384 rbp=0 obl=0 oll=0 omem=0 tot-mem=0 events=r cmd={} user={} redir=-1 resp={} lib-name={} lib-ver={} io-thread=0",
        state.id,
        state.addr,
        state.laddr,
        name,
        state.created.elapsed().as_secs(),
        state.last_interaction.elapsed().as_secs(),
        state.db,
        state.watch.len(),
        state.last_cmd,
        state.user,
        state.proto,
        state.lib_name.as_deref().unwrap_or(""),
        state.lib_ver.as_deref().unwrap_or(""),
    )
}

fn handle_client(args: &[Vec<u8>], state: &mut ConnState, resolved: &Resolved) -> RespValue {
    let Some(sub) = resolved.sub else {
        return err("ERR wrong number of arguments for 'client' command");
    };
    match sub {
        "ID" => RespValue::Integer(state.id as i64),
        "GETNAME" => match &state.name {
            Some(name) => bulk_str(name),
            None => RespValue::Bulk(None),
        },
        "SETNAME" => {
            let name = &args[2];
            if name.iter().any(|b| matches!(b, b' ' | b'\n' | b'\r')) {
                return err("ERR Client names cannot contain spaces, newlines or special characters.");
            }
            state.name = if name.is_empty() { None } else { Some(name.clone()) };
            simple("OK")
        }
        "SETINFO" => {
            let attr = String::from_utf8_lossy(&args[2]).to_ascii_uppercase();
            let value = String::from_utf8_lossy(&args[3]).into_owned();
            match attr.as_str() {
                "LIB-NAME" => state.lib_name = Some(value),
                "LIB-VER" => state.lib_ver = Some(value),
                _ => return err(format!("ERR Unrecognized option '{}'", attr)),
            }
            simple("OK")
        }
        "INFO" => RespValue::Verbatim("txt".into(), client_line(state).into_bytes()),
        "LIST" => {
            let mut type_filter: Option<String> = None;
            let mut id_filter: Option<HashSet<u64>> = None;
            let mut i = 2usize;
            while i < args.len() {
                match String::from_utf8_lossy(&args[i]).to_ascii_uppercase().as_str() {
                    "TYPE" => {
                        if i + 1 >= args.len() || type_filter.is_some() { return err("ERR syntax error"); }
                        let raw = String::from_utf8_lossy(&args[i + 1]).into_owned();
                        let t = raw.to_ascii_lowercase();
                        if !matches!(t.as_str(), "normal" | "master" | "replica" | "pubsub") {
                            return err(format!("ERR Unknown client type '{}'", raw));
                        }
                        type_filter = Some(t);
                        i += 2;
                    }
                    "ID" => {
                        i += 1;
                        if i >= args.len() { return err("ERR syntax error"); }
                        let mut ids = HashSet::new();
                        while i < args.len() {
                            let raw = String::from_utf8_lossy(&args[i]).into_owned();
                            match raw.parse::<i64>() {
                                Ok(v) if v.to_string() == raw => { if v > 0 { ids.insert(v as u64); } i += 1; }
                                Ok(_) => { i += 1; }
                                Err(_) => return err("ERR Invalid client ID"),
                            }
                        }
                        id_filter = Some(ids);
                    }
                    _ => return err("ERR syntax error"),
                }
            }
            if type_filter.is_some() && id_filter.is_some() {
                return err("ERR syntax error");
            }
            let fresh = client_reg(state, None);
            let mut reg = clients().lock().unwrap_or_else(|e| e.into_inner());
            if let std::collections::hash_map::Entry::Vacant(e) = reg.entry(state.id) {
                e.insert(fresh);
            } else if let Some(e) = reg.get_mut(&state.id) { e.line = client_line(state); }
            let mut lines: Vec<(u64, String)> = reg.iter().filter_map(|(id, e)| {
                if let Some(ids) = &id_filter {
                    if !ids.contains(id) { return None; }
                }
                if let Some(t) = &type_filter {
                    let sub = crate::pubsub::global().subscription_count(*id) > 0;
                    let keep = match t.as_str() {
                        "normal" => !sub,
                        "pubsub" => sub,
                        "master" | "replica" => false,
                        _ => false,
                    };
                    if !keep { return None; }
                }
                Some((*id, e.line.clone()))
            }).collect();
            drop(reg);
            lines.sort_by_key(|x| x.0);
            let joined = if lines.is_empty() { String::new() } else {
                format!("{}\n", lines.into_iter().map(|x| x.1).collect::<Vec<_>>().join("\n"))
            };
            RespValue::Verbatim("txt".into(), joined.into_bytes())
        }
        "GETREDIR" => RespValue::Integer(if state.tracking { state.tracking_redirect } else { -1 }),
        "KILL" => {
            if args.len() < 3 { return err("ERR wrong number of arguments for 'client|kill' command"); }
            if args.len() == 3 {
                let addr = String::from_utf8_lossy(&args[2]).into_owned();
                if !addr.contains(':') { return err("ERR No such client"); }
                let ids: Vec<u64> = {
                    let reg = clients().lock().unwrap_or_else(|e| e.into_inner());
                    reg.iter().filter(|(_, c)| c.addr == addr && !c.laddr.is_empty()).map(|(id, _)| *id).collect()
                };
                let mut n = 0i64;
                for id in ids { if client_kill(id) { n += 1; } }
                return RespValue::Integer(n);
            }
            let mut id_filter: Option<u64> = None;
            let mut type_filter: Option<String> = None;
            let mut user_filter: Option<String> = None;
            let mut addr_filter: Option<String> = None;
            let mut laddr_filter: Option<String> = None;
            let mut skipme = true;
            let mut maxage: Option<u64> = None;
            let mut i = 2usize;
            while i < args.len() {
                if i + 1 >= args.len() { return err("ERR syntax error"); }
                let opt = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
                let val = String::from_utf8_lossy(&args[i + 1]).into_owned();
                match opt.as_str() {
                    "ID" => {
                        let v = val.parse::<u64>().ok().filter(|v| *v > 0);
                        if let Some(v) = v { id_filter = Some(v); } else { return err("ERR client-id should be greater than 0"); }
                    }
                    "TYPE" => {
                        let t = val.to_ascii_lowercase();
                        if !matches!(t.as_str(), "normal" | "master" | "replica" | "pubsub") {
                            return err(format!("ERR Unknown client type '{}'", val));
                        }
                        type_filter = Some(t);
                    }
                    "USER" => user_filter = Some(val),
                    "ADDR" => addr_filter = Some(val),
                    "LADDR" => laddr_filter = Some(val),
                    "SKIPME" => {
                        let v = val.to_ascii_lowercase();
                        if v == "yes" { skipme = true; }
                        else if v == "no" { skipme = false; }
                        else { return err("ERR syntax error"); }
                    }
                    "MAXAGE" => {
                        let v = match val.parse::<u64>() {
                            Ok(v) => v,
                            Err(_) => return err("ERR maxage is not an integer or out of range"),
                        };
                        maxage = Some(v);
                    }
                    _ => return err("ERR syntax error"),
                }
                i += 2;
            }
            let now = Instant::now();
            let mut ids: Vec<u64> = Vec::new();
            {
                let reg = clients().lock().unwrap_or_else(|e| e.into_inner());
                for (id, c) in reg.iter() {
                    if let Some(v) = id_filter { if *id != v { continue; } }
                    if let Some(t) = &type_filter {
                        let is_pubsub = crate::pubsub::global().subscription_count(*id) > 0;
                        let ok = match t.as_str() {
                            "normal" => !is_pubsub,
                            "pubsub" => is_pubsub,
                            _ => false,
                        };
                        if !ok { continue; }
                    }
                    if let Some(u) = &user_filter { if &c.user != u { continue; } }
                    if let Some(a) = &addr_filter { if &c.addr != a { continue; } }
                    if let Some(l) = &laddr_filter { if &c.laddr != l { continue; } }
                    if skipme && *id == state.id { continue; }
                    if let Some(m) = maxage {
                        if now.duration_since(c.created).as_secs() < m { continue; }
                    }
                    ids.push(*id);
                }
            }
            let mut n = 0i64;
            for id in ids { if client_kill(id) { n += 1; } }
            RespValue::Integer(n)
        }
        "REPLY" => {
            if args.len() != 3 {
                return err("ERR syntax error");
            }
            match String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str() {
                "ON" => { state.reply_mode = 0; simple("OK") }
                "OFF" => { state.reply_mode = 1; state.suppress_current_reply = false; simple("OK") }
                "SKIP" => {
                    state.suppress_current_reply = true;
                    state.skip_next_reply = true;
                    simple("OK")
                }
                _ => err("ERR syntax error"),
            }
        }
        "TRACKING" => {
            if args.len() < 3 {
                return err("ERR syntax error");
            }
            let on = String::from_utf8_lossy(&args[2]).to_ascii_uppercase();
            if !matches!(on.as_str(), "ON" | "OFF") { return err("ERR syntax error"); }
            let mut mode = 0u8;
            let mut optin_seen = false;
            let mut optout_seen = false;
            let mut redirect: Option<u64> = None;
            let mut prefixes: Vec<Vec<u8>> = Vec::new();
            let mut bcast = false;
            let mut noloop = false;
            let mut i = 3usize;
            while i < args.len() {
                match String::from_utf8_lossy(&args[i]).to_ascii_uppercase().as_str() {
                    "OPTIN" => { mode = 1; optin_seen = true; i += 1; }
                    "OPTOUT" => { mode = 2; optout_seen = true; i += 1; }
                    "BCAST" => { bcast = true; i += 1; }
                    "NOLOOP" => { noloop = true; i += 1; }
                    "REDIRECT" => {
                        if i + 1 >= args.len() { return err("ERR syntax error"); }
                        let raw = String::from_utf8_lossy(&args[i + 1]);
                        let id = raw.parse::<u64>().ok().filter(|v| *v > 0);
                        redirect = Some(id.unwrap_or(0));
                        i += 2;
                    }
                    "PREFIX" => {
                        if i + 1 >= args.len() { return err("ERR syntax error"); }
                        prefixes.push(args[i + 1].clone());
                        i += 2;
                    }
                    _ => return err("ERR syntax error"),
                }
            }
            if optin_seen && optout_seen {
                return err("ERR You can't specify both OPTIN mode and OPTOUT mode");
            }
            match on.as_str() {
                "ON" => {
                    if !prefixes.is_empty() && !bcast {
                        return err("ERR PREFIX option requires BCAST mode to be enabled");
                    }
                    if state.tracking && state.tracking_bcast != bcast {
                        return err("ERR You can't switch BCAST mode on/off before disabling tracking for this client, and then re-enabling it with a different mode.");
                    }
                    if state.tracking && state.tracking_mode != 0 && mode != 0 && state.tracking_mode != mode {
                        return err("ERR You can't switch OPTIN/OPTOUT mode before disabling tracking for this client, and then re-enabling it with a different mode.");
                    }
                    if let Some(id) = redirect {
                        if id == 0 || !client_exists(id) {
                            return err("ERR The client ID you want redirect to does not exist");
                        }
                        state.tracking_redirect = id as i64;
                    } else {
                        state.tracking_redirect = 0;
                    }
                    state.tracking = true;
                    state.tracking_mode = mode;
                    state.tracking_bcast = bcast;
                    state.tracking_noloop = noloop;
                    state.tracking_prefixes = prefixes;
                    state.tracked_keys.clear();
                }
                "OFF" => {
                    if !args[3..].is_empty() { return err("ERR syntax error"); }
                    state.tracking = false;
                    state.tracking_mode = 0;
                    state.tracking_bcast = false;
                    state.tracking_noloop = false;
                    state.tracking_redirect = -1;
                    state.tracking_prefixes.clear();
                    state.tracking_caching = None;
                    state.tracked_keys.clear();
                }
                _ => unreachable!(),
            }
            simple("OK")
        }
        "CACHING" => {
            if args.len() != 3 {
                return err("ERR syntax error");
            }
            if !state.tracking {
                return err("ERR CLIENT CACHING can be called only when the client is in tracking mode with OPTIN or OPTOUT mode enabled");
            }
            let opt = String::from_utf8_lossy(&args[2]).to_ascii_uppercase();
            let is_yes = match opt.as_str() {
                "YES" => true,
                "NO" => false,
                _ => return err("ERR syntax error"),
            };
            if state.tracking_mode == 0 {
                return err(format!(
                    "ERR CLIENT CACHING {} is only valid when tracking is enabled in {} mode.",
                    opt,
                    if is_yes { "OPTIN" } else { "OPTOUT" }
                ));
            }
            if is_yes && state.tracking_mode != 1 {
                return err("ERR CLIENT CACHING YES is only valid when tracking is enabled in OPTIN mode.");
            }
            if !is_yes && state.tracking_mode != 2 {
                return err("ERR CLIENT CACHING NO is only valid when tracking is enabled in OPTOUT mode.");
            }
            state.tracking_caching = Some(is_yes);
            simple("OK")
        }
        "NO-EVICT" => {
            if args.len() != 3 { return err("ERR syntax error"); }
            match String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str() {
                "ON" => { state.no_evict = true; simple("OK") }
                "OFF" => { state.no_evict = false; simple("OK") }
                _ => err("ERR syntax error"),
            }
        }
        "NO-TOUCH" => {
            if args.len() != 3 { return err("ERR syntax error"); }
            match String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str() {
                "ON" => { state.no_touch = true; simple("OK") }
                "OFF" => { state.no_touch = false; simple("OK") }
                _ => err("ERR syntax error"),
            }
        }
        "PAUSE" => {
            if args.len() < 3 || args.len() > 4 {
                return err("ERR wrong number of arguments for 'client|pause' command");
            }
            let raw = String::from_utf8_lossy(&args[2]).into_owned();
            let timeout = match raw.parse::<i64>() {
                Ok(v) => v,
                Err(_) => return err("ERR timeout is not an integer or out of range"),
            };
            if timeout < 0 { return err("ERR timeout is negative"); }
            let all = if args.len() == 4 {
                let mode = String::from_utf8_lossy(&args[3]).to_ascii_uppercase();
                if !matches!(mode.as_str(), "WRITE" | "ALL") {
                    return err("ERR CLIENT PAUSE mode must be WRITE or ALL");
                }
                mode == "ALL"
            } else { true };
            set_pause_ms(timeout as u64, all);
            simple("OK")
        }
        "UNPAUSE" => {
            if args.len() != 2 {
                return err("ERR wrong number of arguments for 'client|unpause' command");
            }
            clear_pause();
            simple("OK")
        }
        "TRACKINGINFO" => {
            let flags = if !state.tracking {
                vec![bulk_str("off")]
            } else {
                let mut f = vec![bulk_str("on")];
                if state.tracking_mode == 1 { f.push(bulk_str("optin")); }
                if state.tracking_mode == 2 { f.push(bulk_str("optout")); }
                if state.tracking_bcast { f.push(bulk_str("bcast")); }
                if state.tracking_noloop { f.push(bulk_str("noloop")); }
                f
            };
            let prefixes: Vec<RespValue> = if state.tracking_bcast && state.tracking_prefixes.is_empty() {
                vec![bulk_str("")]
            } else {
                state.tracking_prefixes.iter().map(bulk_str).collect()
            };
            RespValue::Map(vec![
                (bulk_str("flags"), RespValue::Set(flags)),
                (bulk_str("redirect"), RespValue::Integer(state.tracking_redirect)),
                (bulk_str("prefixes"), RespValue::Array(Some(prefixes))),
            ])
        }
        "UNBLOCK" => {
            if args.len() < 3 || args.len() > 4 {
                return err("ERR wrong number of arguments for 'client|unblock' command");
            }
            let raw = String::from_utf8_lossy(&args[2]).into_owned();
            let id = match raw.parse::<u64>() {
                Ok(v) if v > 0 && v.to_string() == raw => v,
                _ => return err("ERR Invalid client ID"),
            };
            let error_mode = if args.len() == 4 {
                match String::from_utf8_lossy(&args[3]).to_ascii_uppercase().as_str() {
                    "TIMEOUT" => false,
                    "ERROR" => true,
                    _ => return err("ERR CLIENT UNBLOCK mode must be TIMEOUT or ERROR"),
                }
            } else { false };
            RespValue::Integer(if crate::server::request_unblock(id, error_mode) { 1 } else { 0 })
        },
        "HELP" => help_reply("client|help"),
        other => err(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try CLIENT HELP.", other)),
    }
}

struct KeySpecWire {
    flags: Vec<String>,
    bs_type: String,
    bs_index: usize,
    bs_keyword: String,
    bs_startfrom: i64,
    fk_type: String,
    lastkey: i64,
    keystep: i64,
    limit: i64,
    keynumidx: i64,
    firstkey: i64,
}

fn parse_key_spec(v: &RespValue) -> Option<KeySpecWire> {
    if !matches!(v, RespValue::Map(_)) { return None; }
    let flags = resp_simple_list(meta_map_get(v, "flags").unwrap_or(&RespValue::Null));
    let bs = meta_map_get(v, "begin_search")?;
    let bs_type = resp_text(meta_map_get(bs, "type")?);
    let bs_spec = meta_map_get(bs, "spec")?;
    let fk = meta_map_get(v, "find_keys")?;
    let fk_type = resp_text(meta_map_get(fk, "type")?);
    let fk_spec = meta_map_get(fk, "spec")?;
    Some(KeySpecWire {
        flags,
        bs_type,
        bs_index: resp_int(meta_map_get(bs_spec, "index").unwrap_or(&RespValue::Null)) as usize,
        bs_keyword: resp_text(meta_map_get(bs_spec, "keyword").unwrap_or(&RespValue::Null)),
        bs_startfrom: resp_int(meta_map_get(bs_spec, "startfrom").unwrap_or(&RespValue::Null)),
        fk_type,
        lastkey: resp_int(meta_map_get(fk_spec, "lastkey").unwrap_or(&RespValue::Null)),
        keystep: resp_int(meta_map_get(fk_spec, "keystep").unwrap_or(&RespValue::Null)),
        limit: resp_int(meta_map_get(fk_spec, "limit").unwrap_or(&RespValue::Null)),
        keynumidx: resp_int(meta_map_get(fk_spec, "keynumidx").unwrap_or(&RespValue::Null)),
        firstkey: resp_int(meta_map_get(fk_spec, "firstkey").unwrap_or(&RespValue::Null)),
    })
}

fn command_get_keys(args: &[Vec<u8>], with_flags: bool) -> RespValue {
    if args.len() < 3 { return err("ERR Invalid command specified"); }
    let inner_args = args[2..].to_vec();
    let Ok(inner) = resolve_command(&inner_args) else { return err("ERR Invalid command specified"); };
    if validate_arity(inner.spec, inner_args.len()).is_err() {
        return err("ERR Invalid number of arguments specified for command");
    }
    let reg = registry();
    let Some(info) = reg.info_map.get(&inner.display_lower) else { return err("ERR Invalid command specified"); };
    let RespValue::Array(Some(f)) = info else { return err("ERR Invalid command specified"); };
    let specs: Vec<KeySpecWire> = match f.get(8) {
        Some(RespValue::Set(items)) | Some(RespValue::Array(Some(items))) =>
            items.iter().filter_map(parse_key_spec).collect(),
        _ => Vec::new(),
    };
    let has_specs = specs.iter().any(|s| !s.flags.iter().any(|x| x.eq_ignore_ascii_case("not_key")));
    let argc = inner_args.len() as i64;
    let mut out: Vec<(Vec<u8>, Vec<String>)> = Vec::new();
    for spec in specs {
        if spec.flags.iter().any(|x| x.eq_ignore_ascii_case("not_key")) { continue; }
        let first: i64 = if spec.bs_type == "index" {
            spec.bs_index as i64
        } else if spec.bs_type == "keyword" {
            let start = if spec.bs_startfrom > 0 { spec.bs_startfrom } else { argc + spec.bs_startfrom };
            let end = if spec.bs_startfrom > 0 { argc - 1 } else { 1 };
            let mut found = 0i64;
            if start <= end {
                let mut i = start;
                while i <= end && i < argc {
                    if i >= 1 && inner_args[i as usize].eq_ignore_ascii_case(spec.bs_keyword.as_bytes()) { found = i + 1; break; }
                    i += 1;
                }
            } else {
                let mut i = start;
                while i >= end && i >= 1 {
                    if i < argc && inner_args[i as usize].eq_ignore_ascii_case(spec.bs_keyword.as_bytes()) { found = i + 1; break; }
                    if i == i64::MIN { break; }
                    i -= 1;
                }
            }
            if found == 0 { continue; }
            found
        } else { continue; };
        let last: i64;
        let step: i64;
        if spec.fk_type == "range" {
            step = spec.keystep.max(1);
            if spec.lastkey >= 0 { last = first + spec.lastkey; }
            else if spec.limit == 0 { last = argc + spec.lastkey; }
            else { last = first + ((argc - first) / spec.limit + spec.lastkey); }
        } else if spec.fk_type == "keynum" {
            step = spec.keystep.max(1);
            let is_eval_like = matches!(inner.spec.name.to_ascii_lowercase().as_str(), "eval" | "evalsha" | "eval_ro" | "evalsha_ro" | "fcall" | "fcall_ro");
            let ki = first + spec.keynumidx;
            if ki < 0 || ki >= argc {
                if is_eval_like { continue; }
                return err("ERR Invalid arguments specified for command");
            }
            let parsed_n = std::str::from_utf8(&inner_args[ki as usize]).ok().and_then(|x| x.parse::<i64>().ok());
            let n = match parsed_n {
                Some(v) => v,
                None => {
                    if is_eval_like { continue; }
                    return err("ERR Invalid number of arguments specified for command");
                }
            };
            if n.to_string() != String::from_utf8_lossy(&inner_args[ki as usize]) {
                if is_eval_like { continue; }
                return err("ERR Invalid number of arguments specified for command");
            }
            if n <= 0 {
                if is_eval_like { continue; }
                return err("ERR Invalid number of arguments specified for command");
            }
            let f0 = first + spec.firstkey;
            last = f0 + n - 1;
            if last >= argc || last < f0 || f0 >= argc {
                if is_eval_like { continue; }
                return err("ERR Invalid arguments specified for command");
            }
            let mut flags: Vec<String> = spec.flags.iter().filter(|x| !matches!(x.to_ascii_lowercase().as_str(), "variable_flags"|"incomplete"|"not_key")).cloned().collect();
            let _ = &mut flags;
            for i in (f0..=last).step_by(step as usize) {
                if i >= argc || i < f0 { continue; }
                out.push((inner_args[i as usize].clone(), flags.clone()));
            }
            if spec.flags.iter().any(|x| x.eq_ignore_ascii_case("incomplete")) { return err("ERR Invalid arguments specified for command"); }
            continue;
        } else { continue; }
        if last >= argc || last < first || first >= argc { return err("ERR Invalid arguments specified for command"); }
        let mut flags: Vec<String> = spec.flags.iter().filter(|x| !matches!(x.to_ascii_lowercase().as_str(), "variable_flags"|"incomplete"|"not_key")).cloned().collect();
        if spec.flags.iter().any(|x| x.eq_ignore_ascii_case("variable_flags")) && inner.spec.name.eq_ignore_ascii_case("SET") {
            let has_get = inner_args.iter().skip(2).any(|a| a.eq_ignore_ascii_case(b"GET"));
            flags = if has_get { vec!["RW".into(), "access".into(), "update".into()] } else { vec!["OW".into(), "update".into()] };
        } else if spec.flags.iter().any(|x| x.eq_ignore_ascii_case("variable_flags")) && inner.spec.name.eq_ignore_ascii_case("BITFIELD") {
            let mut write_op = false;
            let mut i = 2usize;
            while i < inner_args.len() {
                let op = String::from_utf8_lossy(&inner_args[i]).to_ascii_uppercase();
                if matches!(op.as_str(), "SET" | "INCRBY") { write_op = true; break; }
                if op == "GET" {
                    i += 3;
                } else { i += 1; }
            }
            flags = if write_op { vec!["RW".into(), "access".into(), "update".into()] } else { vec!["RO".into(), "access".into()] };
        }
        for i in (first..=last).step_by(step as usize) {
            if i >= argc || i < first { continue; }
            out.push((inner_args[i as usize].clone(), flags.clone()));
        }
        if spec.flags.iter().any(|x| x.eq_ignore_ascii_case("incomplete")) { return err("ERR Invalid arguments specified for command"); }
    }
    if inner.spec.name.eq_ignore_ascii_case("SORT") {
        let mut j = 2usize;
        while j + 1 < inner_args.len() {
            if inner_args[j].eq_ignore_ascii_case(b"STORE") {
                out.push((inner_args[j + 1].clone(), vec!["OW".into(), "update".into()]));
                break;
            }
            j += 1;
        }
    }
    if out.is_empty() {
        if !has_specs { return err("ERR The command has no key arguments"); }
        return RespValue::Array(Some(Vec::new()));
    }
    if with_flags {
        RespValue::Array(Some(out.into_iter().map(|(k, flags)| RespValue::Array(Some(vec![
            bulk_str(&k), RespValue::Set(flags.into_iter().map(RespValue::Simple).collect()),
        ]))).collect()))
    } else {
        RespValue::Array(Some(out.into_iter().map(|(k, _)| bulk_str(&k)).collect()))
    }
}

fn handle_command(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    let reg = registry();
    let Some(sub) = resolved.sub else { return reg.command_reply.clone(); };
    match sub {
        "COUNT" => RespValue::Integer(reg.top_indices.len() as i64),
        "INFO" => {
            if args.len() == 2 { return reg.command_reply.clone(); }
            let mut out = Vec::new();
            for raw in args.iter().skip(2) {
                let name = String::from_utf8_lossy(raw).to_ascii_lowercase();
                match reg.info_map.get(&name) {
                    Some(info) => out.push(info.clone()),
                    None => out.push(RespValue::Null),
                }
            }
            RespValue::Array(Some(out))
        }
        "DOCS" => {
            if args.len() == 2 { return reg.docs_all.clone(); }
            let mut out = Vec::new();
            for raw in args.iter().skip(2) {
                let name = String::from_utf8_lossy(raw).to_ascii_lowercase();
                if let Some(d) = reg.docs_map.get(&name) { out.push((bulk_str(&name), d.clone())); }
            }
            RespValue::Map(out)
        }
        "LIST" => {
            let mut pattern: Option<Vec<u8>> = None;
            let mut aclcat: Option<String> = None;
            let mut module: Option<String> = None;
            let mut i = 2usize;
            while i < args.len() {
                if !String::from_utf8_lossy(&args[i]).eq_ignore_ascii_case("FILTERBY") { return err("ERR syntax error"); }
                i += 1;
                if i + 1 >= args.len() { return err("ERR syntax error"); }
                let kind = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
                let val = args[i + 1].clone();
                i += 2;
                match kind.as_str() {
                    "PATTERN" => pattern = Some(val),
                    "ACLCAT" => aclcat = Some(String::from_utf8_lossy(&val).to_ascii_lowercase()),
                    "MODULE" => module = Some(String::from_utf8_lossy(&val).to_ascii_lowercase()),
                    _ => return err("ERR syntax error"),
                }
            }
            if pattern.is_none() && aclcat.is_none() && module.is_none() { return reg.list_reply.clone(); }
            let mut out = Vec::new();
            for name in &reg.list_names {
                if let Some(pat) = &pattern { if !glob_match(pat, name.as_bytes()) { continue; } }
                if let Some(cat) = &aclcat {
                    let wanted = format!("@{}", cat);
                    let fields = match reg.info_map.get(name) { Some(RespValue::Array(Some(f))) => f, _ => continue };
                    let acls = resp_simple_list(fields.get(6).unwrap_or(&RespValue::Null));
                    if !acls.iter().any(|a| a.eq_ignore_ascii_case(&wanted)) { continue; }
                }
                if let Some(m) = &module {
                    let is_vec = name.starts_with('v') && matches!(m.as_str(), "vectorset" | "vector-sets" | "vset");
                    if !is_vec { continue; }
                }
                out.push(bulk_str(name));
            }
            RespValue::Array(Some(out))
        }
        "GETKEYS" => command_get_keys(args, false),
        "GETKEYSANDFLAGS" => command_get_keys(args, true),
        "HELP" => help_reply("command|help"),
        other => err(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try COMMAND HELP.", other)),
    }
}
fn config_get(args: &[Vec<u8>]) -> RespValue {
    let patterns: Vec<&[u8]> = args[2..].iter().map(|a| a.as_slice()).collect();
    let mut out = Vec::new();
    for (name, value) in crate::config::all() {
        if patterns.iter().any(|p| glob_match(p, name.as_bytes())) {
            out.push((bulk_str(&name), bulk_str(&value)));
        }
    }
    RespValue::Map(out)
}

fn config_set(args: &[Vec<u8>]) -> RespValue {
    if args.len() < 4 {
        return err("ERR wrong number of arguments for 'config|set' command");
    }
    if !args.len().is_multiple_of(2) {
        return err("ERR syntax error");
    }
    let mut i = 2usize;
    while i < args.len() {
        let name = String::from_utf8_lossy(&args[i]).into_owned();
        let value = String::from_utf8_lossy(&args[i + 1]).into_owned();
        if let Err(e) = crate::config::set(&name, &value) {
            return RespValue::Error(e);
        }
        i += 2;
    }
    simple("OK")
}

fn handle_config(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "GET" => config_get(args),
        "SET" => config_set(args),
        "RESETSTAT" => {
            crate::stats::reset();
            hist_state().lock().unwrap_or_else(|e| e.into_inner()).clear();
            simple("OK")
        }
        "REWRITE" => err("ERR The server is running without a config file"),
        "HELP" => help_reply("config|help"),
        other => err(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try CONFIG HELP.", other)),
    }
}

fn server_start() -> &'static Instant {
    static T: OnceLock<Instant> = OnceLock::new();
    T.get_or_init(Instant::now)
}
pub fn init_server_start() {
    let _ = server_start();
    let _ = last_save_time().compare_exchange(0, now_secs(), Ordering::Relaxed, Ordering::Relaxed);
}
fn now_secs() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64 }
fn last_save_time() -> &'static AtomicI64 {
    static T: OnceLock<AtomicI64> = OnceLock::new();
    T.get_or_init(|| AtomicI64::new(0))
}
fn current_last_save() -> i64 {
    let v = last_save_time().load(Ordering::Relaxed);
    if v != 0 { v } else { let now = now_secs(); last_save_time().store(now, Ordering::Relaxed); now }
}
fn touch_last_save() { last_save_time().store(now_secs(), Ordering::Relaxed); }
fn run_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let pid = std::process::id() as u128;
        let mut x = nanos ^ (pid << 96) ^ 0x9e3779b97f4a7c15u128;
        let mut out = String::with_capacity(40);
        while out.len() < 40 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = (x & 0xff) as u8;
            for nib in [v >> 4, v & 0x0f] {
                out.push(char::from_digit(nib as u32, 16).unwrap_or('0'));
                if out.len() == 40 { break; }
            }
        }
        out
    })
}
fn handle_info(args: &[Vec<u8>], state: &ConnState, storage: &Arc<dyn Storage>) -> RespValue {
    let sections: Vec<String> = args.iter().skip(1).map(|a| String::from_utf8_lossy(a).to_ascii_lowercase()).collect();
    let all = sections.is_empty() || sections.iter().any(|s| s == "all" || s == "default" || s == "everything");
    let want = |name: &str| all || sections.iter().any(|s| s == name);
    let st = crate::stats::snapshot();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let mut records = Vec::new();
    let mut used_mem = 0usize;
    let mut expires = 0usize;
    let mut keys_count = 0usize;
    let mut dbs: Vec<(u32, usize, usize)> = Vec::new();
    for db in 0..16u32 {
        let rs = storage.kv_all(db).unwrap_or_default();
        let live: Vec<_> = rs.into_iter().filter(|r| r.entry.expire_at_ms.is_none_or(|t| t > now)).collect();
        if !live.is_empty() {
            let e = live.iter().filter(|r| r.entry.expire_at_ms.is_some()).count();
            dbs.push((db, live.len(), e));
            for r in &live {
                used_mem += r.key.len() + r.entry.value.len() + 64;
                records.push(r.clone());
            }
            expires += e;
            keys_count += live.len();
        }
    }
    let _ = &mut records;
    let mut out = String::new();
    if want("server") {
        let _ = state;
        let uptime = server_start().elapsed().as_secs();
        let port = crate::config::get("port").unwrap_or_else(|| "0".into());
        out.push_str(&format!(
            "# Server\r\nredis_version:8.0.0\r\nredis_git_sha1:00000000\r\nredis_git_dirty:0\r\nredis_build_id:0\r\nredis_mode:standalone\r\nos:Linux\r\narch_bits:64\r\nmultiplexing_api:epoll\r\natomicvar_api:c11-builtin\r\ngcc_version:0.0.0\r\nprocess_id:{}\r\nprocess_supervised:no\r\nrun_id:{}\r\nserver_time_usec:{}\r\ntcp_port:{}\r\nuptime_in_seconds:{}\r\nuptime_in_days:{}\r\nhz:10\r\nconfigured_hz:10\r\nlru_clock:{}\r\nmonotonic_clock:POSIX clock_gettime\r\nio_threads_active:0\r\nexecutable:yasql\r\nconfig_file:\r\nlistener0:name=tcp,bind=*,bind=-::*,port:{}\r\n\r\n",
            std::process::id(), run_id(), now * 1000, port, uptime, uptime / 86400, uptime, port
        ));
    }
    if want("clients") {
        out.push_str(&format!(
            "# Clients\r\nconnected_clients:{}\r\ncluster_connections:0\r\nmaxclients:10000\r\nclient_recent_max_input_buffer:0\r\nclient_recent_max_output_buffer:0\r\nblocked_clients:0\r\ntracking_clients:0\r\npubsub_clients:0\r\nwatching_clients:0\r\nclients_in_timeout_table:0\r\ntotal_watched_keys:0\r\ntotal_blocking_keys:0\r\ntotal_blocking_keys_on_nokey:0\r\n\r\n",
            st.active
        ));
    }
    if want("memory") {
        out.push_str(&format!(
            "# Memory\r\nused_memory:{}\r\nused_memory_human:{}B\r\nused_memory_rss:{}\r\nused_memory_rss_human:{}B\r\nused_memory_peak:{}\r\nused_memory_peak_human:{}B\r\nused_memory_peak_perc:100.00%\r\nused_memory_overhead:{}\r\nused_memory_startup:0\r\nused_memory_dataset:{}\r\nused_memory_dataset_perc:100.00%\r\nallocator_allocated:{}\r\nallocator_active:{}\r\nallocator_resident:{}\r\nallocator_muzzy:0\r\ntotal_system_memory:{}\r\ntotal_system_memory_human:{}B\r\nused_memory_lua:0\r\nused_memory_vm_eval:0\r\nused_memory_lua_human:0B\r\nused_memory_scripts_eval:0\r\nnumber_of_cached_scripts:0\r\nnumber_of_functions:0\r\nnumber_of_libraries:0\r\nused_memory_vm_functions:0\r\nused_memory_vm_total:0\r\nused_memory_vm_total_human:0B\r\nused_memory_functions:0\r\nused_memory_scripts:0\r\nused_memory_scripts_human:0B\r\nmaxmemory:{}\r\nmaxmemory_human:{}B\r\nmaxmemory_policy:{}\r\nallocator_frag_ratio:1.00\r\nallocator_frag_bytes:0\r\nallocator_rss_ratio:1.00\r\nallocator_rss_bytes:0\r\nrss_overhead_ratio:1.00\r\nrss_overhead_bytes:0\r\nmem_fragmentation_ratio:1.00\r\nmem_fragmentation_bytes:0\r\nmem_not_counted_for_evict:0\r\nmem_replication_backlog:0\r\nmem_total_replication_buffers:0\r\nmem_clients_slaves:0\r\nmem_clients_normal:0\r\nmem_cluster_links:0\r\nmem_aof_buffer:0\r\nmem_allocator:libc\r\nactive_defrag_running:0\r\nlazyfree_pending_objects:0\r\nlazyfreed_objects:0\r\n\r\n",
            used_mem, used_mem, used_mem * 2, used_mem * 2, used_mem, used_mem, used_mem, used_mem,
            used_mem, used_mem * 2, used_mem * 2, 16_913_285_120u64, 16_913_285_120u64,
            crate::config::maxmemory(), crate::config::maxmemory(), crate::config::policy()
        ));
    }
    if want("persistence") {
        out.push_str(&format!(
            "# Persistence\r\nloading:0\r\nasync_loading:0\r\ncurrent_cow_peak:0\r\ncurrent_cow_size:0\r\ncurrent_cow_size_age:0\r\ncurrent_fork_perc:0.00\r\ncurrent_save_keys_processed:0\r\ncurrent_save_keys_total:0\r\nrdb_changes_since_last_save:0\r\nrdb_bgsave_in_progress:0\r\nrdb_last_save_time:{}\r\nrdb_last_bgsave_status:ok\r\nrdb_last_bgsave_time_sec:-1\r\nrdb_current_bgsave_time_sec:-1\r\nrdb_saves:0\r\nrdb_last_cow_size:0\r\nrdb_last_load_keys_expired:0\r\nrdb_last_load_keys_loaded:0\r\naof_enabled:0\r\naof_rewrite_in_progress:0\r\naof_rewrite_scheduled:0\r\naof_last_rewrite_time_sec:-1\r\naof_current_rewrite_time_sec:-1\r\naof_last_bgrewrite_status:ok\r\naof_rewrites:0\r\naof_rewrites_consecutive_failures:0\r\naof_last_write_status:ok\r\naof_last_cow_size:0\r\nmodule_fork_in_progress:0\r\nmodule_fork_last_cow_size:0\r\n\r\n",
            current_last_save()
        ));
    }
    if want("stats") {
        out.push_str(&format!(
            "# Stats\r\ntotal_connections_received:{}\r\ntotal_commands_processed:{}\r\ninstantaneous_ops_per_sec:0\r\ntotal_net_input_bytes:0\r\ntotal_net_output_bytes:0\r\ntotal_net_repl_input_bytes:0\r\ntotal_net_repl_output_bytes:0\r\ninstantaneous_input_kbps:0.00\r\ninstantaneous_output_kbps:0.00\r\ninstantaneous_input_repl_kbps:0.00\r\ninstantaneous_output_repl_kbps:0.00\r\nrejected_connections:0\r\nsync_full:0\r\nsync_partial_ok:0\r\nsync_partial_err:0\r\nexpired_subkeys:0\r\nexpired_keys:{}\r\nexpired_stale_perc:0.00\r\nexpired_time_cap_reached_count:0\r\nexpire_cycle_cpu_milliseconds:0\r\nevicted_keys:{}\r\nevicted_clients:0\r\nevicted_scripts:0\r\ntotal_eviction_exceeded_time:0\r\ncurrent_eviction_exceeded_time:0\r\nkeyspace_hits:{}\r\nkeyspace_misses:{}\r\npubsub_channels:0\r\npubsub_patterns:0\r\npubsubshard_channels:0\r\nlatest_fork_usec:0\r\ntotal_forks:0\r\nmigrate_cached_sockets:0\r\nslave_expires_tracked_keys:0\r\nactive_defrag_hits:0\r\nactive_defrag_misses:0\r\nactive_defrag_key_hits:0\r\nactive_defrag_key_misses:0\r\ntotal_active_defrag_time:0\r\ncurrent_active_defrag_time:0\r\ntracking_total_keys:0\r\ntracking_total_items:0\r\ntracking_total_prefixes:0\r\nunexpected_error_replies:0\r\ntotal_error_replies:0\r\ndump_payload_sanitizations:0\r\ntotal_reads_processed:{}\r\ntotal_writes_processed:{}\r\nio_threaded_reads_processed:0\r\nio_threaded_writes_processed:0\r\nclient_query_buffer_limit_disconnections:0\r\nclient_output_buffer_limit_disconnections:0\r\nreply_buffer_shrinks:0\r\nreply_buffer_expands:0\r\neventloop_cycles:0\r\neventloop_duration_sum:0\r\neventloop_duration_cmd_sum:0\r\ninstantaneous_eventloop_cycles_per_sec:0\r\ninstantaneous_eventloop_duration_usec:0\r\nacl_access_denied_auth:0\r\nacl_access_denied_cmd:0\r\nacl_access_denied_key:0\r\nacl_access_denied_channel:0\r\nerrorstat_ERR:0\r\n\r\n",
            st.connections, st.commands, st.expired, st.evicted, st.hits, st.misses, st.commands, st.commands
        ));
    }
    if want("commandstats") {
        out.push_str("# Commandstats\r\n");
        let h = hist_state().lock().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<&String> = h.keys().collect();
        names.sort();
        for name in names {
            let v = &h[name];
            let per = if v.calls > 0 { v.total_us as f64 / v.calls as f64 } else { 0.0 };
            out.push_str(&format!("cmdstat_{}:calls={},usec={},usec_per_call={:.2},rejected_calls=0,failed_calls=0\r\n", name, v.calls, v.total_us, per));
        }
        out.push_str("\r\n");
    }
    if want("latencystats") {
        out.push_str("# Latencystats\r\n");
        let h = hist_state().lock().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<&String> = h.keys().collect();
        names.sort();
        for name in names {
            let v = &h[name];
            let avg = if v.calls > 0 { v.total_us as f64 / v.calls as f64 } else { 0.0 };
            out.push_str(&format!("latency_percentiles_usec_{}:p50={:.3},p99={:.3},p99.9={:.3}\r\n", name, avg, avg, avg));
        }
        out.push_str("\r\n");
    }
    if want("replication") {
        out.push_str("# Replication\r\nrole:master\r\nconnected_slaves:0\r\nmaster_failover_state:no-failover\r\nmaster_replid:0000000000000000000000000000000000000000\r\nmaster_replid2:0000000000000000000000000000000000000000\r\nmaster_repl_offset:0\r\nsecond_repl_offset:-1\r\nrepl_backlog_active:0\r\nrepl_backlog_size:1048576\r\nrepl_backlog_first_byte_offset:0\r\nrepl_backlog_histlen:0\r\n\r\n");
    }
    if want("cpu") { out.push_str("# CPU\r\nused_cpu_sys:0.000000\r\nused_cpu_user:0.000000\r\nused_cpu_sys_children:0.000000\r\nused_cpu_user_children:0.000000\r\nused_cpu_sys_main_thread:0.000000\r\nused_cpu_user_main_thread:0.000000\r\n\r\n"); }
    if want("modules") { out.push_str("# Modules\r\n\r\n"); }
    if want("errorstats") { out.push_str("# Errorstats\r\nerrorstat_ERR:count=0\r\n\r\n"); }
    if want("cluster") { out.push_str("# Cluster\r\ncluster_enabled:0\r\n\r\n"); }
    if want("keyspace") {
        out.push_str("# Keyspace\r\n");
        for (db, n, e) in dbs { out.push_str(&format!("db{}:keys={},expires={},avg_ttl=0,subexpiry=0\r\n", db, n, e)); }
    }
    let _ = (keys_count, expires);
    RespValue::Verbatim("txt".into(), out.into_bytes())
}

fn handle_time() -> RespValue {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    RespValue::Array(Some(vec![
        bulk_str(now.as_secs().to_string()),
        bulk_str(now.subsec_micros().to_string()),
    ]))
}

fn handle_reset(state: &mut ConnState, cfg: &RedisConfig) -> RespValue {
    state.proto = 2;
    state.db = 0;
    state.name = None;
    state.lib_name = None;
    state.lib_ver = None;
    state.multi = None;
    state.multi_error = false;
    state.watch.clear();
    crate::pubsub::global().remove_conn(state.id);
    state.authenticated = cfg.password.is_empty();
    state.user = "default".to_string();
    state.tracking = false;
    state.tracking_mode = 0;
    state.tracking_bcast = false;
    state.tracking_noloop = false;
    state.tracked_keys.clear();
    state.tracking_redirect = -1;
    state.tracking_prefixes.clear();
    state.tracking_caching = None;
    state.reply_mode = 0;
    state.suppress_current_reply = false;
    state.skip_next_reply = false;
    state.no_evict = false;
    state.no_touch = false;
    simple("RESET")
}

fn acl_hex(bits: usize) -> String {
    let need = bits.max(1).div_ceil(8).max(1);
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    let mut x = seed ^ 0x9e3779b97f4a7c15;
    let mut out = String::with_capacity(need * 2);
    for _ in 0..need {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        out.push_str(&format!("{:02x}", (x & 0xff) as u8));
    }
    out.truncate(bits.max(1).div_ceil(4));
    out
}
fn acl_user_map(user: &AclUser) -> RespValue {
    let mut flags = vec![bulk_str(if user.enabled { "on" } else { "off" })];
    if user.nopass { flags.push(bulk_str("nopass")); }
    if user.sanitize_payload { flags.push(bulk_str("sanitize-payload")); }
    let passwords: Vec<RespValue> = user.passwords.iter().map(bulk_str).collect();
    let selectors: Vec<RespValue> = user.selectors.iter().map(|sel| {
        RespValue::Map(vec![
            (bulk_str("commands"), bulk_str(if sel.commands.is_empty() { "-@all" } else { &sel.commands })),
            (bulk_str("keys"), bulk_str(&sel.keys)),
            (bulk_str("channels"), bulk_str(&sel.channels)),
        ])
    }).collect();
    RespValue::Map(vec![
        (bulk_str("flags"), RespValue::Set(flags)),
        (bulk_str("passwords"), RespValue::Array(Some(passwords))),
        (bulk_str("commands"), bulk_str(if user.commands.is_empty() { "-@all" } else { &user.commands })),
        (bulk_str("keys"), bulk_str(&user.keys)),
        (bulk_str("channels"), bulk_str(&user.channels)),
        (bulk_str("selectors"), RespValue::Array(Some(selectors))),
    ])
}
fn acl_list_line(name: &str, u: &AclUser, is_default: bool) -> String {
    let mut parts = vec![format!("user {}", name)];
    parts.push(if u.enabled { "on".into() } else { "off".into() });
    if u.nopass { parts.push("nopass".into()); }
    if u.sanitize_payload { parts.push("sanitize-payload".into()); }
    for p in &u.passwords { parts.push(format!("#{}", p)); }
    if is_default {
        parts.push(if u.keys.is_empty() { "~*".into() } else { u.keys.clone() });
        parts.push(if u.channels.is_empty() { "&*".into() } else { u.channels.clone() });
    } else {
        parts.push(u.keys.clone());
        parts.push(if u.channels.is_empty() { "resetchannels".into() } else { u.channels.clone() });
    }
    parts.push(if u.commands.is_empty() { "-@all".into() } else { u.commands.clone() });
    for sel in &u.selectors {
        let mut p: Vec<String> = Vec::new();
        if sel.keys.is_empty() { p.push("resetkeys".into()); } else { p.push(sel.keys.clone()); }
        p.push("resetchannels".into());
        if !sel.channels.is_empty() { p.push(sel.channels.clone()); }
        p.push(if sel.commands.is_empty() { "-@all".into() } else { sel.commands.clone() });
        parts.push(format!("({})", p.join(" ")));
    }
    parts.join(" ")
}
fn acl_valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn acl_modifier_target_valid(tok: &str) -> bool {
    let rest = if tok.starts_with('+') || tok.starts_with('-') { &tok[1..] } else { return false };
    if rest.eq_ignore_ascii_case("@all") || rest.eq_ignore_ascii_case("all") { return true; }
    if let Some(cat) = rest.strip_prefix('@') {
        let lc = cat.to_ascii_lowercase();
        return lc == "all" || registry().acl_cat_map.contains_key(&lc);
    }
    let base = rest.split('|').next().unwrap_or(rest);
    registry().lookup(&base.to_ascii_lowercase()).is_some()
}
fn handle_acl(args: &[Vec<u8>], resolved: &Resolved, state: &ConnState) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "WHOAMI" => bulk_str(&state.user),
        "USERS" => {
            let mut names: Vec<String> = acl_users().lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
            names.push("default".to_string());
            names.sort();
            RespValue::Array(Some(names.into_iter().map(bulk_str).collect()))
        }
        "LIST" => {
            let default = acl_get_user("default").unwrap_or_else(AclUser::new);
            let mut out = vec![bulk_str(acl_list_line("default", &default, true))];
            let users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let mut keys: Vec<&String> = users.keys().collect();
            keys.sort();
            for k in keys { out.push(bulk_str(acl_list_line(k, &users[k], false))); }
            RespValue::Array(Some(out))
        }
        "CAT" => {
            if let Some(raw_arg) = args.get(2) {
                let raw = String::from_utf8_lossy(raw_arg).into_owned();
                let cat = raw.to_ascii_lowercase();
                match registry().acl_cat_map.get(&cat) {
                    Some(v) => v.clone(),
                    None => err(format!("ERR Unknown category '{}'", raw)),
                }
            } else { registry().acl_cats_reply.clone() }
        }
        "GETUSER" => {
            let Some(name) = args.get(2).map(|u| String::from_utf8_lossy(u).into_owned()) else {
                return err("ERR wrong number of arguments for 'acl|getuser' command");
            };
            match acl_get_user(&name) {
                Some(user) => acl_user_map(&user),
                None => RespValue::Bulk(None),
            }
        }
        "SETUSER" => {
            let Some(name_b) = args.get(2) else { return err("ERR wrong number of arguments for 'acl|setuser' command"); };
            let name = String::from_utf8_lossy(name_b).into_owned();
            if name.contains(' ') || name.contains('\0') {
                return err("ERR Usernames can't contain spaces or null characters");
            }
            if name.is_empty() || name.eq_ignore_ascii_case("default") { return simple("OK"); }
            let mut users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let user = users.entry(name).or_insert_with(AclUser::new);
            let mut i = 3;
            let mut cur_sel: Option<AclSelector> = None;
            while i < args.len() {
                let tok = String::from_utf8_lossy(&args[i]).into_owned();
                let lower = tok.to_ascii_lowercase();
                if tok == "(" {
                    if cur_sel.is_some() { return err("ERR Unmatched parenthesis in ACL SETUSER"); }
                    cur_sel = Some(AclSelector { commands: "-@all".into(), keys: String::new(), channels: String::new() });
                    i += 1;
                    continue;
                }
                if tok == ")" {
                    let Some(sel) = cur_sel.take() else { return err("ERR Unmatched parenthesis in ACL SETUSER"); };
                    user.selectors.push(sel);
                    i += 1;
                    continue;
                }
                if let Some(sel) = cur_sel.as_mut() {
                    let applied = match lower.as_str() {
                        "allkeys" => { sel.keys = "~*".into(); true }
                        "allchannels" => { sel.channels = "&*".into(); true }
                        "resetkeys" => { sel.keys.clear(); true }
                        "resetchannels" => { sel.channels.clear(); true }
                        "allcommands" => { sel.commands = "+@all".into(); true }
                        "nocommands" => { sel.commands = "-@all".into(); true }
                        _ if tok.starts_with('+') || tok.starts_with('-') => {
                            if !acl_modifier_target_valid(&tok) {
                                return err(format!("ERR Error in ACL SETUSER modifier '{}': Unknown command or category name in ACL", tok));
                            }
                            if sel.commands.is_empty() { sel.commands = "-@all".into(); }
                            sel.commands.push(' ');
                            sel.commands.push_str(&tok);
                            true
                        }
                        _ if tok.starts_with('~') => {
                            if !sel.keys.split_whitespace().any(|x| x == tok) {
                                if !sel.keys.is_empty() { sel.keys.push(' '); }
                                sel.keys.push_str(&tok);
                            }
                            true
                        }
                        _ if tok.starts_with('&') => {
                            if !sel.channels.split_whitespace().any(|x| x == tok) {
                                if !sel.channels.is_empty() { sel.channels.push(' '); }
                                sel.channels.push_str(&tok);
                            }
                            true
                        }
                        _ => false,
                    };
                    if !applied { return err(format!("ERR Error in ACL SETUSER modifier '{}': Syntax error", tok)); }
                    i += 1;
                    continue;
                }
                match lower.as_str() {
                    "on" => user.enabled = true,
                    "off" => user.enabled = false,
                    "nopass" => { user.nopass = true; user.passwords.clear(); }
                    "sanitize-payload" => user.sanitize_payload = true,
                    "skip-sanitize-payload" => user.sanitize_payload = false,
                    "reset" => {
                        user.enabled = false; user.nopass = false; user.sanitize_payload = true;
                        user.passwords.clear(); user.commands = "-@all".to_string();
                        user.keys.clear(); user.channels.clear(); user.selectors.clear();
                    }
                    "resetpass" => {
                        user.passwords.clear();
                        user.nopass = false;
                    }
                    "allkeys" => user.keys = "~*".to_string(),
                    "allchannels" => user.channels = "&*".to_string(),
                    "resetkeys" => user.keys.clear(),
                    "resetchannels" => user.channels.clear(),
                    "allcommands" => user.commands = "+@all".to_string(),
                    "nocommands" => user.commands = "-@all".to_string(),
                    _ if tok.starts_with('>') && tok.len() > 1 => {
                        let p = yasql_ir::sha256_hex(&args[i][1..]);
                        if !user.passwords.contains(&p) { user.passwords.push(p); }
                        user.nopass = false;
                    }
                    _ if tok.starts_with('<') && tok.len() > 1 => {
                        let p = yasql_ir::sha256_hex(&args[i][1..]);
                        user.passwords.retain(|x| x != &p);
                    }
                    _ if tok.starts_with('#') && tok.len() > 1 => {
                        let h = &tok[1..];
                        if !acl_valid_hash(h) {
                            return err(format!("ERR Error in ACL SETUSER modifier '{}': The password hash must be exactly 64 characters and contain only lowercase hexadecimal characters", tok));
                        }
                        if !user.passwords.contains(&h.to_string()) { user.passwords.push(h.to_string()); }
                        user.nopass = false;
                    }
                    _ if tok.starts_with('!') && tok.len() > 1 => {
                        let h = &tok[1..];
                        if !acl_valid_hash(h) {
                            return err(format!("ERR Error in ACL SETUSER modifier '{}': The password hash must be exactly 64 characters and contain only lowercase hexadecimal characters", tok));
                        }
                        user.passwords.retain(|x| x != h);
                    }
                    _ if lower == "+@all" || lower == "+all" => {
                        user.commands = "+@all".to_string();
                    }
                    _ if lower == "-@all" => {
                        user.commands = "-@all".to_string();
                    }
                    _ if tok.starts_with('+') || tok.starts_with('-') => {
                        if !acl_modifier_target_valid(&tok) {
                            return err(format!("ERR Error in ACL SETUSER modifier '{}': Unknown command or category name in ACL", tok));
                        }
                        if user.commands.is_empty() { user.commands = "-@all".to_string(); }
                        user.commands.push(' ');
                        user.commands.push_str(&tok);
                    }
                    _ if tok.starts_with('~') => {
                        if !user.keys.split_whitespace().any(|x| x == tok) {
                            if !user.keys.is_empty() { user.keys.push(' '); }
                            user.keys.push_str(&tok);
                        }
                    }
                    _ if tok.starts_with('&') => {
                        if !user.channels.split_whitespace().any(|x| x == tok) {
                            if !user.channels.is_empty() { user.channels.push(' '); }
                            user.channels.push_str(&tok);
                        }
                    }
                    _ => return err(format!("ERR Error in ACL SETUSER modifier '{}': Syntax error", tok)),
                }
                i += 1;
            }
            if cur_sel.is_some() { return err("ERR Unmatched parenthesis in ACL SETUSER"); }
            simple("OK")
        }
        "DELUSER" => {
            for name in args.iter().skip(2) {
                if String::from_utf8_lossy(name).eq_ignore_ascii_case("default") {
                    return err("ERR The 'default' user cannot be removed");
                }
            }
            let mut users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let mut n = 0i64;
            for name in args.iter().skip(2) {
                let key = String::from_utf8_lossy(name).into_owned();
                if users.remove(&key).is_some() { n += 1; }
            }
            RespValue::Integer(n)
        }
        "GENPASS" => {
            let bits: i64 = match args.get(2) {
                None => 256,
                Some(b) => match std::str::from_utf8(b).ok().and_then(|s| s.parse::<i64>().ok()) {
                    Some(v) => v,
                    None => return err("ERR value is not an integer or out of range"),
                },
            };
            if !(1..=4096).contains(&bits) {
                return err("ERR ACL GENPASS argument must be the number of bits for the output password, a positive number up to 4096");
            }
            bulk_str(acl_hex(bits as usize))
        }
        "LOG" => if args.get(2).is_some_and(|a| a.eq_ignore_ascii_case(b"RESET")) { simple("OK") } else {
            if let Some(raw) = args.get(2) {
                if std::str::from_utf8(raw).ok().and_then(|s| s.parse::<i64>().ok()).is_none() {
                    return err("ERR value is not an integer or out of range");
                }
            }
            RespValue::Array(Some(vec![]))
        },
        "LOAD" | "SAVE" => err("ERR This Redis instance is not configured to use an ACL file. You may want to specify users via the ACL SETUSER command and then issue a CONFIG REWRITE (assuming you have a Redis configuration file set) in order to store users in the Redis configuration."),
        "DRYRUN" => {
            let Some(name) = args.get(2).map(|u| String::from_utf8_lossy(u).into_owned()) else {
                return err("ERR wrong number of arguments for 'acl|dryrun' command");
            };
            let Some(user) = acl_get_user(&name) else {
                return err(format!("ERR User '{}' not found", name));
            };
            if !user.enabled { return err("ERR User disabled"); }
            if args.len() < 4 { return err("ERR wrong number of arguments for 'acl|dryrun' command"); }
            let inner = args[3..].to_vec();
            let cmd_name = String::from_utf8_lossy(&inner[0]).into_owned();
            let resolved = match resolve_command(&inner) {
                Ok(r) => r,
                Err(_) => return err(format!("ERR Command '{}' not found", cmd_name)),
            };
            if let Err(e) = validate_arity(resolved.spec, inner.len()) { return e; }
            match acl_authorize(&user, &resolved, &inner) {
                Ok(()) => simple("OK"),
                Err(AclDeny::Command) => bulk_str(format!("User {} has no permissions to run the '{}' command", name, resolved.display_lower)),
                Err(AclDeny::Key(key)) => bulk_str(format!("User {} has no permissions to access the '{}' key", name, String::from_utf8_lossy(&key))),
                Err(AclDeny::Channel(ch)) => bulk_str(format!("User {} has no permissions to access the '{}' channel", name, String::from_utf8_lossy(&ch))),
            }
        }
        "HELP" => help_reply("acl|help"),
        other => err(format!("ERR Unknown subcommand '{}' for ACL", other)),
    }
}
fn handle_memory(args: &[Vec<u8>], resolved: &Resolved, storage: &Arc<dyn Storage>) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "USAGE" => {
            if args.len() < 3 { return err("ERR wrong number of arguments for 'memory|usage' command"); }
            if args.len() != 3 && (args.len() != 5 || !args[3].eq_ignore_ascii_case(b"SAMPLES")) {
                return err("ERR syntax error");
            }
            if args.len() == 5 {
                let n = match std::str::from_utf8(&args[4]).ok().and_then(|s| s.parse::<i64>().ok()) {
                    Some(v) => v,
                    None => return err("ERR value is not an integer or out of range"),
                };
                if n < 0 { return err("ERR syntax error"); }
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
            let mut total = 0i64;
            let mut found = false;
            for db in 0..16u32 {
                if let Ok(Some(e)) = storage.kv_get(db, &args[2]) {
                    if e.expire_at_ms.is_none_or(|t| t > now) {
                        found = true;
                        total += (e.value.len() + args[2].len() + 64) as i64;
                    }
                }
            }
            if found { RespValue::Integer(total) } else { RespValue::Bulk(None) }
        }
        "STATS" => {
            let snap = crate::stats::snapshot();
            RespValue::Map(vec![
                (bulk_str("peak.allocated"), RespValue::Integer(snap.hits as i64)),
                (bulk_str("total.allocated"), RespValue::Integer(0)),
                (bulk_str("keys.count"), RespValue::Integer(0)),
            ])
        }
        "DOCTOR" => RespValue::Verbatim("txt".into(), b"Hi Sam, this instance is empty or is using very little memory, my issues detector can't be used in these conditions. Please, leave for your mission on Earth and fill it with some data. The new Sam and I will be back to our programming as soon as I finished rebooting.\n".to_vec()),
        "MALLOC-STATS" => bulk_str("Stats not supported for the current allocator"),
        "PURGE" => simple("OK"),
        "HELP" => help_reply("memory|help"),
        _ => err("ERR Unknown subcommand for MEMORY"),
    }
}
fn handle_slowlog(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "GET" => {
            let count = match args.get(2) {
                None => 10,
                Some(a) => match std::str::from_utf8(a).ok().and_then(|s| s.parse::<i64>().ok()) {
                    Some(v) if v >= -1 => v,
                    _ => return err("ERR count should be greater than or equal to -1"),
                },
            };
            let st = slowlog_state().lock().unwrap_or_else(|e| e.into_inner());
            let lim = if count < 0 { st.1.len() } else { count as usize };
            let entries: Vec<RespValue> = st.1.iter().take(lim).map(|e| RespValue::Array(Some(vec![
                RespValue::Integer(e.id as i64),
                RespValue::Integer(e.ts),
                RespValue::Integer(e.dur),
                RespValue::Array(Some(e.argv.iter().map(bulk_str).collect())),
                bulk_str(&e.addr),
                bulk_str(&e.name),
            ]))).collect();
            RespValue::Array(Some(entries))
        }
        "LEN" => {
            let st = slowlog_state().lock().unwrap_or_else(|e| e.into_inner());
            RespValue::Integer(st.1.len() as i64)
        }
        "RESET" => {
            let mut st = slowlog_state().lock().unwrap_or_else(|e| e.into_inner());
            st.1.clear();
            simple("OK")
        }
        "HELP" => help_reply("slowlog|help"),
        _ => err("ERR Unknown subcommand for SLOWLOG"),
    }
}
#[derive(Clone, Copy)]
struct LatPoint { ts: i64, ms: i64 }
fn latency_state() -> &'static Mutex<HashMap<String, VecDeque<LatPoint>>> {
    static L: OnceLock<Mutex<HashMap<String, VecDeque<LatPoint>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}
#[derive(Default)]
struct CommandHist { calls: u64, total_us: u64, buckets: BTreeMap<i64, u64> }
fn hist_state() -> &'static Mutex<HashMap<String, CommandHist>> {
    static H: OnceLock<Mutex<HashMap<String, CommandHist>>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(HashMap::new()))
}
pub fn histogram_record(name: &str, usec: i64) {
    let us = usec.max(1);
    let mut bucket = 1i64;
    while bucket < us && bucket < (1i64 << 40) { bucket <<= 1; }
    let mut h = hist_state().lock().unwrap_or_else(|e| e.into_inner());
    let e = h.entry(name.to_ascii_lowercase()).or_default();
    e.calls += 1;
    e.total_us = e.total_us.saturating_add(us as u64);
    *e.buckets.entry(bucket).or_insert(0) += 1;
}
pub fn latency_record(event: &str, ms: i64) {
    let threshold = crate::config::get("latency-monitor-threshold").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    if threshold <= 0 || ms < threshold { return; }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let mut m = latency_state().lock().unwrap_or_else(|e| e.into_inner());
    let q = m.entry(event.to_ascii_lowercase()).or_default();
    q.push_back(LatPoint { ts, ms });
    while q.len() > 160 { q.pop_front(); }
}
fn handle_latency(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    let sub = resolved.sub.unwrap_or("");
    match sub {
        "LATEST" => {
            if args.len() != 2 { return err("ERR wrong number of arguments for 'latency|latest' command"); }
            let m = latency_state().lock().unwrap_or_else(|e| e.into_inner());
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let out: Vec<RespValue> = keys.into_iter().map(|k| {
                let q = &m[k];
                let last = q.back().map(|p| p.ms).unwrap_or(0);
                let max = q.iter().map(|p| p.ms).max().unwrap_or(0);
                let ts = q.back().map(|p| p.ts).unwrap_or(0);
                RespValue::Array(Some(vec![bulk_str(k), RespValue::Integer(ts), RespValue::Integer(last), RespValue::Integer(max)]))
            }).collect();
            RespValue::Array(Some(out))
        }
        "HISTORY" => {
            if args.len() != 3 { return err("ERR wrong number of arguments for 'latency|history' command"); }
            let event = String::from_utf8_lossy(&args[2]).to_ascii_lowercase();
            let m = latency_state().lock().unwrap_or_else(|e| e.into_inner());
            let out: Vec<RespValue> = m.get(&event).map(|q| q.iter().map(|p| RespValue::Array(Some(vec![
                RespValue::Integer(p.ts), RespValue::Integer(p.ms)
            ]))).collect()).unwrap_or_default();
            RespValue::Array(Some(out))
        }
        "GRAPH" => {
            if args.len() != 3 { return err("ERR wrong number of arguments for 'latency|graph' command"); }
            let event = String::from_utf8_lossy(&args[2]).to_ascii_lowercase();
            let m = latency_state().lock().unwrap_or_else(|e| e.into_inner());
            let Some(q) = m.get(&event) else {
                return err(format!("ERR No samples available for event '{}'", String::from_utf8_lossy(&args[2])));
            };
            let max = q.iter().map(|p| p.ms).max().unwrap_or(0).max(1);
            let mut out = format!("{} - high {} ms, low {} ms ({} samples)\n", event, max, q.iter().map(|p| p.ms).min().unwrap_or(0), q.len());
            for p in q.iter().rev().take(20) {
                let bars = ((p.ms * 30) / max).max(1) as usize;
                out.push_str(&format!("{}\n", "#".repeat(bars)));
            }
            RespValue::Bulk(Some(out.into_bytes()))
        }
        "DOCTOR" => {
            let threshold = crate::config::get("latency-monitor-threshold").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            if threshold <= 0 {
                RespValue::Verbatim("txt".into(), b"I'm sorry, Dave, I can't do that. Latency monitoring is disabled in this Redis instance. You may use \"CONFIG SET latency-monitor-threshold <milliseconds>.\" in order to enable it. If we weren't in a deep space mission I'd suggest to take a look at https://redis.io/docs/latest/operate/oss_and_stack/management/optimization/latency-monitor.\n".to_vec())
            } else {
                let has = !latency_state().lock().unwrap_or_else(|e| e.into_inner()).is_empty();
                if has {
                    RespValue::Verbatim("txt".into(), b"Dave, I have observed latency spikes in this Redis instance. You don't mind talking about it, do you Dave?\n".to_vec())
                } else {
                    RespValue::Verbatim("txt".into(), b"Dave, no latency spike was observed during the lifetime of this Redis instance, not in the slightest bit. I honestly think you ought to sit down calmly, take a stress pill, and think things over.\n".to_vec())
                }
            }
        }
        "RESET" => {
            let mut m = latency_state().lock().unwrap_or_else(|e| e.into_inner());
            let n = m.len() as i64;
            m.clear();
            RespValue::Integer(n)
        }
        "HISTOGRAM" => {
            if args.len() < 2 { return err("ERR wrong number of arguments for 'latency|histogram' command"); }
            let filters: Vec<String> = args.iter().skip(2).map(|a| String::from_utf8_lossy(a).to_ascii_lowercase()).collect();
            let h = hist_state().lock().unwrap_or_else(|e| e.into_inner());
            let mut names: Vec<&String> = h.keys().filter(|k| filters.is_empty() || filters.iter().any(|f| *k == f || k.starts_with(&format!("{}|", f)))).collect();
            names.sort();
            let out: Vec<(RespValue, RespValue)> = names.into_iter().map(|k| {
                let v = &h[k];
                let mut hist = Vec::new();
                for (b, c) in &v.buckets {
                    hist.push(RespValue::Integer(*b));
                    hist.push(RespValue::Integer(*c as i64));
                }
                let val = RespValue::Array(Some(vec![
                    bulk_str("calls"), RespValue::Integer(v.calls as i64),
                    bulk_str("histogram_usec"), RespValue::Array(Some(hist)),
                ]));
                (bulk_str(k), val)
            }).collect();
            RespValue::Map(out)
        }
        "HELP" => help_reply("latency|help"),
        _ => err("ERR Unknown subcommand for LATENCY"),
    }
}
fn handle_debug(_args: &[Vec<u8>], _resolved: &Resolved) -> RespValue {
    err("ERR DEBUG command not allowed. If the enable-debug-command option is set to \"local\", you can run it from a local connection, otherwise you need to set this option in the configuration file, and then restart the server.")
}

fn handle_module(_args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "LIST" => RespValue::Array(Some(vec![])),
        "HELP" => RespValue::Array(Some(vec![
            RespValue::Simple("MODULE <subcommand> [<arg> [value] [opt] ...]. Subcommands are:".into()),
            RespValue::Simple("LIST".into()),
            RespValue::Simple("    Return a list of loaded modules.".into()),
            RespValue::Simple("LOAD <path> [<arg> ...]".into()),
            RespValue::Simple("    Load a module library from <path>, passing to it any optional arguments.".into()),
            RespValue::Simple("LOADEX <path> [[CONFIG NAME VALUE] [CONFIG NAME VALUE]] [ARGS ...]".into()),
            RespValue::Simple("    Load a module library from <path>, while passing it module configurations and optional arguments.".into()),
            RespValue::Simple("UNLOAD <name>".into()),
            RespValue::Simple("    Unload a module.".into()),
            RespValue::Simple("HELP".into()),
            RespValue::Simple("    Print this help.".into()),
        ])),
        "LOAD" | "LOADEX" => err("ERR Error loading the extension. Please check the server logs."),
        "UNLOAD" => err("ERR Error unloading module: no such module with that name"),
        other => err(format!("ERR Unknown subcommand '{}' for MODULE", other)),
    }
}

fn acl_command_allowed_rule(commands: &str, resolved: &Resolved) -> bool {
    let full = resolved.display_lower.to_ascii_lowercase();
    let top = resolved.top.to_ascii_lowercase();
    let mut allowed = false;
    for tok in commands.split_whitespace() {
        let (add, name) = if let Some(t) = tok.strip_prefix('+') { (true, t) }
            else if let Some(t) = tok.strip_prefix('-') { (false, t) }
            else { continue };
        let matched = if name.eq_ignore_ascii_case("@all") || name.eq_ignore_ascii_case("all") {
            true
        } else if let Some(cat) = name.strip_prefix('@') {
            let wanted = format!("@{}", cat.to_ascii_lowercase());
            resolved.spec.acl_list().iter().any(|c| c.eq_ignore_ascii_case(&wanted))
        } else if name.contains('|') {
            name.eq_ignore_ascii_case(&full)
        } else {
            name.eq_ignore_ascii_case(&full) || name.eq_ignore_ascii_case(&top)
        };
        if matched { allowed = add; }
    }
    allowed
}

fn acl_key_allowed_rule(keys: &str, key: &[u8]) -> bool {
    let patterns: Vec<&str> = keys.split_whitespace().filter_map(|t| t.strip_prefix('~')).collect();
    if patterns.is_empty() { return false; }
    patterns.iter().any(|p| glob_match(p.as_bytes(), key))
}

fn acl_channel_allowed_rule(channels: &str, ch: &[u8]) -> bool {
    let patterns: Vec<&str> = channels.split_whitespace().filter_map(|t| t.strip_prefix('&')).collect();
    if patterns.is_empty() { return false; }
    patterns.iter().any(|p| glob_match(p.as_bytes(), ch))
}

enum AclDeny { Command, Key(Vec<u8>), Channel(Vec<u8>) }

fn acl_rule_key_ok(keys: &str, key_args: &[Vec<u8>]) -> bool {
    key_args.iter().all(|k| acl_key_allowed_rule(keys, k))
}
fn acl_rule_channel_ok(channels: &str, channel_args: &[Vec<u8>]) -> bool {
    channel_args.iter().all(|ch| acl_channel_allowed_rule(channels, ch))
}

fn acl_authorize(user: &AclUser, resolved: &Resolved, args: &[Vec<u8>]) -> Result<(), AclDeny> {
    let key_args = command_keys_for(args);
    let channel_args: Vec<Vec<u8>> = match resolved.top {
        "PUBLISH" | "SPUBLISH" => args.get(1..2).unwrap_or(&[]).to_vec(),
        "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" => args.get(1..).unwrap_or(&[]).to_vec(),
        _ => Vec::new(),
    };
    let mut rules: Vec<(&str, &str, &str)> = Vec::new();
    rules.push((&user.commands, &user.keys, &user.channels));
    for sel in &user.selectors { rules.push((&sel.commands, &sel.keys, &sel.channels)); }
    let command_rules: Vec<(&str, &str, &str)> = rules.into_iter()
        .filter(|(commands, _, _)| acl_command_allowed_rule(commands, resolved))
        .collect();
    if command_rules.is_empty() { return Err(AclDeny::Command); }
    let key_ok_rules: Vec<(&str, &str, &str)> = command_rules.iter().copied()
        .filter(|(_, keys, _)| acl_rule_key_ok(keys, &key_args)).collect();
    if key_ok_rules.is_empty() {
        let bad = key_args.iter().find(|k| !command_rules.iter().any(|(_, keys, _)| acl_key_allowed_rule(keys, k)))
            .cloned().unwrap_or_default();
        return Err(AclDeny::Key(bad));
    }
    if key_args.is_empty() && command_rules.len() == 1 {
        let (_, _, channels) = command_rules[0];
        if !acl_rule_channel_ok(channels, &channel_args) {
            let bad = channel_args.iter().find(|ch| !acl_channel_allowed_rule(channels, ch)).cloned().unwrap_or_default();
            return Err(AclDeny::Channel(bad));
        }
        return Ok(());
    }
    if channel_args.iter().all(|ch| key_ok_rules.iter().any(|(_, _, channels)| acl_channel_allowed_rule(channels, ch))) {
        return Ok(());
    }
    let bad = channel_args.iter().find(|ch| !key_ok_rules.iter().any(|(_, _, channels)| acl_channel_allowed_rule(channels, ch)))
        .cloned().unwrap_or_default();
    Err(AclDeny::Channel(bad))
}

pub fn acl_check(state: &ConnState, resolved: &Resolved, args: &[Vec<u8>]) -> Option<RespValue> {
    if state.user.eq_ignore_ascii_case("default") { return None; }
    if matches!(resolved.top, "AUTH" | "HELLO" | "QUIT" | "RESET") { return None; }
    let Some(user) = acl_get_user(&state.user) else {
        return Some(err("NOPERM User not found"));
    };
    if !user.enabled {
        return Some(err("NOPERM User is disabled"));
    }
    match acl_authorize(&user, resolved, args) {
        Ok(()) => None,
        Err(AclDeny::Command) => Some(err(format!(
            "NOPERM User {} has no permissions to run the '{}' command",
            state.user, resolved.display_lower
        ))),
        Err(AclDeny::Key(_)) => Some(err("NOPERM No permissions to access a key")),
        Err(AclDeny::Channel(_)) => Some(err("NOPERM No permissions to access a channel")),
    }
}

fn resp_write_cmd(stream: &mut TcpStream, args: &[Vec<u8>]) -> std::io::Result<()> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
    stream.write_all(&out)?;
    stream.flush()
}
fn resp_read_line(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        stream.read_exact(&mut b)?;
        line.push(b[0]);
        if line.ends_with(b"\r\n") { line.truncate(line.len() - 2); return Ok(line); }
        if line.len() > 1024 * 1024 { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long")); }
    }
}
fn resp_read_reply(stream: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let line = resp_read_line(stream)?;
    let kind = line.first().copied().unwrap_or(b'-');
    let body = line.get(1..).unwrap_or(&[]).to_vec();
    if kind == b'$' {
        let n = String::from_utf8_lossy(&body).parse::<i64>().unwrap_or(-1);
        if n >= 0 {
            let mut d = vec![0u8; n as usize + 2];
            stream.read_exact(&mut d)?;
            d.truncate(n as usize);
            return Ok((kind, d));
        }
    }
    Ok((kind, body))
}
fn migrate_cmd(stream: &mut TcpStream, args: &[Vec<u8>]) -> Result<(), String> {
    resp_write_cmd(stream, args).map_err(|e| format!("IOERR error or timeout reading from target instance: {}", e))?;
    let (kind, body) = resp_read_reply(stream).map_err(|e| format!("IOERR error or timeout reading from target instance: {}", e))?;
    if kind == b'-' {
        let msg = String::from_utf8_lossy(&body).into_owned();
        if msg.starts_with("BUSYKEY") { return Err(msg); }
        return Err(format!("TARGETERR {}", msg));
    }
    Ok(())
}
fn handle_migrate(args: &[Vec<u8>], state: &ConnState, storage: &Arc<dyn Storage>) -> RespValue {
    if args.len() < 6 { return err("ERR wrong number of arguments for 'migrate' command"); }
    let host = String::from_utf8_lossy(&args[1]).into_owned();
    let port: u16 = match String::from_utf8_lossy(&args[2]).parse() { Ok(p) => p, Err(_) => return err("ERR Invalid TCP port specified") };
    let mut keys: Vec<Vec<u8>> = Vec::new();
    if !args[3].is_empty() { keys.push(args[3].clone()); }
    let db: u32 = match String::from_utf8_lossy(&args[4]).parse() { Ok(v) => v, Err(_) => return err("ERR DB index is out of range") };
    let timeout: u64 = String::from_utf8_lossy(&args[5]).parse().unwrap_or(1000);
    let mut copy = false;
    let mut replace = false;
    let mut auth: Option<(Option<Vec<u8>>, Vec<u8>)> = None;
    let mut i = 6usize;
    while i < args.len() {
        match String::from_utf8_lossy(&args[i]).to_ascii_uppercase().as_str() {
            "COPY" => { copy = true; i += 1; }
            "REPLACE" => { replace = true; i += 1; }
            "AUTH" => {
                if i + 1 >= args.len() { return err("ERR syntax error"); }
                auth = Some((None, args[i + 1].clone())); i += 2;
            }
            "AUTH2" => {
                if i + 2 >= args.len() { return err("ERR syntax error"); }
                auth = Some((Some(args[i + 1].clone()), args[i + 2].clone())); i += 3;
            }
            "KEYS" => {
                keys.extend(args[i + 1..].iter().cloned());
                i = args.len();
            }
            _ => return err("ERR syntax error"),
        }
    }
    if keys.is_empty() { return err("ERR syntax error"); }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let mut entries: Vec<(Vec<u8>, Vec<u8>, Option<i64>)> = Vec::new();
    for k in &keys {
        if let Ok(Some(e)) = storage.kv_get(state.db, k) {
            if e.expire_at_ms.is_none_or(|t| t > now) {
                let mut dump = b"YASQLDUMP1".to_vec();
                dump.extend_from_slice(&(e.value.len() as u64).to_le_bytes());
                dump.extend_from_slice(&e.value);
                let ttl = e.expire_at_ms.map(|t| (t - now).max(0)).unwrap_or(0);
                entries.push((k.clone(), dump, Some(ttl)));
            }
        }
    }
    if entries.is_empty() { return err("NOKEY No keys to migrate"); }
    let target = match (host.as_str(), port).to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return err("IOERR error or timeout connecting to the client"),
    };
    let dur = Duration::from_millis(timeout.max(1));
    let mut stream = match TcpStream::connect_timeout(&target, dur) {
        Ok(s) => s,
        Err(_) => return err("IOERR error or timeout connecting to the client"),
    };
    let _ = stream.set_read_timeout(Some(dur));
    let _ = stream.set_write_timeout(Some(dur));
    if let Some((user, pass)) = auth {
        let mut cmd = vec![b"AUTH".to_vec()];
        if let Some(u) = user { cmd.push(u); }
        cmd.push(pass);
        if let Err(e) = migrate_cmd(&mut stream, &cmd) { return err(e); }
    }
    if let Err(e) = migrate_cmd(&mut stream, &[b"SELECT".to_vec(), db.to_string().into_bytes()]) { return err(e); }
    let timeout_arg = timeout.to_string().into_bytes();
    for (key, dump, _) in &entries {
        let ttl = {
            let e = storage.kv_get(state.db, key).ok().flatten();
            e.and_then(|x| x.expire_at_ms).map(|t| (t - now).max(0)).unwrap_or(0)
        };
        let mut cmd = vec![
            b"RESTORE".to_vec(), key.clone(), ttl.to_string().into_bytes(), dump.clone(),
        ];
        if replace { cmd.push(b"REPLACE".to_vec()); }
        if let Err(e) = migrate_cmd(&mut stream, &cmd) { return err(e); }
    }
    let _ = &timeout_arg;
    if !copy {
        for key in &keys {
            let _ = storage.kv_delete(state.db, key);
            crate::watch::bump(state.db, key);
        }
    }
    simple("OK")
}

struct WutRng(u64);
impl WutRng {
    fn new() -> Self {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        let pid = std::process::id() as u64;
        WutRng(t ^ (pid << 32) ^ 0x9e3779b97f4a7c15)
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn rand(&mut self) -> i32 { (self.next() % 0x7fff_ffff) as i32 }
}
struct LwCanvas { width: i32, height: i32, px: Vec<u8> }
impl LwCanvas {
    fn new(width: i32, height: i32, bg: u8) -> Self {
        LwCanvas { width, height, px: vec![bg; (width.max(0) * height.max(0)) as usize] }
    }
    fn get(&self, x: i32, y: i32) -> u8 {
        if x < 0 || x >= self.width || y < 0 || y >= self.height { 0 }
        else { self.px[(x + y * self.width) as usize] }
    }
    fn set(&mut self, x: i32, y: i32, color: u8) {
        if x >= 0 && x < self.width && y >= 0 && y < self.height {
            let w = self.width as usize;
            self.px[x as usize + y as usize * w] = color;
        }
    }
    fn line(&mut self, mut x1: i32, mut y1: i32, x2: i32, y2: i32, color: u8) {
        let dx = (x2 - x1).abs();
        let dy = (y2 - y1).abs();
        let sx = if x1 < x2 { 1 } else { -1 };
        let sy = if y1 < y2 { 1 } else { -1 };
        let mut err = dx - dy;
        loop {
            self.set(x1, y1, color);
            if x1 == x2 && y1 == y2 { break; }
            let e2 = err * 2;
            if e2 > -dy { err -= dy; x1 += sx; }
            if e2 < dx { err += dx; y1 += sy; }
        }
    }
    fn square(&mut self, x: i32, y: i32, size: f32, angle: f32, color: u8) {
        let size = (size / std::f32::consts::SQRT_2).round();
        let mut k = std::f32::consts::PI / 4.0 + angle;
        let mut px = [0i32; 4];
        let mut py = [0i32; 4];
        for j in 0..4 {
            px[j] = (k.sin() * size).round() as i32 + x;
            py[j] = (k.cos() * size).round() as i32 + y;
            k += std::f32::consts::PI / 2.0;
        }
        for j in 0..4 { self.line(px[j], py[j], px[(j + 1) % 4], py[(j + 1) % 4], color); }
    }
}
fn lolwut5(args: &[Vec<u8>], rng: &mut WutRng) -> RespValue {
    let parse = |i: usize, default: i64| -> Result<i64, RespValue> {
        match args.get(i) {
            None => Ok(default),
            Some(b) => match String::from_utf8_lossy(b).parse::<i64>() {
                Ok(v) => Ok(v),
                Err(_) => Err(err("ERR value is not an integer or out of range")),
            },
        }
    };
    let mut cols = match parse(0, 66) { Ok(v) => v, Err(e) => return e }.clamp(1, 1000) as i32;
    let spr = match parse(1, 8) { Ok(v) => v, Err(e) => return e }.clamp(1, 200) as i32;
    let spc = match parse(2, 12) { Ok(v) => v, Err(e) => return e }.clamp(1, 200) as i32;
    if cols < 1 { cols = 1; }
    let width = cols * 2;
    let padding = if width > 4 { 2 } else { 0 };
    let square_side = (width - padding * 2) as f32 / spr as f32;
    let height = (square_side * spc as f32 + (padding * 2) as f32) as i32;
    let mut canvas = LwCanvas::new(width, height, 0);
    for y in 0..spc {
        for x in 0..spr {
            let mut sx = (x as f32 * square_side + square_side / 2.0 + padding as f32) as i32;
            let mut sy = (y as f32 * square_side + square_side / 2.0 + padding as f32) as i32;
            let mut angle = 0.0f32;
            if y > 1 {
                let mut r = || rng.rand() as f32 / 0x7fff_ffffu32 as f32;
                let mut r1 = r() / spc as f32 * y as f32;
                let mut r2 = r() / spc as f32 * y as f32;
                let mut r3 = r() / spc as f32 * y as f32;
                if rng.rand() % 2 != 0 { r1 = -r1; }
                if rng.rand() % 2 != 0 { r2 = -r2; }
                if rng.rand() % 2 != 0 { r3 = -r3; }
                angle = r1;
                sx += (r2 * square_side / 3.0) as i32;
                sy += (r3 * square_side / 3.0) as i32;
            }
            canvas.square(sx, sy, square_side, angle, 1);
        }
    }
    let mut text = String::new();
    let mut y = 0;
    while y < canvas.height {
        let mut x = 0;
        while x < canvas.width {
            let mut byte = 0u32;
            if canvas.get(x, y) != 0 { byte |= 1 << 0; }
            if canvas.get(x, y + 1) != 0 { byte |= 1 << 1; }
            if canvas.get(x, y + 2) != 0 { byte |= 1 << 2; }
            if canvas.get(x + 1, y) != 0 { byte |= 1 << 3; }
            if canvas.get(x + 1, y + 1) != 0 { byte |= 1 << 4; }
            if canvas.get(x + 1, y + 2) != 0 { byte |= 1 << 5; }
            if canvas.get(x, y + 3) != 0 { byte |= 1 << 6; }
            if canvas.get(x + 1, y + 3) != 0 { byte |= 1 << 7; }
            if let Some(ch) = char::from_u32(0x2800 + byte) { text.push(ch); }
            x += 2;
        }
        if y + 4 < canvas.height { text.push('\n'); }
        y += 4;
    }
    text.push_str("\nGeorg Nees - schotter, plotter on paper, 1968. Redis ver. 8.0.0\n");
    RespValue::Verbatim("txt".into(), text.into_bytes())
}
fn lolwut6(args: &[Vec<u8>], rng: &mut WutRng) -> RespValue {
    let parse = |i: usize, default: i64| -> Result<i64, RespValue> {
        match args.get(i) {
            None => Ok(default),
            Some(b) => match String::from_utf8_lossy(b).parse::<i64>() {
                Ok(v) => Ok(v),
                Err(_) => Err(err("ERR value is not an integer or out of range")),
            },
        }
    };
    let cols = match parse(0, 80) { Ok(v) => v, Err(e) => return e }.clamp(1, 1000) as i32;
    let rows = match parse(1, 20) { Ok(v) => v, Err(e) => return e }.clamp(1, 1000) as i32;
    let mut canvas = LwCanvas::new(cols, rows, 3);
    for color in (1..=2i32).rev() {
        let mut offset = -10i32;
        while offset < canvas.width {
            offset += rng.rand() % 8;
            let xoff = offset;
            let width = 10 + rng.rand() % 9;
            let height = if color == 2 { canvas.height / 2 + rng.rand() % (canvas.height / 2).max(1) }
                else { canvas.height / 2 + rng.rand() % (canvas.height / 3).max(1) };
            let starty = canvas.height - 1;
            for yy in (starty - height + 1)..=starty {
                for xx in xoff..(xoff + width) {
                    canvas.set(xx, yy, color as u8);
                }
            }
            offset += if color == 2 { width / 2 } else { width + 1 };
        }
    }
    let mut offset = -10i32;
    while offset < canvas.width {
        offset += rng.rand() % 8;
        let xoff = offset;
        let width = 5 + rng.rand() % 14;
        let height = canvas.height / 3 + rng.rand() % (canvas.height / 2).max(1);
        let starty = canvas.height - 1;
        let endy = starty - height + 1;
        for yy in endy..=starty {
            for xx in xoff..(xoff + width) {
                if yy == endy && (xx <= xoff + 1 || xx >= xoff + width - 2) { continue; }
                let mut color = 0u8;
                if xx > xoff + 1 && xx < xoff + width - 2 && yy > endy + 1 && yy < starty - 1 {
                    let relx = xx - (xoff + 1);
                    let rely = yy - (endy + 1);
                    if (relx / 2) % 2 != 0 && rely % 2 != 0 {
                        color = if rng.rand() % 2 == 0 { 1 } else { 2 };
                    }
                }
                canvas.set(xx, yy, color);
            }
        }
        offset += width + 5;
    }
    let escapes = ["0;30;40m", "0;90;100m", "0;37;47m", "0;97;107m"];
    let mut text = String::new();
    for y in 0..canvas.height {
        for x in 0..canvas.width {
            let c = canvas.get(x, y).min(3) as usize;
            text.push_str("\x1b[");
            text.push_str(escapes[c]);
            text.push_str(" \x1b[0m");
        }
        if y + 1 < canvas.height { text.push('\n'); }
    }
    text.push_str("\nDedicated to the 8 bit game developers of past and present.\nOriginal 8 bit image from Plaguemon by hikikomori. Redis ver. 8.0.0\n");
    RespValue::Verbatim("txt".into(), text.into_bytes())
}
fn handle_lolwut(args: &[Vec<u8>]) -> RespValue {
    let mut ver = "8.0.0".to_string();
    let mut start = 1usize;
    if args.len() >= 3 && args[1].eq_ignore_ascii_case(b"version") {
        let raw = String::from_utf8_lossy(&args[2]).into_owned();
        let v: i64 = match raw.parse::<i64>() {
            Ok(v) => v,
            Err(_) => return err("ERR value is not an integer or out of range"),
        };
        ver = format!("{}.0.0", v as u32);
        start = 3;
    }
    let rest = &args[start.min(args.len())..];
    let mut rng = WutRng::new();
    if (ver.starts_with("5.") && !ver.starts_with("5.9")) || ver.starts_with("4.9") {
        lolwut5(rest, &mut rng)
    } else if (ver.starts_with("6.") && !ver.starts_with("6.9")) || ver.starts_with("5.9") {
        lolwut6(rest, &mut rng)
    } else {
        RespValue::Verbatim("txt".into(), b"Redis ver. 8.0.0\n".to_vec())
    }
}

type BgState = (Option<Instant>, Option<Instant>, bool);
fn bg_timer() -> &'static Mutex<BgState> {
    static B: OnceLock<Mutex<BgState>> = OnceLock::new();
    B.get_or_init(|| Mutex::new((None, None, false)))
}
static IN_EXEC: AtomicBool = AtomicBool::new(false);
pub fn set_in_exec(v: bool) { IN_EXEC.store(v, Ordering::Relaxed); }
fn bg_active(slot: &Option<Instant>, now: Instant) -> bool {
    slot.is_some_and(|t| now < t)
}
fn handle_bgsave(args: &[Vec<u8>]) -> RespValue {
    let mut schedule = false;
    if args.len() > 1 {
        if args.len() == 2 && args[1].eq_ignore_ascii_case(b"SCHEDULE") {
            schedule = true;
        } else {
            return err("ERR syntax error");
        }
    }
    let now = Instant::now();
    let mut st = bg_timer().lock().unwrap_or_else(|e| e.into_inner());
    if bg_active(&st.0, now) {
        return err("ERR Background save already in progress");
    }
    if bg_active(&st.1, now) || IN_EXEC.load(Ordering::Relaxed) {
        if schedule || IN_EXEC.load(Ordering::Relaxed) {
            st.2 = true;
            return simple("Background saving scheduled");
        }
        return err("ERR Another child process is active (AOF?): can't BGSAVE right now. Use BGSAVE SCHEDULE in order to schedule a BGSAVE whenever possible.");
    }
    st.0 = Some(now + Duration::from_millis(300));
    simple("Background saving started")
}
fn handle_save() -> RespValue {
    let now = Instant::now();
    let st = bg_timer().lock().unwrap_or_else(|e| e.into_inner());
    if bg_active(&st.0, now) {
        return err("ERR Background save already in progress");
    }
    touch_last_save();
    simple("OK")
}
fn handle_bgrewriteaof() -> RespValue {
    let now = Instant::now();
    let mut st = bg_timer().lock().unwrap_or_else(|e| e.into_inner());
    if bg_active(&st.1, now) {
        return err("ERR Background append only file rewriting already in progress");
    }
    if bg_active(&st.0, now) || IN_EXEC.load(Ordering::Relaxed) {
        st.2 = true;
        return simple("Background append only file rewriting scheduled");
    }
    st.1 = Some(now + Duration::from_millis(300));
    simple("Background append only file rewriting started")
}

/// Handle connection/command-framework commands. Returns `None` for data
/// commands that continue into the `yasql-ir` KV VM.
pub fn handle_framework(
    args: &[Vec<u8>],
    resolved: &Resolved,
    state: &mut ConnState,
    cfg: &RedisConfig,
    storage: &Arc<dyn Storage>,
) -> Option<RespValue> {
    match resolved.top {
        "HELLO" => Some(handle_hello(args, state, cfg)),
        "AUTH" => {
            if args.len() > 3 {
                return Some(err("ERR wrong number of arguments for 'auth' command"));
            }
            let user = if args.len() == 3 { Some(args[1].as_slice()) } else { None };
            let pass = args.last().map(|a| a.as_slice()).unwrap_or(b"");
            Some(match authenticate(state, &cfg.password, user, pass) {
                Ok(()) => simple("OK"),
                Err(e) => e,
            })
        }
        "SELECT" => {
            let db = match parse_i64_arg(&args[1]) {
                Ok(v) => v,
                Err(e) => return Some(e),
            };
            if !(0..16).contains(&db) {
                return Some(err("ERR DB index is out of range"));
            }
            state.db = db as u32;
            Some(simple("OK"))
        }
        "RESET" => Some(handle_reset(state, cfg)),
        "CLIENT" => Some(handle_client(args, state, resolved)),
        "COMMAND" => Some(handle_command(args, resolved)),
        "CONFIG" => Some(handle_config(args, resolved)),
        "INFO" => Some(handle_info(args, state, storage)),
        "TIME" => Some(handle_time()),
        "ACL" => Some(handle_acl(args, resolved, state)),
        "MEMORY" => Some(handle_memory(args, resolved, storage)),
        "SLOWLOG" => Some(handle_slowlog(args, resolved)),
        "LATENCY" => Some(handle_latency(args, resolved)),
        "DEBUG" => Some(handle_debug(args, resolved)),
        "MODULE" => Some(handle_module(args, resolved)),
        "LOLWUT" => Some(handle_lolwut(args)),
        "LASTSAVE" => Some(RespValue::Integer(current_last_save())),
        "MIGRATE" => Some(handle_migrate(args, state, storage)),
        "FUNCTION" => Some(crate::script::handle_function(&cfg.ir_runtime, storage, state.db, args, resolved)),
        "FCALL" | "FCALL_RO" => Some(crate::script::handle_fcall(&cfg.ir_runtime, storage, state.db, args)),
        "ASKING" | "READONLY" | "READWRITE" | "RESTORE-ASKING" | "SFLUSH" => {
            Some(err("ERR This instance has cluster support disabled"))
        }
        "ROLE" => Some(RespValue::Array(Some(vec![
            bulk_str("master"),
            RespValue::Integer(0),
            RespValue::Array(Some(vec![])),
        ]))),
        "SAVE" => Some(handle_save()),
        "BGSAVE" => Some(handle_bgsave(args)),
        "BGREWRITEAOF" => Some(handle_bgrewriteaof()),
        "REPLICAOF" | "SLAVEOF" | "FAILOVER" | "PSYNC" | "SYNC" | "REPLCONF" | "MONITOR" => {
            if resolved.top == "MONITOR" {
                Some(simple("OK"))
            } else {
                Some(err("ERR This instance does not support replication"))
            }
        }
        "CLUSTER" => Some(err("ERR This instance has cluster support disabled")),
        "SENTINEL" => Some(err("ERR This instance does not support Sentinel")),
        "FLUSHDB" => {
            if args.len() > 2
                || (args.len() == 2
                    && !matches!(
                        String::from_utf8_lossy(&args[1]).to_ascii_uppercase().as_str(),
                        "ASYNC" | "SYNC"
                    ))
            {
                return Some(err("ERR syntax error"));
            }
            crate::watch::bump_db(state.db);
            Some(match storage.kv_flush(state.db) {
                Ok(_) => simple("OK"),
                Err(e) => err(format!("ERR {}", e.msg)),
            })
        }
        "FLUSHALL" => {
            if args.len() > 2
                || (args.len() == 2
                    && !matches!(
                        String::from_utf8_lossy(&args[1]).to_ascii_uppercase().as_str(),
                        "ASYNC" | "SYNC"
                    ))
            {
                return Some(err("ERR syntax error"));
            }
            crate::watch::bump_all();
            Some(match storage.kv_clear() {
                Ok(_) => simple("OK"),
                Err(e) => err(format!("ERR {}", e.msg)),
            })
        }
        "WAITAOF" => {
            let numlocal = match parse_i64_arg(&args[1]) { Ok(v) => v, Err(e) => return Some(e) };
            if !(0..=1).contains(&numlocal) {
                return Some(err("ERR value is out of range, value must between 0 and 1"));
            }
            let numreplicas = match parse_i64_arg(&args[2]) { Ok(v) => v, Err(e) => return Some(e) };
            if numreplicas < 0 {
                return Some(err("ERR value is out of range, must be positive"));
            }
            let timeout = match parse_i64_arg(&args[3]) { Ok(v) => v, Err(e) => return Some(e) };
            if timeout < 0 {
                return Some(err("ERR timeout is negative"));
            }
            let aof_on = crate::config::get("appendonly").is_some_and(|v| v.eq_ignore_ascii_case("yes"));
            if numlocal == 1 && !aof_on {
                return Some(err("ERR WAITAOF cannot be used when numlocal is set but appendonly is disabled."));
            }
            Some(RespValue::Array(Some(vec![RespValue::Integer(0), RespValue::Integer(0)])))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_redis_8_metadata_and_lookup() {
        let reg = registry();
        let meta: serde_json::Value = serde_json::from_str(COMMANDS_JSON).unwrap();
        assert_eq!(reg.top_indices.len(), meta["command_count"].as_i64().unwrap() as usize);
        assert_eq!(reg.top_indices.len(), 265);
        assert_eq!(reg.specs.len(), 394);
        assert_eq!(reg.list_names.len(), 394);
        assert_eq!(reg.lookup("get").unwrap().arity, 2);
        assert_eq!(reg.lookup("client|id").unwrap().arity, 2);
        assert_eq!(reg.lookup("acl|cat").unwrap().arity, -2);
        assert!(reg.lookup("definitely-not-a-command").is_none());
    }

    #[test]
    fn every_redis_8_metadata_command_resolves_with_required_arity() {
        let reg = registry();
        for spec in &reg.specs {
            let parts: Vec<&str> = spec.name.split('|').collect();
            let min_args = if spec.arity > 0 {
                spec.arity as usize
            } else if spec.arity < 0 {
                (-spec.arity) as usize
            } else {
                1
            };
            if parts.len() == 2 {
                let mut argv: Vec<Vec<u8>> = vec![parts[0].as_bytes().to_vec(), parts[1].as_bytes().to_vec()];
                while argv.len() < min_args {
                    argv.push(b"x".to_vec());
                }
                let resolved = resolve_command(&argv).unwrap_or_else(|e| panic!("{} failed: {:?}", spec.name, e));
                assert_eq!(resolved.spec.name, spec.name);
                assert!(validate_arity(resolved.spec, argv.len()).is_ok(), "{}", spec.name);
            } else if reg.has_subcommands(spec.name) {
                let argv: Vec<Vec<u8>> = vec![spec.name.as_bytes().to_vec()];
                let resolved = resolve_command(&argv).unwrap_or_else(|e| panic!("{} failed: {:?}", spec.name, e));
                assert_eq!(resolved.spec.name, spec.name);
            } else {
                let mut argv: Vec<Vec<u8>> = vec![spec.name.as_bytes().to_vec()];
                while argv.len() < min_args {
                    argv.push(b"x".to_vec());
                }
                let resolved = resolve_command(&argv).unwrap_or_else(|e| panic!("{} failed: {:?}", spec.name, e));
                assert_eq!(resolved.spec.name, spec.name);
                assert!(validate_arity(resolved.spec, argv.len()).is_ok(), "{}", spec.name);
            }
            if parts.len() == 1 && reg.has_subcommands(spec.name) {
                continue;
            }
            if min_args > parts.len() {
                // Fewer than the minimum arguments must report the Redis-style
                // arity error for this command/subcommand.
                let argv: Vec<Vec<u8>> = parts.iter().map(|p| p.as_bytes().to_vec()).collect();
                let resolved = resolve_command(&argv).unwrap();
                let err = validate_arity(resolved.spec, argv.len()).unwrap_err();
                assert_eq!(
                    err,
                    RespValue::Error(format!(
                        "ERR wrong number of arguments for '{}' command",
                        spec.name.to_ascii_lowercase()
                    )),
                    "{}",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn resolve_arity_and_unknown_errors_match_redis_shape() {
        let argv = |parts: &[&str]| -> Vec<Vec<u8>> { parts.iter().map(|s| s.as_bytes().to_vec()).collect() };
        let get = resolve_command(&argv(&["GET", "k"])).unwrap();
        assert_eq!(get.display_lower, "get");
        assert!(validate_arity(get.spec, 2).is_ok());

        let client_id = resolve_command(&argv(&["CLIENT", "ID"])).unwrap();
        assert_eq!(client_id.display_lower, "client|id");
        let e = validate_arity(client_id.spec, 3).unwrap_err();
        assert_eq!(e, RespValue::Error("ERR wrong number of arguments for 'client|id' command".into()));

        let e = resolve_command(&argv(&["CLIENT", "FOO"])).unwrap_err();
        assert!(matches!(e, RespValue::Error(m) if m.contains("unknown subcommand 'FOO'")));
        let e = resolve_command(&argv(&["NOPE", "a"])).unwrap_err();
        assert!(matches!(e, RespValue::Error(m) if m.starts_with("ERR unknown command 'NOPE'")));
    }


}
