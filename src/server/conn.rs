use super::*;
use super::query::{exec_prepared, run_query, session_status, write_err, write_ok, write_prepare_ok};

pub(super) struct Prepared {
    /// Parsed statement with `?` placeholders (bound per execution).
    pub(super) stmt: crate::sql::ast::Stmt,
    pub(super) param_count: usize,
    pub(super) types: Vec<(u8, bool)>,
    /// Original prepared SQL text used as the IR shape-cache key (avoids
    /// formatting/debug-allocating the bound AST on every execute).
    pub(super) sql_key: String,
}

/// Decrements the active-connection counter when the connection thread ends.
pub(super) struct ActiveGuard(pub(super) Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(super) struct AckGate {
    pending: std::sync::atomic::AtomicUsize,
    waiters: std::sync::atomic::AtomicUsize,
    lock: std::sync::Mutex<()>,
    cv: std::sync::Condvar,
}

impl AckGate {
    pub(super) fn new() -> AckGate {
        AckGate {
            pending: std::sync::atomic::AtomicUsize::new(0),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            lock: std::sync::Mutex::new(()),
            cv: std::sync::Condvar::new(),
        }
    }

    pub(super) fn hold(self: &Arc<Self>) -> AckHold {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.pending
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        AckHold { gate: self.clone() }
    }

    pub(super) fn wait_idle(&self) {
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

pub(super) struct AckHold {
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

pub(super) fn handle_connection(
    stream: TcpStream,
    storage: Arc<dyn Storage>,
    cfg: Arc<Config>,
    conn_id: u32,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    ir_runtime: Arc<yasql_ir::IrRuntime>,
) -> io::Result<()> {
    let mut io = PacketIo::new(Conn::plain(stream));
    let login = match handshake(&mut io, &cfg, conn_id, tls.as_ref(), storage.as_ref())? {
        Some(v) => v,
        None => return Ok(()),
    };
    let (client_caps, initial_db, login_user, client_charset, client_collation) = login;

    let ack_stream: Option<Arc<std::net::TcpStream>> =
        io.plain_clone_stream().map(Arc::new);
    let ack_gate: Option<Arc<AckGate>> = ack_stream.as_ref().map(|_| Arc::new(AckGate::new()));
    let mut session = Session::new(conn_id, &login_user);
    session.ir_runtime = Some(ir_runtime);
    session.system_vars.insert("character_set_client".to_string(), Value::Str(client_charset.clone()));
    session.system_vars.insert("character_set_connection".to_string(), Value::Str(client_charset.clone()));
    session.system_vars.insert("character_set_results".to_string(), Value::Str(client_charset));
    session.system_vars.insert("collation_connection".to_string(), Value::Str(client_collation));
    session.isolation = storage.global_isolation();
    if let Some(db) = initial_db {
        let (cs, coll) = storage
            .database_charset(&db)
            .unwrap_or_else(|| ("utf8mb4".to_string(), "utf8mb4_0900_ai_ci".to_string()));
        session.system_vars.insert("character_set_database".to_string(), Value::Str(cs));
        session.system_vars.insert("collation_database".to_string(), Value::Str(coll));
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
                let decoded = match decode_query_bytes_for_session(data, &session) {
                    Ok(s) => s,
                    Err(e) => { write_err(&mut io, &e)?; continue; }
                };
                let sql: &str = &decoded;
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
                let sql = match decode_query_bytes_for_session(data, &session) {
                    Ok(s) => s,
                    Err(e) => { write_err(&mut io, &e)?; continue; }
                };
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
                                sql_key: sql,
                            },
                        );
                        write_prepare_ok(&mut io, id, param_count, &columns, super::query::result_charset_id(&session))?;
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

fn decode_query_bytes_for_session(data: &[u8], session: &Session) -> Result<String, MysqlError> {
    let cs = session
        .system_vars
        .get("character_set_client")
        .and_then(|v| v.to_text())
        .unwrap_or_else(|| "utf8mb4".to_string());
    let l = cs.to_ascii_lowercase();
    if l == "utf8mb4" || l == "utf8mb3" || l == "utf8" || l == "binary" {
        return Ok(match std::str::from_utf8(data) {
            Ok(s) => s.to_string(),
            Err(_) => decode_sql_bytes(data),
        });
    }
    yasql_core::charset::decode_bytes(&cs, data)
        .map_err(|e| MysqlError::new(1366, "HY000", e.to_string()))
}

// -- handshake --------------------------------------------------------------

type HandshakeLogin = (u32, Option<String>, String, String, String);

pub(super) fn handshake(
    io: &mut PacketIo,
    cfg: &Config,
    conn_id: u32,
    tls: Option<&Arc<rustls::ServerConfig>>,
    storage: &dyn Storage,
) -> io::Result<Option<HandshakeLogin>> {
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
    let (client_charset, client_collation) =
        match yasql_core::charset::find_collation_by_id(parsed.charset as u16) {
            Some(c) if c.supported => (c.charset.to_string(), c.name.to_string()),
            _ => ("utf8mb4".to_string(), "utf8mb4_0900_ai_ci".to_string()),
        };
    Ok(Some((parsed.caps, parsed.database, parsed.username, client_charset, client_collation)))
}

pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub(super) fn random_seed() -> [u8; 20] {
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

pub(super) fn json_escape(value: &str) -> String {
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
pub(super) fn log_json(cfg: &Config, level: &str, event: &str, fields: &[(&str, String)]) {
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

pub(super) fn log_query_error(cfg: &Config, e: &MysqlError, db: &str, sql: &str) {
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
