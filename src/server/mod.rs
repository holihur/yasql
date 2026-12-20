//! Connection handling: handshake, command loop, prepared statements.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use crate::conn::Conn;
use crate::protocol::*;
use crate::sha1;
use crate::sql::engine::{self, Outcome, Session};
use crate::sql::bind;
use crate::sql::lexer;
use crate::sql::parser;
use crate::storage::{self, StorageKind, Storage};
use crate::types::{Column, DataType, MysqlError, SqlResult, Value};

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// PostgreSQL wire v3 listen port (0 disables).
    pub pg_port: u16,
    /// Redis RESP2 listen port (0 disables).
    pub redis_port: u16,
    pub user: String,
    pub password: String,
    /// Which storage backend to run (`--storage`).
    pub storage: StorageKind,
    /// Data directory for persistent backends (`--data-dir`).
    pub data_dir: Option<String>,
    /// PEM certificate chain for TLS (`--tls-cert`).
    pub tls_cert: Option<String>,
    /// PEM private key for TLS (`--tls-key`).
    pub tls_key: Option<String>,
    /// Minimum log level: error | warn | info | debug (`--log-level`).
    pub log_level: String,
    /// Statements slower than this are logged; 0 disables (`--slow-query-ms`).
    pub slow_query_ms: u64,
    /// Hard cap on concurrent connections (`--max-connections`).
    pub max_connections: usize,
    /// Optional JSON log file sink (`--log-file`); None keeps stderr.
    pub log_file: Option<String>,
    /// Rotate active log file after this many bytes (`--log-max-size`; 0=off).
    pub log_max_size: u64,
    /// Rotate active log file after this many seconds (`--log-rotate-secs`; 0=off).
    pub log_rotate_secs: u64,
    /// Number of rotated log files to retain (`--log-keep-files`).
    pub log_keep_files: usize,
    /// Detach and run in the background (`--daemon`).
    pub daemon: bool,
    /// PID file written after listeners bind and removed on clean exit (`--pid-file`).
    pub pid_file: Option<String>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            host: "127.0.0.1".to_string(),
            port: 3306,
            pg_port: 0,
            redis_port: 0,
            user: "root".to_string(),
            password: String::new(),
            storage: StorageKind::Memory,
            data_dir: None,
            tls_cert: None,
            tls_key: None,
            log_level: "info".to_string(),
            slow_query_ms: 0,
            max_connections: 256,
            log_file: None,
            log_max_size: 10 * 1024 * 1024,
            log_rotate_secs: 86_400,
            log_keep_files: 7,
            daemon: false,
            pid_file: None,
        }
    }
}

pub struct RunningServer {
    pub addr: SocketAddr,
    pub storage: Arc<dyn Storage>,
    pub ir_runtime: Arc<yasql_ir::IrRuntime>,
}

/// Bind and start accepting connections in a background thread.
pub fn start(cfg: &Config) -> io::Result<RunningServer> {
    crate::logging::init(
        cfg.log_file.as_deref(),
        cfg.log_max_size,
        cfg.log_rotate_secs,
        cfg.log_keep_files,
    )?;
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))?;
    let addr = listener.local_addr()?;
    let pg_listener = if cfg.pg_port > 0 {
        Some(TcpListener::bind((cfg.host.as_str(), cfg.pg_port))?)
    } else {
        None
    };
    let redis_listener = if cfg.redis_port > 0 {
        Some(TcpListener::bind((cfg.host.as_str(), cfg.redis_port))?)
    } else {
        None
    };
    let storage = storage::open(cfg.storage, cfg.data_dir.as_deref())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let tls = load_tls(cfg)?;
    let shared_cfg = Arc::new(cfg.clone());
    let storage_for_thread = storage.clone();
    let ir_runtime = Arc::new(yasql_ir::IrRuntime::new());
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(pg) = pg_listener {
        let st = storage.clone();
        let cf = Arc::new(yasql_protocol_pg::server::PgConfig { user: cfg.user.clone(), password: cfg.password.clone(), ir_runtime: ir_runtime.clone() });
        let sd = shutdown.clone();
        let sig: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(crate::signals::requested);
        thread::spawn(move || yasql_protocol_pg::server::accept_loop(pg, st, cf, sd, sig));
    }
    if let Some(redis) = redis_listener {
        let st = storage.clone();
        let cf = Arc::new(yasql_protocol_redis::server::RedisConfig { password: cfg.password.clone(), ir_runtime: ir_runtime.clone() });
        let sd = shutdown.clone();
        let sig: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(crate::signals::requested);
        thread::spawn(move || yasql_protocol_redis::server::accept_loop(redis, st, cf, sd, sig));
    }
    let rt = ir_runtime.clone();
    thread::spawn(move || accept_loop(listener, storage_for_thread, shared_cfg, tls, shutdown, rt));
    Ok(RunningServer { addr, storage, ir_runtime })
}

fn write_pid_file(path: &str) -> io::Result<()> {
    let p = std::path::Path::new(path);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(p, format!("{}\n", std::process::id()))
}

fn remove_pid_file(path: &str) {
    let p = std::path::Path::new(path);
    if let Ok(text) = std::fs::read_to_string(p) {
        if text.trim() == std::process::id().to_string() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Bind and accept connections on the calling thread (never returns).
pub fn serve(cfg: &Config) -> io::Result<()> {
    crate::logging::init(
        cfg.log_file.as_deref(),
        cfg.log_max_size,
        cfg.log_rotate_secs,
        cfg.log_keep_files,
    )?;
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))?;
    let addr = listener.local_addr()?;
    let pg_listener = if cfg.pg_port > 0 {
        Some(TcpListener::bind((cfg.host.as_str(), cfg.pg_port))?)
    } else {
        None
    };
    let redis_listener = if cfg.redis_port > 0 {
        Some(TcpListener::bind((cfg.host.as_str(), cfg.redis_port))?)
    } else {
        None
    };
    println!("yasql {} listening on {}", engine::SERVER_VERSION, addr);
    println!(
        "  user: {}   password: {}",
        cfg.user,
        if cfg.password.is_empty() { "<empty>" } else { "<set>" }
    );
    if let Some(pg) = &pg_listener {
        if let Ok(a) = pg.local_addr() {
            println!("  postgres protocol: {}", a);
        }
    }
    if let Some(redis) = &redis_listener {
        if let Ok(a) = redis.local_addr() {
            println!("  redis protocol: {}", a);
        }
    }
    let storage = storage::open(cfg.storage, cfg.data_dir.as_deref())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    println!("  storage: {}", storage.kind().as_str());
    let tls = load_tls(cfg)?;
    println!(
        "  tls: {}",
        if tls.is_some() {
            "enabled (clients may require SSL)"
        } else {
            "disabled (use --tls-cert/--tls-key)"
        }
    );
    crate::signals::install()?;
    if let Some(pid_file) = &cfg.pid_file {
        write_pid_file(pid_file)?;
    }
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shared_cfg = Arc::new(cfg.clone());
    let ir_runtime = Arc::new(yasql_ir::IrRuntime::new());
    if let Some(pg) = pg_listener {
        let st = storage.clone();
        let cf = Arc::new(yasql_protocol_pg::server::PgConfig { user: cfg.user.clone(), password: cfg.password.clone(), ir_runtime: ir_runtime.clone() });
        let sd = shutdown.clone();
        let sig: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(crate::signals::requested);
        thread::spawn(move || yasql_protocol_pg::server::accept_loop(pg, st, cf, sd, sig));
    }
    if let Some(redis) = redis_listener {
        let st = storage.clone();
        let cf = Arc::new(yasql_protocol_redis::server::RedisConfig { password: cfg.password.clone(), ir_runtime: ir_runtime.clone() });
        let sd = shutdown.clone();
        let sig: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(crate::signals::requested);
        thread::spawn(move || yasql_protocol_redis::server::accept_loop(redis, st, cf, sd, sig));
    }
    accept_loop(
        listener,
        storage.clone(),
        shared_cfg,
        tls,
        shutdown,
        ir_runtime,
    );
    if crate::signals::requested() {
        println!("yasql: signal received, shutting down gracefully");
    } else {
        println!("yasql: shutting down (checkpoint + close)");
    }
    if let Err(e) = storage.checkpoint() {
        eprintln!("yasql: checkpoint on shutdown failed: {}", e);
    }
    #[cfg(feature = "error-analysis")]
    {
        let fields = crate::error_analysis::summary_fields();
        if !fields.is_empty() {
            log_json(cfg, "info", "error_analysis_summary", &fields);
        }
    }
    if let Some(pid_file) = &cfg.pid_file {
        remove_pid_file(pid_file);
    }
    Ok(())
}

/// Decode a COM_QUERY payload: valid UTF-8 is preserved as-is; raw bytes that
/// are not valid UTF-8 (e.g. binary string literals sent by mysql-connector)
/// are mapped to private-use chars U+E000+byte so they survive parsing and can
/// be converted back to exact bytes for BLOB columns.
fn decode_sql_bytes(mut data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    while !data.is_empty() {
        match std::str::from_utf8(data) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    out.push_str(std::str::from_utf8(&data[..valid]).unwrap_or(""));
                }
                let bad = e.error_len().unwrap_or(data.len() - valid);
                for &b in &data[valid..valid + bad] {
                    if let Some(c) = char::from_u32(0xE000 + b as u32) {
                        out.push(c);
                    }
                }
                data = &data[valid + bad..];
            }
        }
    }
    out
}

/// Load the TLS server config once, when both files are provided.
fn load_tls(cfg: &Config) -> io::Result<Option<Arc<rustls::ServerConfig>>> {
    match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => Ok(Some(crate::conn::load_server_config(cert, key)?)),
        (None, None) => Ok(None),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS needs both --tls-cert and --tls-key",
        )),
    }
}

fn accept_loop(
    listener: TcpListener,
    storage: Arc<dyn Storage>,
    cfg: Arc<Config>,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    ir_runtime: Arc<yasql_ir::IrRuntime>,
) {
    use std::sync::atomic::Ordering;

    use std::sync::atomic::AtomicUsize;
    let active = Arc::new(AtomicUsize::new(0));
    let max_connections = cfg.max_connections.max(1);

    let _ = listener.set_nonblocking(true);
    let mut next_id: u32 = 1;
    loop {
        if shutdown.load(Ordering::SeqCst) || crate::signals::requested() {
            break;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(std::time::Duration::from_millis(20));
                continue;
            }
            Err(_) => {
                thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        // accepted sockets must go back to blocking mode
        let _ = stream.set_nonblocking(false);

        if active.fetch_add(1, Ordering::SeqCst) >= max_connections {
            // ERROR 1040 (HY000): Too many connections — ERR is the very first
            // packet, exactly as mysqld does.
            let payload = err_packet(1040, "08004", "Too many connections");
            let hdr = [
                (payload.len() & 0xff) as u8,
                ((payload.len() >> 8) & 0xff) as u8,
                ((payload.len() >> 16) & 0xff) as u8,
                0,
            ];
            let _ = (&stream).write_all(&hdr);
            let _ = (&stream).write_all(&payload);
            active.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let conn_id = next_id;
        next_id = next_id.wrapping_add(1);
        let _ = stream.set_nodelay(true);
        let storage = storage.clone();
        let cfg = cfg.clone();
        let tls = tls.clone();
        let shutdown = shutdown.clone();
        let runtime = ir_runtime.clone();
        let slot = ActiveGuard(active.clone());
        thread::spawn(move || {
            let _slot = slot;
            let _ = handle_connection(stream, storage, cfg, conn_id, tls, shutdown, runtime);
        });
    }
}

mod conn;
mod fast;
mod query;

use conn::{handle_connection, ActiveGuard};
#[cfg(feature = "error-analysis")]
use conn::log_json;
pub use query::execute_direct;

#[cfg(test)]
mod tests;
