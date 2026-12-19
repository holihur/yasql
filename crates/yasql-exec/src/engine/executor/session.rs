use super::*;

/// Commit whatever transaction is open, if any.
pub(crate) fn commit_open(storage: &dyn Storage, session: &mut Session) -> SqlResult<()> {
    session.close_savepoints(storage);
    if let Some(txn) = session.txn.take() {
        let snap = txn.snapshot_ts();
        let conn = session.conn_id;
        let result = (|| -> SqlResult<()> {
            let commits = txn.commits()?;
            if !commits.is_empty() {
                storage.commit_txn(&commits, snap)?;
            }
            Ok(())
        })();
        close_txn_read_view(storage, &txn);
        storage.clear_uncommitted(conn);
        storage.release_locks(conn);
        result?;
    }
    Ok(())
}

pub(crate) struct DirtyViewGuard;

impl DirtyViewGuard {
    pub(crate) fn install(conn: u32) -> DirtyViewGuard {
        yasql_storage_api::set_dirty_view_conn(Some(conn));
        DirtyViewGuard
    }
}

impl Drop for DirtyViewGuard {
    fn drop(&mut self) {
        yasql_storage_api::set_dirty_view_conn(None);
    }
}

pub(crate) fn lock_wait_ms(session: &Session) -> u64 {
    session.lock_wait_timeout_secs.saturating_mul(1000)
}

pub(crate) fn bool_var_enabled(v: Option<&Value>, default: bool) -> bool {
    match v {
        None => default,
        Some(Value::Int(i)) => *i != 0,
        Some(Value::Double(d)) => *d != 0.0,
        Some(Value::Decimal(d, _)) => *d != 0,
        Some(Value::Str(s)) => !matches!(
            s.trim().to_ascii_uppercase().as_str(),
            "" | "0" | "OFF" | "FALSE" | "NO"
        ),
        Some(v) if v.is_null() => default,
        Some(_) => true,
    }
}

pub(crate) fn fk_checks_enabled(session: &Session) -> bool {
    bool_var_enabled(session.system_vars.get("foreign_key_checks"), true)
}

pub(crate) fn lock_table_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_table(session.conn_id, table, mode, lock_wait_ms(session))
}

pub(crate) fn lock_row_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    row: RowId,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_row(session.conn_id, table, row, mode, lock_wait_ms(session))
}

pub(crate) fn close_txn_read_view(storage: &dyn Storage, txn: &Txn) {
    txn.close_views(storage);
}

pub(crate) fn txn_with_views(
    storage: &dyn Storage,
    snapshot_ts: u64,
    preserve_consistent: bool,
) -> Txn {
    let write_view = storage.open_read_view(snapshot_ts);
    let consistent_view = storage.open_read_view(snapshot_ts);
    let mut txn = Txn::with_views(snapshot_ts, write_view, snapshot_ts, consistent_view);
    txn.set_preserve_consistent(preserve_consistent);
    txn
}

pub(crate) fn lock_insert_intention_for(
    access: &mut dyn TableAccess,
    session: &Session,
    table: &str,
    column: &str,
    value: &yasql_storage_api::KeyPart,
) -> SqlResult<()> {
    access.lock_insert_intention(
        session.conn_id,
        table,
        column,
        value,
        lock_wait_ms(session),
    )
}

fn column_lock_key(idx: usize) -> String {
    format!("col:{}", idx)
}

pub(crate) fn indexed_lock_columns(schema: &TableSchema) -> Vec<usize> {
    let mut out = Vec::new();
    for (_, group) in schema.constraint_groups() {
        out.extend(group);
    }
    for idx in &schema.indexes {
        out.extend(idx.columns.iter().copied());
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[derive(Default, Clone)]
struct LockConstraint {
    lo: Option<(yasql_storage_api::KeyPart, bool)>,
    hi: Option<(yasql_storage_api::KeyPart, bool)>,
    exact: Option<yasql_storage_api::KeyPart>,
}

fn push_lower(c: &mut LockConstraint, kp: yasql_storage_api::KeyPart, inc: bool) {
    let replace = match &c.lo {
        None => true,
        Some((old, old_inc)) => {
            kp > *old || (kp == *old && !inc && *old_inc)
        }
    };
    if replace {
        c.lo = Some((kp, inc));
    }
}

fn push_upper(c: &mut LockConstraint, kp: yasql_storage_api::KeyPart, inc: bool) {
    let replace = match &c.hi {
        None => true,
        Some((old, old_inc)) => {
            kp < *old || (kp == *old && !inc && *old_inc)
        }
    };
    if replace {
        c.hi = Some((kp, inc));
    }
}

fn literal_key(expr: &Expr, schema: &TableSchema, col: usize) -> Option<yasql_storage_api::KeyPart> {
    match expr {
        Expr::Lit(v) => Some(yasql_storage_api::key_part_for_schema_col(schema, col, v)),
        Expr::Neg(inner) => match &**inner {
            Expr::Lit(v) => {
                let neg = match v {
                    Value::Int(i) => Value::Int(-i),
                    Value::Double(d) => Value::Double(-d),
                    Value::Decimal(d, s) => Value::Decimal(-d, *s),
                    _ => return None,
                };
                Some(yasql_storage_api::key_part_for_schema_col(schema, col, &neg))
            }
            _ => None,
        },
        _ => None,
    }
}

fn resolve_lock_col(expr: &Expr, cols: &[Column]) -> Option<usize> {
    match expr {
        Expr::Col(name) => find_column(cols, name),
        _ => None,
    }
}

fn apply_cmp(
    out: &mut std::collections::BTreeMap<usize, LockConstraint>,
    cols: &[Column],
    schema: &TableSchema,
    col_expr: &Expr,
    lit_expr: &Expr,
    op: yasql_sql::ast::BinOp,
) -> bool {
    use yasql_sql::ast::BinOp::*;
    let Some(ci) = resolve_lock_col(col_expr, cols) else {
        return false;
    };
    let Some(kp) = literal_key(lit_expr, schema, ci) else {
        return false;
    };
    let c = out.entry(ci).or_default();
    match op {
        Eq => {
            c.exact = Some(kp.clone());
            push_lower(c, kp.clone(), true);
            push_upper(c, kp, true);
            true
        }
        Lt => { push_upper(c, kp, false); true }
        Le => { push_upper(c, kp, true); true }
        Gt => { push_lower(c, kp, false); true }
        Ge => { push_lower(c, kp, true); true }
        _ => false,
    }
}

fn collect_lock_constraints(
    expr: &Expr,
    cols: &[Column],
    schema: &TableSchema,
    out: &mut std::collections::BTreeMap<usize, LockConstraint>,
) -> bool {
    use yasql_sql::ast::BinOp::*;
    match expr {
        Expr::Bin(l, BinOp::And, r) => {
            let a = collect_lock_constraints(l, cols, schema, out);
            let b = collect_lock_constraints(r, cols, schema, out);
            a || b
        }
        Expr::Between(lhs, lo, hi, false) => {
            let Some(ci) = resolve_lock_col(lhs, cols) else {
                return false;
            };
            let (Some(lo_k), Some(hi_k)) = (
                literal_key(lo, schema, ci),
                literal_key(hi, schema, ci),
            ) else {
                return false;
            };
            let c = out.entry(ci).or_default();
            push_lower(c, lo_k, true);
            push_upper(c, hi_k, true);
            true
        }
        Expr::Bin(l, op, r) => {
            if matches!(
                op,
                yasql_sql::ast::BinOp::Eq
                    | yasql_sql::ast::BinOp::Lt
                    | yasql_sql::ast::BinOp::Le
                    | yasql_sql::ast::BinOp::Gt
                    | yasql_sql::ast::BinOp::Ge
            ) {
                if apply_cmp(out, cols, schema, l, r, *op) {
                    return true;
                }
                let rev = match op {
                    Lt => Gt,
                    Le => Ge,
                    Gt => Lt,
                    Ge => Le,
                    Eq => Eq,
                    _ => return false,
                };
                return apply_cmp(out, cols, schema, r, l, rev);
            }
            false
        }
        Expr::In(lhs, list, false) => {
            let Some(ci) = resolve_lock_col(lhs, cols) else {
                return false;
            };
            let mut vals = Vec::with_capacity(list.len());
            for e in list {
                let Some(k) = literal_key(e, schema, ci) else {
                    return false;
                };
                vals.push(k);
            }
            if vals.is_empty() {
                return false;
            }
            vals.sort();
            let lo = vals.first().unwrap().clone();
            let hi = vals.last().unwrap().clone();
            let c = out.entry(ci).or_default();
            push_lower(c, lo, true);
            push_upper(c, hi, true);
            true
        }
        _ => false,
    }
}

/// Acquire gap/next-key locks for a locking read or a transactional DML
/// predicate. The helper conservatively locks every indexed leading/predicate
/// column; equality on a missing key locks the containing gap.
pub(crate) fn lock_filter_gaps(
    access: &mut dyn TableAccess,
    session: &Session,
    table: &str,
    cols: &[Column],
    schema: &TableSchema,
    filter: &Option<Expr>,
    mode: DbLockMode,
) -> SqlResult<()> {
    let indexed = indexed_lock_columns(schema);
    if indexed.is_empty() {
        // InnoDB still has an implicit clustered index; conservatively lock a
        // table-wide gap for tables without any declared index.
        access.lock_gap(
            session.conn_id,
            table,
            "*",
            yasql_storage_api::GapBound::Unbounded,
            yasql_storage_api::GapBound::Unbounded,
            mode,
            lock_wait_ms(session),
        )?;
        return Ok(());
    }
    let mut constraints = std::collections::BTreeMap::new();
    if let Some(f) = filter {
        collect_lock_constraints(f, cols, schema, &mut constraints);
    }
    let mut locked_any = false;
    for (ci, c) in constraints {
        if !indexed.contains(&ci) {
            continue;
        }
        locked_any = true;
        let key = column_lock_key(ci);
        if let Some(exact) = c.exact {
            let rows = access.scan(table)?;
            let mut exists = false;
            let mut pred: Option<yasql_storage_api::KeyPart> = None;
            let mut succ: Option<yasql_storage_api::KeyPart> = None;
            for row in &rows {
                let val = row.values.get(ci).cloned().unwrap_or(Value::Null);
                if val.is_null() {
                    continue;
                }
                let kp = yasql_storage_api::key_part_for_schema_col(schema, ci, &val);
                if kp == exact {
                    exists = true;
                    continue;
                }
                if kp < exact
                    && pred
                        .as_ref()
                        .map(|p| kp > *p)
                        .unwrap_or(true)
                {
                    pred = Some(kp.clone());
                }
                if kp > exact
                    && succ
                        .as_ref()
                        .map(|s| kp < *s)
                        .unwrap_or(true)
                {
                    succ = Some(kp);
                }
            }
            if exists && schema.column_is_unique(ci) {
                continue;
            }
            let lo = pred
                .map(yasql_storage_api::GapBound::Excluded)
                .unwrap_or(yasql_storage_api::GapBound::Unbounded);
            let hi = succ
                .map(yasql_storage_api::GapBound::Excluded)
                .unwrap_or(yasql_storage_api::GapBound::Unbounded);
            access.lock_gap(
                session.conn_id,
                table,
                &key,
                lo,
                hi,
                mode,
                lock_wait_ms(session),
            )?;
        } else if c.lo.is_some() || c.hi.is_some() {
            let lo = match c.lo {
                Some((k, true)) => yasql_storage_api::GapBound::Included(k),
                Some((k, false)) => yasql_storage_api::GapBound::Excluded(k),
                None => yasql_storage_api::GapBound::Unbounded,
            };
            let hi = match c.hi {
                Some((k, true)) => yasql_storage_api::GapBound::Included(k),
                Some((k, false)) => yasql_storage_api::GapBound::Excluded(k),
                None => yasql_storage_api::GapBound::Unbounded,
            };
            access.lock_gap(
                session.conn_id,
                table,
                &key,
                lo,
                hi,
                mode,
                lock_wait_ms(session),
            )?;
        }
    }
    if !locked_any {
        // Unrecognized predicate/full scan: take a conservative whole-index
        // gap lock so phantoms cannot be inserted while the transaction lives.
        for ci in indexed {
            access.lock_gap(
                session.conn_id,
                table,
                &column_lock_key(ci),
                yasql_storage_api::GapBound::Unbounded,
                yasql_storage_api::GapBound::Unbounded,
                mode,
                lock_wait_ms(session),
            )?;
        }
    }
    Ok(())
}

pub(crate) fn lock_insert_intentions_for_row(
    access: &mut dyn TableAccess,
    session: &Session,
    table: &str,
    schema: &TableSchema,
    row: &[Value],
) -> SqlResult<()> {
    let indexed = indexed_lock_columns(schema);
    if indexed.is_empty() {
        lock_insert_intention_for(
            access,
            session,
            table,
            "*",
            &yasql_storage_api::KeyPart::Int(0),
        )?;
        return Ok(());
    }
    for ci in indexed {
        let val = row.get(ci).cloned().unwrap_or(Value::Null);
        if val.is_null() {
            continue;
        }
        let kp = yasql_storage_api::key_part_for_schema_col(schema, ci, &val);
        lock_insert_intention_for(access, session, table, &column_lock_key(ci), &kp)?;
    }
    Ok(())
}

pub(crate) const SQL_MODES: &[&str] = &[
    "REAL_AS_FLOAT", "PIPES_AS_CONCAT", "ANSI_QUOTES", "IGNORE_SPACE",
    "ONLY_FULL_GROUP_BY", "NO_UNSIGNED_SUBTRACTION", "NO_DIR_IN_CREATE",
    "POSTGRESQL", "ORACLE", "MSSQL", "DB2", "MAXDB", "NO_KEY_OPTIONS",
    "NO_TABLE_OPTIONS", "NO_FIELD_OPTIONS", "MYSQL323", "MYSQL40", "ANSI",
    "NO_AUTO_VALUE_ON_ZERO", "NO_BACKSLASH_ESCAPES", "STRICT_TRANS_TABLES",
    "STRICT_ALL_TABLES", "NO_ZERO_IN_DATE", "NO_ZERO_DATE", "ALLOW_INVALID_DATES",
    "ERROR_FOR_DIVISION_BY_ZERO", "TRADITIONAL", "NO_AUTO_CREATE_USER",
    "HIGH_NOT_PRECEDENCE", "NO_ENGINE_SUBSTITUTION", "PAD_CHAR_TO_FULL_LENGTH",
    "TIME_TRUNCATE_FRACTIONAL",
];

pub(crate) fn is_known_system_var(key: &str) -> bool {
    matches!(
        key,
        "version" | "version_comment" | "character_set_server" | "character_set_client"
            | "character_set_connection" | "character_set_results" | "character_set_database"
            | "character_set_filesystem" | "collation_server" | "collation_connection"
            | "collation_database" | "max_allowed_packet" | "autocommit" | "sql_mode"
            | "lower_case_table_names" | "transaction_isolation" | "tx_isolation"
            | "transaction_read_only" | "innodb_lock_wait_timeout" | "hostname" | "port"
            | "server_id" | "wait_timeout" | "interactive_timeout" | "net_write_timeout"
            | "net_read_timeout" | "sql_select_limit" | "time_zone" | "system_time_zone"
            | "init_connect" | "socket" | "datadir" | "basedir" | "query_cache_size"
            | "auto_increment_increment" | "sql_auto_is_null" | "sql_safe_updates"
            | "sql_notes" | "foreign_key_checks" | "unique_checks" | "tx_read_only"
            | "max_connections" | "net_buffer_length" | "protocol_version" | "server_port"
            | "have_ssl" | "ssl_cipher" | "version_compile_machine" | "version_compile_os"
            | "default_storage_engine" | "storage_engine" | "join_complexity_limit"
            | "delayed_insert_limit" | "default_table_encryption" | "lc_messages"
            | "cte_max_recursion_depth" | "innodb_autoinc_lock_mode"
            | "innodb_adaptive_hash_index" | "allow_ddl_in_prepared_statements"
            | "max_statement_time" | "core_file" | "transaction_alloc_block_size"
            | "default_week_format" | "div_precision_increment" | "group_concat_max_len"
            | "max_error_count" | "max_sp_recursion_depth" | "optimizer_switch"
            | "read_only" | "super_read_only" | "require_row_format"
            | "default_password_lifetime" | "character_set_charset"
            | "sql_quote_show_create" | "sql_buffer_result" | "sql_big_selects"
            | "sql_log_off" | "sql_require_primary_key" | "sql_generate_invisible_primary_key"
            | "session_track_gtids" | "session_track_schema" | "session_track_state_change"
            | "session_track_system_variables" | "session_track_transaction_info"
            | "lock_wait_timeout" | "gtid_purged" | "gtid_mode" | "enforce_gtid_consistency"
            | "note_verbosity" | "old_character_set_client" | "old_character_set_results"
            | "old_collation_connection" | "old_sql_mode" | "old_sql_notes"
            | "old_time_zone" | "old_unique_checks" | "old_foreign_key_checks"
            | "lock_warnings" | "license" | "performance_schema" | "query_cache_type"
            | "big_tables" | "completion_type" | "bulk_insert_buffer_size"
            | "concurrent_insert" | "delay_key_write" | "eq_range_index_dive_limit"
            | "flush" | "histogram_generation_max_mem_size" | "host_cache_size"
            | "internal_tmp_mem_storage_engine" | "join_buffer_size"
            | "max_heap_table_size" | "max_length_for_sort_data"
            | "max_points_in_geometry" | "max_seeks_for_key" | "max_sort_length"
            | "myisam_data_pointer_size" | "myisam_max_sort_file_size"
            | "myisam_repair_threads" | "myisam_sort_buffer_size"
            | "myisam_stats_method" | "myisam_use_mmap" | "old_alter_table"
            | "optimizer_prune_level" | "optimizer_search_depth" | "parser_max_mem_size"
            | "preload_buffer_size" | "query_alloc_block_size" | "query_prealloc_size"
            | "range_alloc_block_size" | "range_optimizer_max_mem_size"
            | "rbr_exec_mode" | "read_buffer_size" | "read_rnd_buffer_size"
            | "schema_definition_cache" | "show_create_table_verbosity"
            | "show_old_temporals" | "tmp_table_size"
    )
}

pub(crate) fn apply_system_var(
    session: &mut Session,
    key: &str,
    value: Option<Value>,
) -> SqlResult<()> {
    if matches!(
        key,
        "core_file"
            | "version"
            | "version_comment"
            | "have_ssl"
            | "innodb_autoinc_lock_mode"
    ) {
        return Err(MysqlError::new(
            1238,
            "HY000",
            format!("Variable '{}' is a read only variable", key),
        ));
    }
    if !is_known_system_var(key) && !session.system_vars.contains_key(key) {
        return Err(MysqlError::new(
            1193,
            "HY000",
            format!("Unknown system variable '{}'", key),
        ));
    }
    let is_charset_var = matches!(
        key,
        "character_set_server"
            | "character_set_client"
            | "character_set_connection"
            | "character_set_results"
            | "character_set_database"
            | "character_set_filesystem"
    );
    let is_collation_var = matches!(
        key,
        "collation_server" | "collation_connection" | "collation_database"
    );
    if is_charset_var || is_collation_var {
        let (cs, coll) = if is_charset_var {
            let text = match value.as_ref() {
                Some(v) => v.to_text().unwrap_or_default(),
                None => yasql_core::charset::DEFAULT_CHARSET.to_string(),
            };
            let info = yasql_core::charset::find_charset(text.trim())
                .filter(|c| c.supported)
                .ok_or_else(|| {
                    MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", text.trim()))
                })?;
            (
                info.name.to_string(),
                info.default_collation.to_string(),
            )
        } else {
            let text = match value.as_ref() {
                Some(v) => v.to_text().unwrap_or_default(),
                None => yasql_core::charset::DEFAULT_COLLATION.to_string(),
            };
            let info = yasql_core::charset::find_collation(text.trim())
                .filter(|c| c.supported)
                .ok_or_else(|| {
                    MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", text.trim()))
                })?;
            (info.charset.to_string(), info.name.to_string())
        };
        if is_charset_var {
            session
                .system_vars
                .insert(key.to_string(), Value::Str(cs.clone()));
        } else {
            session
                .system_vars
                .insert(key.to_string(), Value::Str(coll.clone()));
        }
        match key {
            "character_set_connection" => {
                session
                    .system_vars
                    .insert("collation_connection".to_string(), Value::Str(coll));
            }
            "character_set_server" => {
                session
                    .system_vars
                    .insert("collation_server".to_string(), Value::Str(coll));
            }
            "character_set_database" => {
                session
                    .system_vars
                    .insert("collation_database".to_string(), Value::Str(coll));
            }
            "collation_connection" => {
                session
                    .system_vars
                    .insert("character_set_connection".to_string(), Value::Str(cs));
            }
            "collation_server" => {
                session
                    .system_vars
                    .insert("character_set_server".to_string(), Value::Str(cs));
            }
            "collation_database" => {
                session
                    .system_vars
                    .insert("character_set_database".to_string(), Value::Str(cs));
            }
            "character_set_filesystem" => {}
            _ => {}
        }
        return Ok(());
    }
    let Some(v) = value else {
        if key == "sql_mode" {
            session.sql_mode = "ONLY_FULL_GROUP_BY".to_string();
        }
        session.system_vars.remove(key);
        return Ok(());
    };
    if key == "sql_mode" {
        if !matches!(v, Value::Str(_)) {
            return Err(MysqlError::new(
                1231,
                "42000",
                format!("Variable 'sql_mode' can't be set to the value of '{}'", v.to_text().unwrap_or_default()),
            ));
        }
        let Some(text) = v.to_text() else {
            return Err(MysqlError::new(
                1231,
                "42000",
                "Variable 'sql_mode' can't be set to the value of ''",
            ));
        };
        let mut tokens: Vec<&str> = Vec::new();
        for raw in text.split(',') {
            let t = raw.trim();
            if t.is_empty() { continue; }
            let up = SQL_MODES.iter().find(|m| m.eq_ignore_ascii_case(t));
            let Some(canon) = up else {
                return Err(MysqlError::new(
                    1265,
                    "HY000",
                    format!("Variable 'sql_mode' can't be set to the value of '{}'", text),
                ));
            };
            tokens.push(canon);
        }
        tokens.sort_by_key(|t| SQL_MODES.iter().position(|m| m == t).unwrap_or(usize::MAX));
        tokens.dedup();
        let joined = tokens.join(",");
        session.sql_mode = joined.clone();
        session.system_vars.insert(key.to_string(), Value::Str(joined));
        return Ok(());
    }
    if key == "innodb_adaptive_hash_index" {
        let ok = match &v {
            Value::Int(i) => *i == 0 || *i == 1,
            Value::Double(d) => *d == 0.0 || *d == 1.0,
            Value::Decimal(d, s) => *d == 0 || *d == 10i128.pow(*s as u32),
            Value::Str(s) => matches!(s.to_ascii_uppercase().as_str(), "ON" | "OFF" | "TRUE" | "FALSE" | "0" | "1"),
            _ => false,
        };
        if !ok {
            return Err(MysqlError::new(
                1231,
                "42000",
                format!("Variable 'innodb_adaptive_hash_index' can't be set to the value of '{}'", v.to_text().unwrap_or_default()),
            ));
        }
        let on = v.as_i64().unwrap_or_else(|| if matches!(&v, Value::Str(s) if s.eq_ignore_ascii_case("ON") || s.eq_ignore_ascii_case("TRUE")) { 1 } else { 0 });
        session.system_vars.insert(key.to_string(), Value::Int(on));
        return Ok(());
    }
    if key == "autocommit" {
        let on = v.as_i64().unwrap_or(0) != 0;
        session.autocommit = on;
        session.system_vars.insert(key.to_string(), Value::Int(on as i64));
        return Ok(());
    }
    if key == "innodb_lock_wait_timeout" {
        let secs = v.as_i64().unwrap_or(50).max(0) as u64;
        session.lock_wait_timeout_secs = secs;
    }
    if matches!(key, "foreign_key_checks" | "unique_checks" | "sql_notes" | "sql_safe_updates") {
        let on = bool_var_enabled(Some(&v), true);
        session.system_vars.insert(key.to_string(), Value::Int(on as i64));
        return Ok(());
    }
    session.system_vars.insert(key.to_string(), v);
    Ok(())
}

pub(crate) fn execute_with(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmt: &Stmt,
) -> SqlResult<Outcome> {
    // Uncorrelated subqueries are evaluated up-front and folded into literals,
    // so the rest of the executor never sees them. Statements without any
    // subquery skip the AST copy entirely.
    let resolved;
    let stmt = if stmt_has_subquery(stmt) {
        resolved = resolve_statement(access, session, stmt)?;
        &resolved
    } else {
        stmt
    };

    match stmt {
        Stmt::CreateTable {
            name,
            if_not_exists,
            columns,
            uniques,
            indexes,
            foreign_keys,
            comment,
            charset,
            collation,
        } => exec_create_table(
            access,
            session,
            name,
            *if_not_exists,
            columns,
            uniques,
            indexes,
            foreign_keys,
            comment,
            charset.as_deref(),
            collation.as_deref(),
        ),
        Stmt::CreateTableLike {
            name,
            if_not_exists,
            like,
        } => exec_create_table_like(access, session, name, *if_not_exists, like),
        Stmt::CreateTableAs {
            name,
            if_not_exists,
            query,
        } => exec_create_table_as(access, session, name, *if_not_exists, query),
        Stmt::AlterTable {
            table,
            add_foreign_keys,
            drop_foreign_keys,
            column_ops,
            comment,
        } => exec_alter_table(
            access,
            session,
            table,
            add_foreign_keys,
            drop_foreign_keys,
            column_ops,
            comment.as_deref(),
        ),
        Stmt::CreateIndex {
            name,
            table,
            columns,
            prefixes,
            unique,
        } => exec_create_index(access, session, name, table, columns, prefixes, *unique),
        Stmt::DropIndex { name, table } => exec_drop_index(access, session, name, table),
        Stmt::CreateDatabase {
            name,
            if_not_exists,
            charset,
            collation,
        } => {
            let cs = charset
                .clone()
                .unwrap_or_else(|| yasql_core::charset::DEFAULT_CHARSET.to_string());
            let coll = collation.clone().unwrap_or_else(|| {
                if charset.is_some() {
                    yasql_core::charset::find_charset(&cs)
                        .map(|c| c.default_collation.to_string())
                        .unwrap_or_else(|| yasql_core::charset::DEFAULT_COLLATION.to_string())
                } else {
                    yasql_core::charset::DEFAULT_COLLATION.to_string()
                }
            });
            access.create_database_charset(name, *if_not_exists, &cs, &coll)?;
            Ok(Outcome::ok(1, 0))
        }
        Stmt::DropDatabase { name, if_exists } => {
            access.drop_database(name, *if_exists)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateUser {
            name,
            host,
            password,
            if_not_exists,
        } => exec_create_user(access, name, host, password, *if_not_exists),
        Stmt::DropUser { users, if_exists } => exec_drop_user(access, users, *if_exists),
        Stmt::Grant {
            privileges,
            db,
            table,
            user,
            host,
            grant_option,
            identified_by,
        } => exec_grant(
            access,
            privileges,
            db,
            table,
            user,
            host,
            *grant_option,
            identified_by,
        ),
        Stmt::Revoke {
            privileges,
            db,
            table,
            user,
            host,
        } => exec_revoke(access, privileges, db, table, user, host),
        Stmt::ShowGrants { user, host } => {
            exec_show_grants(access, session, user.as_deref(), host.as_deref())
        }
        Stmt::DropTable { names, if_exists } => {
            for name in names {
                exec_drop_table(access, session, name, *if_exists, names)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::TableMaintenance { op, tables } => {
            let mut rows = Vec::new();
            for t in tables {
                let schema = require_schema(&*access, t, session)?;
                let display = format!("{}.{}", session.db_name(), schema.name);
                if op == "optimize" {
                    rows.push(vec![
                        Value::Str(display.clone()),
                        Value::Str(op.clone()),
                        Value::Str("note".to_string()),
                        Value::Str(
                            "Table does not support optimize, doing recreate + analyze instead"
                                .to_string(),
                        ),
                    ]);
                }
                rows.push(vec![
                    Value::Str(display),
                    Value::Str(op.clone()),
                    Value::Str("status".to_string()),
                    Value::Str("OK".to_string()),
                ]);
            }
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Op", DataType::VarChar(16)),
                    Column::new("Msg_type", DataType::VarChar(16)),
                    Column::new("Msg_text", DataType::Text),
                ],
                rows,
            })
        }
        Stmt::Truncate { name } => {
            access.touch(name)?;
            let target_q = qualify_table_name(session, name);
            for t in access.all_tables() {
                for fk in &t.foreign_keys {
                    if fk.ref_table.eq_ignore_ascii_case(&target_q) {
                        return Err(MysqlError::new(
                            1701,
                            "42000",
                            format!(
                                "Cannot truncate a table referenced in a foreign key constraint (`{}`, CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}))",
                                t.name,
                                fk.name,
                                fk_cols_sql(&fk.columns),
                                split_table(&fk.ref_table).1,
                                fk_cols_sql(&fk.ref_columns)
                            ),
                        ));
                    }
                }
            }
            access.truncate(name)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::Insert {
            table,
            columns,
            rows,
        } => exec_insert(access, session, table, columns, rows),
        Stmt::InsertOnDup {
            table,
            columns,
            rows,
            updates,
        } => exec_insert_on_dup(access, session, table, columns, rows, updates),
        Stmt::InsertSelect {
            table,
            columns,
            query,
        } => {
            let cv = current_virtuals();
            let resolved = resolve_select(access, session, query, &cv)?;
            let out = exec_select_query(access, session, &resolved, &cv)?;
            let Outcome::Rows { rows, .. } = out else {
                return Err(MysqlError::new(1105, "HY000", "query did not return rows"));
            };
            let row_exprs: Vec<Vec<Expr>> = rows
                .into_iter()
                .map(|r| r.into_iter().map(Expr::Lit).collect())
                .collect();
            exec_insert(access, session, table, columns, &row_exprs)
        }
        Stmt::Select(sel) => exec_select(access, session, sel),
        Stmt::Update {
            table,
            sets,
            filter,
            order_by,
            limit,
        } => exec_update(access, session, table, sets, filter, order_by, *limit),
        Stmt::UpdateJoin {
            table,
            alias,
            joins,
            sets,
            filter,
        } => exec_update_join(access, session, table, alias.as_deref(), joins, sets, filter),
        Stmt::Delete {
            table,
            filter,
            order_by,
            limit,
        } => exec_delete(access, session, table, filter, order_by, *limit),
        Stmt::DeleteJoin {
            targets,
            table,
            alias,
            joins,
            filter,
        } => exec_delete_join(access, session, targets, table, alias.as_deref(), joins, filter),
        Stmt::ShowTables { db, like, full, filter } => {
            let mut out = exec_show_tables(access, session, db.as_deref(), like.as_deref(), *full)?;
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if eval_bool(access, f, columns, &row, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowRoutineStatus { kind, like, filter } => {
            let _ = (kind, like, filter);
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Db", DataType::VarChar(64)),
                    Column::new("Name", DataType::VarChar(64)),
                    Column::new("Type", DataType::VarChar(16)),
                    Column::new("Definer", DataType::VarChar(128)),
                    Column::new("Modified", DataType::DateTime),
                    Column::new("Created", DataType::DateTime),
                    Column::new("Security_type", DataType::VarChar(16)),
                    Column::new("Comment", DataType::VarChar(255)),
                    Column::new("character_set_client", DataType::VarChar(32)),
                    Column::new("collation_connection", DataType::VarChar(32)),
                    Column::new("Database_Collation", DataType::VarChar(32)),
                ],
                rows: Vec::new(),
            })
        }
        Stmt::ShowPlugins => Ok(Outcome::Rows {
            columns: vec![
                Column::new("Name", DataType::VarChar(64)),
                Column::new("Status", DataType::VarChar(16)),
                Column::new("Type", DataType::VarChar(32)),
                Column::new("Library", DataType::VarChar(64)),
                Column::new("License", DataType::VarChar(64)),
            ],
            rows: Vec::new(),
        }),
        Stmt::ShowCreateDatabase { name } => {
            if !access.database_exists(name) {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", name),
                ));
            }
            let (cs, coll) = access.database_charset(name);
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Database", DataType::VarChar(64)),
                    Column::new("Create Database", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(name.clone()),
                    Value::Str(format!(
                        "CREATE DATABASE `{}` /*!40100 DEFAULT CHARACTER SET {} COLLATE {} */",
                        name, cs, coll
                    )),
                ]],
            })
        }
        Stmt::ShowTableStatus { db, like, filter } => {
            let target_db = db.clone().unwrap_or_else(|| session.db_name().to_string());
            if !target_db.eq_ignore_ascii_case("information_schema")
                && !access.database_exists(&target_db)
            {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", target_db),
                ));
            }
            let columns = vec![
                Column::new("Name", DataType::VarChar(64)),
                Column::new("Engine", DataType::VarChar(32)),
                Column::new("Version", DataType::VarChar(10)),
                Column::new("Row_format", DataType::VarChar(16)),
                Column::new("Rows", DataType::BigInt),
                Column::new("Avg_row_length", DataType::BigInt),
                Column::new("Data_length", DataType::BigInt),
                Column::new("Max_data_length", DataType::BigInt),
                Column::new("Index_length", DataType::BigInt),
                Column::new("Data_free", DataType::BigInt),
                Column::new("Auto_increment", DataType::BigInt),
                Column::new("Create_time", DataType::DateTime),
                Column::new("Update_time", DataType::DateTime),
                Column::new("Check_time", DataType::DateTime),
                Column::new("Collation", DataType::VarChar(64)),
                Column::new("Checksum", DataType::BigInt),
                Column::new("Create_options", DataType::VarChar(64)),
                Column::new("Comment", DataType::VarChar(255)),
            ];
            let mut rows = Vec::new();
            for t in access.all_tables() {
                let (tdb, tname) = split_table(&t.name);
                if !tdb.unwrap_or("").eq_ignore_ascii_case(&target_db) {
                    continue;
                }
                if let Some(pat) = like.as_deref() {
                    if !like_match(tname, pat) {
                        continue;
                    }
                }
                let row = vec![
                    Value::Str(tname.to_string()),
                    Value::Str("InnoDB".to_string()),
                    Value::Str("10".to_string()),
                    Value::Str("Dynamic".to_string()),
                    Value::Int(access.table_row_count(&t.name) as i64),
                    Value::Int(0),
                    Value::Int(16384),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Str(if t.collation.is_empty() {
                        "utf8mb4_0900_bin".to_string()
                    } else {
                        t.collation.clone()
                    }),
                    Value::Null,
                    Value::Str(String::new()),
                    Value::Str(t.comment.clone()),
                ];
                if let Some(f) = filter {
                    if !eval_bool(access, f, &columns, &row, session)? {
                        continue;
                    }
                }
                rows.push(row);
            }
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::ShowDatabases => {
            let mut dbs = access.list_databases();
            dbs.push("information_schema".to_string());
            dbs.sort();
            dbs.dedup();
            let viewer = if is_superuser(session) {
                None
            } else {
                current_user_def(&*access, session)
            };
            let rows = dbs
                .into_iter()
                .filter(|db| {
                    is_superuser(session)
                        || db.eq_ignore_ascii_case("information_schema")
                        || viewer
                            .as_ref()
                            .map(|u| user_can_see_db(u, db))
                            .unwrap_or(false)
                })
                .map(|db| vec![Value::Str(db)])
                .collect();
            Ok(Outcome::Rows {
                columns: vec![Column::new("Database", DataType::VarChar(64))],
                rows,
            })
        }
        Stmt::ShowWarnings => Ok(Outcome::Rows {
            columns: show_warnings_columns(),
            rows: Vec::new(),
        }),
        Stmt::ShowVariables { like, filter } => {
            let mut out = exec_show_variables(
                like.as_deref(),
                &session.sql_mode,
                session.isolation,
                session.lock_wait_timeout_secs,
            )?;
            if let Outcome::Rows { rows, .. } = &mut out {
                for row in rows.iter_mut() {
                    if let Some(Value::Str(name)) = row.first() {
                        let key = name.to_ascii_lowercase();
                        if let Some(v) = session.system_vars.get(&key) {
                            let txt = match (&key[..], v) {
                                ("innodb_adaptive_hash_index" | "autocommit", Value::Int(0)) => "OFF".to_string(),
                                ("innodb_adaptive_hash_index" | "autocommit", Value::Int(_)) => "ON".to_string(),
                                (_, Value::Null) => String::new(),
                                (_, val) => val.to_text().unwrap_or_default(),
                            };
                            if row.len() > 1 {
                                row[1] = Value::Str(txt);
                            }
                        }
                    }
                }
            }
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if eval_bool(access, f, columns, &row, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowCreateTable { name } => {
            if access.view(name).is_some() {
                return exec_show_create_view(access, session, name);
            }
            let schema = require_schema(&*access, name, session)?;
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Create Table", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(schema.name.clone()),
                    Value::Str(render_create_table(&schema)),
                ]],
            })
        }
        Stmt::Describe { name, full, db, like, filter } => {
            let lookup_name = match db {
                Some(d) => format!("{}.{}", d, name),
                None => name.clone(),
            };
            access.touch(&lookup_name)?;
            let mut schema = require_schema(&*access, &lookup_name, session)?;
            schema.name = name.clone();
            let mut out = if *full {
                show_full_columns_outcome(&schema)
            } else {
                describe_outcome(&schema)
            };
            if let Outcome::Rows { columns, rows } = &mut out {
                if let Some(pat) = like.as_deref() {
                    let pl = pat.to_ascii_lowercase();
                    rows.retain(|r| {
                        r.first()
                            .and_then(|v| v.to_text())
                            .map(|n| like_match(&n.to_ascii_lowercase(), &pl))
                            .unwrap_or(false)
                    });
                }
                if let Some(f) = filter {
                    let mut kept = Vec::with_capacity(rows.len());
                    for row in rows.drain(..) {
                        if eval_bool(access, f, columns, &row, session)? {
                            kept.push(row);
                        }
                    }
                    *rows = kept;
                }
            }
            Ok(out)
        }
        Stmt::ShowIndex { name, db, filter } => {
            let mut out = if db
                .as_deref()
                .map(|d| d.eq_ignore_ascii_case("information_schema"))
                .unwrap_or(false)
            {
                let cols = vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Non_unique", DataType::Int),
                    Column::new("Key_name", DataType::VarChar(64)),
                    Column::new("Seq_in_index", DataType::Int),
                    Column::new("Column_name", DataType::VarChar(64)),
                    Column::new("Collation", DataType::VarChar(1)),
                    Column::new("Cardinality", DataType::BigInt),
                    Column::new("Sub_part", DataType::BigInt),
                    Column::new("Packed", DataType::VarChar(10)),
                    Column::new("Null", DataType::VarChar(3)),
                    Column::new("Index_type", DataType::VarChar(16)),
                    Column::new("Comment", DataType::VarChar(255)),
                    Column::new("Index_comment", DataType::VarChar(255)),
                    Column::new("Visible", DataType::VarChar(3)),
                    Column::new("Expression", DataType::VarChar(255)),
                ];
                Outcome::Rows { columns: cols, rows: Vec::new() }
            } else if let Some(d) = db.as_deref() {
                let full = format!("{}.{}", d, name);
                let mut schema = require_schema(&*access, &full, session)?;
                schema.name = name.clone();
                show_index_outcome(&schema)
            } else {
                let schema = require_schema(&*access, name, session)?;
                show_index_outcome(&schema)
            };
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                fn lower_expr(e: &Expr) -> Expr {
                    match e {
                        Expr::Lit(Value::Str(s)) => Expr::Lit(Value::Str(s.to_ascii_lowercase())),
                        Expr::Bin(l, op, r) => Expr::Bin(
                            Box::new(lower_expr(l)),
                            *op,
                            Box::new(lower_expr(r)),
                        ),
                        Expr::Not(x) => Expr::Not(Box::new(lower_expr(x))),
                        Expr::In(a, list, n) => Expr::In(
                            Box::new(lower_expr(a)),
                            list.iter().map(lower_expr).collect(),
                            *n,
                        ),
                        other => other.clone(),
                    }
                }
                let lowered_f = lower_expr(f);
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    let lrow: Vec<Value> = row
                        .iter()
                        .map(|v| match v {
                            Value::Str(s) => Value::Str(s.to_ascii_lowercase()),
                            other => other.clone(),
                        })
                        .collect();
                    if eval_bool(access, &lowered_f, columns, &lrow, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowStatus { like, filter } => {
            let mut rows: Vec<Vec<Value>> = vec![
                ("Aborted_clients", "0"),
                ("Aborted_connects", "0"),
                ("Bytes_received", "0"),
                ("Bytes_sent", "0"),
                ("Com_stmt_close", "0"),
                ("Com_stmt_execute", "0"),
                ("Com_stmt_fetch", "0"),
                ("Com_stmt_prepare", "0"),
                ("Com_stmt_reprepare", "0"),
                ("Com_stmt_reset", "0"),
                ("Com_stmt_send_long_data", "0"),
                ("Ssl_cipher", if session.tls { "TLS_AES_256_GCM_SHA384" } else { "" }),
            ]
            .into_iter()
            .map(|(n, v)| vec![Value::Str(n.to_string()), Value::Str(v.to_string())])
            .collect();
            for (name, value) in access.stats() {
                rows.push(vec![
                    Value::Str(name),
                    Value::Str(value.to_string()),
                ]);
            }
            for (name, value) in yasql_error_analysis::status_rows() {
                rows.push(vec![Value::Str(name), Value::Str(value)]);
            }
            let (ir_stats, ir_cached) = match &session.ir_runtime {
                Some(rt) => (rt.stats(), rt.cache_len()),
                None => {
                    let rt = yasql_ir::runtime();
                    (rt.stats(), rt.cache_len())
                }
            };
            rows.push(vec![Value::Str("Ir_compiled_plans".to_string()), Value::Str(ir_stats.compiles.to_string())]);
            rows.push(vec![Value::Str("Ir_cache_hits".to_string()), Value::Str(ir_stats.cache_hits.to_string())]);
            rows.push(vec![Value::Str("Ir_executions".to_string()), Value::Str(ir_stats.executions.to_string())]);
            rows.push(vec![Value::Str("Ir_evictions".to_string()), Value::Str(ir_stats.evictions.to_string())]);
            rows.push(vec![Value::Str("Ir_cached_plans".to_string()), Value::Str(ir_cached.to_string())]);
            let columns = vec![
                Column::new("Variable_name", DataType::VarChar(64)),
                Column::new("Value", DataType::VarChar(1024)),
            ];
            if let Some(pat) = like.as_deref() {
                let pl = pat.to_ascii_lowercase();
                rows.retain(|r| {
                    r.first()
                        .and_then(|v| v.to_text())
                        .map(|n| like_match(&n.to_ascii_lowercase(), &pl))
                        .unwrap_or(false)
                });
            }
            if let Some(f) = filter {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows {
                    if eval_bool(access, f, &columns, &row, session)? {
                        kept.push(row);
                    }
                }
                rows = kept;
            }
            rows.sort_by(|a, b| {
                let an = a.first().and_then(|v| v.to_text()).unwrap_or_default();
                let bn = b.first().and_then(|v| v.to_text()).unwrap_or_default();
                an.to_ascii_lowercase().cmp(&bn.to_ascii_lowercase())
            });
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::ShowCharacterSet { like, filter } => {
            use yasql_core::charset::CHARSETS;
            let columns = vec![
                Column::new("Charset", DataType::VarChar(32)),
                Column::new("Description", DataType::VarChar(64)),
                Column::new("Default collation", DataType::VarChar(64)),
                Column::new("Maxlen", DataType::BigInt),
            ];
            let mut rows: Vec<Vec<Value>> = CHARSETS
                .iter()
                .filter(|c| c.supported)
                .map(|c| vec![
                    Value::Str(c.name.to_string()),
                    Value::Str(format!("{} character set", c.name)),
                    Value::Str(c.default_collation.to_string()),
                    Value::Int(c.maxlen as i64),
                ])
                .collect();
            if let Some(pat) = like.as_deref() {
                let pl = pat.to_ascii_lowercase();
                rows.retain(|r| r.first().and_then(|v| v.to_text()).map(|n| like_match(&n.to_ascii_lowercase(), &pl)).unwrap_or(false));
            }
            if let Some(f) = filter {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows {
                    if eval_bool(access, f, &columns, &row, session)? { kept.push(row); }
                }
                rows = kept;
            }
            rows.sort_by(|a, b| a[0].to_text().unwrap_or_default().cmp(&b[0].to_text().unwrap_or_default()));
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::ShowCollation { like, filter } => {
            use yasql_core::charset::COLLATIONS;
            let columns = vec![
                Column::new("Collation", DataType::VarChar(64)),
                Column::new("Charset", DataType::VarChar(32)),
                Column::new("Id", DataType::BigInt),
                Column::new("Default", DataType::VarChar(3)),
                Column::new("Compiled", DataType::VarChar(3)),
                Column::new("Sortlen", DataType::BigInt),
                Column::new("Pad_attribute", DataType::VarChar(16)),
            ];
            let mut rows: Vec<Vec<Value>> = COLLATIONS
                .iter()
                .filter(|c| c.supported)
                .map(|c| vec![
                    Value::Str(c.name.to_string()),
                    Value::Str(c.charset.to_string()),
                    Value::Int(c.id as i64),
                    Value::Str(if c.default { "Yes" } else { "" }.to_string()),
                    Value::Str("Yes".to_string()),
                    Value::Int(1),
                    Value::Str(if c.pad_space { "PAD SPACE" } else { "NO PAD" }.to_string()),
                ])
                .collect();
            if let Some(pat) = like.as_deref() {
                let pl = pat.to_ascii_lowercase();
                rows.retain(|r| r.first().and_then(|v| v.to_text()).map(|n| like_match(&n.to_ascii_lowercase(), &pl)).unwrap_or(false));
            }
            if let Some(f) = filter {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows {
                    if eval_bool(access, f, &columns, &row, session)? { kept.push(row); }
                }
                rows = kept;
            }
            rows.sort_by(|a, b| a[0].to_text().unwrap_or_default().cmp(&b[0].to_text().unwrap_or_default()));
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::Use { db } => {
            if !access.database_exists(db) {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", db),
                ));
            }
            if !is_superuser(session) {
                let allowed = current_user_def(&*access, session)
                    .map(|u| user_can_see_db(&u, db))
                    .unwrap_or(false);
                if !allowed {
                    return Err(db_denied(&session.user, db));
                }
            }
            session.db = db.clone();
            let (cs, coll) = access.database_charset(db);
            let cs = if cs.is_empty() { yasql_core::charset::DEFAULT_CHARSET.to_string() } else { cs };
            let coll = if coll.is_empty() { yasql_core::charset::DEFAULT_COLLATION.to_string() } else { coll };
            session.system_vars.insert("character_set_database".to_string(), Value::Str(cs));
            session.system_vars.insert("collation_database".to_string(), Value::Str(coll));
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateView {
            name,
            or_replace,
            columns,
            query: _,
            query_sql,
        } => exec_create_view(access, session, name, *or_replace, columns, query_sql),
        Stmt::DropView { names, if_exists } => {
            for name in names {
                let exists = access.view(name).is_some();
                if !exists {
                    if *if_exists {
                        continue;
                    }
                    return Err(MysqlError::new(
                        1051,
                        "42S02",
                        format!("Unknown table '{}'", name),
                    ));
                }
                access.drop_view(name)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::ShowCreateView { name } => exec_show_create_view(access, session, name),
        Stmt::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => exec_create_trigger(access, session, name, table, timing, event, body_sql),
        Stmt::DropTrigger { name, if_exists } => match access.drop_trigger(name) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && (e.code == 1360 || e.code == 1051) => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => exec_create_routine(access, session, name, kind, params_sql, returns_sql, body_sql),
        Stmt::DropRoutine {
            name,
            kind,
            if_exists,
        } => match access.drop_routine(name, kind) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && e.code == 1305 => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::Call { name, args } => exec_call(access, session, name, args),
        Stmt::LoadData { .. } => Err(MysqlError::new(
            1064,
            "42000",
            "LOAD DATA LOCAL INFILE requires the MySQL protocol",
        )),
        Stmt::Signal { sqlstate, message, errno } => Err(MysqlError::new(
            errno.unwrap_or(1644),
            yasql_core::types::static_sqlstate(sqlstate),
            message.clone(),
        )),
        Stmt::PrepareSql { name, source } => {
            let v = eval_expr(access, source, &[], &[], session)?;
            if v.is_null() {
                return Err(MysqlError::new(
                    1064,
                    "42000",
                    "syntax error at position 5 near 'NULL'",
                ));
            }
            let sql = v.to_text().unwrap_or_default().trim().to_string();
            let lower = sql.to_ascii_lowercase();
            let allow_ddl = session
                .system_vars
                .get("allow_ddl_in_prepared_statements")
                .map(|v| v.as_i64().unwrap_or(0) != 0)
                .unwrap_or(false);
            if !allow_ddl {
                for bad in [
                    "create event",
                    "alter event",
                    "drop event",
                    "create procedure",
                    "drop procedure",
                    "create function",
                    "drop function",
                    "create trigger",
                    "drop trigger",
                ] {
                    if lower.starts_with(bad) {
                        return Err(MysqlError::new(
                            1295,
                            "HY000",
                            "This command is not supported in the prepared statement protocol yet",
                        ));
                    }
                }
            }
            let _ = parser::parse_with_params(&sql)?;
            session.prepared_sql.insert(name.clone(), sql);
            Ok(Outcome::ok_empty())
        }
        Stmt::ExecuteSql { name, using } => {
            let Some(sql) = session.prepared_sql.get(name).cloned() else {
                return Err(MysqlError::new(
                    1243,
                    "HY000",
                    format!("Unknown prepared statement handler ({}) given to EXECUTE", name),
                ));
            };
            let (stmt, nparams) = parser::parse_with_params(&sql)?;
            if using.len() < nparams as usize {
                return Err(MysqlError::new(
                    1210,
                    "HY000",
                    format!("bind variable not provided: 'v{}'", using.len() + 1),
                ));
            }
            if using.len() > nparams as usize {
                return Err(MysqlError::new(
                    1210,
                    "HY000",
                    format!(
                        "invalid arguments. expected: {}, found: {}",
                        nparams,
                        using.len()
                    ),
                ));
            }
            let mut vals: Vec<Value> = Vec::with_capacity(nparams as usize);
            for e in using.iter().take(nparams as usize) {
                vals.push(eval_expr(access, e, &[], &[], session)?);
            }
            let bound = crate::bind::bind(&stmt, &vals)?;
            execute_with(access, session, &bound)
        }
        Stmt::DeallocatePrepare { name } => {
            if session.prepared_sql.remove(name).is_none() {
                return Err(MysqlError::new(
                    1243,
                    "HY000",
                    format!("Unknown prepared statement handler ({}) given to DEALLOCATE PREPARE", name),
                ));
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetUserVar { name, expr } => {
            let v = eval_expr(access, expr, &[], &[], session)?;
            session.user_vars.insert(name.clone(), v);
            Ok(Outcome::ok_empty())
        }
        Stmt::SetIsolation { global, level } => {
            let lvl = IsolationLevel::from_mysql(level).ok_or_else(|| {
                MysqlError::new(
                    1231,
                    "42000",
                    format!(
                        "Variable 'transaction_isolation' can't be set to the value of '{}'",
                        level
                    ),
                )
            })?;
            if *global {
                access.set_global_isolation(lvl)?;
            } else {
                session.isolation = lvl;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetSystemVar { name, value } => {
            let key = name.to_ascii_lowercase();
            let is_default = matches!(value, Expr::Lit(Value::Null));
            let v = if is_default {
                None
            } else {
                Some(eval_expr(access, value, &[], &[], session)?)
            };
            apply_system_var(session, &key, v)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::SetMultiple { items } => {
            for (name, expr) in items {
                if name.starts_with('@') && !name.starts_with("@@") {
                    let v = eval_expr(access, expr, &[], &[], session)?;
                    session.user_vars.insert(name.trim_start_matches('@').to_string(), v);
                    continue;
                }
                let mut key = name.trim_start_matches('@').to_ascii_lowercase();
                for prefix in ["session.", "global.", "local."] {
                    if let Some(rest) = key.strip_prefix(prefix) {
                        key = rest.to_string();
                        break;
                    }
                }
                let is_default = matches!(expr, Expr::Lit(Value::Null));
                let v = if is_default {
                    None
                } else {
                    Some(eval_expr(access, expr, &[], &[], session)?)
                };
                apply_system_var(session, &key, v)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetNames { charset, collation } => {
            let (db_cs, db_coll) = access.database_charset(session.db_name());
            let db_cs = if db_cs.is_empty() {
                yasql_core::charset::DEFAULT_CHARSET.to_string()
            } else {
                db_cs
            };
            let db_coll = if db_coll.is_empty() {
                yasql_core::charset::DEFAULT_COLLATION.to_string()
            } else {
                db_coll
            };
            if charset.eq_ignore_ascii_case("DEFAULT") {
                if collation.is_some() {
                    return Err(MysqlError::new(
                        1253,
                        "42000",
                        "COLLATION is not valid with DEFAULT character set",
                    ));
                }
                for key in ["character_set_client", "character_set_connection", "character_set_results"] {
                    session.system_vars.insert(key.to_string(), Value::Str(db_cs.clone()));
                }
                session.system_vars.insert("collation_connection".to_string(), Value::Str(db_coll));
                return Ok(Outcome::ok_empty());
            }
            let cs = yasql_core::charset::find_charset(charset)
                .filter(|c| c.supported)
                .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", charset)))?;
            let coll_name = if let Some(coll) = collation {
                let ci = yasql_core::charset::find_collation(coll)
                    .filter(|c| c.supported)
                    .ok_or_else(|| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", coll)))?;
                if !ci.charset.eq_ignore_ascii_case(cs.name) {
                    return Err(MysqlError::new(1253, "42000", format!("COLLATION '{}' is not valid for CHARACTER SET '{}'", coll, charset)));
                }
                ci.name.to_string()
            } else {
                cs.default_collation.to_string()
            };
            session.system_vars.insert("collation_connection".to_string(), Value::Str(coll_name));
            for key in ["character_set_client", "character_set_connection", "character_set_results"] {
                session.system_vars.insert(key.to_string(), Value::Str(cs.name.to_string()));
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetCharacterSet { charset } => {
            let (db_cs, db_coll) = access.database_charset(session.db_name());
            let db_cs = if db_cs.is_empty() {
                yasql_core::charset::DEFAULT_CHARSET.to_string()
            } else {
                db_cs
            };
            let db_coll = if db_coll.is_empty() {
                yasql_core::charset::DEFAULT_COLLATION.to_string()
            } else {
                db_coll
            };
            let target = if charset.eq_ignore_ascii_case("DEFAULT") {
                db_cs.clone()
            } else {
                let cs = yasql_core::charset::find_charset(charset)
                    .filter(|c| c.supported)
                    .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", charset)))?;
                let _ = cs;
                charset.clone()
            };
            for key in ["character_set_client", "character_set_results"] {
                session.system_vars.insert(key.to_string(), Value::Str(target.clone()));
            }
            session.system_vars.insert("character_set_connection".to_string(), Value::Str(db_cs));
            session.system_vars.insert("collation_connection".to_string(), Value::Str(db_coll));
            Ok(Outcome::ok_empty())
        }
        Stmt::SetTransaction { global, session: session_scope, level, read_only } => {
            if let Some(l) = level {
                let lvl = IsolationLevel::from_mysql(l).ok_or_else(|| {
                    MysqlError::new(1231, "42000", format!("Variable 'transaction_isolation' can't be set to the value of '{}'", l))
                })?;
                if *global {
                    access.set_global_isolation(lvl)?;
                    session.system_vars.insert(
                        "global_transaction_isolation".to_string(),
                        Value::Str(lvl.as_mysql().to_string()),
                    );
                } else {
                    session.isolation = lvl;
                }
            }
            if let Some(ro) = read_only {
                let key = if *global {
                    "global_transaction_read_only"
                } else {
                    "transaction_read_only"
                };
                session.system_vars.insert(
                    key.to_string(),
                    Value::Int(if *ro { 1 } else { 0 }),
                );
                if !*global && *session_scope {
                    session.read_only = *ro;
                }
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetLocal { .. } => Ok(Outcome::ok_empty()),
        Stmt::SetNew { .. }
        | Stmt::Block { .. }
        | Stmt::Declare { .. }
        | Stmt::If { .. }
        | Stmt::While { .. }
        | Stmt::Leave(_)
        | Stmt::Iterate(_)
        | Stmt::Return(_) => Err(MysqlError::new(
            1064,
            "42000",
            "routine statement is only allowed inside a stored routine or trigger",
        )),
        Stmt::SavePoint(_) | Stmt::RollbackToSavePoint(_) | Stmt::ReleaseSavePoint(_) => {
            Ok(Outcome::ok_empty())
        }
        Stmt::Noop { .. }
        | Stmt::Begin { .. }
        | Stmt::Commit
        | Stmt::Rollback
        | Stmt::SetAutocommit(_) => Ok(Outcome::ok_empty()),
    }
}
