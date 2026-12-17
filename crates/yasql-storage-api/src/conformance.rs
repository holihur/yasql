//! Conformance suite shared by every [`Storage`] implementation.
//!
//! Any new backend (WAL, in-memory, future ones) must pass
//! [`run_conformance`] against a fresh, empty instance. It exercises the
//! contract stated on the trait: ordering, auto-increment reservation,
//! idempotent-ish updates on missing ids, error codes and statistics.

use super::{RowId, Storage, TableSchema};
use yasql_core::types::{Column, DataType, Value};

pub fn simple_schema(name: &str) -> TableSchema {
    let mut id = Column::new("id", DataType::Int);
    id.auto_increment = true;
    id.primary_key = true;
    id.nullable = false;
    TableSchema::new(
        name,
        vec![
            id,
            Column::new("name", DataType::VarChar(16)),
            Column::new("score", DataType::Double),
        ],
    )
}

/// Create table `t` with the standard schema if it does not exist yet.
pub fn seed_simple_table(s: &dyn Storage) {
    if s.schema("t").is_none() {
        s.create_table(simple_schema("t")).expect("create table t");
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.to_string())
}

#[allow(clippy::bool_assert_comparison)]
pub fn run_conformance(storage: &dyn Storage) {
    // -- schema ------------------------------------------------------------
    assert!(storage.list_tables().is_empty(), "expected an empty storage");
    assert!(storage.schema("t").is_none());

    storage.create_table(simple_schema("t")).expect("create t");

    let schema = storage.schema("t").expect("schema t");
    assert_eq!(schema.name, "t");
    assert_eq!(schema.columns.len(), 3);
    assert_eq!(schema.find_column("NAME"), Some(1), "case-insensitive lookup");
    assert_eq!(schema.auto_increment_column(), Some(0));
    assert_eq!(storage.list_tables().len(), 1);
    assert!(storage.schema("missing").is_none());

    assert_eq!(
        storage.create_table(simple_schema("t")).unwrap_err().code,
        1050,
        "duplicate table must be 1050"
    );

    // -- auto-increment reservation (before any explicit ids) --------------
    let ids = storage.allocate_auto_ids("t", 2).expect("allocate");
    assert_eq!(ids, vec![1, 2], "fresh counter starts at 1");

    // -- insert / scan -----------------------------------------------------
    let out = storage
        .insert(
            "t",
            vec![
                vec![Value::Int(1), s("alice"), Value::Double(9.5)],
                vec![Value::Int(2), s("bob"), Value::Null],
            ],
        )
        .expect("insert");
    assert_eq!(out.affected(), 2);
    assert_eq!(out.row_ids.len(), 2);
    assert!(out.row_ids[0] < out.row_ids[1], "ids ascend");

    let rows = storage.scan("t").expect("scan");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].values, vec![Value::Int(1), s("alice"), Value::Double(9.5)]);
    assert_eq!(rows[1].values, vec![Value::Int(2), s("bob"), Value::Null]);
    assert_eq!(rows[0].id, out.row_ids[0], "scan keeps row identity");

    // an explicit, larger value pushes the counter forward
    storage
        .insert("t", vec![vec![Value::Int(100), s("x"), Value::Null]])
        .expect("insert explicit id");
    assert_eq!(
        storage.allocate_auto_ids("t", 1).expect("allocate"),
        vec![101],
        "explicit ids advance the counter"
    );

    // -- update / delete ---------------------------------------------------
    let first_id = out.row_ids[0];
    let changed = storage
        .update("t", &[(first_id, vec![(1, s("ALICE"))])])
        .expect("update");
    assert_eq!(changed, 1);
    let row = storage
        .scan("t")
        .unwrap()
        .into_iter()
        .find(|r| r.id == first_id)
        .expect("row still there");
    assert_eq!(row.values[1], s("ALICE"));
    assert_eq!(row.values[0], Value::Int(1), "other columns untouched");

    assert_eq!(
        storage.update("t", &[(9_999, vec![(1, s("nobody"))])]).unwrap(),
        0,
        "unknown row ids are skipped"
    );
    assert_eq!(storage.update("missing", &[]).unwrap_err().code, 1146);

    let deleted = storage.delete("t", &[first_id]).expect("delete");
    assert_eq!(deleted, 1);
    assert_eq!(
        storage.delete("t", &[first_id]).unwrap(),
        0,
        "double delete is a no-op"
    );
    assert_eq!(storage.scan("t").unwrap().len(), 2);
    assert_eq!(storage.delete("missing", &[]).unwrap_err().code, 1146);

    // -- truncate ----------------------------------------------------------
    storage.truncate("t").expect("truncate");
    assert!(storage.scan("t").unwrap().is_empty());
    assert_eq!(
        storage.allocate_auto_ids("t", 1).expect("allocate"),
        vec![1],
        "truncate resets the auto counter"
    );
    assert_eq!(storage.truncate("missing").unwrap_err().code, 1146);

    // -- error codes for missing tables ------------------------------------
    assert_eq!(storage.scan("missing").unwrap_err().code, 1146);
    assert_eq!(
        storage.insert("missing", vec![vec![]]).unwrap_err().code,
        1146
    );
    assert_eq!(storage.allocate_auto_ids("missing", 1).unwrap_err().code, 1146);

    // -- stats -------------------------------------------------------------
    let stats = storage.stats();
    assert!(stats.iter().any(|(k, _)| k == "tables"), "stats has tables");

    // -- drop --------------------------------------------------------------
    storage.drop_table("t").expect("drop t");
    assert!(storage.schema("t").is_none());
    assert!(storage.list_tables().is_empty());
    assert_eq!(storage.drop_table("t").unwrap_err().code, 1051);
}

/// Convenience for tests that need a table plus a couple of rows.
pub fn seed_rows(storage: &dyn Storage) -> Vec<RowId> {
    seed_simple_table(storage);
    storage.insert(
        "t",
        vec![
            vec![Value::Int(1), s("alice"), Value::Double(9.5)],
            vec![Value::Int(2), s("bob"), Value::Double(7.0)],
            vec![Value::Int(3), s("carol"), Value::Null],
        ],
    )
    .expect("seed rows")
    .row_ids
}
