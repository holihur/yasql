use super::*;
use crate::fast_wal::WalRecord;
use yasql_storage_api::IndexDef;
use yasql_core::types::Column;

fn int(n: i64) -> Value {
    Value::Int(n)
}

fn schema() -> TableSchema {
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    let mut sc = TableSchema::new(
        "t",
        vec![id, Column::new("w", DataType::Int), Column::new("v", DataType::VarChar(16))],
    );
    sc.indexes.push(IndexDef {
        name: "idx_t_w".to_string(),
        columns: vec![1],
        unique: false,
        prefixes: vec![None],
    });
    sc.uniques.push(vec![2]);
    sc
}

#[test]
fn fast_state_topk_mvcc_versions_and_gc() {
    let mut s = FastState::new();
    s.create_table(schema()).unwrap();
    let rows = (1..=6)
        .map(|i| (i as RowId, vec![int(i), int(i % 2), Value::Str(format!("r{}", i))]))
        .collect();
    s.insert_with_ids_unchecked("t", rows).unwrap();
    let ts = s.current_ts();
    let top = s
        .index_eq_topk_by_col_at("t", &[1], &[int(0)], ts, 0, true, 2)
        .expect("topk");
    let ids: Vec<RowId> = top.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![6, 4]);

    let snap = s.current_ts();
    s.register_snapshot(snap);
    s.update("t", &[(2, vec![(1, int(1)), (2, Value::Str("changed".into()))])])
        .unwrap();
    assert_eq!(s.row_by_id_at("t", 2, snap).unwrap().values[2], Value::Str("r2".into()));
    assert_eq!(s.row_by_id("t", 2).unwrap().values[2], Value::Str("changed".into()));
    let after = s
        .index_eq_topk_by_col_at("t", &[1], &[int(0)], s.current_ts(), 0, true, 1)
        .unwrap();
    assert_eq!(after.iter().map(|r| r.id).collect::<Vec<_>>(), vec![6]);
    s.delete("t", &[3]).unwrap();
    assert!(s.row_by_id("t", 3).is_none());
    s.gc();
    assert_eq!(s.row_by_id_at("t", 2, snap).unwrap().values[2], Value::Str("r2".into()));
    s.unregister_snapshot(snap);
    s.gc();
    assert_eq!(s.row_by_id("t", 2).unwrap().values[2], Value::Str("changed".into()));
}

#[test]
fn fast_state_batch_validation_and_schema_objects() {
    let mut s = FastState::new();
    s.create_table(schema()).unwrap();
    let dup = WalRecord::Insert {
        table: "t".to_string(),
        rows: vec![
            (1, vec![int(1), int(0), Value::Str("a".into())]),
            (2, vec![int(1), int(0), Value::Str("b".into())]),
        ],
    };
    let err = s.validate_batch(&[dup]).unwrap_err();
    assert_eq!(err.code, 1062);
    // In-batch unique constraint conflicts (code unique) also fail validation.
    let dup_code = WalRecord::Insert {
        table: "t".to_string(),
        rows: vec![
            (1, vec![int(1), int(0), Value::Str("same".into())]),
            (2, vec![int(2), int(0), Value::Str("same".into())]),
        ],
    };
    assert_eq!(s.validate_batch(&[dup_code]).unwrap_err().code, 1062);
    s.insert_with_ids_unchecked(
        "t",
        vec![(1, vec![int(1), int(0), Value::Str("a".into())])],
    )
    .unwrap();
    let inc = WalRecord::Increment {
        table: "t".to_string(),
        key_cols: vec![0],
        key_values: vec![int(1)],
        changes: vec![(1, 5)],
    };
    s.validate_batch(std::slice::from_ref(&inc)).unwrap();
    s.apply_txn_ops(&[inc]).unwrap();
    assert_eq!(s.row_by_id("t", 1).unwrap().values[1], int(5));
    s.create_view(ViewDef {
        name: "v".to_string(),
        columns: vec![],
        query_sql: "SELECT * FROM t".to_string(),
    })
    .unwrap();
    s.create_trigger(TriggerDef {
        name: "tr".to_string(),
        table: "t".to_string(),
        timing: "BEFORE".to_string(),
        event: "INSERT".to_string(),
        body_sql: "SET NEW.w = 1".to_string(),
    })
    .unwrap();
    s.create_routine(RoutineDef {
        name: "p".to_string(),
        kind: "PROCEDURE".to_string(),
        params_sql: "()".to_string(),
        returns_sql: None,
        body_sql: "BEGIN END".to_string(),
    })
    .unwrap();
    assert!(s.needs_implicit_txn("t"));
    assert_eq!(s.list_views().len(), 1);
    assert_eq!(s.triggers_for_table("t").len(), 1);
    assert_eq!(s.list_routines().len(), 1);
}

#[test]
fn fast_state_visit_helpers_preserve_topk_unique_and_propagate_errors() {
    let mut s = FastState::new();
    s.create_table(schema()).unwrap();
    let rows = (1..=6)
        .map(|i| (i as RowId, vec![int(i), int(i % 2), Value::Str(format!("r{}", i))]))
        .collect();
    s.insert_with_ids_unchecked("t", rows).unwrap();
    let ts = s.current_ts();
    let mut topk = Vec::new();
    let res = s.visit_index_eq_topk_by_col_at(
        "t",
        &[1],
        &[int(0)],
        ts,
        0,
        true,
        2,
        &mut |vals| {
            topk.push(vals[0].clone());
            Ok(())
        },
    );
    assert!(matches!(res, Some(Ok(()))));
    assert_eq!(topk, vec![int(6), int(4)]);

    let mut unique = None;
    let res = s.visit_unique_row_at("t", &[0], &[int(2)], ts, &mut |vals| {
        unique = Some(vals[2].clone());
        Ok(())
    });
    assert!(matches!(res, Some(Ok(()))));
    assert_eq!(unique, Some(Value::Str("r2".into())));

    s.update("t", &[(2, vec![(1, int(1)), (2, Value::Str("changed".into()))])])
        .unwrap();
    let mut changed = None;
    let res = s.visit_unique_row_at("t", &[0], &[int(2)], s.current_ts(), &mut |vals| {
        changed = Some(vals[2].clone());
        Ok(())
    });
    assert!(matches!(res, Some(Ok(()))));
    assert_eq!(changed, Some(Value::Str("changed".into())));

    let res = s.visit_index_eq_topk_by_col_at(
        "t",
        &[1],
        &[int(0)],
        s.current_ts(),
        0,
        true,
        2,
        &mut |_| Err(std::io::Error::other("boom")),
    );
    assert!(matches!(res, Some(Err(_))), "visitor I/O error must propagate");
}


#[test]
fn fast_read_view_pool_prunes_unneeded_intermediate_versions() {
    let mut s = FastState::new();
    s.create_table(schema()).unwrap();
    s.insert("t", vec![vec![int(1), int(0), Value::Str("v0".into())]]).unwrap();
    let v1 = s.current_ts();
    s.register_snapshot(v1);
    s.update("t", &[(1, vec![(1, int(1)), (2, Value::Str("v1".into()))])]).unwrap();
    let v2 = s.current_ts();
    s.update("t", &[(1, vec![(1, int(2)), (2, Value::Str("v2".into()))])]).unwrap();
    let v3 = s.current_ts();
    assert!(v3 > v2 && v2 > v1);
    s.register_snapshot(v2);
    s.unregister_snapshot(v2);
    let vers = s.tables.get("t").unwrap().rows.get(&1).unwrap();
    assert_eq!(vers.old.len() + 1, 2, "expected only v1 and latest v3");
    assert_eq!(s.scan_at("t", v1).unwrap()[0].values[2], Value::Str("v0".into()));
    assert_eq!(s.scan("t").unwrap()[0].values[2], Value::Str("v2".into()));
    s.unregister_snapshot(v1);
    let vers = s.tables.get("t").unwrap().rows.get(&1).unwrap();
    assert_eq!(vers.old.len() + 1, 1, "after last view closes only latest remains");

    let rid = s
        .insert("t", vec![vec![int(2), int(0), Value::Str("w0".into())]])
        .unwrap()
        .row_ids[0];
    let t1 = s.current_ts();
    let id1 = s.open_read_view(t1);
    s.update("t", &[(rid, vec![(1, int(1)), (2, Value::Str("w1".into()))])]).unwrap();
    let t2 = s.current_ts();
    let id2 = s.open_read_view(t2);
    s.update("t", &[(rid, vec![(1, int(2)), (2, Value::Str("w2".into()))])]).unwrap();
    let t3 = s.current_ts();
    assert_eq!(s.active_read_views(), 2);
    s.gc();
    let vers = s.tables.get("t").unwrap().rows.get(&rid).unwrap();
    assert_eq!(vers.old.len() + 1, 3);
    assert_eq!(s.row_by_id_at("t", rid, t1).unwrap().values[2], Value::Str("w0".into()));
    assert_eq!(s.row_by_id_at("t", rid, t2).unwrap().values[2], Value::Str("w1".into()));
    assert_eq!(s.row_by_id_at("t", rid, t3).unwrap().values[2], Value::Str("w2".into()));
    s.close_read_view(id1);
    assert_eq!(s.active_read_views(), 1);
    let vers = s.tables.get("t").unwrap().rows.get(&rid).unwrap();
    let mut ts_keep = vec![vers.latest_ts];
    ts_keep.extend(vers.old.iter().map(|(ts, _)| *ts));
    assert_eq!(ts_keep, vec![t3, t2]);
    assert_eq!(s.row_by_id_at("t", rid, t2).unwrap().values[2], Value::Str("w1".into()));
    s.close_read_view(id2);
    assert_eq!(s.active_read_views(), 0);
    assert_eq!(s.tables.get("t").unwrap().rows.get(&rid).unwrap().old.len(), 0);
}
