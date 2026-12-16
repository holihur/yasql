//! Connection handling: handshake, command loop, prepared statements.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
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
use crate::types::{Column, MysqlError, SqlResult, Value};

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

    let mut session = Session::new(conn_id, &login_user);
    session.isolation = storage.global_isolation();
    if let Some(db) = initial_db {
        session.db = db;
    }

    let mut stmts: HashMap<u32, Prepared> = HashMap::new();
    let mut next_stmt_id: u32 = 1;
    let multi_statements = client_caps & CAP_MULTI_STATEMENTS != 0;

    let result = (|| -> io::Result<()> {
    loop {
        let packet = match io.read_packet() {
            Ok(p) => p,
            Err(_) => return Ok(()),
        };
        if packet.is_empty() {
            continue;
        }
        let cmd = packet[0];
        let data = &packet[1..];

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
                let sql = decode_sql_bytes(data);
                run_query(
                    &mut io,
                    storage.as_ref(),
                    &mut session,
                    &sql,
                    multi_statements,
                    &cfg,
                    &shutdown,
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

fn run_query(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &mut Session,
    sql: &str,
    multi_statements: bool,
    cfg: &Config,
    shutdown: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return write_ok(io, session_status(session));
    }
    if trimmed.eq_ignore_ascii_case("SHUTDOWN") {
        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        return write_ok(io, session_status(session));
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
        let started = std::time::Instant::now();
        let result = engine::execute_sql(storage, session, stmt);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if cfg.slow_query_ms > 0 && elapsed_ms >= cfg.slow_query_ms {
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
    io.write_packet(&ok_packet(0, 0, status, 0, ""))
}

fn write_err(io: &mut PacketIo, e: &MysqlError) -> io::Result<()> {
    io.write_packet(&err_packet(e.code, e.state, &e.msg))
}

fn write_outcome(io: &mut PacketIo, outcome: Outcome, status: u16) -> io::Result<()> {
    match outcome {
        Outcome::Rows { columns, rows } => {
            if columns.is_empty() {
                return io.write_packet(&ok_packet(0, 0, status, 0, ""));
            }
            let mut count = Vec::new();
            push_lenenc_int(&mut count, columns.len() as u64);
            io.write_packet(&count)?;
            for c in &columns {
                io.write_packet(&column_def_packet(c, ""))?;
            }
            io.write_packet(&eof_packet(0, status))?;
            for row in &rows {
                io.write_packet(&text_row_packet(row))?;
            }
            io.write_packet(&eof_packet(0, status))
        }
        Outcome::Ok {
            affected,
            last_insert_id,
            info,
        } => io.write_packet(&ok_packet(affected, last_insert_id, status, 0, &info)),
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
