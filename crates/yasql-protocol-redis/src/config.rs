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
    const EXTRA: &[(&str, &str)] = &[
        ("acl-pubsub-default", "resetchannels"),
        ("aclfile", ""),
        ("acllog-max-len", "128"),
        ("active-defrag-cycle-max", "25"),
        ("active-defrag-cycle-min", "1"),
        ("active-defrag-ignore-bytes", "104857600"),
        ("active-defrag-max-scan-fields", "1000"),
        ("active-defrag-threshold-lower", "10"),
        ("active-defrag-threshold-upper", "100"),
        ("active-expire-effort", "1"),
        ("activedefrag", "no"),
        ("activerehashing", "yes"),
        ("always-show-logo", "no"),
        ("aof-load-truncated", "yes"),
        ("aof-rewrite-cpulist", ""),
        ("aof-rewrite-incremental-fsync", "yes"),
        ("aof-timestamp-enabled", "no"),
        ("aof-use-rdb-preamble", "yes"),
        ("aof_rewrite_cpulist", ""),
        ("appenddirname", "appendonlydir"),
        ("appendfilename", "appendonly.aof"),
        ("auto-aof-rewrite-min-size", "67108864"),
        ("auto-aof-rewrite-percentage", "100"),
        ("bgsave-cpulist", ""),
        ("bgsave_cpulist", ""),
        ("bind", "* -::*"),
        ("bind-source-addr", ""),
        ("bio-cpulist", ""),
        ("bio_cpulist", ""),
        ("busy-reply-threshold", "5000"),
        ("client-output-buffer-limit", "normal 0 0 0 slave 268435456 67108864 60 pubsub 33554432 8388608 60"),
        ("client-query-buffer-limit", "1073741824"),
        ("cluster-allow-pubsubshard-when-down", "yes"),
        ("cluster-allow-reads-when-down", "no"),
        ("cluster-allow-replica-migration", "yes"),
        ("cluster-announce-bus-port", "0"),
        ("cluster-announce-hostname", ""),
        ("cluster-announce-human-nodename", ""),
        ("cluster-announce-ip", ""),
        ("cluster-announce-port", "0"),
        ("cluster-announce-tls-port", "0"),
        ("cluster-compatibility-sample-ratio", "0"),
        ("cluster-config-file", "nodes.conf"),
        ("cluster-enabled", "no"),
        ("cluster-link-sendbuf-limit", "0"),
        ("cluster-migration-barrier", "1"),
        ("cluster-node-timeout", "15000"),
        ("cluster-port", "0"),
        ("cluster-preferred-endpoint-type", "ip"),
        ("cluster-replica-no-failover", "no"),
        ("cluster-replica-validity-factor", "10"),
        ("cluster-require-full-coverage", "yes"),
        ("cluster-slave-no-failover", "no"),
        ("cluster-slave-validity-factor", "10"),
        ("crash-log-enabled", "yes"),
        ("crash-memcheck-enabled", "yes"),
        ("daemonize", "yes"),
        ("disable-thp", "yes"),
        ("dynamic-hz", "yes"),
        ("enable-debug-command", "no"),
        ("enable-module-command", "no"),
        ("enable-protected-configs", "no"),
        ("hash-max-ziplist-entries", "512"),
        ("hash-max-ziplist-value", "64"),
        ("hide-user-data-from-log", "no"),
        ("hll-sparse-max-bytes", "3000"),
        ("ignore-warnings", ""),
        ("io-threads", "1"),
        ("jemalloc-bg-thread", "yes"),
        ("latency-tracking", "yes"),
        ("latency-tracking-info-percentiles", "50 99 99.9"),
        ("lazyfree-lazy-eviction", "no"),
        ("lazyfree-lazy-expire", "no"),
        ("lazyfree-lazy-server-del", "no"),
        ("lazyfree-lazy-user-del", "no"),
        ("lazyfree-lazy-user-flush", "no"),
        ("lfu-decay-time", "1"),
        ("lfu-log-factor", "10"),
        ("list-compress-depth", "0"),
        ("list-max-ziplist-size", "-2"),
        ("locale-collate", ""),
        ("logfile", ""),
        ("masterauth", ""),
        ("masteruser", ""),
        ("max-new-connections-per-cycle", "10"),
        ("max-new-tls-connections-per-cycle", "1"),
        ("maxclients", "10000"),
        ("min-replicas-max-lag", "10"),
        ("min-replicas-to-write", "0"),
        ("min-slaves-max-lag", "10"),
        ("min-slaves-to-write", "0"),
        ("no-appendfsync-on-rewrite", "no"),
        ("oom-score-adj", "no"),
        ("oom-score-adj-values", "0 200 800"),
        ("pidfile", "/var/run/redis.pid"),
        ("proc-title-template", "{title} {listen-addr} {server-mode}"),
        ("propagation-error-behavior", "ignore"),
        ("proto-max-bulk-len", "536870912"),
        ("rdb-del-sync-files", "no"),
        ("rdb-save-incremental-fsync", "yes"),
        ("rdbchecksum", "yes"),
        ("rdbcompression", "yes"),
        ("repl-backlog-size", "1048576"),
        ("repl-backlog-ttl", "3600"),
        ("repl-disable-tcp-nodelay", "no"),
        ("repl-diskless-load", "disabled"),
        ("repl-diskless-sync", "yes"),
        ("repl-diskless-sync-delay", "5"),
        ("repl-diskless-sync-max-replicas", "0"),
        ("repl-ping-replica-period", "10"),
        ("repl-ping-slave-period", "10"),
        ("repl-timeout", "60"),
        ("replica-announce-ip", ""),
        ("replica-announce-port", "0"),
        ("replica-announced", "yes"),
        ("replica-full-sync-buffer-limit", "0"),
        ("replica-ignore-disk-write-errors", "no"),
        ("replica-ignore-maxmemory", "yes"),
        ("replica-lazy-flush", "no"),
        ("replica-priority", "100"),
        ("replica-serve-stale-data", "yes"),
        ("replicaof", ""),
        ("requirepass", ""),
        ("sanitize-dump-payload", "no"),
        ("server-cpulist", ""),
        ("server_cpulist", ""),
        ("set-max-listpack-entries", "128"),
        ("set-max-listpack-value", "64"),
        ("set-proc-title", "yes"),
        ("shutdown-on-sigint", "default"),
        ("shutdown-on-sigterm", "default"),
        ("shutdown-timeout", "10"),
        ("slave-announce-ip", ""),
        ("slave-announce-port", "0"),
        ("slave-ignore-maxmemory", "yes"),
        ("slave-lazy-flush", "no"),
        ("slave-priority", "100"),
        ("slave-read-only", "yes"),
        ("slave-serve-stale-data", "yes"),
        ("slaveof", ""),
        ("socket-mark-id", "0"),
        ("stop-writes-on-bgsave-error", "yes"),
        ("stream-node-max-bytes", "4096"),
        ("stream-node-max-entries", "100"),
        ("supervised", "no"),
        ("syslog-enabled", "no"),
        ("syslog-facility", "local0"),
        ("syslog-ident", "redis"),
        ("tcp-backlog", "511"),
        ("tls-auth-clients", "yes"),
        ("tls-ca-cert-dir", ""),
        ("tls-ca-cert-file", ""),
        ("tls-cert-file", ""),
        ("tls-ciphers", ""),
        ("tls-ciphersuites", ""),
        ("tls-client-cert-file", ""),
        ("tls-client-key-file", ""),
        ("tls-client-key-file-pass", ""),
        ("tls-cluster", "no"),
        ("tls-dh-params-file", ""),
        ("tls-key-file", ""),
        ("tls-key-file-pass", ""),
        ("tls-port", "0"),
        ("tls-prefer-server-ciphers", "no"),
        ("tls-protocols", ""),
        ("tls-replication", "no"),
        ("tls-session-cache-size", "20480"),
        ("tls-session-cache-timeout", "300"),
        ("tls-session-caching", "yes"),
        ("tracking-table-max-keys", "1000000"),
        ("unixsocket", ""),
        ("unixsocketperm", "0"),
        ("zset-max-ziplist-entries", "128"),
        ("zset-max-ziplist-value", "64"),
    ];
    for (k, v) in EXTRA { m.insert((*k).to_string(), (*v).to_string()); }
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
