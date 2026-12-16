//! Concurrency invariants that S2 (group commit) must preserve.
//!
//! These pass on the current P1a design and become the regression net for the
//! applier/group-commit rewrite:
//!
//! * a unique/primary key has exactly one winning writer under contention;
//! * live in-memory state equals the state rebuilt by replaying the log;
//! * auto-increment ids stay unique across concurrent sessions.

use std::sync::{Arc, Barrier};
use std::thread;

use yasql::sql::engine::{self, Session};
use yasql::storage::wal::WalStorage;
use yasql::storage::{open, MemoryStorage, Storage, StorageKind};
use yasql::types::Value;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yasql-conc-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn concurrent_unique_keys_have_a_single_winner() {
    let storage = Arc::new(MemoryStorage::new());
    let mut setup = Session::new(1, "root");
    engine::execute_sql(
        storage.as_ref(),
        &mut setup,
        "CREATE TABLE u (id INT PRIMARY KEY)",
    )
    .unwrap();

    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for t in 0..threads {
        let st = storage.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut sess = Session::new(100 + t as u32, "root");
            b.wait();
            let (mut won, mut dup) = (0u32, 0u32);
            for i in 0..50 {
                match engine::execute_sql(
                    st.as_ref(),
                    &mut sess,
                    &format!("INSERT INTO u VALUES ({})", i),
                ) {
                    Ok(_) => won += 1,
                    Err(e) if e.code == 1062 => dup += 1,
                    Err(e) => panic!("unexpected error: {}", e),
                }
            }
            (won, dup)
        }));
    }

    let mut winners = 0;
    for h in handles {
        let (won, dup) = h.join().expect("worker panicked");
        assert_eq!(won + dup, 50, "every attempt either wins or reports 1062");
        winners += won;
    }
    assert_eq!(winners, 50, "exactly one writer wins per key");
    assert_eq!(storage.scan("yasql.u").unwrap().len(), 50);
}

#[test]
fn concurrent_auto_increment_is_unique() {
    let storage = Arc::new(MemoryStorage::new());
    let mut setup = Session::new(1, "root");
    engine::execute_sql(
        storage.as_ref(),
        &mut setup,
        "CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)",
    )
    .unwrap();

    let mut handles = Vec::new();
    for t in 0..6 {
        let st = storage.clone();
        handles.push(thread::spawn(move || {
            let mut sess = Session::new(200 + t, "root");
            for i in 0..40 {
                engine::execute_sql(
                    st.as_ref(),
                    &mut sess,
                    &format!("INSERT INTO ai (v) VALUES ({})", i),
                )
                .expect("insert");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let mut sess = Session::new(1, "root");
    match engine::execute_sql(storage.as_ref(), &mut sess, "SELECT id FROM ai").unwrap() {
        engine::Outcome::Rows { rows, .. } => {
            let mut ids: Vec<i64> = rows.iter().filter_map(|r| r[0].as_i64()).collect();
            assert_eq!(ids.len(), 240);
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), 240, "auto-increment ids must be unique");
        }
        other => panic!("unexpected {:?}", other),
    }
}

/// Multi-writer group commit: independent tables are executed/prepared by
/// concurrent connection threads and committed in leader-elected batches
/// without a dedicated single applier thread; every ack is fsynced and some
/// peers share one fsync.
#[test]
fn wal_multi_writer_parallel_commit_batches_fsyncs() {
    let dir = temp_dir("multi-writer");
    let storage = Arc::new(WalStorage::open(&dir).expect("open wal"));
    let mut setup = Session::new(1, "root");
    for t in 0..4 {
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            &format!("CREATE TABLE mw{} (id INT PRIMARY KEY AUTO_INCREMENT, v INT)", t),
        )
        .unwrap();
    }
    let stat = |name: &str| -> u64 {
        storage
            .stats()
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
            .unwrap_or(0)
    };
    let sync0 = stat("wal_syncs");
    let batches0 = stat("wal_batches");
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for t in 0..4usize {
        let st = storage.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut sess = Session::new(500 + t as u32, "root");
            b.wait();
            for i in 0..40 {
                engine::execute_sql(
                    st.as_ref(),
                    &mut sess,
                    &format!("INSERT INTO mw{} (v) VALUES ({})", t, i),
                )
                .expect("concurrent insert");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let sync_delta = stat("wal_syncs") - sync0;
    let batch_delta = stat("wal_batches") - batches0;
    assert!(batch_delta >= 1, "batch counter must advance");
    assert!(
        sync_delta < 160,
        "concurrent writers should share fsyncs (got {} syncs for 160 commits)",
        sync_delta
    );
    for t in 0..4 {
        let rows = storage.scan(&format!("yasql.mw{}", t)).unwrap();
        assert_eq!(rows.len(), 40, "all acked rows durable in table {}", t);
        let mut vals: Vec<i64> = rows
            .iter()
            .map(|r| r.values[1].as_i64().unwrap())
            .collect();
        vals.sort();
        assert_eq!(vals, (0..40).collect::<Vec<i64>>());
    }
    drop(storage);
    let reopened = WalStorage::open(&dir).expect("reopen wal");
    for t in 0..4 {
        assert_eq!(
            reopened.scan(&format!("yasql.mw{}", t)).unwrap().len(),
            40,
            "replayed table {} retains all rows",
            t
        );
    }
}

/// The state a client observed must be reproducible from the log alone. This is
/// the ordering invariant group commit must keep (validate -> log -> apply must
/// all happen in one order).
#[test]
fn wal_live_state_matches_replay_under_concurrency() {
    let dir = temp_dir("wal-order");
    let live: Vec<(u64, Vec<Value>)>;

    {
        let storage = Arc::new(WalStorage::open(&dir).expect("open wal"));
        let mut setup = Session::new(1, "root");
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v INT)",
        )
        .unwrap();

        let mut handles = Vec::new();
        for t in 0..6 {
            let st = storage.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(300 + t, "root");
                for i in 0..25 {
                    engine::execute_sql(
                        st.as_ref(),
                        &mut sess,
                        &format!("INSERT INTO t (w, v) VALUES ({}, {})", t, i),
                    )
                    .expect("insert");
                    if i % 7 == 0 {
                        let _ = engine::execute_sql(st.as_ref(), &mut sess, "SELECT id FROM t");
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        live = storage
            .scan("yasql.t")
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.values))
            .collect();
        // skip Drop/checkpoint: force the next open to replay the WAL
        std::mem::forget(storage);
    }

    let replayed = WalStorage::open(&dir).expect("reopen wal");
    let rows: Vec<(u64, Vec<Value>)> = replayed
        .scan("yasql.t")
        .unwrap()
        .into_iter()
        .map(|r| (r.id, r.values))
        .collect();
    assert_eq!(rows.len(), 150);
    assert_eq!(rows, live, "replay must reproduce the live state exactly");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Concurrent single-statement autocommit UPDATEs must not lose updates:
/// every `n = n + 1` is retried optimistically on 1213 conflict so the final
/// counter equals the total number of UPDATE statements.
#[test]
fn concurrent_updates_are_not_lost() {
    for wal in [false, true] {
        let dir = temp_dir(if wal { "update-loss-wal" } else { "update-loss-mem" });
        let storage: Arc<dyn Storage> = if wal {
            Arc::new(WalStorage::open(&dir).expect("open wal"))
        } else {
            Arc::new(MemoryStorage::new())
        };
        let mut setup = Session::new(1, "root");
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ctr (id INT PRIMARY KEY, n INT)",
        )
        .unwrap();
        engine::execute_sql(storage.as_ref(), &mut setup, "INSERT INTO ctr VALUES (1, 0)").unwrap();

        let threads = 8;
        let per_thread = if wal { 15 } else { 40 };
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for t in 0..threads {
            let st = storage.clone();
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(400 + t as u32, "root");
                b.wait();
                for _ in 0..per_thread {
                    engine::execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "UPDATE ctr SET n = n + 1 WHERE id = 1",
                    )
                    .unwrap_or_else(|e| panic!("update failed ({:?}): {}", wal, e));
                }
            }));
        }
        for h in handles {
            h.join().expect("worker panicked");
        }
        let row = storage
            .get_row("yasql.ctr", 1)
            .unwrap()
            .expect("counter row");
        assert_eq!(
            row.values[1],
            Value::Int((threads * per_thread) as i64),
            "lost update detected (wal={})",
            wal
        );
        if wal {
            std::mem::forget(storage);
        } else {
            drop(storage);
        }
        if wal {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}


#[test]
fn fast_wal_concurrent_auto_increment_updates_and_replay() {
    let dir = temp_dir("fast-wal-conc");
    {
        let storage = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("open fast");
        let mut setup = Session::new(1, "root");
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)",
        )
        .unwrap();
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ctr (id INT PRIMARY KEY, n INT)",
        )
        .unwrap();
        engine::execute_sql(storage.as_ref(), &mut setup, "INSERT INTO ctr VALUES (1, 0)").unwrap();

        let mut handles = Vec::new();
        for t in 0..6 {
            let st = storage.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(600 + t, "root");
                for i in 0..30 {
                    engine::execute_sql(
                        st.as_ref(),
                        &mut sess,
                        &format!("INSERT INTO ai (v) VALUES ({})", i),
                    )
                    .expect("fast insert");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        match engine::execute_sql(storage.as_ref(), &mut setup, "SELECT id FROM ai").unwrap() {
            engine::Outcome::Rows { rows, .. } => {
                let mut ids: Vec<i64> = rows.iter().filter_map(|r| r[0].as_i64()).collect();
                assert_eq!(ids.len(), 180);
                ids.sort_unstable();
                ids.dedup();
                assert_eq!(ids.len(), 180, "fast auto-increment ids must be unique");
            }
            other => panic!("unexpected {:?}", other),
        }

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for t in 0..8 {
            let st = storage.clone();
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(700 + t, "root");
                b.wait();
                for _ in 0..15 {
                    engine::execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "UPDATE ctr SET n = n + 1 WHERE id = 1",
                    )
                    .unwrap_or_else(|e| panic!("fast update failed: {}", e));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        match engine::execute_sql(storage.as_ref(), &mut setup, "SELECT n FROM ctr WHERE id = 1")
            .unwrap()
        {
            engine::Outcome::Rows { rows, .. } => {
                assert_eq!(rows[0][0], Value::Int(120), "fast engine lost update")
            }
            other => panic!("unexpected {:?}", other),
        }
        // Drop without checkpoint: reopen must replay the WAL.
        std::mem::forget(storage);
    }
    {
        let reopened = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("reopen");
        let mut sess = Session::new(2, "root");
        match engine::execute_sql(reopened.as_ref(), &mut sess, "SELECT COUNT(*) FROM ai").unwrap() {
            engine::Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(180)),
            other => panic!("unexpected {:?}", other),
        }
        match engine::execute_sql(reopened.as_ref(), &mut sess, "SELECT n FROM ctr WHERE id = 1")
            .unwrap()
        {
            engine::Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(120)),
            other => panic!("unexpected {:?}", other),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fast_wal_multi_writer_group_commit_and_live_state_matches_replay() {
    let dir = temp_dir("fast-wal-group");
    let live: Vec<(u64, Vec<Value>)>;
    {
        let storage = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("open fast");
        let mut setup = Session::new(1, "root");
        engine::execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE gc (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v INT)",
        )
        .unwrap();
        let stat = |name: &str| -> u64 {
            storage
                .stats()
                .into_iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v)
                .unwrap_or(0)
        };
        let sync0 = stat("wal_syncs");
        let batches0 = stat("wal_batches");
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for t in 0..4usize {
            let st = storage.clone();
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(800 + t as u32, "root");
                b.wait();
                for i in 0..30 {
                    engine::execute_sql(
                        st.as_ref(),
                        &mut sess,
                        &format!("INSERT INTO gc (w, v) VALUES ({}, {})", t, i),
                    )
                    .expect("concurrent fast insert");
                    if i % 7 == 0 {
                        let _ = engine::execute_sql(st.as_ref(), &mut sess, "SELECT id FROM gc");
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let sync_delta = stat("wal_syncs") - sync0;
        let batch_delta = stat("wal_batches") - batches0;
        assert!(batch_delta >= 1, "fast batch counter must advance");
        assert!(
            sync_delta < 120,
            "fast concurrent writers should share fsyncs (got {} for 120 commits)",
            sync_delta
        );
        live = storage
            .scan("yasql.gc")
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.values))
            .collect();
        std::mem::forget(storage);
    }
    let reopened = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("reopen");
    let rows: Vec<(u64, Vec<Value>)> = reopened
        .scan("yasql.gc")
        .unwrap()
        .into_iter()
        .map(|r| (r.id, r.values))
        .collect();
    assert_eq!(rows.len(), 120);
    assert_eq!(rows, live, "fast WAL replay must reproduce live state exactly");
    let _ = std::fs::remove_dir_all(&dir);
}
