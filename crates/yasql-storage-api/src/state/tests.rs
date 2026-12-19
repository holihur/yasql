use super::*;
use yasql_core::types::{Column, DataType};

fn schema() -> TableSchema {
    let mut id = Column::new("id", DataType::Int);
    id.auto_increment = true;
    TableSchema::new("t", vec![id, Column::new("name", DataType::VarChar(8))])
}

fn state() -> State {
    let mut s = State::new();
    s.create_table(schema()).unwrap();
    s
}

fn int(n: i64) -> Value {
    Value::Int(n)
}

#[test]
fn insert_assigns_ids_and_advances_counters() {
    let mut s = state();
    let out = s
        .insert("t", vec![vec![Value::Int(5), Value::Str("a".into())]])
        .unwrap();
    assert_eq!(out.row_ids, vec![1]);
    assert_eq!(s.next_row_id("t"), Some(2));
    assert_eq!(s.allocate_auto_ids("t", 1).unwrap(), vec![6]);
}

#[test]
fn insert_with_ids_is_idempotent() {
    let mut s = state();
    let rows = vec![
        (10u64, vec![Value::Int(1), Value::Str("a".into())]),
        (11u64, vec![Value::Int(2), Value::Str("b".into())]),
    ];
    s.insert_with_ids_unchecked("t", rows.clone()).unwrap();
    let first = s.scan("t").unwrap();
    s.insert_with_ids_unchecked("t", rows).unwrap();
    let second = s.scan("t").unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 2, "replay must not duplicate rows");
    assert_eq!(s.next_row_id("t"), Some(12));
}

#[test]
fn counters_survive_replay_sequence() {
    let mut s = state();
    s.allocate_auto_ids("t", 2).unwrap();
    s.insert_with_ids_unchecked("t", vec![(1, vec![Value::Int(1), Value::Null])])
        .unwrap();
    s.set_auto_after("t", 1, 2).unwrap();
    assert_eq!(s.allocate_auto_ids("t", 1).unwrap(), vec![3]);
}

#[test]
fn missing_table_errors() {
    let mut s = State::new();
    assert_eq!(s.scan("nope").unwrap_err().code, 1146);
    assert_eq!(s.update("nope", &[]).unwrap_err().code, 1146);
    assert_eq!(s.delete("nope", &[]).unwrap_err().code, 1146);
    assert_eq!(s.truncate("nope").unwrap_err().code, 1146);
    assert_eq!(s.drop_table("nope").unwrap_err().code, 1051);
    assert_eq!(s.allocate_auto_ids("nope", 1).unwrap_err().code, 1146);
    assert_eq!(s.set_auto_after("nope", 1, 1).unwrap_err().code, 1146);
    assert_eq!(s.insert("nope", vec![]).unwrap_err().code, 1146);
    assert!(!s.has_table("nope"));
}

#[test]
fn unique_index_tracks_mutations() {
    let mut s = State::new();
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    s.create_table(TableSchema::new("u", vec![id])).unwrap();
    let cols = vec![0usize];

    s.insert("u", vec![vec![int(1)], vec![int(2)]]).unwrap();
    assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), Some(2));
    assert_eq!(s.lookup_unique("u", &cols, &[int(9)]), None);
    assert_eq!(s.lookup_unique("u", &cols, &[Value::Null]), None);

    // update moves the index entry
    s.update("u", &[(1, vec![(0, int(7))])]).unwrap();
    assert_eq!(s.lookup_unique("u", &cols, &[int(1)]), None);
    assert_eq!(s.lookup_unique("u", &cols, &[int(7)]), Some(1));

    // delete removes it
    s.delete("u", &[2]).unwrap();
    assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), None);

    // truncate clears everything
    s.truncate("u").unwrap();
    assert_eq!(s.lookup_unique("u", &cols, &[int(7)]), None);
}

#[test]
fn validate_batch_matches_sequential_application() {
    use crate::record::WalRecord;

    fn schema(name: &str) -> TableSchema {
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        id.nullable = false;
        let mut code = Column::new("code", DataType::VarChar(8));
        code.unique = true;
        TableSchema::new(name, vec![id, code]).with_uniques(vec![vec![1]])
    }

    // deterministic LCG
    let mut seed = 0x5eed_u64;
    let mut rnd = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) % n
    };

    let mut state = State::new();
    state.create_table(schema("t")).unwrap();

    for round in 0..300 {
        let mut batch: Vec<WalRecord> = Vec::new();
        let n = 1 + rnd(5);
        for _ in 0..n {
            let table = if rnd(2) == 0 { "t" } else { "u" };
            let rec = match rnd(8) {
                0 => WalRecord::CreateTable(schema(table)),
                1 => WalRecord::DropTable(table.to_string()),
                2 => WalRecord::Truncate(table.to_string()),
                3 | 4 => {
                    let rows = (0..1 + rnd(3))
                        .map(|_| {
                            let id = rnd(6) as i64;
                            let code = if rnd(3) == 0 {
                                Value::Null
                            } else {
                                Value::Str(format!("c{}", rnd(4)))
                            };
                            (id as RowId, vec![Value::Int(id), code])
                        })
                        .collect();
                    WalRecord::Insert { table: table.to_string(), rows }
                }
                5 => WalRecord::Update {
                    table: table.to_string(),
                    changes: vec![(
                        rnd(6) as RowId,
                        vec![(1, Value::Str(format!("c{}", rnd(4))))],
                    )],
                },
                6 => WalRecord::Delete {
                    table: table.to_string(),
                    ids: vec![rnd(6) as RowId],
                },
                _ => WalRecord::AllocateIds {
                    table: table.to_string(),
                    first: 1,
                    count: 1,
                },
            };
            batch.push(rec);
        }

        // reference: apply one by one on a clone
        let mut scratch = state.clone();
        let mut seq_err: Option<u16> = None;
        for rec in &batch {
            let r = match rec {
                WalRecord::CreateTable(sc) => {
                    if scratch.has_table(&sc.name) {
                        Err(MysqlError::new(1050, "42S01", "exists"))
                    } else {
                        scratch.create_table(sc.clone())
                    }
                }
                WalRecord::DropTable(name) => scratch.drop_table(name),
                WalRecord::Truncate(name) => scratch.truncate(name),
                WalRecord::Insert { table, rows } => {
                    scratch.insert_with_ids(table, rows.clone()).map(|_| ())
                }
                WalRecord::Update { table, changes } => {
                    scratch.update(table, changes).map(|_| ())
                }
                WalRecord::Delete { table, ids } => scratch.delete(table, ids).map(|_| ()),
                WalRecord::AllocateIds { table, first, count } => {
                    scratch.set_auto_after(table, *first, *count)
                }
                _ => Ok(()),
            };
            if let Err(e) = r {
                seq_err = Some(e.code);
                break;
            }
        }

        let batch_err = state.validate_batch(&batch).err().map(|e| e.code);
        assert_eq!(
            batch_err, seq_err,
            "round {}: batch validation differs from sequential application\n{:?}",
            round, batch
        );

        // advance the live state with the batch (sequentially, so it is a
        // valid reference state for the next round); ignore errors exactly
        // like the applier would never have accepted them
        if seq_err.is_none() {
            state = scratch;
        }
    }
}

#[test]
fn mvcc_snapshot_reads_and_gc() {
    let mut s = State::new();
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    s.create_table(TableSchema::new(
        "u",
        vec![id, Column::new("v", DataType::Int)],
    ))
    .unwrap();
    let cols = vec![0usize];

    s.insert("u", vec![vec![int(1), int(10)]]).unwrap();
    let ts1 = s.current_ts();
    s.register_snapshot(ts1);

    s.insert("u", vec![vec![int(2), int(20)]]).unwrap();
    s.update("u", &[(1, vec![(1, int(99))])]).unwrap();

    // the old snapshot still sees the original row, not the new insert
    let old = s.scan_at("u", ts1).unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].values[1], int(10));
    assert_eq!(s.lookup_unique_at("u", &cols, &[int(1)], ts1), Some(1));
    assert_eq!(s.lookup_unique_at("u", &cols, &[int(2)], ts1), None);
    assert_eq!(s.lookup_range_at("u", 0, None, None, ts1).unwrap(), vec![1]);

    // latest sees both rows and the updated value
    let latest = s.scan("u").unwrap();
    assert_eq!(latest.len(), 2);
    assert_eq!(latest[0].values[1], int(99));
    assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), Some(2));
    assert_eq!(
        s.lookup_range("u", 0, None, None).unwrap(),
        vec![1, 2]
    );

    // GC keeps the version visible to the active snapshot
    s.gc();
    assert_eq!(s.scan_at("u", ts1).unwrap()[0].values[1], int(10));
    assert_eq!(s.lookup_unique_at("u", &cols, &[int(1)], ts1), Some(1));

    // after release, old versions are pruned
    s.unregister_snapshot(ts1);
    assert_eq!(s.scan("u").unwrap()[0].values[1], int(99));
}

#[test]
fn update_checked_rejects_stale_snapshot() {
    let mut s = State::new();
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    s.create_table(TableSchema::new(
        "ctr",
        vec![id, Column::new("n", DataType::Int)],
    ))
    .unwrap();
    s.insert("ctr", vec![vec![int(1), int(0)]]).unwrap();
    let snap = s.current_ts();
    // another writer commits an update after snap was taken
    s.update("ctr", &[(1, vec![(1, int(1))])]).unwrap();
    // a stale writer must be rejected with 1213
    let err = s
        .update_checked("ctr", &[(1, vec![(1, int(1))])], snap)
        .unwrap_err();
    assert_eq!(err.code, 1213);
    // a fresh snapshot succeeds
    let snap2 = s.current_ts();
    assert_eq!(
        s.update_checked("ctr", &[(1, vec![(1, int(2))])], snap2)
            .unwrap(),
        1
    );
}

#[test]
fn duplicate_keys_are_rejected() {
    let mut s = State::new();
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    s.create_table(TableSchema::new("u", vec![id])).unwrap();
    s.insert("u", vec![vec![int(1)]]).unwrap();
    assert_eq!(s.insert("u", vec![vec![int(1)]]).unwrap_err().code, 1062);
    assert_eq!(
        s.update("u", &[(1, vec![(0, int(1))])]).unwrap(),
        1,
        "self-assignment is not a conflict"
    );
}


#[test]
fn read_view_pool_prunes_unneeded_intermediate_versions() {
    let mut s = State::new();
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    s.create_table(TableSchema::new(
        "rv",
        vec![id, Column::new("v", DataType::Int)],
    ))
    .unwrap();
    s.insert("rv", vec![vec![int(1), int(0)]]).unwrap();
    let v1 = s.current_ts();
    s.register_snapshot(v1);
    s.update("rv", &[(1, vec![(1, int(1))])]).unwrap();
    let v2 = s.current_ts();
    s.update("rv", &[(1, vec![(1, int(2))])]).unwrap();
    let v3 = s.current_ts();
    assert!(v3 > v2 && v2 > v1);
    // A short-lived read view at v2 registers and releases; its intermediate
    // version must be reclaimed while v1 remains serviceable.
    s.register_snapshot(v2);
    s.unregister_snapshot(v2);
    let hist = s.tables.get("rv").unwrap().rows.get(&1).unwrap();
    assert_eq!(hist.len(), 2, "expected only v1 and latest v3, got {:?}", hist.keys().collect::<Vec<_>>());
    assert_eq!(s.scan_at("rv", v1).unwrap()[0].values[1], int(0));
    assert_eq!(s.scan("rv").unwrap()[0].values[1], int(2));
    s.unregister_snapshot(v1);
    let hist = s.tables.get("rv").unwrap().rows.get(&1).unwrap();
    assert_eq!(hist.len(), 1, "after last view closes only latest remains");
    assert_eq!(hist.keys().next().copied(), Some(v3));

    // Id-based read-view pool: each live view keeps exactly the versions it
    // can observe; releasing one view reclaims only versions it needed.
    s.create_table(TableSchema::new(
        "rv2",
        vec![
            {
                let mut c = Column::new("id", DataType::Int);
                c.primary_key = true;
                c
            },
            Column::new("v", DataType::Int),
        ],
    ))
    .unwrap();
    s.insert("rv2", vec![vec![int(1), int(0)]]).unwrap();
    let t1 = s.current_ts();
    let id1 = s.open_read_view(t1);
    s.update("rv2", &[(1, vec![(1, int(1))])]).unwrap();
    let t2 = s.current_ts();
    let id2 = s.open_read_view(t2);
    s.update("rv2", &[(1, vec![(1, int(2))])]).unwrap();
    let t3 = s.current_ts();
    assert_eq!(s.active_read_views(), 2);
    s.gc();
    assert_eq!(s.tables.get("rv2").unwrap().rows.get(&1).unwrap().len(), 3);
    assert_eq!(s.scan_at("rv2", t1).unwrap()[0].values[1], int(0));
    assert_eq!(s.scan_at("rv2", t2).unwrap()[0].values[1], int(1));
    assert_eq!(s.scan_at("rv2", t3).unwrap()[0].values[1], int(2));
    s.close_read_view(id1);
    assert_eq!(s.active_read_views(), 1);
    let keys: Vec<Ts> = s.tables.get("rv2").unwrap().rows.get(&1).unwrap().keys().copied().collect();
    assert_eq!(keys, vec![t2, t3]);
    assert_eq!(s.scan_at("rv2", t2).unwrap()[0].values[1], int(1));
    s.close_read_view(id2);
    assert_eq!(s.active_read_views(), 0);
    assert_eq!(s.tables.get("rv2").unwrap().rows.get(&1).unwrap().len(), 1);
}
