//! yasql binary entry point.

use std::process::ExitCode;

use yasql::server::{self, Config};
use yasql::storage::StorageKind;

fn main() -> ExitCode {
    let cfg = match parse_args(std::env::args().skip(1).collect()) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("yasql: {}\n\n{}", msg, USAGE);
            return ExitCode::from(2);
        }
    };

    match server::serve(&cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("yasql: cannot start server on {}:{}: {}", cfg.host, cfg.port, e);
            ExitCode::from(1)
        }
    }
}

const USAGE: &str = "\
Usage: yasql [OPTIONS]

Options:
  -h, --host <ADDR>       Address to listen on        [default: 127.0.0.1]
  -P, --port <PORT>       Port to listen on           [default: 3306]
  -u, --user <NAME>       Accepted user name          [default: root]
  -p, --password <PASS>   Accepted password           [default: empty]
      --storage <KIND>    Storage backend: memory|wal|wal-fast [default: memory]
      --data-dir <PATH>   Data directory (wal backend) [default: ./data]
      --pg-port <PORT>    PostgreSQL wire v3 port (0=disabled)   [default: 0]
      --redis-port <PORT> Redis RESP2 port (0=disabled)         [default: 0]
      --tls-cert <PEM>    Certificate chain; enables TLS with --tls-key
      --tls-key <PEM>     Private key; enables TLS with --tls-cert
      --config <FILE>     Read defaults from a key=value config file
      --log-level <LVL>   error|warn|info|debug                 [default: info]
      --log-file <PATH>   Write JSON events to a rotating file (default stderr)
      --log-max-size <SZ> Rotate log after bytes or K/M/G suffix (0=off) [default: 10M]
      --log-rotate-secs <N> Rotate log after seconds (0=off)      [default: 86400]
      --log-keep-files <N> Rotated log files to retain            [default: 7]
      --slow-query-ms <N> Log statements slower than N ms (0=off)  [default: 0]
      --max-connections <N> Concurrent connection cap            [default: 256]
      --help              Print this help
Character sets: utf8mb4 / utf8mb4_0900_ai_ci server default; per-connection
SET NAMES / SET CHARACTER SET / character_set_* variables are validated
(1115/1273/1253); see docs/charset.md for supported charset/collation matrix.
      --version           Print version
";

/// Returns Ok(None) when the process should exit successfully (--help/--version).
fn parse_args(args: Vec<String>) -> Result<Option<Config>, String> {
    // First pass: collect flag/value pairs so `--config` can act as defaults.
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut it = args.into_iter().peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f.to_string(), Some(v.to_string())),
            None => (arg.clone(), None),
        };
        match flag.as_str() {
            "--help" if inline.is_none() => {
                print!("{}", USAGE);
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("yasql {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            _ => {}
        }
        let value = match inline {
            Some(v) => v,
            None => it
                .next()
                .ok_or_else(|| format!("option '{}' requires a value", flag))?,
        };
        pairs.push((flag, value));
    }

    let config_path = pairs
        .iter()
        .find(|(flag, _)| flag == "--config")
        .map(|(_, value)| value.clone());

    let mut cfg = Config::default();
    if let Some(path) = config_path {
        for (key, value) in read_config(&path)? {
            let flag = config_key_to_flag(&key)?;
            apply_flag(&mut cfg, flag, &value)?;
        }
    }
    for (flag, value) in pairs {
        if flag == "--config" {
            continue;
        }
        apply_flag(&mut cfg, &flag, &value)?;
    }

    if cfg.host.is_empty() {
        return Err("--host must not be empty".to_string());
    }
    if cfg.tls_cert.is_some() != cfg.tls_key.is_some() {
        return Err("TLS needs both --tls-cert and --tls-key".to_string());
    }
    Ok(Some(cfg))
}

/// `key = value` / `key: value` lines; `#`/`;` start a comment.
fn read_config(path: &str) -> Result<Vec<(String, String)>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config '{}': {}", path, e))?;
    let mut out = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[')
        {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .or_else(|| line.split_once(':'))
            .ok_or_else(|| format!("{}:{}: expected 'key = value'", path, lineno + 1))?;
        let key = key.trim().to_ascii_lowercase().replace('_', "-");
        let value = value.trim().trim_matches('"').trim_matches('\'').to_string();
        out.push((key, value));
    }
    Ok(out)
}

fn config_key_to_flag(key: &str) -> Result<&'static str, String> {
    Ok(match key {
        "host" => "--host",
        "port" => "--port",
        "user" => "--user",
        "password" => "--password",
        "storage" => "--storage",
        "data-dir" => "--data-dir",
        "pg-port" | "pg" => "--pg-port",
        "redis-port" | "redis" => "--redis-port",
        "tls-cert" => "--tls-cert",
        "tls-key" => "--tls-key",
        "log-level" => "--log-level",
        "log-file" => "--log-file",
        "log-max-size" => "--log-max-size",
        "log-rotate-secs" | "log-rotate-seconds" => "--log-rotate-secs",
        "log-keep-files" | "log-keep" => "--log-keep-files",
        "slow-query-ms" | "slow-query" => "--slow-query-ms",
        "max-connections" | "max-conn" => "--max-connections",
        other => return Err(format!("unknown config key '{}'", other)),
    })
}

fn apply_flag(cfg: &mut Config, flag: &str, value: &str) -> Result<(), String> {
    match flag {
        "-h" | "--host" => cfg.host = value.to_string(),
        "-P" | "--port" => {
            cfg.port = value
                .parse()
                .map_err(|_| format!("invalid port '{}'", value))?
        }
        "-u" | "--user" => cfg.user = value.to_string(),
        "-p" | "--password" => cfg.password = value.to_string(),
        "--storage" => {
            cfg.storage = StorageKind::parse(value).ok_or_else(|| {
                format!("unknown storage backend '{}' (expected memory, wal or wal-fast)", value)
            })?
        }
        "--data-dir" => cfg.data_dir = Some(value.to_string()),
        "--pg-port" => {
            cfg.pg_port = value
                .parse()
                .map_err(|_| format!("invalid pg-port '{}'", value))?
        }
        "--redis-port" => {
            cfg.redis_port = value
                .parse()
                .map_err(|_| format!("invalid redis-port '{}'", value))?
        }
        "--tls-cert" => cfg.tls_cert = Some(value.to_string()),
        "--tls-key" => cfg.tls_key = Some(value.to_string()),
        "--log-level" => {
            let level = value.to_ascii_lowercase();
            if !matches!(level.as_str(), "error" | "warn" | "info" | "debug") {
                return Err(format!("unknown log level '{}'", value));
            }
            cfg.log_level = level;
        }
        "--slow-query-ms" => {
            cfg.slow_query_ms = value
                .parse()
                .map_err(|_| format!("invalid slow-query-ms '{}'", value))?
        }
        "--max-connections" => {
            cfg.max_connections = value
                .parse()
                .map_err(|_| format!("invalid max-connections '{}'", value))?
        }
        "--log-file" => {
            if value.trim().is_empty() {
                return Err("--log-file must not be empty".to_string());
            }
            cfg.log_file = Some(value.to_string());
        }
        "--log-max-size" => cfg.log_max_size = parse_size(value)?,
        "--log-rotate-secs" => {
            cfg.log_rotate_secs = value
                .parse()
                .map_err(|_| format!("invalid log-rotate-secs '{}'", value))?
        }
        "--log-keep-files" => {
            cfg.log_keep_files = value
                .parse()
                .map_err(|_| format!("invalid log-keep-files '{}'", value))?
        }
        other => return Err(format!("unknown option '{}'", other)),
    }
    Ok(())
}

fn parse_size(raw: &str) -> Result<u64, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Err("invalid size ''".to_string());
    }
    let (num, mult) = if let Some(s) = lower.strip_suffix("gb") {
        (s, 1024u64 * 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix('g') {
        (s, 1024u64 * 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix("mb") {
        (s, 1024u64 * 1024)
    } else if let Some(s) = lower.strip_suffix('m') {
        (s, 1024u64 * 1024)
    } else if let Some(s) = lower.strip_suffix("kb") {
        (s, 1024u64)
    } else if let Some(s) = lower.strip_suffix('k') {
        (s, 1024u64)
    } else if let Some(s) = lower.strip_suffix('b') {
        (s, 1u64)
    } else {
        (lower.as_str(), 1u64)
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid size '{}'", raw))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("size overflow '{}'", raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults() {
        let cfg = parse_args(args(&[])).unwrap().unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 3306);
        assert_eq!(cfg.user, "root");
        assert_eq!(cfg.password, "");
        assert_eq!(cfg.storage, StorageKind::Memory);
        assert_eq!(cfg.data_dir, None);
        assert_eq!(cfg.log_file, None);
        assert_eq!(cfg.log_max_size, 10 * 1024 * 1024);
        assert_eq!(cfg.log_rotate_secs, 86_400);
        assert_eq!(cfg.log_keep_files, 7);
    }

    #[test]
    fn config_file_defaults_and_cli_override() {
        let path = std::env::temp_dir().join(format!("yasql-conf-{}.conf", std::process::id()));
        std::fs::write(
            &path,
            "# my config\nport = 3399\nhost = 0.0.0.0\nstorage = wal\ndata_dir = /tmp/yasql-conf-data\nslow_query_ms = 25\nlog-level: warn\nlog_file = /tmp/yasql-conf.log\nlog_max_size = 2MB\nlog_rotate_secs = 3600\nlog_keep_files = 5\n",
        )
        .unwrap();
        let cfg = parse_args(args(&["--config", path.to_str().unwrap(), "-P", "3400", "--log-max-size", "4K"]))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.port, 3400, "CLI overrides the config file");
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.storage, StorageKind::Wal);
        assert_eq!(cfg.data_dir.as_deref(), Some("/tmp/yasql-conf-data"));
        assert_eq!(cfg.slow_query_ms, 25);
        assert_eq!(cfg.log_level, "warn");
        assert_eq!(cfg.log_file.as_deref(), Some("/tmp/yasql-conf.log"));
        assert_eq!(cfg.log_max_size, 4096);
        assert_eq!(cfg.log_rotate_secs, 3600);
        assert_eq!(cfg.log_keep_files, 5);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn bad_config_is_rejected() {
        let path = std::env::temp_dir().join(format!("yasql-bad-{}.conf", std::process::id()));
        std::fs::write(&path, "this is not a setting\n").unwrap();
        assert!(parse_args(args(&["--config", path.to_str().unwrap()])).is_err());
        std::fs::write(&path, "unknown_key = 1\n").unwrap();
        assert!(parse_args(args(&["--config", path.to_str().unwrap()])).is_err());
        std::fs::write(&path, "log_level = loud\n").unwrap();
        assert!(parse_args(args(&["--config", path.to_str().unwrap()])).is_err());
        let _ = std::fs::remove_file(&path);
        // TLS needs both halves
        assert!(parse_args(args(&["--tls-cert", "server.crt"])).is_err());
        assert!(parse_args(args(&["--tls-key", "server.key"])).is_err());
        assert!(parse_args(args(&["--log-max-size", "abc"])).is_err());
        assert!(parse_args(args(&["--log-rotate-secs", "x"])).is_err());
        assert!(parse_args(args(&["--log-keep-files", "x"])).is_err());
        assert!(parse_args(args(&["--log-file", ""])).is_err());
    }

    #[test]
    fn storage_options() {
        let cfg = parse_args(args(&["--storage", "wal", "--data-dir", "/tmp/yasql-data"]))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.storage, StorageKind::Wal);
        assert_eq!(cfg.data_dir.as_deref(), Some("/tmp/yasql-data"));
        assert!(parse_args(args(&["--storage", "bogus"])).is_err());
    }

    #[test]
    fn explicit_values() {
        let cfg = parse_args(args(&[
            "--host", "0.0.0.0", "--port", "3307", "-u", "alice", "-p", "s3cret",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 3307);
        assert_eq!(cfg.user, "alice");
        assert_eq!(cfg.password, "s3cret");

        let cfg = parse_args(args(&["--port=3308", "--user=bob"])).unwrap().unwrap();
        assert_eq!(cfg.port, 3308);
        assert_eq!(cfg.user, "bob");
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_args(args(&["--port", "abc"])).is_err());
        assert!(parse_args(args(&["--port"])).is_err());
        assert!(parse_args(args(&["--nope"])).is_err());
        assert!(parse_args(args(&["--host="])).is_err());
    }
}
