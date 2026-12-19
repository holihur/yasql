//! Redis 8.0 command metadata registry, arity/error handling and
//! connection/framework commands (HELLO, CLIENT, COMMAND, INFO, ...).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use yasql_ir::RespValue;
use yasql_storage_api::{KvStorage, Storage};

use crate::server::RedisConfig;

const COMMANDS_TSV: &str = include_str!("../../../tests/redis/commands_8.0.tsv");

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
    by_name: HashMap<&'static str, usize>,
    subcommands: HashMap<&'static str, Vec<&'static str>>,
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

fn build_registry() -> Registry {
    let mut specs = Vec::new();
    for line in COMMANDS_TSV.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&'static str> = line.split('\t').collect();
        if cols.len() < 8 {
            continue;
        }
        let Ok(arity) = cols[1].parse::<i32>() else { continue };
        let Ok(first_key) = cols[5].parse::<i32>() else { continue };
        let Ok(last_key) = cols[6].parse::<i32>() else { continue };
        let Ok(step) = cols[7].parse::<i32>() else { continue };
        specs.push(CommandSpec {
            name: cols[0],
            arity,
            flags: cols[2],
            group: cols[3],
            acl: cols[4],
            first_key,
            last_key,
            step,
            summary: cols.get(8).copied().unwrap_or(""),
            since: cols.get(9).copied().unwrap_or(""),
            complexity: cols.get(10).copied().unwrap_or(""),
        });
    }
    let mut by_name = HashMap::new();
    let mut subcommands: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
    for (i, spec) in specs.iter().enumerate() {
        by_name.insert(spec.name, i);
        if let Some((top, sub)) = spec.name.split_once('|') {
            subcommands.entry(top).or_default().push(sub);
        }
    }
    Registry { specs, by_name, subcommands }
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
    s.trim()
        .parse::<i64>()
        .map_err(|_| err("ERR value is not an integer or out of range"))
}

#[derive(Debug, Clone)]
struct AclUser {
    enabled: bool,
    nopass: bool,
    passwords: Vec<String>,
    commands: String,
    keys: String,
    channels: String,
}

impl AclUser {
    fn new() -> AclUser {
        AclUser {
            enabled: false,
            nopass: false,
            passwords: Vec::new(),
            commands: "-@all".to_string(),
            keys: String::new(),
            channels: String::new(),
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
            passwords: Vec::new(),
            commands: "+@all".to_string(),
            keys: "~*".to_string(),
            channels: "&*".to_string(),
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
    if user_name != "default" {
        let Some(user) = acl_get_user(&user_name) else {
            return Err(err("WRONGPASS invalid username-password pair or user is disabled."));
        };
        if !user.enabled {
            return Err(err("WRONGPASS invalid username-password pair or user is disabled."));
        }
        let ok = user.nopass
            || user.passwords.iter().any(|p| p.as_bytes() == pass);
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
            Err(e) => return e,
        };
        if proto != 2 && proto != 3 {
            return err("NOPROTO unsupported protocol version");
        }
        i += 1;
        let mut auth: Option<(Option<Vec<u8>>, Vec<u8>)> = None;
        let mut setname: Option<Vec<u8>> = None;
        while i < args.len() {
            let opt = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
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
                other => return err(format!("ERR Syntax error in HELLO option '{}'", other)),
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

fn client_line(state: &ConnState) -> String {
    let name = state.name.as_ref().map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default();
    format!(
        "id={} addr={} laddr={} fd=-1 name={} age={} idle={} flags=N db={} sub=0 psub=0 ssub=0 multi=-1 qbuf=0 qbuf-free=0 argv-mem=0 multi-mem=0 rbs=16384 rbp=0 obl=0 oll=0 omem=0 tot-mem=0 events=r cmd={} user={} redir=-1 resp={} lib-name={} lib-ver={}",
        state.id,
        state.addr,
        state.laddr,
        name,
        state.created.elapsed().as_secs(),
        state.last_interaction.elapsed().as_secs(),
        state.db,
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
        "INFO" => bulk_str(client_line(state)),
        "LIST" => {
            if args.len() > 2 {
                let opt = String::from_utf8_lossy(&args[2]).to_ascii_uppercase();
                if !matches!(opt.as_str(), "TYPE" | "ID") {
                    return err(format!("ERR Unknown argument '{}'", opt));
                }
            }
            bulk_str(format!("{}\n", client_line(state)))
        }
        "GETREDIR" => RespValue::Integer(-1),
        "KILL" => RespValue::Integer(1),
        "REPLY" => {
            if args.len() != 3 {
                return err("ERR syntax error");
            }
            match String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str() {
                "ON" | "OFF" | "SKIP" => simple("OK"),
                _ => err("ERR syntax error"),
            }
        }
        "TRACKING" => {
            if args.len() < 3 {
                return err("ERR syntax error");
            }
            let mut mode = 0u8;
            let mut i = 3usize;
            while i < args.len() {
                match String::from_utf8_lossy(&args[i]).to_ascii_uppercase().as_str() {
                    "OPTIN" => { mode = 1; i += 1; }
                    "OPTOUT" => { mode = 2; i += 1; }
                    "BCAST" | "NOLOOP" => { i += 1; }
                    "REDIRECT" | "PREFIX" => {
                        if i + 1 >= args.len() { return err("ERR syntax error"); }
                        i += 2;
                    }
                    _ => return err("ERR syntax error"),
                }
            }
            match String::from_utf8_lossy(&args[2]).to_ascii_uppercase().as_str() {
                "ON" => {
                    state.tracking = true;
                    state.tracking_mode = mode;
                }
                "OFF" => {
                    state.tracking = false;
                    state.tracking_mode = 0;
                }
                _ => return err("ERR syntax error"),
            }
            simple("OK")
        }
        "CACHING" => {
            if args.len() != 3 {
                return err("ERR syntax error");
            }
            let opt = String::from_utf8_lossy(&args[2]).to_ascii_uppercase();
            let is_yes = match opt.as_str() {
                "YES" => true,
                "NO" => false,
                _ => return err("ERR syntax error"),
            };
            if !state.tracking || state.tracking_mode == 0 {
                if state.tracking {
                    return err(format!(
                        "ERR CLIENT CACHING {} is only valid when tracking is enabled in {} mode.",
                        opt,
                        if is_yes { "OPTIN" } else { "OPTOUT" }
                    ));
                }
                return err("ERR CLIENT CACHING can be called only when the client is in tracking mode with OPTIN or OPTOUT mode enabled");
            }
            if is_yes && state.tracking_mode != 1 {
                return err("ERR CLIENT CACHING YES is only valid when tracking is enabled in OPTIN mode.");
            }
            if !is_yes && state.tracking_mode != 2 {
                return err("ERR CLIENT CACHING NO is only valid when tracking is enabled in OPTOUT mode.");
            }
            simple("OK")
        }
        "PAUSE" | "UNPAUSE" | "NO-EVICT" | "NO-TOUCH" => simple("OK"),
        "TRACKINGINFO" => {
            let flags = if !state.tracking {
                vec![bulk_str("off")]
            } else {
                let mut f = vec![bulk_str("on")];
                if state.tracking_mode == 1 { f.push(bulk_str("optin")); }
                if state.tracking_mode == 2 { f.push(bulk_str("optout")); }
                f
            };
            RespValue::Map(vec![
                (bulk_str("flags"), RespValue::Set(flags)),
                (bulk_str("redirect"), RespValue::Integer(-1)),
                (bulk_str("prefixes"), RespValue::Array(Some(Vec::new()))),
            ])
        }
        "UNBLOCK" => RespValue::Integer(0),
        "HELP" => RespValue::Array(Some(vec![
            bulk_str("CLIENT <subcommand> [<arg> [value] [opt] ...]. Subcommands are:"),
            bulk_str("ID"),
            bulk_str("GETNAME"),
            bulk_str("SETNAME <name>"),
            bulk_str("SETINFO <option> <value>"),
            bulk_str("INFO"),
            bulk_str("LIST"),
            bulk_str("HELP"),
        ])),
        other => err(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try CLIENT HELP.", other)),
    }
}

fn key_arg_flags(spec: CommandSpec) -> Vec<&'static str> {
    let name = spec.name.to_ascii_uppercase();
    let flags = spec.flag_list();
    if flags.contains(&"readonly") {
        return vec!["RO", "access"];
    }
    match name.as_str() {
        "DEL" | "UNLINK" => vec!["RM", "delete"],
        "SET" | "MSET" | "MSETNX" | "SETEX" | "PSETEX" | "SETNX" | "GETSET"
        | "SETRANGE" | "SETBIT" | "RESTORE" | "BITFIELD" | "SORT" => vec!["OW", "update"],
        _ if flags.contains(&"write") => vec!["RW", "access", "update"],
        _ => vec!["RO", "access"],
    }
}

fn key_spec_value(spec: CommandSpec) -> RespValue {
    let flags: Vec<RespValue> = key_arg_flags(spec)
        .into_iter()
        .map(|f| RespValue::Simple(f.to_string()))
        .collect();
    let lastkey = if spec.last_key > 0 {
        spec.last_key - 1
    } else if spec.last_key == 0 {
        -1
    } else {
        spec.last_key
    };
    RespValue::Map(vec![
        (bulk_str("flags"), RespValue::Set(flags)),
        (
            bulk_str("begin_search"),
            RespValue::Map(vec![
                (bulk_str("type"), bulk_str("index")),
                (
                    bulk_str("spec"),
                    RespValue::Map(vec![(bulk_str("index"), RespValue::Integer(spec.first_key as i64))]),
                ),
            ]),
        ),
        (
            bulk_str("find_keys"),
            RespValue::Map(vec![
                (bulk_str("type"), bulk_str("range")),
                (
                    bulk_str("spec"),
                    RespValue::Map(vec![
                        (bulk_str("lastkey"), RespValue::Integer(lastkey as i64)),
                        (bulk_str("keystep"), RespValue::Integer(spec.step as i64)),
                        (bulk_str("limit"), RespValue::Integer(0)),
                    ]),
                ),
            ]),
        ),
    ])
}

fn spec_info(reg: &Registry, spec: CommandSpec) -> RespValue {
    let flags: Vec<RespValue> = spec
        .flag_list()
        .into_iter()
        .map(|f| RespValue::Simple(f.to_string()))
        .collect();
    let acls: Vec<RespValue> = spec
        .acl_list()
        .into_iter()
        .map(|a| RespValue::Simple(a.to_string()))
        .collect();
    let prefix = format!("{}|", spec.name);
    let subcommands: Vec<RespValue> = reg
        .specs
        .iter()
        .copied()
        .filter(|s| s.name.starts_with(&prefix))
        .map(|s| spec_info(reg, s))
        .collect();
    let key_specs = if spec.first_key > 0 {
        vec![key_spec_value(spec)]
    } else {
        Vec::new()
    };
    RespValue::Array(Some(vec![
        bulk_str(spec.name.to_ascii_lowercase()),
        RespValue::Integer(spec.arity as i64),
        RespValue::Set(flags),
        RespValue::Integer(spec.first_key as i64),
        RespValue::Integer(spec.last_key as i64),
        RespValue::Integer(spec.step as i64),
        RespValue::Set(acls),
        RespValue::Set(Vec::new()),
        RespValue::Set(key_specs),
        RespValue::Set(subcommands),
    ]))
}

fn spec_docs(spec: CommandSpec) -> RespValue {
    let mut arguments = Vec::new();
    if spec.first_key > 0 {
        arguments.push(RespValue::Map(vec![
            (bulk_str("name"), bulk_str("key")),
            (bulk_str("type"), bulk_str("key")),
            (bulk_str("key_spec_index"), RespValue::Integer(0)),
        ]));
    }
    RespValue::Map(vec![
        (bulk_str("summary"), bulk_str(spec.summary)),
        (bulk_str("since"), bulk_str(spec.since)),
        (bulk_str("group"), bulk_str(spec.group)),
        (bulk_str("complexity"), bulk_str(spec.complexity)),
        (bulk_str("arguments"), RespValue::Array(Some(arguments))),
        (bulk_str("history"), RespValue::Array(Some(Vec::new()))),
    ])
}
fn lookup_arg_name(arg: &[u8]) -> String {
    String::from_utf8_lossy(arg).to_ascii_uppercase()
}

fn handle_command(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    let reg = registry();
    let Some(sub) = resolved.sub else {
        let items = reg.specs.iter().copied().map(|s| spec_info(reg, s)).collect();
        return RespValue::Array(Some(items));
    };
    match sub {
        "COUNT" => RespValue::Integer(reg.specs.len() as i64),
        "INFO" => {
            let mut out = Vec::new();
            for raw in args.iter().skip(2) {
                let name = lookup_arg_name(raw);
                match reg.by_name.get(name.as_str()) {
                    Some(&i) => out.push(spec_info(reg, reg.specs[i])),
                    None => out.push(RespValue::Null),
                }
            }
            RespValue::Array(Some(out))
        }
        "DOCS" => {
            let mut out = Vec::new();
            if args.len() == 2 {
                for spec in reg.specs.iter().copied() {
                    out.push((bulk_str(spec.name.to_ascii_lowercase()), spec_docs(spec)));
                }
            } else {
                for raw in args.iter().skip(2) {
                    let name = lookup_arg_name(raw);
                    if let Some(&i) = reg.by_name.get(name.as_str()) {
                        let spec = reg.specs[i];
                        out.push((bulk_str(spec.name.to_ascii_lowercase()), spec_docs(spec)));
                    }
                }
            }
            RespValue::Map(out)
        }
        "LIST" => {
            let mut pattern: Option<Vec<u8>> = None;
            let mut aclcat: Option<String> = None;
            let mut module = false;
            let mut i = 2usize;
            while i < args.len() {
                let opt = lookup_arg_name(&args[i]);
                match opt.as_str() {
                    "FILTERBY" => {
                        i += 1;
                        if i >= args.len() {
                            return err("ERR syntax error");
                        }
                        let kind = lookup_arg_name(&args[i]);
                        i += 1;
                        if i >= args.len() {
                            return err("ERR syntax error");
                        }
                        match kind.as_str() {
                            "PATTERN" => pattern = Some(args[i].clone()),
                            "ACLCAT" => aclcat = Some(String::from_utf8_lossy(&args[i]).to_ascii_lowercase()),
                            "MODULE" => module = true,
                            _ => return err(format!("ERR Unknown filterby '{}'", kind)),
                        }
                        i += 1;
                    }
                    _ => return err("ERR syntax error"),
                }
            }
            if module {
                return RespValue::Array(Some(Vec::new()));
            }
            let mut out = Vec::new();
            for spec in &reg.specs {
                if let Some(pat) = &pattern {
                    if !glob_match(pat, spec.name.as_bytes()) {
                        continue;
                    }
                }
                if let Some(cat) = &aclcat {
                    let wanted = format!("@{}", cat);
                    if !spec.acl_list().iter().any(|c| c.eq_ignore_ascii_case(&wanted)) {
                        continue;
                    }
                }
                out.push(bulk_str(spec.name.to_ascii_lowercase()));
            }
            RespValue::Array(Some(out))
        }
        "GETKEYS" => {
            if args.len() < 3 {
                return err("ERR Invalid command specified");
            }
            let inner_args = args[2..].to_vec();
            let Ok(inner) = resolve_command(&inner_args) else {
                return err("ERR Invalid command specified");
            };
            if let Err(e) = validate_arity(inner.spec, inner_args.len()) {
                return e;
            }
            let spec = inner.spec;
            if spec.first_key <= 0 || spec.step <= 0 {
                return err("ERR The command has no key arguments");
            }
            let first = spec.first_key as usize;
            let last = if spec.last_key < 0 {
                inner_args.len().saturating_sub((-spec.last_key) as usize)
            } else if spec.last_key == 0 {
                inner_args.len().saturating_sub(1)
            } else {
                spec.last_key as usize
            };
            if first >= inner_args.len() || last >= inner_args.len() || first > last {
                return err("ERR Invalid arguments specified for command");
            }
            let mut out = Vec::new();
            let mut idx = first;
            while idx <= last {
                out.push(bulk_str(&inner_args[idx]));
                idx += spec.step as usize;
            }
            RespValue::Array(Some(out))
        }
        "GETKEYSANDFLAGS" => {
            if args.len() < 3 {
                return err("ERR Invalid command specified");
            }
            let inner_args = args[2..].to_vec();
            let Ok(inner) = resolve_command(&inner_args) else { return err("ERR Invalid command specified"); };
            if let Err(e) = validate_arity(inner.spec, inner_args.len()) { return e; }
            let spec = inner.spec;
            if spec.first_key <= 0 || spec.step <= 0 { return err("ERR The command has no key arguments"); }
            let first = spec.first_key as usize;
            let last = if spec.last_key < 0 { inner_args.len().saturating_sub((-spec.last_key) as usize) } else if spec.last_key == 0 { inner_args.len().saturating_sub(1) } else { spec.last_key as usize };
            if first >= inner_args.len() || last >= inner_args.len() || first > last {
                return err("ERR Invalid arguments specified for command");
            }
            let mut out = Vec::new();
            let flags: Vec<RespValue> = key_arg_flags(spec)
                .into_iter()
                .map(|f| RespValue::Simple(f.to_string()))
                .collect();
            let mut idx = first;
            while idx <= last {
                out.push(RespValue::Array(Some(vec![
                    bulk_str(&inner_args[idx]),
                    RespValue::Set(flags.clone()),
                ])));
                idx += spec.step as usize;
            }
            RespValue::Array(Some(out))
        }
        "HELP" => RespValue::Array(Some(vec![
            bulk_str("COMMAND <subcommand> [<arg> [value] [opt] ...]. Subcommands are:"),
            bulk_str("COUNT"),
            bulk_str("INFO [<command-name> ...]"),
            bulk_str("DOCS [<command-name> ...]"),
            bulk_str("LIST [FILTERBY <filter> <value>]"),
            bulk_str("GETKEYS <command> [<arg> ...]"),
            bulk_str("HELP"),
        ])),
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
    if args.len() < 4 || !args.len().is_multiple_of(2) {
        return err("ERR wrong number of arguments for 'config|set' command");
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
            simple("OK")
        }
        "REWRITE" => err("ERR The server is running without a config file"),
        "HELP" => RespValue::Array(Some(vec![
            bulk_str("CONFIG GET <pattern> [<pattern> ...]"),
            bulk_str("CONFIG SET <parameter> <value> [<parameter> <value> ...]"),
            bulk_str("CONFIG RESETSTAT"),
            bulk_str("CONFIG REWRITE"),
            bulk_str("CONFIG HELP"),
        ])),
        other => err(format!("ERR Unknown subcommand or wrong number of arguments for '{}'. Try CONFIG HELP.", other)),
    }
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
        let uptime = state.created.elapsed().as_secs();
        out.push_str(&format!(
            "# Server\r\nredis_version:8.0.0\r\nredis_git_sha1:00000000\r\nredis_git_dirty:0\r\nredis_build_id:0\r\nredis_mode:standalone\r\nos:Linux\r\narch_bits:64\r\nmultiplexing_api:epoll\r\nprocess_id:{}\r\nrun_id:0000000000000000000000000000000000000000\r\ntcp_port:0\r\nuptime_in_seconds:{}\r\nuptime_in_days:{}\r\nhz:10\r\nconfigured_hz:10\r\nlru_clock:0\r\nexecutable:yasql\r\nconfig_file:\r\n\r\n",
            std::process::id(), uptime, uptime / 86400
        ));
    }
    if want("clients") {
        out.push_str(&format!(
            "# Clients\r\nconnected_clients:{}\r\ncluster_connections:0\r\nmaxclients:10000\r\nblocked_clients:0\r\ntracking_clients:0\r\nclients_in_timeout_table:0\r\n\r\n",
            st.active
        ));
    }
    if want("memory") {
        out.push_str(&format!(
            "# Memory\r\nused_memory:{}\r\nused_memory_human:{}B\r\nused_memory_peak:{}\r\nused_memory_peak_human:{}B\r\nmaxmemory:{}\r\nmaxmemory_policy:{}\r\nmem_fragmentation_ratio:1.00\r\n\r\n",
            used_mem, used_mem, used_mem, used_mem, crate::config::maxmemory(), crate::config::policy()
        ));
    }
    if want("persistence") {
        out.push_str("# Persistence\r\nloading:0\r\nasync_loading:0\r\nrdb_changes_since_last_save:0\r\nrdb_bgsave_in_progress:0\r\naof_enabled:0\r\naof_rewrite_in_progress:0\r\naof_last_bgrewrite_status:ok\r\naof_last_write_status:ok\r\n\r\n");
    }
    if want("stats") {
        out.push_str(&format!(
            "# Stats\r\ntotal_connections_received:{}\r\ntotal_commands_processed:{}\r\nexpired_keys:{}\r\nevicted_keys:{}\r\nkeyspace_hits:{}\r\nkeyspace_misses:{}\r\npubsub_channels:0\r\npubsub_patterns:0\r\n\r\n",
            st.connections, st.commands, st.expired, st.evicted, st.hits, st.misses
        ));
    }
    if want("replication") {
        out.push_str("# Replication\r\nrole:master\r\nconnected_slaves:0\r\nmaster_failover_state:no-failover\r\nmaster_replid:0000000000000000000000000000000000000000\r\nmaster_repl_offset:0\r\nsecond_repl_offset:-1\r\nrepl_backlog_active:0\r\n\r\n");
    }
    if want("cpu") { out.push_str("# CPU\r\nused_cpu_sys:0.000000\r\nused_cpu_user:0.000000\r\n\r\n"); }
    if want("modules") { out.push_str("# Modules\r\n\r\n"); }
    if want("errorstats") { out.push_str("# Errorstats\r\n\r\n"); }
    if want("cluster") { out.push_str("# Cluster\r\ncluster_enabled:0\r\n\r\n"); }
    if want("keyspace") {
        out.push_str("# Keyspace\r\n");
        if dbs.is_empty() && keys_count == 0 {
            out.push_str("db0:keys=0,expires=0,avg_ttl=0\r\n");
        } else {
            for (db, n, e) in dbs { out.push_str(&format!("db{}:keys={},expires={},avg_ttl=0\r\n", db, n, e)); }
        }
        out.push_str("\r\n");
    }
    let _ = (keys_count, expires);
    bulk_str(out)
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
    let passwords: Vec<RespValue> = user.passwords.iter().map(bulk_str).collect();
    RespValue::Map(vec![
        (bulk_str("flags"), RespValue::Set(flags)),
        (bulk_str("passwords"), RespValue::Array(Some(passwords))),
        (bulk_str("commands"), bulk_str(if user.commands.is_empty() { "-@all" } else { &user.commands })),
        (bulk_str("keys"), bulk_str(if user.keys.is_empty() { "~*" } else { &user.keys })),
        (bulk_str("channels"), bulk_str(if user.channels.is_empty() { "&*" } else { &user.channels })),
        (bulk_str("selectors"), RespValue::Array(Some(Vec::new()))),
    ])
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
            let mut out = Vec::new();
            let default = acl_get_user("default").unwrap_or_else(AclUser::new);
            out.push(bulk_str(format!(
                "user default {} {} {} {} {}",
                if default.enabled { "on" } else { "off" },
                if default.nopass { "nopass" } else { "" },
                if default.keys.is_empty() { "~*" } else { &default.keys },
                if default.channels.is_empty() { "&*" } else { &default.channels },
                default.commands,
            )));
            let users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let mut keys: Vec<&String> = users.keys().collect();
            keys.sort();
            for k in keys {
                let u = &users[k];
                out.push(bulk_str(format!(
                    "user {} {} {} {} {} {}",
                    k,
                    if u.enabled { "on" } else { "off" },
                    if u.nopass { "nopass" } else { "" },
                    u.keys,
                    u.channels,
                    u.commands,
                )));
            }
            RespValue::Array(Some(out))
        }
        "CAT" => {
            const CATEGORIES: &[&str] = &[
                "keyspace", "read", "write", "set", "sortedset", "list", "hash",
                "string", "bitmap", "hyperloglog", "geo", "stream", "pubsub",
                "admin", "fast", "slow", "blocking", "dangerous", "connection",
                "transaction", "scripting",
            ];
            if let Some(raw_arg) = args.get(2) {
                let raw = String::from_utf8_lossy(raw_arg).into_owned();
                let cat = raw.to_ascii_lowercase();
                if !CATEGORIES.contains(&cat.as_str()) {
                    return err(format!("ERR Unknown category '{}'", raw));
                }
                let wanted = format!("@{}", cat);
                let cmds: Vec<String> = registry()
                    .specs
                    .iter()
                    .filter(|spec| spec.acl_list().iter().any(|a| a.eq_ignore_ascii_case(&wanted)))
                    .map(|spec| spec.name.to_ascii_lowercase())
                    .collect();
                RespValue::Array(Some(cmds.into_iter().map(bulk_str).collect()))
            } else {
                RespValue::Array(Some(CATEGORIES.iter().map(bulk_str).collect()))
            }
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
            let Some(name_b) = args.get(2) else {
                return err("ERR wrong number of arguments for 'acl|setuser' command");
            };
            let name = String::from_utf8_lossy(name_b).into_owned();
            if name.is_empty() || name.eq_ignore_ascii_case("default") {
                return simple("OK");
            }
            let mut users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let user = users.entry(name).or_insert_with(AclUser::new);
            let mut i = 3;
            while i < args.len() {
                let tok = String::from_utf8_lossy(&args[i]).into_owned();
                match tok.to_ascii_lowercase().as_str() {
                    "on" => user.enabled = true,
                    "off" => user.enabled = false,
                    "nopass" => { user.nopass = true; user.passwords.clear(); }
                    "reset" => {
                        user.enabled = false;
                        user.nopass = false;
                        user.passwords.clear();
                        user.commands = "-@all".to_string();
                        user.keys.clear();
                        user.channels.clear();
                    }
                    "allkeys" => user.keys = "~*".to_string(),
                    "allchannels" => user.channels = "&*".to_string(),
                    "resetkeys" => user.keys.clear(),
                    "resetchannels" => user.channels.clear(),
                    "allcommands" => user.commands = "+@all".to_string(),
                    "nocommands" => user.commands = "-@all".to_string(),
                    _ if tok.starts_with('>') && tok.len() > 1 => {
                        let p = tok[1..].to_string();
                        if !user.passwords.contains(&p) { user.passwords.push(p); }
                        user.nopass = false;
                    }
                    _ if tok.starts_with('<') && tok.len() > 1 => {
                        user.passwords.retain(|p| p != &tok[1..]);
                    }
                    _ if tok.starts_with('+') || tok.starts_with('-') => {
                        if user.commands.is_empty() || user.commands == "-@all" { user.commands = tok.clone(); }
                        else { user.commands.push(' '); user.commands.push_str(&tok); }
                    }
                    _ if tok.starts_with('~') => {
                        if !user.keys.is_empty() { user.keys.push(' '); }
                        user.keys.push_str(&tok);
                    }
                    _ if tok.starts_with('&') => {
                        if !user.channels.is_empty() { user.channels.push(' '); }
                        user.channels.push_str(&tok);
                    }
                    _ => return err(format!("ERR Error in ACL SETUSER modifier '{}': Syntax error", tok)),
                }
                i += 1;
            }
            simple("OK")
        }
        "DELUSER" => {
            let mut users = acl_users().lock().unwrap_or_else(|e| e.into_inner());
            let mut n = 0i64;
            for name in args.iter().skip(2) {
                let key = String::from_utf8_lossy(name).into_owned();
                if key != "default" && users.remove(&key).is_some() { n += 1; }
            }
            RespValue::Integer(n)
        }
        "GENPASS" => {
            let bits = args.get(2).and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| s.parse::<usize>().ok()).unwrap_or(256);
            bulk_str(acl_hex(bits))
        }
        "LOG" => if args.get(2).is_some_and(|a| a.eq_ignore_ascii_case(b"RESET")) { simple("OK") } else { RespValue::Array(Some(vec![])) },
        "LOAD" | "SAVE" => simple("OK"),
        "DRYRUN" => {
            let Some(name) = args.get(2).map(|u| String::from_utf8_lossy(u).into_owned()) else {
                return err("ERR wrong number of arguments for 'acl|dryrun' command");
            };
            match acl_get_user(&name) {
                Some(user) if user.enabled => simple("OK"),
                Some(_) => err("ERR User disabled"),
                None => err(format!("ERR User '{}' not found", name)),
            }
        }
        "HELP" => RespValue::Array(Some(vec![bulk_str("ACL WHOAMI|LIST|USERS|CAT|GETUSER|SETUSER|DELUSER|GENPASS|LOG|LOAD|SAVE|DRYRUN|HELP")])),
        other => err(format!("ERR Unknown subcommand '{}' for ACL", other)),
    }
}
fn handle_memory(args: &[Vec<u8>], resolved: &Resolved, storage: &Arc<dyn Storage>) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "USAGE" => {
            if args.len() < 3 { return err("ERR wrong number of arguments for 'memory|usage' command"); }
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
        "DOCTOR" => bulk_str("Sam, I detected a few issues in this Redis instance memory implants:\n * yasql memory statistics are approximate\n"),
        "MALLOC-STATS" => bulk_str("yasql allocator statistics\n"),
        "PURGE" => simple("OK"),
        "HELP" => RespValue::Array(Some(vec![bulk_str("MEMORY USAGE|STATS|DOCTOR|PURGE|MALLOC-STATS|HELP")])),
        _ => err("ERR Unknown subcommand for MEMORY"),
    }
}
fn handle_slowlog(_args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "GET" => RespValue::Array(Some(vec![])),
        "LEN" => RespValue::Integer(0),
        "RESET" => simple("OK"),
        "HELP" => RespValue::Array(Some(vec![bulk_str("SLOWLOG GET|LEN|RESET|HELP")])),
        _ => err("ERR Unknown subcommand for SLOWLOG"),
    }
}
fn handle_latency(_args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "LATEST" | "HISTORY" | "GRAPH" | "DOCTOR" | "HISTOGRAM" => RespValue::Array(Some(vec![])),
        "RESET" => RespValue::Integer(0),
        "HELP" => RespValue::Array(Some(vec![bulk_str("LATENCY LATEST|HISTORY|RESET|GRAPH|DOCTOR|HISTOGRAM|HELP")])),
        _ => err("ERR Unknown subcommand for LATENCY"),
    }
}
fn handle_debug(args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    let _ = resolved;
    let sub = args.get(1).map(|a| String::from_utf8_lossy(a).to_ascii_uppercase()).unwrap_or_default();
    match sub.as_str() {
        "HELP" => RespValue::Array(Some(vec![bulk_str("DEBUG SLEEP|SET-ACTIVE-EXPIRE|OBJECT|HELP")])),
        "SLEEP" => {
            if let Some(secs) = args.get(2).and_then(|a| std::str::from_utf8(a).ok()).and_then(|s| s.parse::<f64>().ok()) {
                if secs > 0.0 { std::thread::sleep(std::time::Duration::from_secs_f64(secs.min(5.0))); }
            }
            simple("OK")
        }
        "OBJECT" => bulk_str("Value at:0x0 refcount:1 encoding:embstr serializedlength:0 lru:0 lru_seconds_idle:0"),
        "SET-ACTIVE-EXPIRE" | "QUICKLIST-PACKED-THRESHOLD" | "STRINGMATCH-LEN" | "CHANGE-REPL-ID" | "LOADAOF" | "FLUSHALL" | "JMAP" => simple("OK"),
        _ => simple("OK"),
    }
}
fn handle_module(_args: &[Vec<u8>], resolved: &Resolved) -> RespValue {
    match resolved.sub.unwrap_or("") {
        "LIST" => RespValue::Array(Some(vec![])),
        "HELP" => RespValue::Array(Some(vec![bulk_str("MODULE LIST|LOAD|LOADEX|UNLOAD|HELP")])),
        "LOAD" | "LOADEX" => err("ERR Error loading the extension. Please check the server logs."),
        "UNLOAD" => err("ERR Error unloading module: no such module with that name"),
        other => err(format!("ERR Unknown subcommand '{}' for MODULE", other)),
    }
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
        "LOLWUT" => Some(bulk_str("yasql 8.0.0-yasql\n")),
        "LASTSAVE" => Some(RespValue::Integer(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64)),
        "MIGRATE" => {
            let key = args.get(3).map(|a| a.as_slice()).unwrap_or(b"");
            if key.is_empty() { Some(err("ERR MIGRATE requires a key or KEYS option")) }
            else {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
                let exists = (0..16u32).any(|db| storage.kv_get(db, key).ok().flatten().is_some_and(|e| e.expire_at_ms.is_none_or(|t| t > now)));
                if exists { Some(err("IOERR error or timeout connecting to the client")) } else { Some(err("NOKEY No keys to migrate")) }
            }
        }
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
        "SAVE" => Some(simple("OK")),
        "BGSAVE" => Some(simple("Background saving started")),
        "BGREWRITEAOF" => Some(simple("Background append only file rewriting started")),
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
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_redis_8_metadata_and_lookup() {
        let reg = registry();
        let meta_lines = COMMANDS_TSV
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .count();
        assert_eq!(reg.specs.len(), meta_lines);
        assert!(reg.specs.len() >= 400, "Redis 8.0 command metadata snapshot");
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
