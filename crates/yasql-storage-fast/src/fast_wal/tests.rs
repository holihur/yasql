use super::*;
use super::record::*;
use super::engine_core::*;

use yasql_storage_api::{IndexDef, Storage, StorageKind, TableSchema};
use yasql_core::types::{Column, DataType};
use yasql_storage_api::KvStorage;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wal-unit-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn schema() -> TableSchema {
    let mut id = Column::new("id", DataType::Int);
    id.primary_key = true;
    id.auto_increment = true;
    let mut code = Column::new("code", DataType::VarChar(16));
    code.unique = true;
    let mut sc = TableSchema::new("yasql.t", vec![id, code, Column::new("n", DataType::Int)]);
    sc.uniques.push(vec![1]);
    sc.indexes.push(IndexDef {
        name: "idx_t_n".to_string(),
        columns: vec![2],
        unique: false,
        prefixes: vec![None],
    });
    sc
}

#[test]
fn fast_wal_record_roundtrip_and_fast_path_variants() {
    let records = vec![
        WalRecord::Increment {
            table: "t".to_string(),
            key_cols: vec![0],
            key_values: vec![Value::Int(1)],
            changes: vec![(2, 3)],
        },
        WalRecord::Txn(vec![
            WalRecord::Insert {
                table: "t".to_string(),
                rows: vec![(10, vec![Value::Int(1), Value::Str("a".into()), Value::Int(0)])],
            },
            WalRecord::Update {
                table: "t".to_string(),
                changes: vec![(10, vec![(2, Value::Int(9))])],
            },
        ]),
        WalRecord::CreateView {
            name: "v".to_string(),
            columns: vec!["id".to_string()],
            query_sql: "SELECT id FROM t".to_string(),
        },
        WalRecord::CreateTrigger {
            name: "tr".to_string(),
            table: "t".to_string(),
            timing: "BEFORE".to_string(),
            event: "INSERT".to_string(),
            body_sql: "SET NEW.n = 1".to_string(),
        },
        WalRecord::CreateRoutine {
            name: "p1".to_string(),
            kind: "PROCEDURE".to_string(),
            params_sql: "()".to_string(),
            returns_sql: None,
            body_sql: "BEGIN END".to_string(),
        },
        WalRecord::CreateUser(UserDef {
            name: "u1".to_string(),
            host: "%".to_string(),
            password: "pw".to_string(),
            grants: vec![Grant {
                db: None,
                table: None,
                privileges: vec!["SELECT".to_string()],
                grant_option: false,
            }],
        }),
        WalRecord::SetGlobalIsolation { level: 2 },
    ];
    for rec in records {
        let encoded = rec.encode();
        let decoded = WalRecord::decode(&encoded).expect("decode");
        assert_eq!(decoded, rec);
    }
}

#[test]
fn fast_wal_reopen_replays_views_triggers_routines_and_isolation() {
    let dir = temp_dir("replay-meta");
    {
        let storage = FastWalStorage::open(&dir).expect("open");
        assert_eq!(storage.kind(), StorageKind::FastWal);
        assert!(!storage.has_views());
        storage.create_table(schema()).expect("create table");
        storage
            .insert_with_ids(
                "yasql.t",
                vec![(1, vec![Value::Int(1), Value::Str("a".into()), Value::Int(0)])],
            )
            .expect("insert");
        storage
            .update("yasql.t", &[(1, vec![(2, Value::Int(7))])])
            .expect("update");
        storage
            .create_view(ViewDef {
                name: "v".to_string(),
                columns: vec!["id".to_string()],
                query_sql: "SELECT id FROM t".to_string(),
            })
            .expect("create view");
        storage
            .create_trigger(TriggerDef {
                name: "tr".to_string(),
                table: "yasql.t".to_string(),
                timing: "BEFORE".to_string(),
                event: "INSERT".to_string(),
                body_sql: "SET NEW.n = 1".to_string(),
            })
            .expect("create trigger");
        storage
            .create_routine(RoutineDef {
                name: "p1".to_string(),
                kind: "PROCEDURE".to_string(),
                params_sql: "()".to_string(),
                returns_sql: None,
                body_sql: "BEGIN END".to_string(),
            })
            .expect("create routine");
        storage
            .create_user(UserDef {
                name: "u1".to_string(),
                host: "%".to_string(),
                password: "pw".to_string(),
                grants: vec![],
            })
            .expect("create user");
        storage
            .set_global_isolation(IsolationLevel::Serializable)
            .expect("set isolation");
        assert!(storage.has_views());
        assert!(storage.needs_implicit_txn("yasql.t"));
        // Drop without checkpoint so the replayed WAL is the only source.
        std::mem::forget(storage);
    }
    {
        let storage = FastWalStorage::open(&dir).expect("reopen");
        assert!(
            storage.has_views(),
            "replayed view must set has_views for autocommit readers"
        );
        assert_eq!(storage.list_views().len(), 1);
        assert_eq!(storage.get_view("v").expect("view").query_sql, "SELECT id FROM t");
        assert_eq!(storage.list_triggers().len(), 1);
        assert!(storage.has_triggers("yasql.t"));
        assert_eq!(storage.list_routines().len(), 1);
        assert_eq!(storage.get_user("u1").expect("user").password, "pw");
        assert_eq!(storage.global_isolation(), IsolationLevel::Serializable);
        let row = storage.get_row("yasql.t", 1).expect("get").expect("row");
        assert_eq!(row.values[2], Value::Int(7));
        storage.drop_view("v").expect("drop view");
        assert!(!storage.has_views());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fast_wal_checkpoint_empties_wal_and_survives_reopen() {
    let dir = temp_dir("checkpoint");
    let storage = FastWalStorage::open(&dir).expect("open");
    storage.create_table(schema()).expect("create table");
    storage
        .insert_with_ids(
            "yasql.t",
            vec![(1, vec![Value::Int(1), Value::Str("a".into()), Value::Int(3)])],
        )
        .expect("insert");
    assert!(storage.wal_len() > 0);
    storage.checkpoint().expect("checkpoint");
    assert_eq!(storage.wal_len(), 0);
    assert_eq!(fs::metadata(dir.join(WAL_NAME)).unwrap().len(), 0);
    drop(storage);
    let reopened = FastWalStorage::open(&dir).expect("reopen");
    let row = reopened.get_row("yasql.t", 1).expect("get").expect("row");
    assert_eq!(row.values[2], Value::Int(3));
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fast_wal_parallel_ack_queue_preserves_batch_barrier_and_fifo() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    let q = Arc::new(AckQueue::new());
    let mut workers = Vec::new();
    for _ in 0..3 {
        let qw = q.clone();
        workers.push(std::thread::spawn(move || {
            while let Some((cb, res)) = qw.pop_task() {
                cb(res);
                qw.complete_task();
            }
        }));
    }
    type TestEvent = (u32, u32, &'static str);
    let events: Arc<Mutex<Vec<TestEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let make_cb = |batch: u32, conn: u32| -> (AckFn, SqlResult<OkVal>) {
        let events = events.clone();
        let active = active.clone();
        let max_active = max_active.clone();
        let cb: AckFn = Box::new(move |_res| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            events.lock().unwrap().push((batch, conn, "start"));
            std::thread::sleep(std::time::Duration::from_millis(2));
            events.lock().unwrap().push((batch, conn, "end"));
            active.fetch_sub(1, Ordering::SeqCst);
        });
        (cb, Ok(OkVal::Unit))
    };
    let mut batch1 = Vec::new();
    let mut batch2 = Vec::new();
    for conn in 0..6 {
        batch1.push(make_cb(1, conn));
    }
    for conn in 0..6 {
        batch2.push(make_cb(2, conn));
    }
    q.push_callbacks(batch1);
    q.push_callbacks(batch2);
    q.flush();
    q.close();
    for h in workers {
        h.join().unwrap();
    }
    let evs = events.lock().unwrap().clone();
    assert!(max_active.load(Ordering::SeqCst) >= 2, "callbacks must run in parallel");
    let max_b1_end = evs
        .iter()
        .enumerate()
        .filter(|(_, e)| e.0 == 1 && e.2 == "end")
        .map(|(i, _)| i)
        .max()
        .unwrap();
    let min_b2_start = evs
        .iter()
        .enumerate()
        .filter(|(_, e)| e.0 == 2 && e.2 == "start")
        .map(|(i, _)| i)
        .min()
        .unwrap();
    assert!(
        max_b1_end < min_b2_start,
        "batch barrier must finish batch1 callbacks before batch2 starts"
    );
    for conn in 0..6 {
        let order: Vec<(u32, &'static str)> = evs
            .iter()
            .filter(|e| e.1 == conn)
            .map(|e| (e.0, e.2))
            .collect();
        assert_eq!(
            order,
            vec![(1, "start"), (1, "end"), (2, "start"), (2, "end")],
            "per-connection FIFO order across batches"
        );
    }
}


#[test]
fn fast_wal_gap_lock_and_read_view_pool_reopen_consistency() {
    let dir = temp_dir("gap-rv");
    {
        let storage = FastWalStorage::open(&dir).expect("open");
        storage.create_table(schema()).expect("create table");
        storage
            .insert_with_ids(
                "yasql.t",
                vec![(1, vec![Value::Int(1), Value::Str("a".into()), Value::Int(10)])],
            )
            .unwrap();
        let ts = storage.current_ts();
        let view = storage.open_read_view(ts);
        storage
            .lock_gap(
                1,
                "yasql.t",
                "col:0",
                GapBound::Included(KeyPart::Int(1)),
                GapBound::Included(KeyPart::Int(10)),
                DbLockMode::Exclusive,
                0,
            )
            .unwrap();
        assert_eq!(
            storage
                .lock_insert_intention(2, "yasql.t", "col:0", &KeyPart::Int(5), 0)
                .unwrap_err()
                .code,
            1205
        );
        storage
            .update("yasql.t", &[(1, vec![(2, Value::Int(11))])])
            .unwrap();
        assert_eq!(
            storage.scan_at("yasql.t", ts).unwrap()[0].values[2],
            Value::Int(10)
        );
        assert_eq!(
            storage.scan("yasql.t").unwrap()[0].values[2],
            Value::Int(11)
        );
        storage.release_locks(1);
        storage.release_locks(2);
        storage.close_read_view(view);
        assert_eq!(storage.active_read_view_count(), 0);
        std::mem::forget(storage);
    }
    let reopened = FastWalStorage::open(&dir).expect("reopen");
    assert_eq!(
        reopened.scan("yasql.t").unwrap()[0].values[2],
        Value::Int(11)
    );
    assert_eq!(reopened.active_read_view_count(), 0);
    let _ = fs::remove_dir_all(&dir);
}


#[test]
fn fast_wal_kv_storage_interface_conformance_and_replay() {
    let dir = temp_dir("kv-api");
    {
        let storage = FastWalStorage::open(&dir).expect("open");
        yasql_storage_api::kv::run_kv_conformance(&storage);
        let results = storage
            .kv_apply(&[
                yasql_storage_api::KvBatchOp::Put {
                    namespace: 0,
                    key: b"persist-a".to_vec(),
                    value: b"va".to_vec(),
                    expire_at_ms: Some(9_999_999),
                    condition: yasql_storage_api::KvCondition::Always,
                },
                yasql_storage_api::KvBatchOp::Put {
                    namespace: 0,
                    key: b"persist-b".to_vec(),
                    value: b"vb".to_vec(),
                    expire_at_ms: None,
                    condition: yasql_storage_api::KvCondition::Always,
                },
            ])
            .unwrap();
        assert_eq!(results, vec![true, true]);
        std::mem::forget(storage);
    }
    let reopened = FastWalStorage::open(&dir).expect("reopen");
    assert_eq!(
        reopened.kv_get(0, b"persist-a").unwrap(),
        Some(yasql_storage_api::KvEntry { value: b"va".to_vec(), expire_at_ms: Some(9_999_999) })
    );
    assert_eq!(
        reopened.kv_get(0, b"persist-b").unwrap(),
        Some(yasql_storage_api::KvEntry { value: b"vb".to_vec(), expire_at_ms: None })
    );
    assert!(reopened.kv_all(0).unwrap().iter().any(|r| r.key == b"persist-a"));
    std::mem::forget(reopened);
    let _ = fs::remove_dir_all(&dir);
}
