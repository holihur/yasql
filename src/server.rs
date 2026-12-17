//! Connection handling: handshake, command loop, prepared statements.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use crate::conn::{self, Conn};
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
}

impl Default for Config {
    fn default() -> Config {
        Config {
            host: "127.0.0.1".to_string(),
            port: 3306,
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
        }
    }
}

pub struct RunningServer {
    pub addr: SocketAddr,
    pub storage: Arc<dyn Storage>,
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
    let storage = storage::open(cfg.storage, cfg.data_dir.as_deref())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let tls = load_tls(cfg)?;
    let shared_cfg = Arc::new(cfg.clone());
    let storage_for_thread = storage.clone();
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    thread::spawn(move || accept_loop(listener, storage_for_thread, shared_cfg, tls, shutdown));
    Ok(RunningServer { addr, storage })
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
    println!("yasql {} listening on {}", engine::SERVER_VERSION, addr);
    println!(
        "  user: {}   password: {}",
        cfg.user,
        if cfg.password.is_empty() { "<empty>" } else { "<set>" }
    );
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
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    accept_loop(
        listener,
        storage.clone(),
        Arc::new(cfg.clone()),
        tls,
        shutdown,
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
        (Some(cert), Some(key)) => Ok(Some(conn::load_server_config(cert, key)?)),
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
        let slot = ActiveGuard(active.clone());
        thread::spawn(move || {
            let _slot = slot;
            let _ = handle_connection(stream, storage, cfg, conn_id, tls, shutdown);
        });
    }
}

struct Prepared {
    /// Parsed statement with `?` placeholders (bound per execution).
    stmt: crate::sql::ast::Stmt,
    param_count: usize,
    types: Vec<(u8, bool)>,
}

/// Decrements the active-connection counter when the connection thread ends.
struct ActiveGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct AckGate {
    pending: std::sync::atomic::AtomicUsize,
    waiters: std::sync::atomic::AtomicUsize,
    lock: std::sync::Mutex<()>,
    cv: std::sync::Condvar,
}

impl AckGate {
    fn new() -> AckGate {
        AckGate {
            pending: std::sync::atomic::AtomicUsize::new(0),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            lock: std::sync::Mutex::new(()),
            cv: std::sync::Condvar::new(),
        }
    }

    fn hold(self: &Arc<Self>) -> AckHold {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.pending
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        AckHold { gate: self.clone() }
    }

    fn wait_idle(&self) {
        use std::sync::atomic::Ordering;
        if self.pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.pending.load(Ordering::Acquire) > 0 {
            self.waiters.fetch_add(1, Ordering::SeqCst);
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct AckHold {
    gate: Arc<AckGate>,
}

impl Drop for AckHold {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        if self.gate.pending.fetch_sub(1, Ordering::SeqCst) == 1
            && self.gate.waiters.load(Ordering::SeqCst) > 0
        {
            let _guard = self.gate.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.gate.cv.notify_all();
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    storage: Arc<dyn Storage>,
    cfg: Arc<Config>,
    conn_id: u32,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    let mut io = PacketIo::new(Conn::plain(stream));
    let login = match handshake(&mut io, &cfg, conn_id, tls.as_ref(), storage.as_ref())? {
        Some(v) => v,
        None => return Ok(()),
    };
    let (client_caps, initial_db, login_user) = login;

    let ack_stream: Option<Arc<std::net::TcpStream>> =
        io.plain_clone_stream().map(Arc::new);
    let ack_gate: Option<Arc<AckGate>> = ack_stream.as_ref().map(|_| Arc::new(AckGate::new()));
    let mut session = Session::new(conn_id, &login_user);
    session.isolation = storage.global_isolation();
    if let Some(db) = initial_db {
        session.db = db;
    }

    let mut stmts: HashMap<u32, Prepared> = HashMap::new();
    let mut next_stmt_id: u32 = 1;
    let multi_statements = client_caps & CAP_MULTI_STATEMENTS != 0;

    let mut query_cache: Vec<(String, crate::sql::ast::Stmt)> = Vec::new();
    let result = (|| -> io::Result<()> {
    let mut packet_buf: Vec<u8> = Vec::with_capacity(256);
    loop {
        if io.read_packet_into(&mut packet_buf).is_err() {
            return Ok(());
        }
        // A pipelined next command must not overtake a pending deferred ACK on
        // the same connection: keep per-connection response order FIFO.
        if let Some(gate) = &ack_gate {
            gate.wait_idle();
        }
        if packet_buf.is_empty() {
            continue;
        }
        let cmd = packet_buf[0];
        let data = &packet_buf[1..];

        match cmd {
            COM_QUIT => return Ok(()),
            COM_PING => write_ok(&mut io, session_status(&session))?,
            COM_INIT_DB => {
                let db = String::from_utf8_lossy(data).to_string();
                match engine::use_database(storage.as_ref(), &mut session, &db) {
                    Ok(()) => write_ok(&mut io, session_status(&session))?,
                    Err(e) => {
                        crate::error_analysis::record(e.code, e.state, &e.msg, &session.db, &format!("USE {}", db));
                        write_err(&mut io, &e)?;
                    }
                }
            }
            COM_QUERY => {
                let decoded;
                let sql: &str = match std::str::from_utf8(data) {
                    Ok(s) => s,
                    Err(_) => {
                        decoded = decode_sql_bytes(data);
                        &decoded
                    }
                };
                run_query(
                    &mut io,
                    storage.as_ref(),
                    &mut session,
                    sql,
                    multi_statements,
                    &cfg,
                    &shutdown,
                    &mut query_cache,
                    ack_stream.as_ref(),
                    ack_gate.as_ref(),
                )?;
            }
            COM_STMT_PREPARE => {
                let sql = decode_sql_bytes(data);
                let prepared = parser::parse_with_params(&sql).and_then(|(stmt, params)| {
                    let columns = engine::prepare_stmt(storage.as_ref(), &session, &stmt)?;
                    Ok((stmt, params as usize, columns))
                });
                match prepared {
                    Ok((stmt, param_count, columns)) => {
                        let id = next_stmt_id;
                        next_stmt_id = next_stmt_id.wrapping_add(1);
                        if next_stmt_id == 0 {
                            next_stmt_id = 1;
                        }
                        stmts.insert(
                            id,
                            Prepared {
                                stmt,
                                param_count,
                                types: Vec::new(),
                            },
                        );
                        write_prepare_ok(&mut io, id, param_count, &columns)?;
                    }
                    Err(e) => {
                        crate::error_analysis::record(e.code, e.state, &e.msg, &session.db, &sql);
                        write_err(&mut io, &e)?;
                    }
                }
            }
            COM_STMT_EXECUTE => {
                let _ = exec_prepared(&mut io, storage.as_ref(), &mut session, &mut stmts, data)?;
            }
            COM_STMT_CLOSE => {
                if data.len() >= 4 {
                    let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    stmts.remove(&id);
                }
                // no response for COM_STMT_CLOSE
            }
            COM_STMT_RESET => {
                if data.len() >= 4 {
                    let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    if let Some(p) = stmts.get_mut(&id) {
                        p.types.clear();
                        write_ok(&mut io, session_status(&session))?;
                    } else {
                        write_err(
                            &mut io,
                            &MysqlError::new(
                                1243,
                                "HY000",
                                format!("Unknown prepared statement handler ({}) given to yasql", id),
                            ),
                        )?;
                    }
                } else {
                    write_err(&mut io, &MysqlError::new(1243, "HY000", "Malformed COM_STMT_RESET"))?;
                }
            }
            COM_SHUTDOWN => {
                shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
                write_ok(&mut io, session_status(&session))?;
                return Ok(());
            }
            COM_SET_OPTION => {
                io.write_packet(&eof_packet(0, SERVER_STATUS_AUTOCOMMIT))?;
            }
            COM_RESET_CONNECTION => {
                if let Some(txn) = session.txn.take() {
                    let ts = txn.snapshot_ts();
                    txn.rollback();
                    storage.unregister_snapshot(ts);
                }
                storage.clear_uncommitted(conn_id);
                storage.release_locks(conn_id);
                session.db.clear();
                session.user_vars.clear();
                session.sql_mode = "ONLY_FULL_GROUP_BY".to_string();
                session.isolation = storage.global_isolation();
                session.lock_wait_timeout_secs = 50;
                stmts.clear();
                write_ok(&mut io, session_status(&session))?;
            }
            COM_FIELD_LIST => {
                write_err(
                    &mut io,
                    &MysqlError::new(
                        1235,
                        "42000",
                        "COM_FIELD_LIST is not supported by yasql; use SHOW COLUMNS instead",
                    ),
                )?;
            }
            other => {
                write_err(
                    &mut io,
                    &MysqlError::new(
                        1047,
                        "08S01",
                        format!("Unknown command {:#04x} to yasql", other),
                    ),
                )?;
            }
        }
    }
    })();
    if let Some(txn) = session.txn.take() {
        let ts = txn.snapshot_ts();
        txn.rollback();
        storage.unregister_snapshot(ts);
    }
    storage.clear_uncommitted(conn_id);
    storage.release_locks(conn_id);
    result
}

// -- handshake --------------------------------------------------------------

fn handshake(
    io: &mut PacketIo,
    cfg: &Config,
    conn_id: u32,
    tls: Option<&Arc<rustls::ServerConfig>>,
    storage: &dyn Storage,
) -> io::Result<Option<(u32, Option<String>, String)>> {
    io.reset_seq();
    let seed = random_seed();
    io.write_packet(&handshake_packet(
        engine::SERVER_VERSION,
        conn_id,
        &seed,
        server_caps(tls.is_some()),
    ))?;

    let mut response = io.read_packet()?;
    if response.is_empty() {
        return Ok(None);
    }
    if response[0] == 0xff {
        // client aborted the handshake itself
        return Ok(None);
    }
    if response[0] == 0xfe && response.len() < 9 {
        io.write_packet(&err_packet(
            1045,
            "28000",
            "yasql requires the MySQL 4.1+ protocol",
        ))?;
        return Ok(None);
    }
    if response.len() == 32
        && u32::from_le_bytes([response[0], response[1], response[2], response[3]]) & CAP_SSL != 0
    {
        // SSLRequest: the client starts TLS right after this packet.
        let Some(tls_config) = tls else {
            io.write_packet(&err_packet(
                1043,
                "08S01",
                "yasql was started without TLS; pass --tls-cert/--tls-key or connect with --skip-ssl",
            ))?;
            return Ok(None);
        };
        let conn = match io.take_stream() {
            Some(conn) => conn,
            None => return Ok(None),
        };
        let upgraded = match conn.upgrade(tls_config.clone()) {
            Ok(upgraded) => upgraded,
            Err(_) => return Ok(None),
        };
        io.set_stream(upgraded);
        response = io.read_packet()?;
        if response.is_empty() {
            return Ok(None);
        }
    }

    let parsed = match parse_handshake_response(&response) {
        Some(p) => p,
        None => {
            io.write_packet(&err_packet(1043, "08S01", "Malformed handshake response"))?;
            return Ok(None);
        }
    };

    let expected_password: Option<String> =
        if !cfg.user.is_empty() && parsed.username.eq_ignore_ascii_case(&cfg.user) {
            Some(cfg.password.clone())
        } else {
            storage.get_user(&parsed.username).map(|u| u.password)
        };
    let auth_ok = match &expected_password {
        Some(pw) if pw.is_empty() => {
            if parsed.auth_response.is_empty() {
                true
            } else {
                let expected = sha1::native_password_scramble(b"", &seed);
                constant_time_eq(&expected, &parsed.auth_response)
            }
        }
        Some(pw) => {
            let expected = sha1::native_password_scramble(pw.as_bytes(), &seed);
            constant_time_eq(&expected, &parsed.auth_response)
        }
        None => false,
    };

    if expected_password.is_none() || !auth_ok {
        let msg = format!(
            "Access denied for user '{}'@'localhost' (using password: {})",
            parsed.username,
            if parsed.auth_response.is_empty() { "NO" } else { "YES" }
        );
        crate::error_analysis::record(1045, "28000", &msg, "", "");
        io.write_packet(&err_packet(1045, "28000", &msg))?;
        return Ok(None);
    }

    if let Some(ref db) = parsed.database {
        if !db.is_empty() {
            let mut tmp = Session::new(conn_id, &parsed.username);
            if let Err(e) = engine::use_database(storage, &mut tmp, db) {
                io.write_packet(&err_packet(e.code, e.state, &e.msg))?;
                return Ok(None);
            }
        }
    }

    io.write_packet(&ok_packet(0, 0, SERVER_STATUS_AUTOCOMMIT, 0, ""))?;
    Ok(Some((parsed.caps, parsed.database, parsed.username)))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn random_seed() -> [u8; 20] {
    use std::fs::File;
    use std::io::Read as _;
    let mut seed = [0u8; 20];
    let mut filled = 0usize;
    if let Ok(mut f) = File::open("/dev/urandom") {
        let mut buf = [0u8; 64];
        if f.read_exact(&mut buf).is_ok() {
            for b in buf.iter() {
                // scramble bytes must be non-zero (0 terminates the string)
                if *b != 0 && filled < seed.len() {
                    seed[filled] = *b;
                    filled += 1;
                }
            }
        }
    }
    if filled < seed.len() {
        // deterministic fallback keeps the server usable without /dev/urandom
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut x = nanos ^ (std::process::id() as u64) << 32 | 0x5eed;
        for slot in seed.iter_mut().skip(filled) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let b = (x >> 33) as u8;
            *slot = if b == 0 { 1 } else { b };
        }
    }
    seed
}

// -- structured logging -----------------------------------------------------

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One JSON object per line on stderr; numbers stay unquoted.
fn log_json(cfg: &Config, level: &str, event: &str, fields: &[(&str, String)]) {
    let rank = |l: &str| match l {
        "error" => 0,
        "warn" => 1,
        "info" => 2,
        _ => 3,
    };
    if rank(level) > rank(&cfg.log_level) {
        return;
    }
    let mut out = format!(
        "{{\"ts\":\"{}\",\"level\":\"{}\",\"event\":\"{}\"",
        engine::now_string(),
        level,
        event
    );
    for (key, value) in fields {
        let rendered = if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
            value.clone()
        } else {
            format!("\"{}\"", json_escape(value))
        };
        out.push_str(&format!(",\"{}\":{}", key, rendered));
    }
    out.push('}');
    crate::logging::write_line(
        cfg.log_file.as_deref(),
        cfg.log_max_size,
        cfg.log_rotate_secs,
        cfg.log_keep_files,
        &out,
    );
}

fn log_query_error(cfg: &Config, e: &MysqlError, db: &str, sql: &str) {
    crate::error_analysis::record(e.code, e.state, &e.msg, db, sql);
    let fields: Vec<(&str, String)> = vec![
        ("code", e.code.to_string()),
        ("state", e.state.to_string()),
        ("message", e.msg.clone()),
        ("db", db.to_string()),
        ("sql", sql.to_string()),
    ];
    #[cfg(feature = "error-analysis")]
    let fields = {
        let mut fields = fields;
        let analysis = crate::error_analysis::analyze(e.code, e.state, &e.msg);
        fields.push(("category", analysis.category.to_string()));
        fields.push(("severity", analysis.severity.to_string()));
        fields.push(("hint", analysis.hint.to_string()));
        fields
    };
    log_json(cfg, "error", "query_error", &fields);
}

// -- query execution --------------------------------------------------------

/// Strict scanner for the common single-row literal INSERT shape. Returns
/// `None` (caller falls back to the full parser/executor) on any syntax or
/// value shape not covered, preserving all error messages and semantics.
struct SimpleInsertScan<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> SimpleInsertScan<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn kw(&mut self, word: &str) -> bool {
        self.ws();
        let w = word.as_bytes();
        if self.i + w.len() <= self.b.len()
            && self.b[self.i..self.i + w.len()].eq_ignore_ascii_case(w)
        {
            let after = self.b.get(self.i + w.len()).copied();
            if after.is_none() || !after.unwrap().is_ascii_alphanumeric() {
                self.i += w.len();
                return true;
            }
        }
        false
    }
    fn byte(&mut self, c: u8) -> bool {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn ident(&mut self) -> Option<&'a str> {
        self.ws();
        let start = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_alphanumeric() || c == b'_' {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start {
            return None;
        }
        std::str::from_utf8(&self.b[start..self.i]).ok()
    }
    fn value(&mut self) -> Option<Value> {
        self.ws();
        if self.b.get(self.i) == Some(&b'\'') {
            self.i += 1;
            let start = self.i;
            while let Some(&c) = self.b.get(self.i) {
                if c == b'\'' {
                    let s = std::str::from_utf8(&self.b[start..self.i]).ok()?.to_string();
                    self.i += 1;
                    return Some(Value::Str(s));
                }
                if c == b'\\' {
                    return None;
                }
                self.i += 1;
            }
            return None;
        }
        let start = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        let digits = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_digit() {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == digits {
            self.i = start;
            return None;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).ok()?;
        s.parse::<i64>().ok().map(Value::Int)
    }
}

enum FastInsertResult {
    Respond(SqlResult<(u64, u64)>),
    Deferred,
}

enum FastUpdateResult {
    Respond(SqlResult<u64>),
    Deferred,
}

fn write_ok_raw_packet(
    stream: &std::net::TcpStream,
    seq: u8,
    affected: u64,
    last_insert_id: u64,
    status: u16,
) -> io::Result<()> {
    let mut buf = [0u8; 256];
    let mut pos = 4usize;
    buf[pos] = 0x00;
    pos += 1;
    for v in [affected, last_insert_id] {
        if v < 251 {
            buf[pos] = v as u8;
            pos += 1;
        } else if v < 1 << 16 {
            buf[pos] = 0xfc;
            buf[pos + 1..pos + 3].copy_from_slice(&(v as u16).to_le_bytes());
            pos += 3;
        } else if v < 1 << 24 {
            buf[pos] = 0xfd;
            buf[pos + 1..pos + 4].copy_from_slice(&(v as u32).to_le_bytes()[..3]);
            pos += 4;
        } else {
            buf[pos] = 0xfe;
            buf[pos + 1..pos + 9].copy_from_slice(&v.to_le_bytes());
            pos += 9;
        }
    }
    buf[pos..pos + 2].copy_from_slice(&status.to_le_bytes());
    pos += 2;
    buf[pos..pos + 2].copy_from_slice(&0u16.to_le_bytes());
    pos += 2;
    let len = pos - 4;
    buf[0] = (len & 0xff) as u8;
    buf[1] = ((len >> 8) & 0xff) as u8;
    buf[2] = ((len >> 16) & 0xff) as u8;
    buf[3] = seq;
    let mut s = stream;
    s.write_all(&buf[..pos])?;
    s.flush()
}

fn write_raw_packet(
    stream: &std::net::TcpStream,
    seq: u8,
    payload: &[u8],
) -> io::Result<()> {
    let len = payload.len();
    let mut s = stream;
    if len <= 252 {
        let mut buf = [0u8; 256];
        buf[0] = (len & 0xff) as u8;
        buf[1] = ((len >> 8) & 0xff) as u8;
        buf[2] = ((len >> 16) & 0xff) as u8;
        buf[3] = seq;
        buf[4..4 + len].copy_from_slice(payload);
        s.write_all(&buf[..4 + len])?;
    } else {
        let hdr = [
            (len & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            ((len >> 16) & 0xff) as u8,
            seq,
        ];
        s.write_all(&hdr)?;
        s.write_all(payload)?;
    }
    s.flush()
}

struct FastInsertPlan {
    storage: usize,
    version: u64,
    db: String,
    table: String,
    qual: String,
    schema: Arc<crate::storage::TableSchema>,
    auto_idx: Option<usize>,
}

thread_local! {
    static FAST_INSERT_PLAN: RefCell<Option<Rc<FastInsertPlan>>> = const { RefCell::new(None) };
}

/// Fast path for a single-row literal INSERT when running as root in
/// autocommit mode on a table without triggers/foreign keys. Returns `None`
/// to fall back to the generic engine whenever any condition is not met or an
/// error needs exact generic handling.
fn fast_root_insert(
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
    cfg: &Arc<Config>,
    ack_stream: Option<&Arc<std::net::TcpStream>>,
    ack_gate: Option<&Arc<AckGate>>,
) -> Option<FastInsertResult> {
    if !session.autocommit || session.txn.is_some() || !session.user.eq_ignore_ascii_case("root") {
        return None;
    }
    let mut sc = SimpleInsertScan { b: sql.as_bytes(), i: 0 };
    if !sc.kw("INSERT") || !sc.kw("INTO") {
        return None;
    }
    let table = sc.ident()?;
    if storage.has_active_locks() {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    let version = storage.metadata_version();
    let plan = if let Some(ver) = version {
        let cached = FAST_INSERT_PLAN.with(|c| c.borrow().clone());
        if let Some(p) = cached {
            if p.storage == sid
                && p.version == ver
                && p.table == table
                && p.db == session.db_name()
            {
                p
            } else {
                let qual = format!("{}.{}", session.db_name(), table);
                let schema = storage.schema_arc(&qual)?;
                if !schema.foreign_keys.is_empty()
                    || schema
                        .indexes
                        .iter()
                        .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
                    || storage.needs_implicit_txn(&qual)
                {
                    return None;
                }
                let auto_idx = schema.auto_increment_column();
                let p = Rc::new(FastInsertPlan {
                    storage: sid,
                    version: ver,
                    db: session.db_name().to_string(),
                    table: table.to_string(),
                    qual,
                    schema,
                    auto_idx,
                });
                FAST_INSERT_PLAN.with(|c| *c.borrow_mut() = Some(p.clone()));
                p
            }
        } else {
            let qual = format!("{}.{}", session.db_name(), table);
            let schema = storage.schema_arc(&qual)?;
            if !schema.foreign_keys.is_empty()
                || schema
                    .indexes
                    .iter()
                    .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
                || storage.needs_implicit_txn(&qual)
            {
                return None;
            }
            let auto_idx = schema.auto_increment_column();
            let p = Rc::new(FastInsertPlan {
                storage: sid,
                version: ver,
                db: session.db_name().to_string(),
                table: table.to_string(),
                qual,
                schema,
                auto_idx,
            });
            FAST_INSERT_PLAN.with(|c| *c.borrow_mut() = Some(p.clone()));
            p
        }
    } else {
        let qual = format!("{}.{}", session.db_name(), table);
        let schema = storage.schema_arc(&qual)?;
        if !schema.foreign_keys.is_empty()
            || schema
                .indexes
                .iter()
                .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
            || storage.needs_implicit_txn(&qual)
        {
            return None;
        }
        let auto_idx = schema.auto_increment_column();
        Rc::new(FastInsertPlan {
            storage: sid,
            version: 0,
            db: session.db_name().to_string(),
            table: table.to_string(),
            qual,
            schema,
            auto_idx,
        })
    };
    let qual = &plan.qual;
    let schema = &plan.schema;
    let cols = &schema.columns;
    let mut row: Vec<Value> = cols
        .iter()
        .map(|c| c.default.clone().unwrap_or(Value::Null))
        .collect();
    let mut seen: [usize; 16] = [usize::MAX; 16];
    let mut nseen = 0usize;
    if !sc.byte(b'(') {
        return None;
    }
    loop {
        let name = sc.ident()?;
        let idx = schema.find_column(name)?;
        if nseen >= seen.len() || seen[..nseen].contains(&idx) {
            return None;
        }
        seen[nseen] = idx;
        nseen += 1;
        if sc.byte(b',') {
            continue;
        }
        if sc.byte(b')') {
            break;
        }
        return None;
    }
    if !sc.kw("VALUES") || !sc.byte(b'(') {
        return None;
    }
    let mut nvals = 0usize;
    loop {
        let val = sc.value()?;
        if nvals >= nseen {
            return None;
        }
        let idx = seen[nvals];
        let col = &cols[idx];
        let tn = col.type_name.as_bytes();
        let starts_ci = |prefix: &str| {
            tn.len() >= prefix.len()
                && tn[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        };
        if starts_ci("set(") || starts_ci("enum(") || starts_ci("year") {
            return None;
        }
        row[idx] = match (col.ty, val) {
            (DataType::Int | DataType::BigInt, Value::Int(n)) => Value::Int(n),
            (DataType::VarChar(n), Value::Str(s)) if s.chars().count() <= n as usize => {
                Value::Str(s)
            }
            (DataType::Text, Value::Str(s)) => Value::Str(s),
            _ => return None,
        };
        nvals += 1;
        if sc.byte(b',') {
            continue;
        }
        if sc.byte(b')') {
            break;
        }
        return None;
    }
    if nvals != nseen {
        return None;
    }
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    for (i, c) in cols.iter().enumerate() {
        if !c.nullable && row[i].is_null() && !c.auto_increment {
            return None;
        }
    }
    let auto_idx = plan.auto_idx;
    if let (Some(ai), Some(stream), true) = (
        auto_idx,
        ack_stream,
        storage.supports_deferred_insert(),
    ) {
        let status = session_status(session);
        let cfg2 = cfg.clone();
        let db2 = session.db_name().to_string();
        let sql2 = sql.to_string();
        let stream2 = stream.clone();
        let hold = ack_gate.map(|gate| gate.hold());
        let callback = Box::new(move |res: SqlResult<(u64, u64)>| {
            match res {
                Ok((affected, last)) => {
                    let _ = write_ok_raw_packet(&stream2, 1, affected, last, status);
                }
                Err(e) => {
                    log_query_error(&cfg2, &e, &db2, &sql2);
                    let payload = err_packet(e.code, e.state, &e.msg);
                    let _ = write_raw_packet(&stream2, 1, &payload);
                }
            }
            drop(hold);
        });
        return match storage.insert_auto_deferred(qual, vec![row], ai, callback) {
            Ok(true) => Some(FastInsertResult::Deferred),
            Ok(false) => None,
            Err(e) => Some(FastInsertResult::Respond(Err(e))),
        };
    }
    let result = match auto_idx {
        Some(ai) => storage.insert_auto(qual, vec![row], ai).map(|o| {
            let last = o.auto_ids.last().copied().unwrap_or(0).max(0) as u64;
            (o.row_ids.len() as u64, last)
        }),
        None => storage.insert(qual, vec![row]).map(|o| (o.row_ids.len() as u64, 0)),
    };
    Some(FastInsertResult::Respond(result))
}

/// Fast path for root autocommit simple `UPDATE t SET c = c +/- lit WHERE k = lit`
/// on non-indexed integer columns with a single-column unique/PK key.
fn fast_root_update(
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
    cfg: &Arc<Config>,
    ack_stream: Option<&Arc<std::net::TcpStream>>,
    ack_gate: Option<&Arc<AckGate>>,
) -> Option<FastUpdateResult> {
    if !session.autocommit || session.txn.is_some() || !session.user.eq_ignore_ascii_case("root") {
        return None;
    }
    let mut sc = SimpleInsertScan { b: sql.as_bytes(), i: 0 };
    if !sc.kw("UPDATE") {
        return None;
    }
    let table = sc.ident()?;
    if !sc.kw("SET") {
        return None;
    }
    let set_col = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let src_col = sc.ident()?;
    if !set_col.eq_ignore_ascii_case(src_col) {
        return None;
    }
    sc.ws();
    let sign: i64 = match sc.b.get(sc.i) {
        Some(b'+') => {
            sc.i += 1;
            1
        }
        Some(b'-') => {
            sc.i += 1;
            -1
        }
        _ => return None,
    };
    let delta = match sc.value()? {
        Value::Int(n) => n.checked_mul(sign)?,
        _ => return None,
    };
    if !sc.kw("WHERE") {
        return None;
    }
    let key_col = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let key_val = match sc.value()? {
        Value::Int(n) => n,
        _ => return None,
    };
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    let qual = format!("{}.{}", session.db_name(), table);
    if storage.has_views() || storage.has_active_locks() || storage.needs_implicit_txn(&qual) {
        return None;
    }
    let schema = storage.schema_arc(&qual)?;
    let col_idx = schema.find_column(set_col)?;
    let key_idx = schema.find_column(key_col)?;
    let col = schema.columns.get(col_idx)?;
    if !matches!(col.ty, DataType::Int | DataType::BigInt)
        || col.primary_key
        || col.unique
        || col.auto_increment
    {
        return None;
    }
    if schema.uniques.iter().any(|g| g.contains(&col_idx))
        || schema.indexes.iter().any(|ix| ix.columns.contains(&col_idx))
        || schema.columns[key_idx].primary_key
            && schema.columns.iter().filter(|c| c.primary_key).count() != 1
    {
        return None;
    }
    let key_unique = (schema.columns.iter().filter(|c| c.primary_key).count() == 1
        && schema.columns[key_idx].primary_key)
        || schema.column_is_unique(key_idx);
    if !key_unique {
        return None;
    }
    if let (Some(stream), true) = (ack_stream, storage.supports_deferred_increment()) {
        let status = session_status(session);
        let cfg2 = cfg.clone();
        let db2 = session.db_name().to_string();
        let sql2 = sql.to_string();
        let stream2 = stream.clone();
        let hold = ack_gate.map(|gate| gate.hold());
        let callback = Box::new(move |res: SqlResult<u64>| {
            match res {
                Ok(affected) => {
                    let _ = write_ok_raw_packet(&stream2, 1, affected, 0, status);
                }
                Err(e) => {
                    log_query_error(&cfg2, &e, &db2, &sql2);
                    let payload = err_packet(e.code, e.state, &e.msg);
                    let _ = write_raw_packet(&stream2, 1, &payload);
                }
            }
            drop(hold);
        });
        return match storage.increment_by_unique_deferred(
            &qual,
            &[key_idx],
            &[Value::Int(key_val)],
            &[(col_idx, delta)],
            callback,
        ) {
            Ok(true) => Some(FastUpdateResult::Deferred),
            Ok(false) => None,
            Err(e) => Some(FastUpdateResult::Respond(Err(e))),
        };
    }
    match storage.increment_by_unique(
        &qual,
        &[key_idx],
        &[Value::Int(key_val)],
        &[(col_idx, delta)],
    ) {
        Ok(Some(affected)) => Some(FastUpdateResult::Respond(Ok(affected))),
        Ok(None) => None,
        Err(_) => None,
    }
}

struct FastSelectPlan {
    storage: usize,
    version: u64,
    db: String,
    sql: String,
    qual: String,
    table: String,
    proj_names: Vec<String>,
    proj_idx: Vec<usize>,
    out_cols: Vec<Column>,
    filter_col: usize,
    filter_name: String,
    filter_key: Value,
    order_name: Option<String>,
    order: Option<(usize, bool)>,
    limit: Option<usize>,
    header: Vec<u8>,
    next_seq: u8,
}

thread_local! {
    static FAST_SELECT_PLANS: RefCell<Vec<Rc<FastSelectPlan>>> = const { RefCell::new(Vec::new()) };
}

fn store_select_plan(plan: Rc<FastSelectPlan>) {
    FAST_SELECT_PLANS.with(|c| {
        let mut cache = c.borrow_mut();
        cache.retain(|p| p.sql != plan.sql || p.db != plan.db);
        cache.insert(0, plan);
        cache.truncate(4);
    });
}

fn push_select_header_packet(buf: &mut Vec<u8>, seq: &mut u8, payload: &[u8]) {
    let len = payload.len();
    buf.push((len & 0xff) as u8);
    buf.push(((len >> 8) & 0xff) as u8);
    buf.push(((len >> 16) & 0xff) as u8);
    buf.push(*seq);
    *seq = seq.wrapping_add(1);
    buf.extend_from_slice(payload);
}

fn build_select_header(cols: &[Column], status: u16) -> (Vec<u8>, u8) {
    let mut buf = Vec::with_capacity(128);
    let mut seq = 1u8;
    let mut count = Vec::with_capacity(9);
    push_lenenc_int(&mut count, cols.len() as u64);
    push_select_header_packet(&mut buf, &mut seq, &count);
    for c in cols {
        push_select_header_packet(&mut buf, &mut seq, &column_def_packet(c, ""));
    }
    push_select_header_packet(&mut buf, &mut seq, &eof_packet(0, status));
    (buf, seq)
}

fn execute_select_plan(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    plan: &FastSelectPlan,
    filter_key: &Value,
) -> io::Result<()> {
    let ts = storage.current_ts();
    let key = std::slice::from_ref(filter_key);
    let status = session_status(session);
    if status != SERVER_STATUS_AUTOCOMMIT
        || !io.try_write_result_header(&plan.header, plan.next_seq)
    {
        io.write_column_count(plan.out_cols.len() as u64)?;
        for c in &plan.out_cols {
            io.write_column_def(c, "")?;
        }
        io.write_eof_packet(0, status)?;
    }
    let visited = if let Some((order_col, desc)) = plan.order {
        storage.visit_eq_topk_by_col_at(
            &plan.qual,
            &[plan.filter_col],
            key,
            ts,
            order_col,
            desc,
            plan.limit.unwrap_or(usize::MAX),
            &mut |vals| io.write_text_row_projected(vals, &plan.proj_idx),
        )
    } else {
        storage.visit_unique_row_at(
            &plan.qual,
            &[plan.filter_col],
            key,
            ts,
            &mut |vals| io.write_text_row_projected(vals, &plan.proj_idx),
        )
    };
    if let Some(res) = visited {
        res?;
    } else {
        let rows = if let Some((order_col, desc)) = plan.order {
            storage
                .index_eq_topk_by_col_at(
                    &plan.qual,
                    &[plan.filter_col],
                    key,
                    ts,
                    order_col,
                    desc,
                    plan.limit.unwrap_or(usize::MAX),
                )
                .unwrap_or_default()
        } else {
            match storage.unique_row_at(&plan.qual, &[plan.filter_col], key, ts) {
                Ok(Some(r)) => vec![r],
                _ => Vec::new(),
            }
        };
        for row in &rows {
            io.write_text_row_projected(&row.values, &plan.proj_idx)?;
        }
    }
    io.write_eof_packet(0, status)
}

/// Text-level fast path for the common literal single-table SELECT form
/// (`SELECT c... FROM t WHERE col = int [ORDER BY pk [DESC|ASC] LIMIT n]`).
/// It avoids AST parsing/query-cache moves and, for repeated structural
/// queries with different literal keys, reuses a schema-validated plan.
fn fast_root_select_text(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
) -> Option<io::Result<()>> {
    if !session.autocommit
        || session.txn.is_some()
        || !session.user.eq_ignore_ascii_case("root")
        || session.isolation == crate::types::IsolationLevel::Serializable
        || session.isolation == crate::types::IsolationLevel::ReadUncommitted
        || crate::storage::dirty_view_conn().is_some()
        || storage.has_views()
        || storage.has_active_locks()
    {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    let version = storage.metadata_version();
    if let Some(ver) = version {
        let cached = FAST_SELECT_PLANS.with(|c| {
            c.borrow()
                .iter()
                .find(|p| {
                    p.storage == sid
                        && p.version == ver
                        && p.sql == sql
                        && p.db == session.db_name()
                })
                .cloned()
        });
        if let Some(plan) = cached {
            return Some(execute_select_plan(
                io,
                storage,
                session,
                &plan,
                &plan.filter_key,
            ));
        }
    }
    let mut sc = SimpleInsertScan {
        b: sql.as_bytes(),
        i: 0,
    };
    if !sc.kw("SELECT") {
        return None;
    }
    let mut proj_names = [""; 16];
    let mut nproj = 0usize;
    loop {
        let name = sc.ident()?;
        if nproj >= proj_names.len() {
            return None;
        }
        proj_names[nproj] = name;
        nproj += 1;
        if sc.byte(b',') {
            continue;
        }
        break;
    }
    if !sc.kw("FROM") {
        return None;
    }
    let table = sc.ident()?;
    if !sc.kw("WHERE") {
        return None;
    }
    let filter_name = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let filter_int = match sc.value()? {
        Value::Int(n) => n,
        _ => return None,
    };
    let order_opt = if sc.kw("ORDER") {
        if !sc.kw("BY") {
            return None;
        }
        let oname = sc.ident()?;
        let desc = if sc.kw("DESC") {
            true
        } else {
            let _ = sc.kw("ASC");
            false
        };
        if !sc.kw("LIMIT") {
            return None;
        }
        let limit = match sc.value()? {
            Value::Int(n) if n >= 0 => n as usize,
            _ => return None,
        };
        Some((oname, desc, limit))
    } else {
        None
    };
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    if let Some(ver) = version {
        let cached = FAST_SELECT_PLANS.with(|c| {
            let cache = c.borrow();
            cache
                .iter()
                .find(|p| {
                    if p.storage != sid
                        || p.version != ver
                        || p.db != session.db_name()
                        || p.table != table
                        || p.filter_name != filter_name
                        || p.order_name.as_deref() != order_opt.map(|o| o.0)
                        || p.proj_names.len() != nproj
                        || !p
                            .proj_names
                            .iter()
                            .zip(proj_names[..nproj].iter())
                            .all(|(a, b)| a == b)
                    {
                        return false;
                    }
                    match (p.order.as_ref(), order_opt) {
                        (None, None) => p.limit.is_none(),
                        (Some((_, pd)), Some((_, desc, lim))) => *pd == desc && p.limit == Some(lim),
                        _ => false,
                    }
                })
                .cloned()
        });
        if let Some(plan) = cached {
            let key = Value::Int(filter_int);
            return Some(execute_select_plan(io, storage, session, &plan, &key));
        }
    }
    let qual = format!("{}.{}", session.db_name(), table);
    let schema = storage.schema_arc(&qual)?;
    let filter_col = schema.find_column(filter_name)?;
    if !matches!(
        schema.columns[filter_col].ty,
        DataType::Int | DataType::BigInt
    ) {
        return None;
    }
    let mut proj_idx: Vec<usize> = Vec::with_capacity(nproj);
    let mut out_cols: Vec<Column> = Vec::with_capacity(nproj);
    for &name in &proj_names[..nproj] {
        let idx = schema.find_column(name)?;
        let mut c = schema.columns[idx].clone();
        if c.name.as_ref() != name {
            c.name = name.into();
        }
        proj_idx.push(idx);
        out_cols.push(c);
    }
    let order_info = match order_opt {
        None => {
            let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
            let unique_single = (pk_count == 1 && schema.columns[filter_col].primary_key)
                || schema.column_is_unique(filter_col);
            if !unique_single {
                return None;
            }
            None
        }
        Some((oname, desc, limit)) => {
            let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
            if pk_count != 1 {
                return None;
            }
            let order_col = schema.find_column(oname)?;
            if !schema.columns[order_col].primary_key {
                return None;
            }
            Some((order_col, desc, limit))
        }
    };
    let status = session_status(session);
    let (header, next_seq) = build_select_header(&out_cols, status);
    let order_name = order_opt.map(|o| o.0.to_string());
    let plan = Rc::new(FastSelectPlan {
        storage: sid,
        version: version.unwrap_or(0),
        db: session.db_name().to_string(),
        sql: sql.to_string(),
        qual,
        table: table.to_string(),
        proj_names: proj_names[..nproj].iter().map(|s| s.to_string()).collect(),
        proj_idx,
        out_cols,
        filter_col,
        filter_name: filter_name.to_string(),
        filter_key: Value::Int(filter_int),
        order_name,
        order: order_info.as_ref().map(|(oc, desc, _)| (*oc, *desc)),
        limit: order_info.as_ref().map(|(_, _, l)| *l),
        header,
        next_seq,
    });
    if version.is_some() {
        store_select_plan(plan.clone());
    }
    let key = Value::Int(filter_int);
    Some(execute_select_plan(io, storage, session, &plan, &key))
}

/// Fast path for root autocommit simple single-table SELECTs after the
/// statement has been parsed/cached. Writes the result set directly to the
/// connection buffer; returns `None` before writing anything when the shape
/// is not fully covered so the generic engine handles it.
fn fast_root_select(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    stmt: &crate::sql::ast::Stmt,
    sql: &str,
) -> Option<io::Result<()>> {
    if !session.autocommit
        || session.txn.is_some()
        || !session.user.eq_ignore_ascii_case("root")
        || session.isolation == crate::types::IsolationLevel::Serializable
        || session.isolation == crate::types::IsolationLevel::ReadUncommitted
        || crate::storage::dirty_view_conn().is_some()
        || storage.has_views()
        || storage.has_active_locks()
    {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    if let Some(ver) = storage.metadata_version() {
        let cached = FAST_SELECT_PLANS.with(|c| {
            c.borrow()
                .iter()
                .find(|p| {
                    p.storage == sid
                        && p.version == ver
                        && p.sql == sql
                        && p.db == session.db_name()
                })
                .cloned()
        });
        if let Some(plan) = cached {
            return Some(execute_select_plan(
                io,
                storage,
                session,
                &plan,
                &plan.filter_key,
            ));
        }
    }
    let crate::sql::ast::Stmt::Select(sel) = stmt else {
        return None;
    };
    if !sel.ctes.is_empty()
        || !sel.set_ops.is_empty()
        || sel.left_branch.is_some()
        || sel.derived.is_some()
        || sel.values.is_some()
        || !sel.joins.is_empty()
        || sel.table_alias.is_some()
        || !sel.table_alias_cols.is_empty()
        || sel.distinct
        || !sel.group_by.is_empty()
        || sel.having.is_some()
        || sel.lock.is_some()
        || sel.into.is_some()
        || sel.limit_param.is_some()
        || sel.offset_param.is_some()
        || sel.offset != 0
    {
        return None;
    }
    let table = sel.table.as_deref()?;
    if table.contains('.') {
        return None;
    }
    let filter = sel.filter.as_ref()?;
    let (filter_col_name, filter_val) = match filter {
        crate::sql::ast::Expr::Bin(l, crate::sql::ast::BinOp::Eq, r) => match (&**l, &**r) {
            (crate::sql::ast::Expr::Col(c), crate::sql::ast::Expr::Lit(v)) => (c.as_str(), v),
            (crate::sql::ast::Expr::Lit(v), crate::sql::ast::Expr::Col(c)) => (c.as_str(), v),
            _ => return None,
        },
        _ => return None,
    };
    let filter_int = match filter_val {
        Value::Int(n) => *n,
        _ => return None,
    };
    let qual = format!("{}.{}", session.db_name(), table);
    let schema = storage.schema_arc(&qual)?;
    if filter_col_name.contains('.') {
        return None;
    }
    let filter_col = schema.find_column(filter_col_name)?;
    if !matches!(
        schema.columns[filter_col].ty,
        DataType::Int | DataType::BigInt
    ) {
        return None;
    }
    let mut proj_idx: Vec<usize> = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        let crate::sql::ast::SelectItem::Col(name) = item else {
            return None;
        };
        if name.contains('.') {
            return None;
        }
        proj_idx.push(schema.find_column(name)?);
    }
    if proj_idx.is_empty() {
        return None;
    }
    let order_info = if sel.order.is_empty() {
        if sel.limit.is_some() {
            return None;
        }
        let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
        let unique_single = (pk_count == 1 && schema.columns[filter_col].primary_key)
            || schema.column_is_unique(filter_col);
        if !unique_single {
            return None;
        }
        None
    } else {
        let limit = sel.limit? as usize;
        if sel.order.len() != 1 {
            return None;
        }
        let (order_name, asc) = &sel.order[0];
        if order_name.contains('.') || order_name.starts_with("__expr:") {
            return None;
        }
        let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
        if pk_count != 1 {
            return None;
        }
        let order_col = schema.find_column(order_name)?;
        if !schema.columns[order_col].primary_key {
            return None;
        }
        Some((order_col, !*asc, limit))
    };
    let mut out_cols: Vec<Column> = Vec::with_capacity(proj_idx.len());
    for (i, item) in sel.items.iter().enumerate() {
        let crate::sql::ast::SelectItem::Col(name) = item else {
            return None;
        };
        let mut c = schema.columns[proj_idx[i]].clone();
        if c.name.as_ref() != name.as_str() {
            c.name = name.clone().into();
        }
        out_cols.push(c);
    }
    let status = session_status(session);
    let (header, next_seq) = build_select_header(&out_cols, status);
    let plan = Rc::new(FastSelectPlan {
        storage: sid,
        version: storage.metadata_version().unwrap_or(0),
        db: session.db_name().to_string(),
        sql: sql.to_string(),
        qual,
        table: table.to_string(),
        proj_names: sel
            .items
            .iter()
            .filter_map(|item| match item {
                crate::sql::ast::SelectItem::Col(name) => Some(name.clone()),
                _ => None,
            })
            .collect(),
        proj_idx,
        out_cols,
        filter_col,
        filter_name: filter_col_name.to_string(),
        filter_key: Value::Int(filter_int),
        order_name: sel.order.first().map(|(name, _)| name.clone()),
        order: order_info.map(|(oc, desc, _)| (oc, desc)),
        limit: order_info.map(|(_, _, l)| l),
        header,
        next_seq,
    });
    if storage.metadata_version().is_some() {
        store_select_plan(plan.clone());
    }
    Some(execute_select_plan(
        io,
        storage,
        session,
        &plan,
        &plan.filter_key,
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_query(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &mut Session,
    sql: &str,
    multi_statements: bool,
    cfg: &Arc<Config>,
    shutdown: &std::sync::atomic::AtomicBool,
    query_cache: &mut Vec<(String, crate::sql::ast::Stmt)>,
    ack_stream: Option<&Arc<std::net::TcpStream>>,
    ack_gate: Option<&Arc<AckGate>>,
) -> io::Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return write_ok(io, session_status(session));
    }
    if trimmed.eq_ignore_ascii_case("SHUTDOWN") {
        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        return write_ok(io, session_status(session));
    }

    // Fast path for the overwhelmingly common single statement without a
    // semicolon: avoid the statement-splitting scan/allocation entirely.
    if !sql.as_bytes().contains(&b';') {
        let started = if cfg.slow_query_ms > 0 {
            Some(std::time::Instant::now())
        } else {
            None
        };
        let b = trimmed.as_bytes();
        let is_insert = b.len() >= 7
            && b[..6].eq_ignore_ascii_case(b"INSERT")
            && (b.len() == 6 || b[6].is_ascii_whitespace());
        if is_insert && cfg.slow_query_ms == 0 {
            if let Some(res) =
                fast_root_insert(storage, session, trimmed, cfg, ack_stream, ack_gate)
            {
                return match res {
                    FastInsertResult::Deferred => Ok(()),
                    FastInsertResult::Respond(Ok((affected, last_id))) => io.write_ok_packet(
                        affected,
                        last_id,
                        session_status(session),
                        0,
                        "",
                    ),
                    FastInsertResult::Respond(Err(e)) => {
                        log_query_error(cfg, &e, &session.db, trimmed);
                        write_err(io, &e)
                    }
                };
            }
        }
        let is_update = b.len() >= 7
            && b[..6].eq_ignore_ascii_case(b"UPDATE")
            && (b.len() == 6 || b[6].is_ascii_whitespace());
        if is_update && cfg.slow_query_ms == 0 {
            if let Some(res) =
                fast_root_update(storage, session, trimmed, cfg, ack_stream, ack_gate)
            {
                return match res {
                    FastUpdateResult::Deferred => Ok(()),
                    FastUpdateResult::Respond(Ok(affected)) => {
                        io.write_ok_packet(affected, 0, session_status(session), 0, "")
                    }
                    FastUpdateResult::Respond(Err(e)) => {
                        log_query_error(cfg, &e, &session.db, trimmed);
                        write_err(io, &e)
                    }
                };
            }
        }
        let is_select = b.len() >= 7
            && b[..6].eq_ignore_ascii_case(b"SELECT")
            && b[6].is_ascii_whitespace();
        if is_select && cfg.slow_query_ms == 0 {
            if let Some(res) = fast_root_select_text(io, storage, session, trimmed) {
                return res;
            }
        }
        let is_explain = b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"EXPLAIN");
        let cacheable = b.len() >= 6
            && (b[..6].eq_ignore_ascii_case(b"SELECT")
                || b[..6].eq_ignore_ascii_case(b"UPDATE"));
        let result = if is_explain || !cacheable {
            engine::execute_sql(storage, session, trimmed)
        } else {
            let hit = query_cache.iter().position(|(sql, _)| sql == trimmed);
            if let Some(i) = hit {
                let entry = query_cache.remove(i);
                query_cache.push(entry);
            } else {
                match parser::parse(trimmed) {
                    Ok(stmt) => {
                        if query_cache.len() >= 16 {
                            query_cache.remove(0);
                        }
                        query_cache.push((trimmed.to_string(), stmt));
                    }
                    Err(e) => {
                        log_query_error(cfg, &e, &session.db, trimmed);
                        return write_err(io, &e);
                    }
                }
            }
            let stmt = &query_cache.last().unwrap().1;
            if let Some(res) = fast_root_select(io, storage, session, stmt, trimmed) {
                return res;
            }
            engine::execute(storage, session, stmt)
        };
        if let Some(t0) = started {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            if elapsed_ms >= cfg.slow_query_ms {
                log_json(
                    cfg,
                    "warn",
                    "slow_query",
                    &[
                        ("ms", elapsed_ms.to_string()),
                        ("db", session.db_name().to_string()),
                        ("sql", trimmed.to_string()),
                    ],
                );
            }
        }
        return match result {
            Ok(outcome) => write_outcome(io, outcome, session_status(session)),
            Err(e) => {
                log_query_error(cfg, &e, &session.db, trimmed);
                write_err(io, &e)
            }
        };
    }
    let mut parts = lexer::split_statements(sql);
    if parts.is_empty() {
        return write_ok(io, session_status(session));
    }
    if !multi_statements && parts.len() > 1 {
        // The client expects a single response. Execute the leading statements
        // silently and report only the last one.
        let last = parts.pop().unwrap();
        for stmt in &parts {
            let result = engine::execute_sql(storage, session, stmt);
            if let Err(e) = result {
                log_query_error(cfg, &e, &session.db, stmt);
                return write_err(io, &e);
            }
        }
        parts.clear();
        parts.push(last);
    }

    let total = parts.len();
    for (i, stmt) in parts.iter().enumerate() {
        let started = if cfg.slow_query_ms > 0 {
            Some(std::time::Instant::now())
        } else {
            None
        };
        let result = engine::execute_sql(storage, session, stmt);
        if let Some(t0) = started {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            if elapsed_ms >= cfg.slow_query_ms {
                log_json(
                    cfg,
                    "warn",
                    "slow_query",
                    &[
                        ("ms", elapsed_ms.to_string()),
                        ("db", session.db_name().to_string()),
                        ("sql", stmt.clone()),
                    ],
                );
            }
        }
        match result {
            Ok(outcome) => {
                let mut status = session_status(session);
                if i + 1 < total {
                    status |= SERVER_MORE_RESULTS_EXISTS;
                }
                write_outcome(io, outcome, status)?;
            }
            Err(e) => {
                log_query_error(cfg, &e, &session.db, stmt);
                return write_err(io, &e);
            }
        }
    }
    Ok(())
}

fn exec_prepared(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &mut Session,
    stmts: &mut HashMap<u32, Prepared>,
    data: &[u8],
) -> io::Result<bool> {
    if data.len() < 9 {
        write_err(
            io,
            &MysqlError::new(1243, "HY000", "Malformed COM_STMT_EXECUTE packet"),
        )?;
        return Ok(false);
    }
    let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let mut pos = 4usize;
    let _flags = data[pos];
    pos += 1;
    pos += 4; // iteration count

    let prepared_stmt = {
        let prepared = match stmts.get_mut(&id) {
            Some(p) => p,
            None => {
                write_err(
                    io,
                    &MysqlError::new(
                        1243,
                        "HY000",
                        format!("Unknown prepared statement handler ({}) given to yasql", id),
                    ),
                )?;
                return Ok(false);
            }
        };

        let mut values: Vec<Value> = vec![Value::Null; prepared.param_count];
        if prepared.param_count > 0 {
            let bitmap_len = prepared.param_count.div_ceil(8);
            if pos + bitmap_len + 1 > data.len() {
                write_err(
                    io,
                    &MysqlError::new(1243, "HY000", "Truncated COM_STMT_EXECUTE parameters"),
                )?;
                return Ok(false);
            }
            let bitmap = &data[pos..pos + bitmap_len];
            pos += bitmap_len;
            let new_bound = data[pos];
            pos += 1;

            if new_bound != 0 {
                prepared.types.clear();
                for _ in 0..prepared.param_count {
                    if pos + 2 > data.len() {
                        write_err(
                            io,
                            &MysqlError::new(1243, "HY000", "Truncated COM_STMT_EXECUTE parameter types"),
                        )?;
                        return Ok(false);
                    }
                    let ty = data[pos] & 0x3f;
                    let unsigned = data[pos + 1] & 0x80 != 0;
                    pos += 2;
                    prepared.types.push((ty, unsigned));
                }
            } else if prepared.types.len() != prepared.param_count {
                write_err(
                    io,
                    &MysqlError::new(
                        1210,
                        "HY000",
                        "Incorrect arguments to COM_STMT_EXECUTE: parameter types unknown",
                    ),
                )?;
                return Ok(false);
            }

            for i in 0..prepared.param_count {
                let is_null = bitmap[i / 8] & (1 << (i % 8)) != 0;
                if is_null {
                    values[i] = Value::Null;
                    continue;
                }
                let (ty, unsigned) = prepared.types[i];
                match decode_binary_param(data, &mut pos, ty, unsigned) {
                    Some(v) => values[i] = v,
                    None => {
                        write_err(
                            io,
                            &MysqlError::new(1243, "HY000", "Truncated COM_STMT_EXECUTE parameter value"),
                        )?;
                        return Ok(false);
                    }
                }
            }
        }

        bind::bind(&prepared.stmt, &values)
    };

    let bound = match prepared_stmt {
        Ok(stmt) => stmt,
        Err(e) => {
            crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
            write_err(io, &e)?;
            return Ok(false);
        }
    };

    let result = engine::execute(storage, session, &bound);

    match result {
        Ok(Outcome::Rows { columns, rows }) => {
            write_binary_resultset(io, &columns, &rows, SERVER_STATUS_AUTOCOMMIT)?
        }
        Ok(Outcome::Ok {
            affected,
            last_insert_id,
            info,
        }) => io.write_packet(&ok_packet(
            affected,
            last_insert_id,
            SERVER_STATUS_AUTOCOMMIT,
            0,
            &info,
        ))?,
        Err(e) => {
            crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
            write_err(io, &e)?;
        }
    }
    Ok(true)
}

// -- packet writers ---------------------------------------------------------

fn session_status(session: &Session) -> u16 {
    if session.autocommit {
        SERVER_STATUS_AUTOCOMMIT
    } else {
        0
    }
}

fn write_ok(io: &mut PacketIo, status: u16) -> io::Result<()> {
    io.write_ok_packet(0, 0, status, 0, "")
}

fn write_err(io: &mut PacketIo, e: &MysqlError) -> io::Result<()> {
    io.write_packet(&err_packet(e.code, e.state, &e.msg))
}

fn write_outcome(io: &mut PacketIo, outcome: Outcome, status: u16) -> io::Result<()> {
    match outcome {
        Outcome::Rows { columns, rows } => {
            if columns.is_empty() {
                return io.write_ok_packet(0, 0, status, 0, "");
            }
            io.write_column_count(columns.len() as u64)?;
            for c in &columns {
                io.write_column_def(c, "")?;
            }
            io.write_eof_packet(0, status)?;
            for row in &rows {
                io.write_text_row(row)?;
            }
            io.write_eof_packet(0, status)
        }
        Outcome::Ok {
            affected,
            last_insert_id,
            info,
        } => io.write_ok_packet(affected, last_insert_id, status, 0, &info),
    }
}

fn write_binary_resultset(
    io: &mut PacketIo,
    columns: &[Column],
    rows: &[Vec<Value>],
    status: u16,
) -> io::Result<()> {
    let mut count = Vec::new();
    push_lenenc_int(&mut count, columns.len() as u64);
    io.write_packet(&count)?;
    for c in columns {
        io.write_packet(&column_def_packet(c, ""))?;
    }
    io.write_packet(&eof_packet(0, status))?;
    for row in rows {
        io.write_packet(&binary_row_packet(columns, row))?;
    }
    io.write_packet(&eof_packet(0, status))
}

fn write_prepare_ok(
    io: &mut PacketIo,
    id: u32,
    param_count: usize,
    columns: &[Column],
) -> io::Result<()> {
    let mut p = Vec::with_capacity(12);
    p.push(0x00);
    p.extend_from_slice(&id.to_le_bytes());
    p.extend_from_slice(&(columns.len() as u16).to_le_bytes());
    p.extend_from_slice(&(param_count as u16).to_le_bytes());
    p.push(0x00); // filler
    p.extend_from_slice(&0u16.to_le_bytes()); // warning count
    io.write_packet(&p)?;

    if param_count > 0 {
        for i in 0..param_count {
            io.write_packet(&param_def_packet(i))?;
        }
        io.write_packet(&eof_packet(0, SERVER_STATUS_AUTOCOMMIT))?;
    }
    if !columns.is_empty() {
        for c in columns {
            io.write_packet(&column_def_packet(c, ""))?;
        }
        io.write_packet(&eof_packet(0, SERVER_STATUS_AUTOCOMMIT))?;
    }
    Ok(())
}

/// Metadata used by tests / callers that want to inspect the engine directly.
pub fn execute_direct(
    storage: &dyn Storage,
    session: &mut Session,
    sql: &str,
) -> SqlResult<Outcome> {
    engine::execute_sql(storage, session, sql)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_ack_gate_waits_for_pending_ack_release() {
        let gate = Arc::new(AckGate::new());
        gate.wait_idle();
        let hold = gate.hold();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate2 = gate.clone();
        let done2 = done.clone();
        let h = thread::spawn(move || {
            gate2.wait_idle();
            done2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        thread::sleep(std::time::Duration::from_millis(20));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
        drop(hold);
        h.join().unwrap();
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        gate.wait_idle();
    }
}
