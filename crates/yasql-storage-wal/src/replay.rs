use super::*;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use yasql_storage_api::state::State;
use yasql_storage_api::{
    table_not_found, RoutineDef, TriggerDef, ViewDef,
};
use yasql_storage_api::record::{frame, WalRecord};
use yasql_core::types::{IsolationLevel, MysqlError, SqlResult};

pub(super) fn replay_or_fail(state: &mut State, rec: &WalRecord) -> io::Result<()> {
    apply_replay(state, rec).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

pub(super) fn apply_replay(state: &mut State, rec: &WalRecord) -> SqlResult<()> {
    let outcome = match rec {
        WalRecord::CreateTable(schema) => {
            if !state.has_table(&schema.name) {
                state.create_table(schema.clone())
            } else {
                Ok(())
            }
        }
        WalRecord::DropTable(name) => state.drop_table(name),
        WalRecord::Truncate(name) => state.truncate(name),
        WalRecord::Insert { table, rows } => {
            state.insert_with_ids_unchecked(table, rows.clone()).map(|_| ())
        }
        WalRecord::Update { table, changes } => state.update(table, changes).map(|_| ()),
        WalRecord::Delete { table, ids } => state.delete(table, ids).map(|_| ()),
        WalRecord::AllocateIds { table, first, count } => state.set_auto_after(table, *first, *count),
        WalRecord::Txn(ops) => state.apply_txn_ops(ops),
        WalRecord::CreateView {
            name,
            columns,
            query_sql,
        } => {
            let def = ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            };
            match state.create_view(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1050 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::ReplaceView {
            name,
            columns,
            query_sql,
        } => state.replace_view(ViewDef {
            name: name.clone(),
            columns: columns.clone(),
            query_sql: query_sql.clone(),
        }),
        WalRecord::DropView { name } => {
            let _ = state.drop_view(name);
            Ok(())
        }
        WalRecord::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => {
            let def = TriggerDef {
                name: name.clone(),
                table: table.clone(),
                timing: timing.clone(),
                event: event.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_trigger(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1359 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropTrigger { name } => {
            let _ = state.drop_trigger(name);
            Ok(())
        }
        WalRecord::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => {
            let def = RoutineDef {
                name: name.clone(),
                kind: kind.clone(),
                params_sql: params_sql.clone(),
                returns_sql: returns_sql.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_routine(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1304 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropRoutine { name, kind } => {
            let _ = state.drop_routine(name, kind);
            Ok(())
        }
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema.clone()),
        WalRecord::CreateDatabase { name, charset, collation } => {
            let _ = state.create_database_charset(name, true, charset, collation);
            Ok(())
        }
        WalRecord::DropDatabase { name } => {
            let _ = state.drop_database(name, false);
            Ok(())
        }
        WalRecord::CreateUser(user) => {
            let _ = state.create_user(user.clone());
            Ok(())
        }
        WalRecord::DropUser { name } => {
            let _ = state.drop_user(name);
            Ok(())
        }
        WalRecord::ReplaceUser(user) => state.replace_user(user.clone()),
        WalRecord::SetGlobalIsolation { level } => {
            if let Some(lvl) = IsolationLevel::from_u8(*level) {
                state.set_global_isolation(lvl);
            }
            Ok(())
        }
    };
    match outcome {
        // a log written for a table that is already gone is not fatal
        Err(e) if e.code == 1146 || e.code == 1051 => Ok(()),
        other => other,
    }
}

pub(super) fn write_snapshot(dir: &Path, state: &State) -> SqlResult<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&state.current_ts().to_le_bytes());
    for schema in state.list_tables() {
        buf.extend_from_slice(&frame(&WalRecord::CreateTable(schema.clone()).encode()));
        let rows = state.scan(&schema.name)?;
        if !rows.is_empty() {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::Insert {
                        table: schema.name.clone(),
                        rows: rows.into_iter().map(|r| (r.id, r.values)).collect(),
                    }
                    .encode(),
                ),
            );
        }
        if let Some(next_auto) = state.auto_counter(&schema.name) {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::AllocateIds {
                        table: schema.name.clone(),
                        first: next_auto,
                        count: 0,
                    }
                    .encode(),
                ),
            );
        }
    }

    for v in state.list_views() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateView {
                name: v.name,
                columns: v.columns,
                query_sql: v.query_sql,
            }
            .encode(),
        ));
    }
    for t in state.list_triggers() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateTrigger {
                name: t.name,
                table: t.table,
                timing: t.timing,
                event: t.event,
                body_sql: t.body_sql,
            }
            .encode(),
        ));
    }
    for r in state.list_routines() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateRoutine {
                name: r.name,
                kind: r.kind,
                params_sql: r.params_sql,
                returns_sql: r.returns_sql,
                body_sql: r.body_sql,
            }
            .encode(),
        ));
    }

    if state.global_isolation() != IsolationLevel::RepeatableRead {
        buf.extend_from_slice(
            &frame(
                &WalRecord::SetGlobalIsolation {
                    level: state.global_isolation().as_u8(),
                }
                .encode(),
            ),
        );
    }
    for db in state.list_databases() {
        let (charset, collation) = state.database_charset(&db);
        buf.extend_from_slice(&frame(
            &WalRecord::CreateDatabase { name: db, charset, collation }.encode(),
        ));
    }
    for user in state.list_users() {
        buf.extend_from_slice(&frame(&WalRecord::CreateUser(user).encode()));
    }

    let tmp = dir.join("snapshot.tmp");
    let final_path = dir.join(SNAPSHOT_NAME);
    {
        let mut f = File::create(&tmp).map_err(io_err)?;
        f.write_all(&buf).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
    }
    fs::rename(&tmp, &final_path).map_err(io_err)?;
    Ok(())
}

pub(super) fn err_table_missing(table: &str) -> MysqlError {
    table_not_found("yasql", table)
}
