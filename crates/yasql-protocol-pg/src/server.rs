//! PostgreSQL wire protocol v3 adapter. SQL runs through the shared SQL→IR path.

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use yasql_core::types::{DataType, MysqlError, SqlResult, Value};


use yasql_exec::engine::{self, Outcome, Session};
use yasql_exec::bind;
use yasql_sql::parser;
use yasql_storage_api::Storage;

#[derive(Debug, Clone)]
pub struct PgConfig {
    pub user: String,
    pub password: String,
    pub ir_runtime: Arc<yasql_ir::IrRuntime>,
}

const SSL_REQUEST: u32 = 80877103;
const PROTOCOL_V3: u32 = 196608;
const MAX_MSG: usize = 16 * 1024 * 1024;

struct PgStatement {
    sql: String,
    param_count: usize,
}

struct PgPortal {
    sql: String,
    cache_key: String,
    bound: yasql_sql::ast::Stmt,
    cached: Option<SqlResult<Outcome>>,
}

fn mysql_to_pg_sql(sql: &str) -> String {
    // Convert PostgreSQL $n placeholders to the parser's ? placeholders.
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            out.push(c as char);
            if c == q {
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    out.push(q as char);
                    i += 2;
                    continue;
                }
                quote = None;
            } else if c == b'\\' && q == b'\'' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            quote = Some(c);
            out.push(c as char);
            i += 1;
            continue;
        }
        if c == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            out.push('?');
            continue;
        }
        out.push(c as char);
        i += 1;
    }
    out
}

fn parse_pg_params(sql: &str, params: &[Option<Vec<u8>>]) -> SqlResult<(String, yasql_sql::ast::Stmt, Vec<Value>)> {
    let converted = mysql_to_pg_sql(sql);
    let (stmt, nparams) = parser::parse_with_params(&converted)?;
    let mut values = Vec::with_capacity(params.len());
    for (i, p) in params.iter().enumerate() {
        let _ = i;
        let v = match p {
            None => Value::Null,
            Some(bytes) => {
                let s = String::from_utf8_lossy(bytes).into_owned();
                if let Ok(n) = s.parse::<i64>() {
                    Value::Int(n)
                } else if let Ok(f) = s.parse::<f64>() {
                    Value::Double(f)
                } else {
                    Value::Str(s)
                }
            }
        };
        values.push(v);
    }
    if values.len() < nparams as usize {
        values.resize(nparams as usize, Value::Null);
    }
    let bound = if params.is_empty() { stmt } else { bind::bind(&stmt, &values)? };
    Ok((converted, bound, values))
}

fn pg_type_oid(ty: &DataType) -> u32 {
    match ty {
        DataType::Int => 23,
        DataType::BigInt => 20,
        DataType::Double => 701,
        DataType::Decimal { .. } => 1700,
        DataType::VarChar(_) => 1043,
        DataType::Text => 25,
        DataType::Blob => 17,
        DataType::Date => 1082,
        DataType::DateTime => 1114,
        DataType::Time => 1083,
    }
}

fn pg_type_size(ty: &DataType) -> i16 {
    match ty {
        DataType::Int => 4,
        DataType::BigInt | DataType::Double | DataType::DateTime | DataType::Time => 8,
        DataType::Date => 4,
        _ => -1,
    }
}

fn write_msg(writer: &mut TcpStream, tag: u8, body: &[u8]) -> std::io::Result<()> {
    let len = (body.len() + 4) as u32;
    writer.write_all(&[tag])?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(body)?;
    Ok(())
}

fn write_error(writer: &mut TcpStream, code: &str, msg: &str) -> std::io::Result<()> {
    let state = if code.len() == 5 { code } else { "42000" };
    let mut body = Vec::new();
    body.extend_from_slice(b"SERROR\0VERROR\0");
    body.push(b'C');
    body.extend_from_slice(state.as_bytes());
    body.push(0);
    body.push(b'M');
    body.extend_from_slice(msg.as_bytes());
    body.push(0);
    body.push(0);
    write_msg(writer, b'E', &body)
}

fn write_ready(writer: &mut TcpStream, status: u8) -> std::io::Result<()> {
    write_msg(writer, b'Z', &[status])
}

fn pg_value_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Bytes(b) => {
            let mut s = String::with_capacity(2 + b.len() * 2);
            s.push_str("\\x");
            for byte in b {
                s.push_str(&format!("{:02x}", byte));
            }
            Some(s.into_bytes())
        }
        other => Some(other.to_text().unwrap_or_default().into_bytes()),
    }
}

fn send_row_description(writer: &mut TcpStream, columns: &[yasql_core::types::Column]) -> std::io::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&(columns.len() as i16).to_be_bytes());
    for col in columns {
        body.extend_from_slice(col.name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&pg_type_oid(&col.ty).to_be_bytes());
        body.extend_from_slice(&pg_type_size(&col.ty).to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
    }
    write_msg(writer, b'T', &body)
}

fn command_tag(sql: &str, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Rows { rows, .. } => format!("SELECT {}", rows.len()),
        Outcome::Multi { results, .. } => {
            let n: usize = results.iter().map(|r| match r {
                Outcome::Rows { rows, .. } => rows.len(),
                _ => 0,
            }).sum();
            format!("SELECT {}", n)
        }
        Outcome::Ok { affected, .. } => {
            let first = sql.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
            match first.as_str() {
                "INSERT" => format!("INSERT 0 {}", affected),
                "UPDATE" => format!("UPDATE {}", affected),
                "DELETE" => format!("DELETE {}", affected),
                "CREATE" => "CREATE TABLE".to_string(),
                "DROP" => "DROP TABLE".to_string(),
                "ALTER" => "ALTER TABLE".to_string(),
                "SET" => "SET".to_string(),
                other if !other.is_empty() => other.to_string(),
                _ => "OK".to_string(),
            }
        }
    }
}

fn write_outcome(
    writer: &mut TcpStream,
    sql: &str,
    outcome: &Outcome,
    with_description: bool,
) -> std::io::Result<()> {
    if let Outcome::Rows { columns, rows } = outcome {
        if with_description {
            send_row_description(writer, columns)?;
        }
        for row in rows {
            let mut body = Vec::new();
            body.extend_from_slice(&(row.len() as i16).to_be_bytes());
            for v in row {
                match pg_value_bytes(v) {
                    None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(b) => {
                        body.extend_from_slice(&(b.len() as i32).to_be_bytes());
                        body.extend_from_slice(&b);
                    }
                }
            }
            write_msg(writer, b'D', &body)?;
        }
    }
    let tag = command_tag(sql, outcome);
    let mut body = tag.into_bytes();
    body.push(0);
    write_msg(writer, b'C', &body)
}

fn execute_query(
    writer: &mut TcpStream,
    storage: &dyn Storage,
    session: &mut Session,
    sql: &str,
    with_description: bool,
    ready: bool,
) -> std::io::Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() || trimmed == ";" {
        write_msg(writer, b'I', &[])?;
        return if ready { write_ready(writer, b'I') } else { Ok(()) };
    }
    let result = engine::execute_sql(storage, session, trimmed);
    match result {
        Ok(outcome) => write_outcome(writer, trimmed, &outcome, with_description)?,
        Err(e) => write_error(writer, e.state, &e.msg)?,
    }
    if ready {
        write_ready(writer, b'I')?;
    }
    Ok(())
}

fn cstr(data: &[u8], pos: &mut usize) -> String {
    let start = *pos;
    while *pos < data.len() && data[*pos] != 0 {
        *pos += 1;
    }
    let s = String::from_utf8_lossy(&data[start..*pos]).into_owned();
    if *pos < data.len() {
        *pos += 1;
    }
    s
}

fn read_startup<R: Read>(reader: &mut R) -> std::io::Result<Option<(u32, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if !(8..=MAX_MSG).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad PG startup length"));
    }
    let mut body = vec![0u8; len - 4];
    reader.read_exact(&mut body)?;
    let code = if body.len() >= 4 {
        u32::from_be_bytes([body[0], body[1], body[2], body[3]])
    } else {
        0
    };
    Ok(Some((code, body[4..].to_vec())))
}

fn read_pg_message<R: Read>(reader: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    match reader.read_exact(&mut tag) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if !(4..=MAX_MSG).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad PG message length"));
    }
    let mut body = vec![0u8; len - 4];
    reader.read_exact(&mut body)?;
    Ok(Some((tag[0], body)))
}

pub fn accept_loop(
    listener: TcpListener,
    storage: Arc<dyn Storage>,
    cfg: Arc<PgConfig>,
    shutdown: Arc<AtomicBool>,
    signal: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let _ = listener.set_nonblocking(true);
    let mut next_id = 1u32;
    loop {
        if shutdown.load(Ordering::SeqCst) || signal() {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let st = storage.clone();
                let cf = cfg.clone();
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                thread::spawn(move || {
                    let _ = handle_connection(stream, st, cf, id);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    storage: Arc<dyn Storage>,
    cfg: Arc<PgConfig>,
    conn_id: u32,
) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    // Startup phase (SSLRequest is declined with 'N').
    let mut user = "root".to_string();
    let mut database: Option<String> = None;
    loop {
        let Some((code, body)) = read_startup(&mut reader)? else {
            return Ok(());
        };
        if code == SSL_REQUEST {
            writer.write_all(b"N")?;
            writer.flush()?;
            continue;
        }
        if code != PROTOCOL_V3 {
            let _ = write_error(&mut writer, "08P01", "unsupported PostgreSQL protocol version");
            return Ok(());
        }
        let mut pos = 0usize;
        while pos < body.len() {
            let key = cstr(&body, &mut pos);
            if key.is_empty() {
                break;
            }
            let val = cstr(&body, &mut pos);
            match key.as_str() {
                "user" => user = val,
                "database" => database = Some(val),
                _ => {}
            }
        }
        break;
    }
    let _ = user;
    if !cfg.password.is_empty() {
        let mut body = Vec::new();
        body.extend_from_slice(&3u32.to_be_bytes());
        write_msg(&mut writer, b'R', &body)?;
        writer.flush()?;
        let Some((tag, body)) = read_pg_message(&mut reader)? else {
            return Ok(());
        };
        if tag != b'p' {
            let _ = write_error(&mut writer, "28P01", "password authentication failed");
            return Ok(());
        }
        let supplied = String::from_utf8_lossy(&body);
        let supplied = supplied.trim_end_matches('\0');
        if supplied != cfg.password {
            let _ = write_error(&mut writer, "28P01", "password authentication failed");
            return Ok(());
        }
    }
    // AuthenticationOk + ParameterStatus + BackendKeyData + ReadyForQuery.
    write_msg(&mut writer, b'R', &0u32.to_be_bytes())?;
    for (k, v) in [
        ("server_version", "15.0-yasql"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
    ] {
        let mut body = Vec::new();
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
        write_msg(&mut writer, b'S', &body)?;
    }
    let mut key_body = Vec::new();
    key_body.extend_from_slice(&conn_id.to_be_bytes());
    key_body.extend_from_slice(&0x59415351u32.to_be_bytes());
    write_msg(&mut writer, b'K', &key_body)?;
    write_ready(&mut writer, b'I')?;
    writer.flush()?;

    let mut session = Session::new(conn_id, &cfg.user);
    session.ir_runtime = Some(cfg.ir_runtime.clone());
    if let Some(db) = database {
        if !db.is_empty() && db != "postgres" {
            session.db = db;
        }
    }
    let mut statements: HashMap<String, PgStatement> = HashMap::new();
    let mut portals: HashMap<String, PgPortal> = HashMap::new();

    loop {
        let Some((tag, body)) = read_pg_message(&mut reader)? else {
            return Ok(());
        };
        match tag {
            b'Q' => {
                let sql = String::from_utf8_lossy(&body).trim_end_matches('\0').to_string();
                execute_query(&mut writer, storage.as_ref(), &mut session, &sql, true, true)?;
                writer.flush()?;
            }
            b'P' => {
                let mut pos = 0usize;
                let name = cstr(&body, &mut pos);
                let sql = cstr(&body, &mut pos);
                let converted = mysql_to_pg_sql(&sql);
                match parser::parse_with_params(&converted) {
                    Ok((stmt, nparams)) => {
                        let _ = stmt;
                        statements.insert(
                            name,
                            PgStatement { sql: converted, param_count: nparams as usize },
                        );
                        write_msg(&mut writer, b'1', &[])?;
                    }
                    Err(e) => write_error(&mut writer, e.state, &e.msg)?,
                }
            }
            b'B' => {
                let mut pos = 0usize;
                let portal = cstr(&body, &mut pos);
                let stmt_name = cstr(&body, &mut pos);
                let fmt_count = if pos + 2 <= body.len() {
                    let n = i16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
                    pos += 2;
                    n
                } else { 0 };
                pos += fmt_count * 2;
                let param_count = if pos + 2 <= body.len() {
                    let n = i16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
                    pos += 2;
                    n
                } else { 0 };
                let mut params = Vec::with_capacity(param_count);
                for _ in 0..param_count {
                    if pos + 4 > body.len() { params.push(None); continue; }
                    let len = i32::from_be_bytes([body[pos], body[pos+1], body[pos+2], body[pos+3]]);
                    pos += 4;
                    if len < 0 {
                        params.push(None);
                    } else {
                        let len = len as usize;
                        if pos + len > body.len() { params.push(None); continue; }
                        params.push(Some(body[pos..pos+len].to_vec()));
                        pos += len;
                    }
                }
                let Some(st) = statements.get(&stmt_name) else {
                    write_error(&mut writer, "26000", "prepared statement does not exist")?;
                    writer.flush()?;
                    continue;
                };
                match parse_pg_params(&st.sql, &params) {
                    Ok((sql, bound, values)) => {
                        let _ = stmt_name;
                        let cache_key = format!("{}\u{0}pg:{:?}", sql, values);
                        portals.insert(portal, PgPortal {
                            sql,
                            cache_key,
                            bound,
                            cached: None,
                        });
                        write_msg(&mut writer, b'2', &[])?;
                    }
                    Err(e) => write_error(&mut writer, e.state, &e.msg)?,
                }
            }
            b'D' => {
                let kind = body.first().copied().unwrap_or(b'S');
                let mut pos = 1usize;
                let name = cstr(&body, &mut pos);
                if kind == b'S' {
                    let n = statements.get(&name).map(|s| s.param_count).unwrap_or(0);
                    let mut pb = Vec::new();
                    pb.extend_from_slice(&(n as i16).to_be_bytes());
                    for _ in 0..n {
                        pb.extend_from_slice(&25u32.to_be_bytes());
                    }
                    write_msg(&mut writer, b't', &pb)?;
                    write_msg(&mut writer, b'n', &[])?;
                } else {
                    // Execute read-only portals during Describe so clients get
                    // RowDescription before Execute.
                    if let Some(p) = portals.get_mut(&name) {
                        let sql = p.sql.clone();
                        let key = p.cache_key.clone();
                        let bound = p.bound.clone();
                        if is_read_only(&sql) {
                            let outcome = engine::execute_parsed(storage.as_ref(), &mut session, &key, bound);
                            match outcome {
                                Ok(Outcome::Rows { columns, rows }) => {
                                    send_row_description(&mut writer, &columns)?;
                                    p.cached = Some(Ok(Outcome::Rows { columns, rows }));
                                }
                                Ok(other) => {
                                    p.cached = Some(Ok(other));
                                    write_msg(&mut writer, b'n', &[])?;
                                }
                                Err(e) => {
                                    p.cached = None;
                                    write_error(&mut writer, e.state, &e.msg)?;
                                }
                            }
                        } else {
                            write_msg(&mut writer, b'n', &[])?;
                        }
                    } else {
                        write_error(&mut writer, "26000", "portal does not exist")?;
                    }
                }
            }
            b'E' => {
                let mut pos = 0usize;
                let portal = cstr(&body, &mut pos);
                let outcome = if let Some(p) = portals.get_mut(&portal) {
                    if let Some(cached) = p.cached.take() {
                        cached
                    } else {
                        let key = p.cache_key.clone();
                        let bound = p.bound.clone();
                        engine::execute_parsed(storage.as_ref(), &mut session, &key, bound)
                    }
                } else {
                    Err(MysqlError::new(26000, "HY000", "portal does not exist"))
                };
                match outcome {
                    Ok(out) => {
                        let sql = portals.get(&portal).map(|p| p.sql.clone()).unwrap_or_default();
                        write_outcome(&mut writer, &sql, &out, false)?;
                    }
                    Err(e) => write_error(&mut writer, e.state, &e.msg)?,
                }
            }
            b'S' => {
                write_ready(&mut writer, b'I')?;
            }
            b'C' => {
                let kind = body.first().copied().unwrap_or(b'S');
                let mut pos = 1usize;
                let name = cstr(&body, &mut pos);
                if kind == b'S' { statements.remove(&name); } else { portals.remove(&name); }
                write_msg(&mut writer, b'3', &[])?;
            }
            b'H' => { writer.flush()?; }
            b'X' => return Ok(()),
            _ => {
                write_error(&mut writer, "08P01", "unsupported PostgreSQL message")?;
                writer.flush()?;
            }
        }
        if tag == b'S' || tag == b'Q' || tag == b'C' || tag == b'D' || tag == b'E' || tag == b'P' || tag == b'B' {
            writer.flush()?;
        }
    }
}

fn is_read_only(sql: &str) -> bool {
    let first = sql.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
    matches!(first.as_str(), "SELECT" | "SHOW" | "VALUES" | "DESCRIBE" | "DESC" | "EXPLAIN")
}
