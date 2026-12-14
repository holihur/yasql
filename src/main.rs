//! yasql binary entry point.

use std::process::ExitCode;

use yasql::server::{self, Config};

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
      --help              Print this help
      --version           Print version
";

/// Returns Ok(None) when the process should exit successfully (--help/--version).
fn parse_args(args: Vec<String>) -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut it = args.into_iter().peekable();

    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f.to_string(), Some(v.to_string())),
            None => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            it.next()
                .ok_or_else(|| format!("option '{}' requires a value", name))
        };

        match flag.as_str() {
            "--help" | "-h" if inline.is_none() && flag == "--help" => {
                print!("{}", USAGE);
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("yasql {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-h" | "--host" => cfg.host = value("--host")?,
            "-P" | "--port" => {
                let v = value("--port")?;
                cfg.port = v
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port '{}'", v))?;
            }
            "-u" | "--user" => cfg.user = value("--user")?,
            "-p" | "--password" => cfg.password = value("--password")?,
            other => return Err(format!("unknown option '{}'", other)),
        }
    }

    if cfg.host.is_empty() {
        return Err("--host must not be empty".to_string());
    }
    Ok(Some(cfg))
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
