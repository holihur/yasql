//! Connection handling: handshake, command loop, prepared statements.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::protocol::*;
use crate::sha1;
use crate::sql::engine::{self, Outcome, Session, Store};
use crate::sql::lexer;
use crate::types::{Column, MysqlError, SqlResult, Value};

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            host: "127.0.0.1".to_string(),
            port: 3306,
            user: "root".to_string(),
            password: String::new(),
        }
    }
}

pub struct RunningServer {
    pub addr: SocketAddr,
    pub store: Arc<Mutex<Store>>,
}

/// Bind and start accepting connections in a background thread.
pub fn start(cfg: &Config) -> io::Result<RunningServer> {
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))?;
    let addr = listener.local_addr()?;
    let store = Arc::new(Mutex::new(Store::new()));
    let shared_cfg = Arc::new(cfg.clone());
    let store_for_thread = store.clone();
    thread::spawn(move || accept_loop(listener, store_for_thread, shared_cfg));
    Ok(RunningServer { addr, store })
}

/// Bind and accept connections on the calling thread (never returns).
pub fn serve(cfg: &Config) -> io::Result<()> {
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))?;
    let addr = listener.local_addr()?;
    println!("yasql {} listening on {}", engine::SERVER_VERSION, addr);
    println!(
        "  user: {}   password: {}",
        cfg.user,
        if cfg.password.is_empty() { "<empty>" } else { "<set>" }
    );
    let store = Arc::new(Mutex::new(Store::new()));
    accept_loop(listener, store, Arc::new(cfg.clone()));
    Ok(())
}

fn accept_loop(listener: TcpListener, store: Arc<Mutex<Store>>, cfg: Arc<Config>) {
    let mut next_id: u32 = 1;
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let conn_id = next_id;
        next_id = next_id.wrapping_add(1);
        let _ = stream.set_nodelay(true);
        let store = store.clone();
        let cfg = cfg.clone();
        thread::spawn(move || {
            let _ = handle_connection(stream, store, cfg, conn_id);
        });
    }
}

struct Prepared {
    sql: String,
    param_count: usize,
    types: Vec<(u8, bool)>,
}

fn handle_connection(
    stream: TcpStream,
    store: Arc<Mutex<Store>>,
    cfg: Arc<Config>,
    conn_id: u32,
) -> io::Result<()> {
    let mut io = PacketIo::new(stream);
    let login = match handshake(&mut io, &cfg, conn_id)? {
        Some(v) => v,
        None => return Ok(()),
    };
    let (client_caps, initial_db) = login;

    let mut session = Session::new(conn_id, &cfg.user);
    if let Some(db) = initial_db {
        session.db = db;
    }

    let mut stmts: HashMap<u32, Prepared> = HashMap::new();
    let mut next_stmt_id: u32 = 1;
    let multi_statements = client_caps & CAP_MULTI_STATEMENTS != 0;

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
            COM_PING => write_ok(&mut io)?,
            COM_INIT_DB => {
                session.db = String::from_utf8_lossy(data).to_string();
                write_ok(&mut io)?;
            }
            COM_QUERY => {
                let sql = String::from_utf8_lossy(data).to_string();
                run_query(&mut io, &store, &mut session, &sql, multi_statements)?;
            }
            COM_STMT_PREPARE => {
                let sql = String::from_utf8_lossy(data).to_string();
                let prepared = {
                    let guard = store.lock().unwrap();
                    engine::prepare(&guard, &session, &sql)
                };
                match prepared {
                    Ok((param_count, columns)) => {
                        let id = next_stmt_id;
                        next_stmt_id = next_stmt_id.wrapping_add(1);
                        if next_stmt_id == 0 {
                            next_stmt_id = 1;
                        }
                        stmts.insert(
                            id,
                            Prepared {
                                sql,
                                param_count,
                                types: Vec::new(),
                            },
                        );
                        write_prepare_ok(&mut io, id, param_count, &columns)?;
                    }
                    Err(e) => write_err(&mut io, &e)?,
                }
            }
            COM_STMT_EXECUTE => {
                match exec_prepared(&mut io, &store, &mut session, &mut stmts, data)? {
                    true => {}
                    false => {}
                }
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
                        write_ok(&mut io)?;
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
            COM_SET_OPTION => {
                io.write_packet(&eof_packet(0, SERVER_STATUS_AUTOCOMMIT))?;
            }
            COM_RESET_CONNECTION => {
                session.db.clear();
                stmts.clear();
                write_ok(&mut io)?;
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
}

// -- handshake --------------------------------------------------------------

fn handshake(
    io: &mut PacketIo,
    cfg: &Config,
    conn_id: u32,
) -> io::Result<Option<(u32, Option<String>)>> {
    io.reset_seq();
    let seed = random_seed();
    io.write_packet(&handshake_packet(
        engine::SERVER_VERSION,
        conn_id,
        &seed,
        SERVER_CAPS,
    ))?;

    let response = io.read_packet()?;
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
        io.write_packet(&err_packet(
            1043,
            "08S01",
            "yasql does not support SSL/TLS connections (connect with --skip-ssl)",
        ))?;
        return Ok(None);
    }

    let parsed = match parse_handshake_response(&response) {
        Some(p) => p,
        None => {
            io.write_packet(&err_packet(1043, "08S01", "Malformed handshake response"))?;
            return Ok(None);
        }
    };

    let user_ok = cfg.user.is_empty() || parsed.username.eq_ignore_ascii_case(&cfg.user);
    let auth_ok = if cfg.password.is_empty() {
        true
    } else {
        let expected = sha1::native_password_scramble(cfg.password.as_bytes(), &seed);
        constant_time_eq(&expected, &parsed.auth_response)
    };

    if !user_ok || !auth_ok {
        io.write_packet(&err_packet(
            1045,
            "28000",
            &format!(
                "Access denied for user '{}'@'localhost' (using password: {})",
                parsed.username,
                if parsed.auth_response.is_empty() { "NO" } else { "YES" }
            ),
        ))?;
        return Ok(None);
    }

    io.write_packet(&ok_packet(0, 0, SERVER_STATUS_AUTOCOMMIT, 0, ""))?;
    Ok(Some((parsed.caps, parsed.database)))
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
        for i in filled..seed.len() {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let b = (x >> 33) as u8;
            seed[i] = if b == 0 { 1 } else { b };
        }
    }
    seed
}

// -- query execution --------------------------------------------------------

fn run_query(
    io: &mut PacketIo,
    store: &Arc<Mutex<Store>>,
    session: &mut Session,
    sql: &str,
    multi_statements: bool,
) -> io::Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return write_ok(io);
    }

    let mut parts = lexer::split_statements(sql);
    if parts.is_empty() {
        return write_ok(io);
    }
    if !multi_statements && parts.len() > 1 {
        // The client expects a single response. Execute the leading statements
        // silently and report only the last one.
        let last = parts.pop().unwrap();
        for stmt in &parts {
            let result = {
                let mut guard = store.lock().unwrap();
                engine::execute_sql(&mut guard, session, stmt)
            };
            if let Err(e) = result {
                return write_err(io, &e);
            }
        }
        parts.clear();
        parts.push(last);
    }

    let total = parts.len();
    for (i, stmt) in parts.iter().enumerate() {
        let result = {
            let mut guard = store.lock().unwrap();
            engine::execute_sql(&mut guard, session, stmt)
        };
        match result {
            Ok(outcome) => {
                let mut status = SERVER_STATUS_AUTOCOMMIT;
                if i + 1 < total {
                    status |= SERVER_MORE_RESULTS_EXISTS;
                }
                write_outcome(io, outcome, status)?;
            }
            Err(e) => {
                return write_err(io, &e);
            }
        }
    }
    Ok(())
}

fn exec_prepared(
    io: &mut PacketIo,
    store: &Arc<Mutex<Store>>,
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

    let (sql, values) = {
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
            let bitmap_len = (prepared.param_count + 7) / 8;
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

        let sql = engine::substitute_placeholders(&prepared.sql, &values);
        (sql, values)
    };
    let _ = values;

    let result = {
        let mut guard = store.lock().unwrap();
        engine::execute_sql(&mut guard, session, &sql)
    };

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
        Err(e) => write_err(io, &e)?,
    }
    Ok(true)
}

// -- packet writers ---------------------------------------------------------

fn write_ok(io: &mut PacketIo) -> io::Result<()> {
    io.write_packet(&ok_packet(0, 0, SERVER_STATUS_AUTOCOMMIT, 0, ""))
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
    store: &Arc<Mutex<Store>>,
    session: &mut Session,
    sql: &str,
) -> SqlResult<Outcome> {
    let mut guard = store.lock().unwrap();
    engine::execute_sql(&mut guard, session, sql)
}
