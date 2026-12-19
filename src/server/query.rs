use super::*;
use super::conn::{log_json, log_query_error, AckGate, Prepared};
use super::fast::{fast_root_insert, fast_root_update, fast_root_select, fast_root_select_text, FastInsertResult, FastUpdateResult};

#[allow(clippy::too_many_arguments)]
pub(super) fn run_query(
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

    // LOAD DATA LOCAL INFILE needs protocol-level file streaming.
    if !trimmed.contains(';') && is_load_data_stmt(trimmed) {
        let outcome = match parser::parse(trimmed) {
            Ok(crate::sql::ast::Stmt::LoadData {
                infile,
                table,
                fields_terminated,
                lines_terminated,
                ignore_lines,
            }) => match exec_load_data(
                io,
                storage,
                session,
                infile,
                table,
                fields_terminated,
                lines_terminated,
                ignore_lines,
            )? {
                Ok(o) => o,
                Err(e) => {
                    log_query_error(cfg, &e, &session.db, trimmed);
                    return write_err(io, &e);
                }
            },
            Ok(_) => return write_err(io, &MysqlError::syntax("invalid LOAD DATA statement")),
            Err(e) => {
                log_query_error(cfg, &e, &session.db, trimmed);
                return write_err(io, &e);
            }
        };
        return write_outcome(io, outcome, session_status(session), session);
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
            let fast = yasql_ir::runtime()
                .execute_fast(trimmed, || {
                    fast_root_insert(storage, session, trimmed, cfg, ack_stream, ack_gate)
                })
                .unwrap_or(None);
            if let Some(res) = fast {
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
            let fast = yasql_ir::runtime()
                .execute_fast(trimmed, || {
                    fast_root_update(storage, session, trimmed, cfg, ack_stream, ack_gate)
                })
                .unwrap_or(None);
            if let Some(res) = fast {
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
        if is_select && cfg.slow_query_ms == 0 && results_are_utf8(session) {
            let fast = yasql_ir::runtime()
                .execute_fast(trimmed, || fast_root_select_text(io, storage, session, trimmed))
                .unwrap_or(None);
            if let Some(res) = fast {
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
            let stmt = query_cache.last().unwrap().1.clone();
            if results_are_utf8(session) {
                let fast = yasql_ir::runtime()
                    .execute_fast(trimmed, || fast_root_select(io, storage, session, &stmt, trimmed))
                    .unwrap_or(None);
                if let Some(res) = fast {
                    return res;
                }
            }
            engine::execute_parsed(storage, session, trimmed, stmt)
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
            Ok(outcome) => write_outcome(io, outcome, session_status(session), session),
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
        let result = if is_load_data_stmt(stmt) {
            match parser::parse(stmt) {
                Ok(crate::sql::ast::Stmt::LoadData {
                    infile,
                    table,
                    fields_terminated,
                    lines_terminated,
                    ignore_lines,
                }) => exec_load_data(
                    io,
                    storage,
                    session,
                    infile,
                    table,
                    fields_terminated,
                    lines_terminated,
                    ignore_lines,
                )?,
                Ok(_) => Err(MysqlError::syntax("invalid LOAD DATA statement")),
                Err(e) => Err(e),
            }
        } else {
            engine::execute_sql(storage, session, stmt)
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
                let stop_after = matches!(
                    &outcome,
                    Outcome::Multi { error: Some(_), .. }
                );
                write_outcome(io, outcome, status, session)?;
                if stop_after {
                    return Ok(());
                }
            }
            Err(e) => {
                log_query_error(cfg, &e, &session.db, stmt);
                return write_err(io, &e);
            }
        }
    }
    Ok(())
}

pub(super) fn exec_prepared(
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
        let param_charset = session
            .system_vars
            .get("character_set_client")
            .and_then(|v| v.to_text())
            .unwrap_or_else(|| "utf8mb4".to_string());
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
                match decode_binary_param_charset(data, &mut pos, ty, unsigned, &param_charset) {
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

        (bind::bind(&prepared.stmt, &values), prepared.sql_key.clone())
    };

    let (bound, sql_key) = match prepared_stmt {
        (Ok(stmt), key) => (stmt, key),
        (Err(e), _) => {
            crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
            write_err(io, &e)?;
            return Ok(false);
        }
    };

    let result = engine::execute_parsed(storage, session, &sql_key, bound);
    let base_status = session_status(session);
    let cs_id = result_charset_id(session);

    fn write_binary_single(
        io: &mut PacketIo,
        outcome: Outcome,
        status: u16,
        cs_id: u16,
        session: &Session,
    ) -> io::Result<()> {
        match outcome {
            Outcome::Rows { columns, rows } => {
                let rows = match encode_rows_charset(session, &columns, rows) {
                    Ok(rows) => rows,
                    Err(e) => return write_err(io, &e),
                };
                write_binary_resultset(io, &columns, &rows, status, cs_id)
            }
            Outcome::Ok {
                affected,
                last_insert_id,
                info,
            } => io.write_packet(&ok_packet(
                affected,
                last_insert_id,
                status,
                0,
                &info,
            )),
            Outcome::Multi { results, error } => {
                for r in results {
                    write_binary_single(io, r, status | SERVER_MORE_RESULTS_EXISTS, cs_id, session)?;
                }
                if let Some(e) = error {
                    write_err(io, &e)
                } else {
                    io.write_packet(&ok_packet(0, 0, status, 0, ""))
                }
            }
        }
    }

    match result {
        Ok(outcome) => {
            if let Outcome::Multi { results, error } = outcome {
                if results.is_empty() {
                    if let Some(e) = error {
                        crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
                        write_err(io, &e)?;
                    } else {
                        io.write_packet(&ok_packet(0, 0, base_status, 0, ""))?;
                    }
                } else {
                    for r in results {
                        write_binary_single(
                            io,
                            r,
                            base_status | SERVER_MORE_RESULTS_EXISTS,
                            cs_id,
                            session,
                        )?;
                    }
                    if let Some(e) = error {
                        crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
                        write_err(io, &e)?;
                    } else {
                        io.write_packet(&ok_packet(0, 0, base_status, 0, ""))?;
                    }
                }
            } else {
                write_binary_single(io, outcome, base_status, cs_id, session)?;
            }
        }
        Err(e) => {
            crate::error_analysis::record(e.code, e.state, &e.msg, session.db_name(), "");
            write_err(io, &e)?;
        }
    }
    Ok(true)
}

fn is_load_data_stmt(stmt: &str) -> bool {
    let t = stmt.trim_start();
    let mut it = t.split_whitespace();
    let Some(first) = it.next() else { return false; };
    let Some(second) = it.next() else { return false; };
    first.eq_ignore_ascii_case("LOAD") && second.eq_ignore_ascii_case("DATA")
}

#[allow(clippy::too_many_arguments)]
fn exec_load_data(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &mut Session,
    infile: String,
    table: String,
    fields_terminated: String,
    lines_terminated: String,
    ignore_lines: usize,
) -> io::Result<SqlResult<Outcome>> {
    let mut request = Vec::with_capacity(1 + infile.len());
    request.push(0xfb);
    request.extend_from_slice(infile.as_bytes());
    io.write_packet(&request)?;
    let mut payload = Vec::new();
    loop {
        let mut pkt = Vec::new();
        io.read_packet_into(&mut pkt)?;
        if pkt.is_empty() {
            break;
        }
        payload.extend_from_slice(&pkt);
    }
    let mut rows = parse_load_data_rows(
        &payload,
        &fields_terminated,
        &lines_terminated,
        ignore_lines,
    );
    if rows.is_empty() {
        return Ok(Ok(Outcome::ok(0, 0)));
    }
    let row_exprs = rows
        .drain(..)
        .map(|fields| {
            fields
                .into_iter()
                .map(|f| crate::sql::ast::Expr::Lit(Value::Str(f)))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let stmt = crate::sql::ast::Stmt::Insert {
        table,
        columns: None,
        rows: row_exprs,
    };
    Ok(engine::execute_parsed(
        storage,
        session,
        "LOAD DATA LOCAL INFILE",
        stmt,
    ))
}

fn parse_load_data_rows(
    payload: &[u8],
    fields_terminated: &str,
    lines_terminated: &str,
    ignore_lines: usize,
) -> Vec<Vec<String>> {
    let text = String::from_utf8_lossy(payload);
    let chars: Vec<char> = text.chars().collect();
    let fdel: Vec<char> = if fields_terminated.is_empty() {
        vec!['\t']
    } else {
        fields_terminated.chars().collect()
    };
    let ldel: Vec<char> = if lines_terminated.is_empty() {
        vec!['\n']
    } else {
        lines_terminated.chars().collect()
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let c = chars[i];
        if c == '\\' && i + 1 < n {
            let esc = chars[i + 1];
            let mapped = match esc {
                't' => '\t',
                'n' => '\n',
                'r' => '\r',
                '0' => '\0',
                'b' => '\u{0008}',
                'Z' => '\u{001a}',
                '\\' => '\\',
                '\'' => '\'',
                '"' => '"',
                other => other,
            };
            field.push(mapped);
            i += 2;
            continue;
        }
        if i + ldel.len() <= n && chars[i..i + ldel.len()] == ldel[..] {
            row.push(std::mem::take(&mut field));
            if !(row.len() == 1 && row[0].is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
            i += ldel.len();
            continue;
        }
        if i + fdel.len() <= n && chars[i..i + fdel.len()] == fdel[..] {
            row.push(std::mem::take(&mut field));
            i += fdel.len();
            continue;
        }
        field.push(c);
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    if ignore_lines > 0 && ignore_lines < rows.len() {
        rows.drain(0..ignore_lines);
    } else if ignore_lines >= rows.len() {
        rows.clear();
    }
    rows
}

// -- packet writers ---------------------------------------------------------

pub(super) fn session_status(session: &Session) -> u16 {
    let mut status = if session.autocommit {
        SERVER_STATUS_AUTOCOMMIT
    } else {
        0
    };
    if session.txn.is_some() {
        status |= SERVER_STATUS_IN_TRANS;
    }
    status
}

fn results_charset(session: &Session) -> String {
    session
        .system_vars
        .get("character_set_results")
        .and_then(|v| v.to_text())
        .unwrap_or_else(|| "utf8mb4".to_string())
}

fn is_utf8_charset(cs: &str) -> bool {
    matches!(cs.to_ascii_lowercase().as_str(), "utf8" | "utf8mb3" | "utf8mb4" | "binary")
}

fn results_are_utf8(session: &Session) -> bool {
    is_utf8_charset(&results_charset(session))
}

pub(super) fn result_charset_id(session: &Session) -> u16 {
    let cs = results_charset(session);
    if cs.eq_ignore_ascii_case("binary") {
        return 63;
    }
    let conn_coll = session
        .system_vars
        .get("collation_connection")
        .and_then(|v| v.to_text());
    if let Some(coll) = conn_coll {
        if let Some(ci) = yasql_core::charset::find_collation(&coll) {
            if ci.charset.eq_ignore_ascii_case(&cs) {
                return ci.id;
            }
        }
    }
    yasql_core::charset::find_charset(&cs)
        .and_then(|c| yasql_core::charset::find_collation(c.default_collation))
        .map(|c| c.id)
        .unwrap_or(33)
}

fn encode_rows_charset(
    session: &Session,
    columns: &[Column],
    rows: Vec<Vec<Value>>,
) -> SqlResult<Vec<Vec<Value>>> {
    let cs = results_charset(session);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut nrow = Vec::with_capacity(row.len());
        for (i, v) in row.into_iter().enumerate() {
            let target_binary = columns.get(i).map(|c| {
                matches!(c.ty, DataType::Blob)
                    || (matches!(c.ty, DataType::VarChar(_) | DataType::Text)
                        && c.charset.eq_ignore_ascii_case("binary"))
            }).unwrap_or(false);
            match v {
                Value::Str(s) => {
                    let target = if target_binary { "binary" } else { cs.as_str() };
                    if is_utf8_charset(target) && !target.eq_ignore_ascii_case("binary") {
                        nrow.push(Value::Str(s));
                    } else {
                        let bytes = yasql_core::charset::encode_string(target, &s)
                            .map_err(|e| MysqlError::new(1366, "HY000", e.to_string()))?;
                        nrow.push(Value::Bytes(bytes));
                    }
                }
                other => nrow.push(other),
            }
        }
        out.push(nrow);
    }
    Ok(out)
}

pub(super) fn write_ok(io: &mut PacketIo, status: u16) -> io::Result<()> {
    io.write_ok_packet(0, 0, status, 0, "")
}

pub(super) fn write_err(io: &mut PacketIo, e: &MysqlError) -> io::Result<()> {
    io.write_packet(&err_packet(e.code, e.state, &e.msg))
}

pub(super) fn write_outcome(io: &mut PacketIo, outcome: Outcome, status: u16, session: &Session) -> io::Result<()> {
    match outcome {
        Outcome::Multi { results, error } => {
            if results.is_empty() {
                if let Some(e) = error {
                    return write_err(io, &e);
                }
                return write_ok(io, status);
            }
            for r in results {
                write_text_single(io, r, status | SERVER_MORE_RESULTS_EXISTS, session)?;
            }
            if let Some(e) = error {
                write_err(io, &e)
            } else {
                write_ok(io, status)
            }
        }
        other => write_text_single(io, other, status, session),
    }
}

fn write_text_single(io: &mut PacketIo, outcome: Outcome, status: u16, session: &Session) -> io::Result<()> {
    match outcome {
        Outcome::Rows { columns, rows } => {
            let rows = match encode_rows_charset(session, &columns, rows) {
                Ok(rows) => rows,
                Err(e) => return write_err(io, &e),
            };
            if columns.is_empty() {
                return io.write_ok_packet(0, 0, status, 0, "");
            }
            io.write_column_count(columns.len() as u64)?;
            let cs_id = result_charset_id(session);
            for c in &columns {
                io.write_column_def_with_charset(c, "", Some(cs_id))?;
            }
            io.write_eof_packet(0, status)?;
            for row in &rows {
                io.write_text_row_cols(&columns, row)?;
            }
            io.write_eof_packet(0, status)
        }
        Outcome::Ok {
            affected,
            last_insert_id,
            info,
        } => io.write_ok_packet(affected, last_insert_id, status, 0, &info),
        Outcome::Multi { results, error } => {
            for r in results {
                write_text_single(io, r, status | SERVER_MORE_RESULTS_EXISTS, session)?;
            }
            if let Some(e) = error {
                write_err(io, &e)
            } else {
                write_ok(io, status)
            }
        }
    }
}

pub(super) fn write_binary_resultset(
    io: &mut PacketIo,
    columns: &[Column],
    rows: &[Vec<Value>],
    status: u16,
    charset_id: u16,
) -> io::Result<()> {
    let mut count = Vec::new();
    push_lenenc_int(&mut count, columns.len() as u64);
    io.write_packet(&count)?;
    for c in columns {
        io.write_packet(&column_def_packet_with_charset(c, "", Some(charset_id)))?;
    }
    io.write_packet(&eof_packet(0, status))?;
    for row in rows {
        io.write_packet(&binary_row_packet(columns, row))?;
    }
    io.write_packet(&eof_packet(0, status))
}

pub(super) fn write_prepare_ok(
    io: &mut PacketIo,
    id: u32,
    param_count: usize,
    columns: &[Column],
    charset_id: u16,
    status: u16,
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
        io.write_packet(&eof_packet(0, status))?;
    }
    if !columns.is_empty() {
        for c in columns {
            io.write_packet(&column_def_packet_with_charset(c, "", Some(charset_id)))?;
        }
        io.write_packet(&eof_packet(0, status))?;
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
