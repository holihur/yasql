//! Runtime Redis CONFIG state (process-wide).
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn defaults() -> HashMap<String, String> {
    let mut m = HashMap::new();
    for (k, v) in [
        ("appendonly", "no"), ("dbfilename", "dump.rdb"), ("databases", "16"),
        ("dir", ""), ("loglevel", "notice"), ("lua-time-limit", "5000"),
        ("maxmemory", "0"), ("maxmemory-policy", "noeviction"),
        ("maxmemory-samples", "5"), ("maxmemory-eviction-tenacity", "10"), ("maxmemory-clients", "0"),
        ("notify-keyspace-events", ""), ("protected-mode", "yes"),
        ("replica-read-only", "yes"), ("save", ""), ("tcp-keepalive", "300"),
        ("timeout", "0"), ("hz", "10"), ("slowlog-log-slower-than", "10000"),
        ("slowlog-max-len", "128"),
        ("appendfsync", "everysec"), ("latency-monitor-threshold", "0"), ("port", "0"),
        ("list-max-listpack-size", "-2"), ("hash-max-listpack-entries", "512"),
        ("hash-max-listpack-value", "64"), ("set-max-intset-entries", "512"),
        ("zset-max-listpack-entries", "128"), ("zset-max-listpack-value", "64"),
    ] { m.insert(k.to_string(), v.to_string()); }
    m
}
fn map() -> &'static Mutex<HashMap<String, String>> {
    static M: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(defaults()))
}
pub fn get(name: &str) -> Option<String> {
    map().lock().unwrap_or_else(|e| e.into_inner()).get(&name.to_ascii_lowercase()).cloned()
}
pub fn set_listening_port(port: u16) {
    map().lock().unwrap_or_else(|e| e.into_inner()).insert("port".to_string(), port.to_string());
}
pub fn all() -> Vec<(String, String)> {
    let m = map().lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<(String, String)> = m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    v.sort();
    v
}
pub fn parse_memory(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(x) = t.strip_suffix("gb") { (x, 1024u64 * 1024 * 1024) }
        else if let Some(x) = t.strip_suffix("mb") { (x, 1024u64 * 1024) }
        else if let Some(x) = t.strip_suffix("kb") { (x, 1024u64) }
        else if let Some(x) = t.strip_suffix('g') { (x, 1024u64 * 1024 * 1024) }
        else if let Some(x) = t.strip_suffix('m') { (x, 1024u64 * 1024) }
        else if let Some(x) = t.strip_suffix('k') { (x, 1024u64) }
        else { (t.as_str(), 1u64) };
    num.parse::<u64>().ok().and_then(|n| n.checked_mul(mult)).ok_or_else(|| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be a memory value", s))
}
pub fn set(name: &str, value: &str) -> Result<(), String> {
    let key = name.to_ascii_lowercase();
    let val = match key.as_str() {
        "maxmemory" => parse_memory(value)
            .map_err(|_| "ERR CONFIG SET failed (possibly related to argument 'maxmemory') - argument must be a memory value".to_string())?
            .to_string(),
        "maxmemory-policy" => {
            if !matches!(value, "noeviction" | "allkeys-lru" | "allkeys-lfu" | "allkeys-random" | "volatile-lru" | "volatile-lfu" | "volatile-random" | "volatile-ttl") {
                return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument(s) must be one of the following: volatile-lru, volatile-lfu, volatile-random, volatile-ttl, allkeys-lru, allkeys-lfu, allkeys-random, noeviction", name));
            }
            value.to_string()
        }
        "databases" => {
            return Err("ERR CONFIG SET failed (possibly related to argument 'databases') - can't set immutable config".to_string());
        }
        "slowlog-max-len" => {
            let v: i64 = value.parse().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            if v < 0 { return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be between 0 and 9223372036854775807 inclusive", name)); }
            value.to_string()
        }
        "timeout" => {
            let v: i64 = value.parse().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            if !(0..=2147483647).contains(&v) { return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be between 0 and 2147483647 inclusive", name)); }
            value.to_string()
        }
        "hash-max-listpack-entries" | "hash-max-listpack-value" | "set-max-intset-entries" | "zset-max-listpack-entries" | "zset-max-listpack-value" => {
            let v: i64 = value.parse().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            if v < 0 { return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be between 0 and 9223372036854775807 inclusive", name)); }
            value.to_string()
        }
        "list-max-listpack-size" => {
            let _: i64 = value.parse().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            value.to_string()
        }
        "tcp-keepalive" | "lua-time-limit" | "hz" | "slowlog-log-slower-than" | "port" => {
            value.parse::<i64>().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            value.to_string()
        }
        "appendfsync" => {
            if !matches!(value, "always" | "everysec" | "no") {
                return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be one of the following: always, everysec, no", name));
            }
            value.to_string()
        }
        "latency-monitor-threshold" => {
            let v: i64 = value.parse().map_err(|_| format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument couldn't be parsed into an integer", name))?;
            if v < 0 { return Err(format!("ERR CONFIG SET failed (possibly related to argument '{}') - argument must be >= 0", name)); }
            value.to_string()
        }
        _ => value.to_string(),
    };
    let mut m = map().lock().unwrap_or_else(|e| e.into_inner());
    if !m.contains_key(&key) { return Err(format!("ERR Unknown option or number of arguments for CONFIG SET - '{}'", name)); }
    if key == "maxmemory-policy" {
        yasql_ir::set_lfu_policy(key_policy_is_lfu(&val));
    }
    m.insert(key, val);
    Ok(())
}
pub fn maxmemory() -> u64 { get("maxmemory").and_then(|s| s.parse().ok()).unwrap_or(0) }
pub fn policy() -> String { get("maxmemory-policy").unwrap_or_else(|| "noeviction".into()) }

fn key_policy_is_lfu(policy: &str) -> bool {
    policy.ends_with("-lfu")
}
