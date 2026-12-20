//! SQL executor: parses, plans and runs statements against a pluggable
//! [`Storage`] backend. It owns all SQL semantics (type coercion, NULL
//! handling, ordering, projection) and never reaches into storage internals.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use yasql_sql::ast::*;
use yasql_sql::parser;
use crate::txn::{StoreAccess, TableAccess, Txn, TxnAccess};
use yasql_storage_api::{DbLockMode, Grant, IndexDef, RoutineDef, RowId, Storage, StoredRow, TableSchema, TriggerDef, UserDef, ViewDef};
use yasql_core::types::*;

pub const SERVER_VERSION: &str = "8.0.0-yasql";
pub const SERVER_VERSION_COMMENT: &str = "yasql - zero-dependency MySQL-compatible server";

#[derive(Debug, Clone)]
pub struct Session {
    pub conn_id: u32,
    pub user: String,
    pub db: String,
    /// Open transaction, if the client issued BEGIN and has not committed yet.
    pub txn: Option<Txn>,
    /// `SET autocommit`: when false, statements run inside an implicit txn.
    pub autocommit: bool,
    /// Session user variables (`@name`) used by CALL OUT/INOUT and `SET @x`.
    pub user_vars: HashMap<String, Value>,
    /// Session `sql_mode` (default enables ONLY_FULL_GROUP_BY).
    pub sql_mode: String,
    pub system_vars: HashMap<String, Value>,
    pub prepared_sql: HashMap<String, String>,
    /// Named savepoint transaction snapshots (MySQL SAVEPOINT / ROLLBACK TO).
    pub savepoints: Vec<(String, Txn, u64)>,
    pub isolation: IsolationLevel,
    pub lock_wait_timeout_secs: u64,
    /// Session default `SET SESSION TRANSACTION READ ONLY`.
    pub read_only: bool,
    /// Explicit transaction read-only mode (`START TRANSACTION READ ONLY`).
    pub txn_read_only: bool,
    /// True when this connection negotiated TLS.
    pub tls: bool,
    /// CLIENT_FOUND_ROWS: UPDATE reports matched instead of changed rows.
    pub found_rows: bool,
    /// Last auto-generated id for `LAST_INSERT_ID()`.
    pub last_insert_id: u64,
    /// Pre-LIMIT row count for `FOUND_ROWS()` with SQL_CALC_FOUND_ROWS.
    pub last_found_rows: u64,
    /// Results collected while a stored procedure body runs.
    pub captured_results: Vec<Outcome>,
    /// Per-server IR runtime/cache (falls back to process runtime in tests).
    pub ir_runtime: Option<Arc<yasql_ir::IrRuntime>>,
}

impl Session {
    pub fn new(conn_id: u32, user: &str) -> Session {
        let mut system_vars = HashMap::new();
        for key in [
            "character_set_server",
            "character_set_client",
            "character_set_connection",
            "character_set_results",
            "character_set_database",
        ] {
            system_vars.insert(
                key.to_string(),
                Value::Str(yasql_core::charset::DEFAULT_CHARSET.to_string()),
            );
        }
        for key in ["collation_server", "collation_connection", "collation_database"] {
            system_vars.insert(
                key.to_string(),
                Value::Str(yasql_core::charset::DEFAULT_COLLATION.to_string()),
            );
        }
        system_vars.insert(
            "character_set_filesystem".to_string(),
            Value::Str("binary".to_string()),
        );
        system_vars.insert("foreign_key_checks".to_string(), Value::Int(1));
        system_vars.insert("unique_checks".to_string(), Value::Int(1));
        Session {
            conn_id,
            user: user.to_string(),
            db: String::new(),
            txn: None,
            autocommit: true,
            user_vars: HashMap::new(),
            sql_mode: "ONLY_FULL_GROUP_BY".to_string(),
            system_vars,
            prepared_sql: HashMap::new(),
            savepoints: Vec::new(),
            isolation: IsolationLevel::RepeatableRead,
            lock_wait_timeout_secs: 50,
            read_only: false,
            txn_read_only: false,
            tls: false,
            found_rows: false,
            last_insert_id: 0,
            last_found_rows: 0,
            captured_results: Vec::new(),
            ir_runtime: None,
        }
    }

    /// Close every savepoint-pinned read view (commit/rollback/disconnect).
    pub fn close_savepoints(&mut self, storage: &dyn Storage) {
        for (_, sp_txn, _) in self.savepoints.drain(..) {
            sp_txn.close_views(storage);
        }
    }

    /// Logical database name (\`yasql\` when unset).
    pub fn db_name(&self) -> &str {
        if self.db.is_empty() {
            "yasql"
        } else {
            &self.db
        }
    }
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Ok {
        affected: u64,
        last_insert_id: u64,
        info: String,
    },
    Rows {
        columns: Vec<Column>,
        rows: Vec<Vec<Value>>,
    },
    /// Stored procedure CALL: multiple result sets, optionally followed by an
    /// error (SIGNAL) after earlier result sets were produced.
    Multi {
        results: Vec<Outcome>,
        error: Option<MysqlError>,
    },
}

impl Outcome {
    pub fn ok(affected: u64, last_insert_id: u64) -> Outcome {
        Outcome::Ok {
            affected,
            last_insert_id,
            info: String::new(),
        }
    }

    pub fn ok_empty() -> Outcome {
        Outcome::ok(0, 0)
    }

    pub fn is_rows(&self) -> bool {
        matches!(self, Outcome::Rows { .. })
    }
}

struct EngineSqlBackend<'a> {
    storage: &'a dyn Storage,
    session: &'a mut Session,
}

impl<'a> yasql_ir::SqlExecutor for EngineSqlBackend<'a> {
    type Outcome = Outcome;

    fn execute_ast(&mut self, stmt: &Stmt) -> SqlResult<Outcome> {
        execute(self.storage, self.session, stmt)
    }
}

pub fn execute_sql(storage: &dyn Storage, session: &mut Session, sql: &str) -> SqlResult<Outcome> {
    // `EXPLAIN <statement>` produces a query plan; `EXPLAIN <table>` falls
    // through to the DESCRIBE handling in the parser.
    let trimmed = sql.trim_start();
    if let Some(rest) = strip_prefix_ci(trimmed, "EXPLAIN") {
        let rest = rest.trim_start();
        if !rest.is_empty() && parser::parse(rest).is_ok() {
            return explain_outcome(storage, session, rest);
        }
    }
    let stmt = parser::parse(sql)?;
    execute_parsed(storage, session, sql, stmt)
}

/// Execute an already parsed/bound statement through the shared IR layer.
pub fn execute_parsed(
    storage: &dyn Storage,
    session: &mut Session,
    sql: &str,
    stmt: Stmt,
) -> SqlResult<Outcome> {
    let runtime = session.ir_runtime.clone();
    let mut backend = EngineSqlBackend { storage, session };
    match runtime {
        Some(rt) => rt.execute_sql(sql, stmt, &mut backend),
        None => yasql_ir::runtime().execute_sql(sql, stmt, &mut backend),
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = &s[prefix.len()..];
    if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()) {
        Some(rest)
    } else {
        None
    }
}


mod aggregates;
mod auth;
mod ddl;
mod dml;
mod executor;
mod expr;
mod info;
mod join;
mod plan;
mod query;
mod routines;
mod select;

pub(crate) use aggregates::*;
pub use auth::*;
pub(crate) use ddl::*;
pub(crate) use dml::*;
pub use executor::*;
pub use expr::*;
pub(crate) use info::*;
pub(crate) use join::*;
pub use plan::*;
pub(crate) use query::*;
pub(crate) use routines::*;
pub(crate) use select::*;

#[cfg(test)]
mod tests;
