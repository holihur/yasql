use super::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use yasql_storage_api::{
    DbLockMode, GapBound, KeyPart, RowId, Storage, TableSchema,
};
use yasql_storage_api::record::{frame, parse_frames, crc32, WalRecord};
use yasql_core::types::Value;

use std::sync::atomic::{AtomicU64, Ordering};

use yasql_storage_api::record::KIND_DROP;
use yasql_core::types::{Column, DataType};
use yasql_storage_api::KvStorage;


static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "yasql-wal-{}-{}-{}",
            std::process::id(),
            n,
            tag
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open(dir: &TempDir) -> WalStorage {
    WalStorage::open(&dir.path).expect("open wal storage")
}

#[test]
fn crc32_known_vector() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
    assert_ne!(crc32(b"a"), crc32(b"b"));
}

#[test]
fn record_codec_roundtrip() {
    let mut id = Column::new("id", DataType::Int);
    id.auto_increment = true;
    id.primary_key = true;
    id.nullable = false;
    let schema = TableSchema::new(
        "t",
        vec![
            id,
            Column::new("name", DataType::VarChar(32)),
            Column::new("score", DataType::Double),
            Column::new("note", DataType::Text),
        ],
    );
    let mut big = Column::new("b", DataType::BigInt);
    big.default = Some(Value::Int(-7));
    let mut schema2 = schema.clone();
    schema2.columns.push(big);

    let records = vec![
        WalRecord::CreateTable(schema),
        WalRecord::CreateTable(schema2),
        WalRecord::DropTable("t".into()),
        WalRecord::Truncate("t".into()),
        WalRecord::Insert {
            table: "t".into(),
            rows: vec![
                (1, vec![Value::Int(5), Value::Null, Value::Double(1.25), Value::Str("x".into())]),
                (2, vec![Value::Int(-5), Value::Str("a'b".into()), Value::Null, Value::Str("".into())]),
            ],
        },
        WalRecord::Update {
            table: "t".into(),
            changes: vec![(1, vec![(1, Value::Str("new".into())), (2, Value::Double(9.5))])],
        },
        WalRecord::Delete {
            table: "t".into(),
            ids: vec![1, 2, 3],
        },
        WalRecord::AllocateIds {
            table: "t".into(),
            first: 42,
            count: 7,
        },
    ];

    for rec in records {
        let encoded = rec.encode();
        let decoded = WalRecord::decode(&encoded).expect("decode");
        assert_eq!(decoded, rec, "roundtrip for {:?}", rec);
    }
}

#[test]
fn decode_rejects_garbage() {
    assert!(WalRecord::decode(&[]).is_err());
    assert!(WalRecord::decode(&[99]).is_err());
    assert!(WalRecord::decode(&[KIND_DROP, 0, 0]).is_err());
    // trailing bytes are rejected so frame boundaries stay trustworthy
    let mut ok = WalRecord::DropTable("t".into()).encode();
    ok.push(0);
    assert!(WalRecord::decode(&ok).is_err());
}

#[test]
fn frames_detect_torn_tail() {
    let good = frame(&WalRecord::DropTable("t".into()).encode());
    let (_, len) = parse_frames(&good);
    assert_eq!(len, good.len());

    // truncate in the middle of the payload
    let (records, len2) = parse_frames(&good[..good.len() - 2]);
    assert!(records.is_empty());
    assert_eq!(len2, 0);

    // flip a byte: CRC must reject it
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xff;
    let (records, len3) = parse_frames(&bad);
    assert!(records.is_empty());
    assert_eq!(len3, 0);
}

#[test]
fn conformance() {
    let dir = TempDir::new("conformance");
    let storage = open(&dir);
    yasql_storage_api::conformance::run_conformance(&storage);
}

#[test]
fn data_survives_unclean_shutdown() {
    let dir = TempDir::new("crash");
    {
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage
            .insert(
                "t",
                vec![
                    vec![Value::Int(1), Value::Str("alice".into()), Value::Double(9.5)],
                    vec![Value::Int(2), Value::Str("bob".into()), Value::Null],
                ],
            )
            .unwrap();
        // simulate `kill -9`: skip Drop/checkpoint entirely
        std::mem::forget(storage);
    }

    let reopened = open(&dir);
    let rows = reopened.scan("t").expect("table survived");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].values[1], Value::Str("alice".into()));
    assert_eq!(rows[1].values[2], Value::Null);
    assert_eq!(reopened.list_tables().len(), 1);
    assert!(dir.path.join(WAL_NAME).exists());
}

#[test]
fn torn_tail_is_truncated_and_recovered() {
    let dir = TempDir::new("torn");
    {
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage
            .insert("t", vec![vec![Value::Int(7), Value::Str("seven".into()), Value::Null]])
            .unwrap();
        std::mem::forget(storage);
    }

    let wal_path = dir.path.join(WAL_NAME);
    let before = fs::metadata(&wal_path).unwrap().len();
    // append a half-written record, as a crash mid-write would leave
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        let mut partial = frame(&WalRecord::DropTable("t".into()).encode());
        partial.truncate(partial.len() - 3);
        f.write_all(&partial).unwrap();
        f.sync_all().unwrap();
    }
    assert!(fs::metadata(&wal_path).unwrap().len() > before);

    let reopened = open(&dir);
    assert_eq!(reopened.scan("t").unwrap().len(), 1, "row survived the torn tail");
    assert!(
        fs::metadata(&wal_path).unwrap().len() <= before,
        "torn tail must be truncated"
    );
    // and the table was not dropped by the partial record
    assert!(reopened.schema("t").is_some());
}

#[test]
fn garbage_tail_does_not_break_startup() {
    let dir = TempDir::new("garbage");
    {
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        std::mem::forget(storage);
    }
    {
        let mut f = OpenOptions::new().append(true).open(dir.path.join(WAL_NAME)).unwrap();
        f.write_all(&[0xff; 64]).unwrap();
        f.sync_all().unwrap();
    }
    let reopened = open(&dir);
    assert_eq!(reopened.scan("t").unwrap().len(), 1);
}

#[test]
fn checkpoint_compacts_the_log() {
    let dir = TempDir::new("checkpoint");
    let storage = open(&dir);
    yasql_storage_api::conformance::seed_simple_table(&storage);
    storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
    assert!(storage.wal_len() > 0);
    storage.checkpoint().unwrap();
    assert_eq!(storage.wal_len(), 0);
    assert!(dir.path.join(SNAPSHOT_NAME).exists());
    drop(storage);

    let reopened = open(&dir);
    assert_eq!(reopened.scan("t").unwrap().len(), 1);
    assert_eq!(reopened.wal_len(), 0, "checkpoint on drop leaves an empty log");
}

#[test]
fn auto_increment_survives_restart() {
    let dir = TempDir::new("autoinc");
    {
        let storage = open(&dir);
        storage
            .create_table(yasql_storage_api::conformance::simple_schema("t"))
            .unwrap();
        let ids = storage.allocate_auto_ids("t", 3).unwrap();
        assert_eq!(ids, vec![1, 2, 3]);
        std::mem::forget(storage);
    }
    let reopened = open(&dir);
    assert_eq!(reopened.allocate_auto_ids("t", 1).unwrap(), vec![4]);
}

#[test]
fn replay_is_idempotent() {
    let dir = TempDir::new("idem");
    {
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        storage.update("t", &[(1, vec![(1, Value::Str("x".into()))])]).unwrap();
        storage.delete("t", &[1]).unwrap();
        std::mem::forget(storage);
    }
    // replaying the same log onto the same base state must be stable
    let snapshot = |dir: &TempDir| -> Vec<(RowId, Vec<Value>)> {
        let s = open(dir);
        let rows = s.scan("t").unwrap();
        std::mem::forget(s);
        rows.into_iter().map(|r| (r.id, r.values)).collect()
    };
    assert_eq!(snapshot(&dir), snapshot(&dir));
}

#[test]
fn auto_counter_replay_is_deterministic() {
    // the same log replayed into two independent directories must yield the
    // same next auto-increment value
    let a = TempDir::new("det-a");
    let b = TempDir::new("det-b");
    {
        let s = open(&a);
        s.create_table(yasql_storage_api::conformance::simple_schema("t")).unwrap();
        s.insert(
            "t",
            vec![
                vec![Value::Null, Value::Str("a".into()), Value::Null],
                vec![Value::Null, Value::Str("b".into()), Value::Null],
            ],
        )
        .unwrap();
        std::mem::forget(s);
    }
    fs::copy(a.path.join(WAL_NAME), b.path.join(WAL_NAME)).unwrap();

    let sa = open(&a);
    let sb = open(&b);
    assert_eq!(
        sa.allocate_auto_ids("t", 1).unwrap(),
        sb.allocate_auto_ids("t", 1).unwrap(),
        "auto-increment replay must be deterministic"
    );
}

#[test]
fn unique_constraints_survive_restart() {
    let dir = TempDir::new("unique");
    {
        let s = open(&dir);
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        id.nullable = false;
        let mut email = Column::new("email", DataType::VarChar(32));
        email.unique = true;
        s.create_table(
            TableSchema::new("u", vec![id, email]).with_uniques(vec![vec![1]]),
        )
        .unwrap();
        s.insert("u", vec![vec![Value::Int(1), Value::Str("a".into())]])
            .unwrap();
        std::mem::forget(s);
    }
    let s = open(&dir);
    let schema = s.schema("u").expect("schema survived");
    assert_eq!(schema.uniques, vec![vec![1]]);
    assert!(schema.columns[0].primary_key);
    assert!(schema.columns[1].unique);
    // enforcement works after recovery, including the primary key
    assert_eq!(
        s.insert("u", vec![vec![Value::Int(2), Value::Str("a".into())]])
            .unwrap_err()
            .code,
        1062
    );
    assert_eq!(
        s.insert("u", vec![vec![Value::Int(1), Value::Str("b".into())]])
            .unwrap_err()
            .code,
        1062
    );
}

#[test]
fn stats_report_log_size() {
    let dir = TempDir::new("stats");
    let storage = open(&dir);
    yasql_storage_api::conformance::seed_simple_table(&storage);
    storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
    let stats = storage.stats();
    let wal_bytes = stats.iter().find(|(k, _)| k == "wal_bytes").unwrap().1;
    assert!(wal_bytes > 0);
    assert!(stats.iter().any(|(k, v)| k == "wal_syncs" && *v > 0));
}

#[test]
fn concurrent_readers_see_committed_rows() {
    use std::sync::Arc;
    use std::thread;

    let dir = TempDir::new("concurrent");
    let storage = Arc::new(open(&dir));
    yasql_storage_api::conformance::seed_simple_table(storage.as_ref());

    let mut handles = Vec::new();
    for w in 0..3 {
        let s = storage.clone();
        handles.push(thread::spawn(move || {
            for i in 0..20 {
                s.insert(
                    "t",
                    vec![vec![Value::Int(w * 100 + i), Value::Str("x".into()), Value::Null]],
                )
                .unwrap();
            }
        }));
    }
    for r in 0..3 {
        let s = storage.clone();
        handles.push(thread::spawn(move || {
            for _ in 0..20 {
                let rows = s.scan("t").unwrap();
                assert!(rows.len() <= 60, "reader {} saw too many rows", r);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(storage.row_count("t"), 60);
    storage.checkpoint().unwrap();
    assert_eq!(storage.row_count("t"), 60);
}


#[test]
fn wal_gap_lock_and_read_view_pool_reopen_consistency() {
    let dir = TempDir::new("gap-rv");
    {
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        let out = storage
            .insert(
                "t",
                vec![vec![Value::Int(1), Value::Str("a".into()), Value::Null]],
            )
            .unwrap();
        let rid = out.row_ids[0];
        let ts = storage.current_ts();
        let view = storage.open_read_view(ts);
        storage
            .lock_gap(
                1,
                "t",
                "col:0",
                GapBound::Included(KeyPart::Int(1)),
                GapBound::Included(KeyPart::Int(10)),
                DbLockMode::Exclusive,
                0,
            )
            .unwrap();
        assert_eq!(
            storage
                .lock_insert_intention(2, "t", "col:0", &KeyPart::Int(5), 0)
                .unwrap_err()
                .code,
            1205
        );
        storage
            .update("t", &[(rid, vec![(1, Value::Str("changed".into()))])])
            .unwrap();
        assert_eq!(
            storage.scan_at("t", ts).unwrap()[0].values[1],
            Value::Str("a".into())
        );
        assert_eq!(
            storage.scan("t").unwrap()[0].values[1],
            Value::Str("changed".into())
        );
        storage.release_locks(1);
        storage.release_locks(2);
        storage.close_read_view(view);
        assert_eq!(storage.active_read_view_count(), 0);
        std::mem::forget(storage);
    }
    let reopened = open(&dir);
    assert_eq!(
        reopened.scan("t").unwrap()[0].values[1],
        Value::Str("changed".into())
    );
    assert_eq!(reopened.active_read_view_count(), 0);
}


#[test]
fn wal_kv_storage_interface_conformance_and_replay() {
    let dir = TempDir::new("kv-api");
    {
        let storage = open(&dir);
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
    let reopened = open(&dir);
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
}
