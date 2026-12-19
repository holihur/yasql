use super::*;

    #[test]
    fn errors_have_mysql_codes() {
        let mut db = Db::new();
        assert_eq!(db.err("SELECT * FROM nope").code, 1146);
        db.seed();
        assert_eq!(db.err("CREATE TABLE t (a INT)").code, 1050);
        assert_eq!(db.err("DROP TABLE nope").code, 1051);
        assert_eq!(db.err("SELECT nope FROM t").code, 1054);
        assert_eq!(db.err("SELECT * FROM t WHERE nope = 1").code, 1054);
        assert_eq!(db.err("INSERT INTO t (name) VALUES (NULL)").code, 1048);
        assert_eq!(
            db.err("INSERT INTO t (id, name) VALUES (1)").code,
            1136
        );
        assert_eq!(db.err("SELECT * FROM t ORDER BY nope").code, 1054);
        assert_eq!(db.err("SELECT FOO() FROM t").code, 1305);
        // joins are supported now; a missing joined table is 1146 and
        // unsupported join kinds (FULL/STRAIGHT/LATERAL) stay 1235
        assert_eq!(db.err("SELECT * FROM t JOIN u ON t.id = u.id").code, 1146);
        assert_eq!(db.err("SELECT * FROM t FULL JOIN t ON t.id = t.id").code, 1235);
        // statement-level syntax errors
        assert_eq!(db.err("SELEC 1").code, 1064);
        // successful statements keep the connection usable
        assert!(db.run("INSERT INTO t (name) VALUES ('ok')").is_ok_or_empty());
    }

    #[test]
    fn subqueries() {
        let mut db = Db::new();
        db.run("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE o (id INT PRIMARY KEY, uid INT, amount INT)");
        db.run("INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c')");
        db.run("INSERT INTO o VALUES (10,1,5),(11,1,7),(12,2,3)");

        // IN (subquery)
        let (_, rows) = db.rows("SELECT name FROM u WHERE id IN (SELECT uid FROM o) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM u WHERE id NOT IN (SELECT uid FROM o)");
        assert_eq!(rows, vec![vec![s("c")]]);

        // EXISTS
        let (_, rows) =
            db.rows("SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = 2) ORDER BY id");
        assert_eq!(rows.len(), 3, "uncorrelated EXISTS is true for every row");
        let (_, rows) =
            db.rows("SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = 99)");
        assert!(rows.is_empty());

        // scalar subquery
        let (_, rows) = db.rows("SELECT (SELECT COUNT(*) FROM o) AS c");
        assert_eq!(rows[0][0], Value::Int(3));
        let (_, rows) = db.rows("SELECT name FROM u WHERE id = (SELECT uid FROM o WHERE id = 12)");
        assert_eq!(rows, vec![vec![s("b")]]);
        let (_, rows) = db.rows("SELECT (SELECT id FROM o WHERE id = 999) AS x");
        assert_eq!(rows[0][0], Value::Null);
        let (_, rows) = db.rows("SELECT name FROM u WHERE id IN (SELECT 2)");
        assert_eq!(rows, vec![vec![s("b")]]);

        // subquery in DML
        db.run("UPDATE u SET name = 'z' WHERE id IN (SELECT uid FROM o WHERE amount > 5)");
        let (_, rows) = db.rows("SELECT name FROM u WHERE id = 1");
        assert_eq!(rows[0][0], s("z"));

        // correlated subqueries reference outer columns per row
        let (_, rows) = db.rows(
            "SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = u.id) ORDER BY id",
        );
        assert_eq!(rows, vec![vec![s("z")], vec![s("b")]]);
    }

    #[test]
    fn autocommit_zero_groups_statements_into_a_transaction() {
        let mut db = Db::new();
        db.seed();

        db.run("SET autocommit = 0");
        let (_, rows) = db.rows("SELECT @@autocommit");
        assert_eq!(rows[0][0], Value::Int(0));

        db.run("INSERT INTO t (name) VALUES ('auto0')");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'auto0'").1.len(),
            1,
            "the implicit transaction sees its own write"
        );
        db.run("ROLLBACK");
        assert!(
            db.rows("SELECT name FROM t WHERE name = 'auto0'").1.is_empty(),
            "ROLLBACK must discard autocommit=0 writes"
        );

        db.run("INSERT INTO t (name) VALUES ('keep')");
        db.run("COMMIT");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'keep'").1.len(), 1);

        // switching autocommit back on commits the open transaction
        db.run("INSERT INTO t (name) VALUES ('pending')");
        db.run("SET autocommit = 1");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'pending'").1.len(), 1);
        let (_, rows) = db.rows("SELECT @@autocommit");
        assert_eq!(rows[0][0], Value::Int(1));
    }

    #[test]
    fn information_schema_views() {
        let mut db = Db::new();
        db.seed();

        let (cols, rows) = db.rows("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.tables");
        assert!(cols.contains(&"TABLE_NAME".to_string()));
        assert!(
            rows.iter().any(|r| r[0] == s("t")),
            "table t must be listed: {:?}",
            rows
        );

        let (_, rows) = db.rows(
            "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_KEY FROM information_schema.columns WHERE TABLE_NAME = 't' ORDER BY ORDINAL_POSITION",
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0], s("id"));
        assert_eq!(rows[0][1], s("int"));
        assert_eq!(rows[0][2], s("PRI"));
        assert_eq!(rows[1][2], s(""));

        let (_, rows) = db.rows("SELECT SCHEMA_NAME FROM information_schema.schemata");
        assert!(
            rows.iter().any(|r| r[0] == s("yasql")),
            "yasql must be in schemata: {:?}",
            rows
        );

        assert_eq!(db.err("SELECT * FROM information_schema.nope").code, 1146);

        // table-qualified column references still resolve
        let (_, rows) = db.rows("SELECT t.id FROM t WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(1));
    }

    #[test]
    fn transaction_isolation_between_sessions() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(8))").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (1, 'committed')").unwrap();

        // A opens a transaction and writes; B must not see it
        assert_eq!(storage.active_read_view_count(), 0);
        run(&storage, &mut a, "BEGIN").unwrap();
        assert_eq!(storage.active_read_view_count(), 2);
        run(&storage, &mut a, "INSERT INTO u VALUES (2, 'pending')").unwrap();
        let unseen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match unseen {
            Outcome::Rows { rows, .. } => assert!(rows.is_empty(), "dirty read: {:?}", rows),
            other => panic!("unexpected {:?}", other),
        }

        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(storage.active_read_view_count(), 0);
        let seen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match seen {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn next_key_gap_locks_block_range_inserts() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        run(&storage, &mut a, "CREATE TABLE gap (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO gap VALUES (1, 10), (10, 100), (20, 200)").unwrap();
        run(&storage, &mut b, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();

        // Range SELECT ... FOR UPDATE must lock the next-key range (1,10],
        // blocking an insert into the gap even though no row has id=5.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM gap WHERE id BETWEEN 1 AND 10 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO gap VALUES (5, 50)").unwrap_err();
        assert_eq!(err.code, 1205, "gap insert must wait/timeout: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // Equality on a missing key also takes a gap lock under RR.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM gap WHERE id = 15 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO gap VALUES (15, 150)").unwrap_err();
        assert_eq!(err.code, 1205, "missing-key gap insert must be blocked: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // Transactional UPDATE range also takes gap/next-key locks.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "UPDATE gap SET v = v + 1 WHERE id BETWEEN 1 AND 10").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO gap VALUES (4, 40)").unwrap_err();
        assert_eq!(err.code, 1205, "UPDATE range gap insert must be blocked: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // ROLLBACK TO SAVEPOINT releases gap/row locks acquired after it.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SAVEPOINT sp_gap").unwrap();
        run(&storage, &mut a, "SELECT * FROM gap WHERE id BETWEEN 1 AND 10 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO gap VALUES (3, 30)").unwrap_err();
        assert_eq!(err.code, 1205, "savepoint-held gap lock must block insert: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK TO SAVEPOINT sp_gap").unwrap();
        run(&storage, &mut b, "INSERT INTO gap VALUES (3, 30)").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // After rollback the gap lock is gone and the insert succeeds.
        run(&storage, &mut b, "INSERT INTO gap VALUES (5, 50)").unwrap();
        let rows = match run(&storage, &mut a, "SELECT id FROM gap ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(3)], vec![Value::Int(5)], vec![Value::Int(10)], vec![Value::Int(20)]]);
    }

    #[test]
    fn next_key_secondary_savepoint_rr_and_mvcc_views() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let mut c = Session::new(3, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        run(
            &storage,
            &mut a,
            "CREATE TABLE sec (id INT PRIMARY KEY, k INT, v INT, KEY idx_k (k))",
        )
        .unwrap();
        run(
            &storage,
            &mut a,
            "INSERT INTO sec VALUES (1, 10, 1), (2, 10, 2), (3, 20, 3)",
        )
        .unwrap();
        run(&storage, &mut b, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut c, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();

        // Non-unique secondary index equality must lock the matching value gap
        // even though rows with k=10 already exist.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM sec WHERE k = 10 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO sec VALUES (4, 10, 99)").unwrap_err();
        assert_eq!(err.code, 1205, "secondary equality phantom must be blocked: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM sec WHERE k BETWEEN 10 AND 15 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "INSERT INTO sec VALUES (5, 12, 99)").unwrap_err();
        assert_eq!(err.code, 1205, "secondary range phantom must be blocked: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // SAVEPOINT rollback must restore a lock mode upgrade (S -> X -> S),
        // not keep the X lock or drop the original S lock.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM sec WHERE id = 1 FOR SHARE").unwrap();
        run(&storage, &mut a, "SAVEPOINT sp_up").unwrap();
        run(&storage, &mut a, "SELECT * FROM sec WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        let err = run(&storage, &mut b, "SELECT * FROM sec WHERE id = 1 FOR SHARE").unwrap_err();
        assert_eq!(err.code, 1205, "X upgrade must conflict with share: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK TO SAVEPOINT sp_up").unwrap();
        run(&storage, &mut b, "BEGIN").unwrap();
        run(&storage, &mut b, "SELECT * FROM sec WHERE id = 1 FOR SHARE").unwrap();
        let err = run(&storage, &mut b, "SELECT * FROM sec WHERE id = 1 FOR UPDATE").unwrap_err();
        assert_eq!(err.code, 1205, "original S lock must remain after rollback: {}", err.msg);
        run(&storage, &mut b, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // Locking read is a current read in RR but must not advance the
        // transaction snapshot for subsequent plain reads.
        run(&storage, &mut a, "BEGIN").unwrap();
        assert_eq!(run(&storage, &mut a, "SELECT v FROM sec WHERE id = 1").unwrap().rows_first(), Value::Int(1));
        run(&storage, &mut b, "UPDATE sec SET v = 20 WHERE id = 1").unwrap();
        assert_eq!(
            run(&storage, &mut a, "SELECT v FROM sec WHERE id = 1 FOR UPDATE").unwrap().rows_first(),
            Value::Int(20)
        );
        assert_eq!(
            run(&storage, &mut a, "SELECT v FROM sec WHERE id = 1").unwrap().rows_first(),
            Value::Int(1)
        );
        run(&storage, &mut a, "ROLLBACK").unwrap();

        // RR savepoint + MVCC: rolling back to the savepoint after a locking
        // read must restore the old snapshot row instead of losing versions.
        run(&storage, &mut a, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut a, "SELECT v FROM sec WHERE id = 1").unwrap().rows_first(),
            Value::Int(20)
        );
        run(&storage, &mut b, "UPDATE sec SET v = 30 WHERE id = 1").unwrap();
        run(&storage, &mut a, "SAVEPOINT sp_gc").unwrap();
        assert_eq!(
            run(&storage, &mut a, "SELECT v FROM sec WHERE id = 1 FOR UPDATE").unwrap().rows_first(),
            Value::Int(30)
        );
        run(&storage, &mut a, "ROLLBACK TO SAVEPOINT sp_gc").unwrap();
        let rows = match run(&storage, &mut a, "SELECT id, v FROM sec WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(20)]]);
        run(&storage, &mut a, "COMMIT").unwrap();

        // READ COMMITTED savepoint rebase also keeps its pinned version alive.
        run(&storage, &mut b, "UPDATE sec SET v = 40 WHERE id = 1").unwrap();
        run(&storage, &mut c, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        run(&storage, &mut c, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut c, "SELECT v FROM sec WHERE id = 1").unwrap().rows_first(),
            Value::Int(40)
        );
        run(&storage, &mut b, "UPDATE sec SET v = 50 WHERE id = 1").unwrap();
        run(&storage, &mut c, "SAVEPOINT sp_rc").unwrap();
        assert_eq!(
            run(&storage, &mut c, "SELECT v FROM sec WHERE id = 1 FOR UPDATE").unwrap().rows_first(),
            Value::Int(50)
        );
        run(&storage, &mut c, "ROLLBACK TO SAVEPOINT sp_rc").unwrap();
        assert_eq!(storage.active_read_view_count(), 4);
        let rows = match run(&storage, &mut c, "SELECT id, v FROM sec WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(50)]]);
        run(&storage, &mut c, "COMMIT").unwrap();
        assert_eq!(storage.active_read_view_count(), 0);
    }

    #[test]
    fn rr_dml_consistent_snapshot_range_current_read_and_no_index_gap() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let mut c = Session::new(3, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        let first = |s: &dyn Storage, sess: &mut Session, sql: &str| match run(s, sess, sql).unwrap() {
            Outcome::Rows { rows, .. } => rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or(Value::Null),
            other => panic!("unexpected {:?}", other),
        };
        run(&storage, &mut a, "CREATE TABLE dm (id INT PRIMARY KEY, k INT, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO dm VALUES (1, 10, 1), (2, 20, 10)").unwrap();
        run(&storage, &mut b, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut c, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();

        // RR UPDATE is a current read but must not advance the plain SELECT snapshot.
        run(&storage, &mut a, "BEGIN").unwrap();
        assert_eq!(first(&storage, &mut a, "SELECT v FROM dm WHERE id = 2"), Value::Int(10));
        run(&storage, &mut b, "UPDATE dm SET v = 20 WHERE id = 2").unwrap();
        run(&storage, &mut a, "UPDATE dm SET v = 99 WHERE id = 1").unwrap();
        assert_eq!(first(&storage, &mut a, "SELECT v FROM dm WHERE id = 2"), Value::Int(10));
        assert_eq!(first(&storage, &mut a, "SELECT v FROM dm WHERE id = 1"), Value::Int(99));
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(first(&storage, &mut b, "SELECT v FROM dm WHERE id = 2"), Value::Int(20));
        assert_eq!(first(&storage, &mut b, "SELECT v FROM dm WHERE id = 1"), Value::Int(99));

        // RR DELETE likewise keeps the snapshot stable for untouched rows.
        run(&storage, &mut a, "BEGIN").unwrap();
        assert_eq!(first(&storage, &mut a, "SELECT v FROM dm WHERE id = 2"), Value::Int(20));
        run(&storage, &mut b, "UPDATE dm SET v = 30 WHERE id = 2").unwrap();
        run(&storage, &mut a, "DELETE FROM dm WHERE id = 1").unwrap();
        assert_eq!(first(&storage, &mut a, "SELECT v FROM dm WHERE id = 2"), Value::Int(20));
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(first(&storage, &mut b, "SELECT v FROM dm WHERE id = 2"), Value::Int(30));

        // Range UPDATE sees rows committed after the RR transaction snapshot.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut b, "INSERT INTO dm VALUES (3, 15, 3)").unwrap();
        run(&storage, &mut a, "UPDATE dm SET v = 99 WHERE k BETWEEN 10 AND 20").unwrap();
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(
            match run(&storage, &mut b, "SELECT v FROM dm ORDER BY id").unwrap() {
                Outcome::Rows { rows, .. } => rows,
                other => panic!("unexpected {:?}", other),
            },
            vec![vec![Value::Int(99)], vec![Value::Int(99)]]
        );

        // Range DELETE sees a row inserted after the RR snapshot.
        run(&storage, &mut a, "CREATE TABLE dm2 (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO dm2 VALUES (1, 10), (10, 20)").unwrap();
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut b, "INSERT INTO dm2 VALUES (5, 5)").unwrap();
        run(&storage, &mut a, "DELETE FROM dm2 WHERE id BETWEEN 1 AND 10").unwrap();
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(
            match run(&storage, &mut b, "SELECT COUNT(*) FROM dm2").unwrap() {
                Outcome::Rows { rows, .. } => rows[0][0].clone(),
                other => panic!("unexpected {:?}", other),
            },
            Value::Int(0)
        );

        // Tables with no declared index still get an implicit clustered gap lock.
        run(&storage, &mut a, "CREATE TABLE nopk (a INT, b INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO nopk VALUES (1, 1)").unwrap();
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "SELECT * FROM nopk WHERE a = 1 FOR UPDATE").unwrap();
        run(&storage, &mut c, "BEGIN").unwrap();
        let err = run(&storage, &mut c, "INSERT INTO nopk VALUES (1, 2)").unwrap_err();
        assert_eq!(err.code, 1205, "no-index table gap insert must be blocked: {}", err.msg);
        run(&storage, &mut c, "ROLLBACK").unwrap();
        run(&storage, &mut a, "ROLLBACK").unwrap();
        run(&storage, &mut c, "INSERT INTO nopk VALUES (1, 2)").unwrap();

        assert_eq!(storage.active_read_view_count(), 0);
    }

    trait OutcomeRowsExt {
        fn rows_first(&self) -> Value;
    }
    impl OutcomeRowsExt for Outcome {
        fn rows_first(&self) -> Value {
            match self {
                Outcome::Rows { rows, .. } => rows
                    .first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(Value::Null),
                other => panic!("unexpected {:?}", other),
            }
        }
    }

    #[test]
    fn rebase_preserves_local_dml_changes_across_commits() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        let vals = |s: &dyn Storage, sess: &mut Session, sql: &str| match run(s, sess, sql).unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        run(&storage, &mut a, "CREATE TABLE rx (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO rx VALUES (1, 1), (2, 2)").unwrap();
        run(&storage, &mut a, "CREATE TABLE ry (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO ry VALUES (1, 1)").unwrap();

        // RR: local UPDATE before a rebase survives a second current-read DML.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "UPDATE rx SET v = 11 WHERE id = 1").unwrap();
        run(&storage, &mut b, "UPDATE rx SET v = 22 WHERE id = 2").unwrap();
        run(&storage, &mut a, "UPDATE rx SET v = 111 WHERE id = 2").unwrap();
        assert_eq!(
            vals(&storage, &mut a, "SELECT id, v FROM rx ORDER BY id"),
            vec![
                vec![Value::Int(1), Value::Int(11)],
                vec![Value::Int(2), Value::Int(111)],
            ]
        );
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(
            vals(&storage, &mut b, "SELECT v FROM rx ORDER BY id"),
            vec![vec![Value::Int(11)], vec![Value::Int(111)]]
        );

        // RR: local INSERT survives a rebase on another table.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "INSERT INTO rx VALUES (10, 10)").unwrap();
        run(&storage, &mut b, "UPDATE ry SET v = 2 WHERE id = 1").unwrap();
        run(&storage, &mut a, "UPDATE rx SET v = 112 WHERE id = 1").unwrap();
        assert_eq!(
            vals(&storage, &mut a, "SELECT v FROM rx WHERE id = 10"),
            vec![vec![Value::Int(10)]]
        );
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(
            vals(&storage, &mut b, "SELECT v FROM rx WHERE id = 10"),
            vec![vec![Value::Int(10)]]
        );

        // RR: local DELETE and cross-table UPDATE survive a rebase.
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "DELETE FROM rx WHERE id = 2").unwrap();
        run(&storage, &mut a, "UPDATE rx SET v = 50 WHERE id = 1").unwrap();
        run(&storage, &mut b, "UPDATE ry SET v = 3 WHERE id = 1").unwrap();
        run(&storage, &mut a, "UPDATE ry SET v = 99 WHERE id = 1").unwrap();
        run(&storage, &mut a, "COMMIT").unwrap();
        assert_eq!(
            vals(&storage, &mut b, "SELECT id, v FROM rx ORDER BY id"),
            vec![
                vec![Value::Int(1), Value::Int(50)],
                vec![Value::Int(10), Value::Int(10)],
            ]
        );
        assert_eq!(
            vals(&storage, &mut b, "SELECT v FROM ry WHERE id = 1"),
            vec![vec![Value::Int(99)]]
        );

        // READ COMMITTED per-statement rebase also keeps local writes/commits.
        let mut c = Session::new(3, "root");
        run(&storage, &mut c, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        run(&storage, &mut c, "BEGIN").unwrap();
        run(&storage, &mut c, "UPDATE rx SET v = 60 WHERE id = 1").unwrap();
        run(&storage, &mut b, "UPDATE ry SET v = 4 WHERE id = 1").unwrap();
        assert_eq!(
            vals(&storage, &mut c, "SELECT v FROM rx WHERE id = 1"),
            vec![vec![Value::Int(60)]]
        );
        run(&storage, &mut c, "INSERT INTO rx VALUES (20, 20)").unwrap();
        run(&storage, &mut b, "UPDATE ry SET v = 5 WHERE id = 1").unwrap();
        let _ = vals(&storage, &mut c, "SELECT v FROM ry WHERE id = 1");
        run(&storage, &mut c, "COMMIT").unwrap();
        assert_eq!(
            vals(&storage, &mut b, "SELECT v FROM rx WHERE id = 1"),
            vec![vec![Value::Int(60)]]
        );
        assert_eq!(
            vals(&storage, &mut b, "SELECT v FROM rx WHERE id = 20"),
            vec![vec![Value::Int(20)]]
        );
    }

    #[test]
    fn deadlock_rollback_releases_read_view() {
        use std::sync::{mpsc, Arc};
        let storage = Arc::new(MemoryStorage::new());
        let mut setup = Session::new(1, "root");
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE dl (id INT PRIMARY KEY, v INT)",
        )
        .unwrap();
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "INSERT INTO dl VALUES (1, 10), (2, 20)",
        )
        .unwrap();

        let make_worker = |conn_id: u32, first: &'static str, second: &'static str| {
            let st = storage.clone();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let mut sess = Session::new(conn_id, "root");
                execute_sql(st.as_ref(), &mut sess, "SET SESSION innodb_lock_wait_timeout = 2").unwrap();
                execute_sql(st.as_ref(), &mut sess, "BEGIN").unwrap();
                execute_sql(
                    st.as_ref(),
                    &mut sess,
                    &format!("SELECT * FROM dl WHERE id = {} FOR UPDATE", first),
                )
                .unwrap();
                ready_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                let code = execute_sql(
                    st.as_ref(),
                    &mut sess,
                    &format!("SELECT * FROM dl WHERE id = {} FOR UPDATE", second),
                )
                .err()
                .map(|e| e.code);
                let _ = execute_sql(st.as_ref(), &mut sess, "ROLLBACK");
                code
            });
            (ready_rx, go_tx, handle)
        };
        let (r1, g1, h1) = make_worker(2, "1", "2");
        let (r2, g2, h2) = make_worker(3, "2", "1");
        r1.recv().unwrap();
        r2.recv().unwrap();
        g1.send(()).unwrap();
        g2.send(()).unwrap();
        let code1 = h1.join().unwrap();
        let code2 = h2.join().unwrap();
        assert!(
            code1 == Some(1213) || code2 == Some(1213),
            "expected deadlock victim, got {:?}/{:?}",
            code1,
            code2
        );
        assert_eq!(
            storage.active_read_view_count(),
            0,
            "deadlock auto-rollback must release its read view"
        );
    }

    #[test]
    fn explain_shows_index_usage() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE id = 2");
        assert_eq!(cols.len(), 8);
        let cell = |r: &Vec<Value>, i: usize| r[i].to_text().unwrap_or_default();
        assert_eq!(cell(&rows[0], 2), "t");
        assert_eq!(cell(&rows[0], 3), "const", "primary key equality uses the index");
        assert_eq!(cell(&rows[0], 5), "PRIMARY");
        assert_eq!(cell(&rows[0], 6), "1");
        assert_eq!(cell(&rows[0], 7), "", "non-covering SELECT * has no Using index");
        let (_, rows) = db.rows("EXPLAIN SELECT id FROM t WHERE id = 2");
        assert_eq!(cell(&rows[0], 7), "Using index", "PK-only projection is covering");

        // a non-indexed predicate falls back to a full scan and reports the row count
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE name = 'alice'");
        assert_eq!(cell(&rows[0], 3), "ALL");
        assert_eq!(cell(&rows[0], 6), "3");

        // EXPLAIN of a table name is still DESCRIBE
        let (cols, rows) = db.rows("EXPLAIN t");
        assert_eq!(cols[0], "Field");
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn rows_scanned_counts_examined_rows_on_filtered_scan() {
        let mut db = Db::new();
        db.run("CREATE TABLE rs (id INT PRIMARY KEY, v INT)");
        let mut vals = Vec::with_capacity(1000);
        for i in 1..=1000 {
            vals.push(format!("({}, {})", i, i % 7));
        }
        db.run(&format!("INSERT INTO rs VALUES {}", vals.join(",")));
        let before = db.storage.rows_scanned();
        let (_, rows) = db.rows("SELECT id FROM rs WHERE v = 3");
        let after = db.storage.rows_scanned();
        assert_eq!(rows.len(), 143);
        assert_eq!(after - before, 1000, "full scan must count examined rows");
    }

    #[test]
    fn primary_key_is_enforced() {
        let mut db = Db::new();
        db.seed();
        let e = db.err("INSERT INTO t (id, name) VALUES (1, 'dup')");
        assert_eq!(e.code, 1062);
        assert!(e.msg.contains("Duplicate entry"), "message: {}", e.msg);
        // a free explicit id still works, and the row is queryable
        db.run("INSERT INTO t (id, name) VALUES (50, 'ok')");
        let (_, rows) = db.rows("SELECT name FROM t WHERE id = 50");
        assert_eq!(rows[0][0], s("ok"));
        // updating a row onto an existing key is rejected as well
        assert_eq!(db.err("UPDATE t SET id = 1 WHERE id = 50").code, 1062);
        // self-assignment is not a conflict
        db.run("UPDATE t SET id = 50 WHERE id = 50");
    }

    #[test]
    fn describe_and_show() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("DESCRIBE t");
        assert_eq!(cols, vec!["Field", "Type", "Null", "Key", "Default", "Extra"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0], s("id"));
        assert_eq!(rows[0][1], s("int"));
        assert_eq!(rows[0][2], s("NO"));
        assert_eq!(rows[0][3], s("PRI"));
        assert_eq!(rows[0][5], s("auto_increment"));
        assert_eq!(rows[1][1], s("varchar(16)"));
        assert_eq!(rows[2][2], s("YES"));

        let (cols, rows) = db.rows("SHOW TABLES");
        assert_eq!(cols, vec!["Tables_in_yasql"]);
        assert_eq!(rows, vec![vec![s("t")]]);

        db.run("CREATE TABLE other (a INT)");
        let (_, rows) = db.rows("SHOW TABLES LIKE 'ot%'");
        assert_eq!(rows, vec![vec![s("other")]]);

        let (_, rows) = db.rows("SHOW CREATE TABLE t");
        assert!(rows[0][1].to_text().unwrap().contains("CREATE TABLE `t`"));
        assert!(rows[0][1].to_text().unwrap().contains("AUTO_INCREMENT"));

        let (_, rows) = db.rows("SHOW DATABASES");
        assert_eq!(rows, vec![vec![s("information_schema")], vec![s("yasql")]]);

        let (_, rows) = db.rows("SHOW VARIABLES LIKE 'version'");
        assert_eq!(rows[0][1], s(SERVER_VERSION));

        let (_, rows) = db.rows("SHOW WARNINGS");
        assert!(rows.is_empty());

        // USE changes the reported database name; the database must exist.
        db.run("CREATE DATABASE shop");
        db.run("USE shop");
        let (colnames, rows) = db.rows("SHOW TABLES");
        assert_eq!(colnames, vec!["Tables_in_shop"]);
        assert!(rows.is_empty(), "a fresh database starts empty: {:?}", rows);
        // the previous database is still reachable by qualified name
        let (_, rows) = db.rows("SELECT id FROM yasql.t LIMIT 1");
        assert_eq!(rows.len(), 1);
        db.run("CREATE TABLE shop_only (a INT)");
        let (_, rows) = db.rows("SHOW TABLES");
        assert_eq!(rows, vec![vec![s("shop_only")]]);
        let (_, rows) = db.rows("SELECT DATABASE()");
        assert_eq!(rows[0][0], s("shop"));
    }

    #[test]
    fn correlated_subqueries() {
        let mut db = Db::new();
        db.run("CREATE TABLE cu (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE co (id INT PRIMARY KEY, uid INT, amount INT)");
        db.run("CREATE TABLE cp (id INT PRIMARY KEY, oid INT, note VARCHAR(8))");
        db.run("INSERT INTO cu VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d')");
        db.run("INSERT INTO co VALUES (10,1,5),(11,1,7),(12,2,3),(13,NULL,9)");
        db.run("INSERT INTO cp VALUES (100,10,'p'),(101,12,'q'),(102,11,'a')");

        // Correlated scalar subquery in SELECT list (no match -> NULL).
        let (_, rows) = db.rows("SELECT id, (SELECT SUM(amount) FROM co WHERE co.uid = cu.id) AS total FROM cu ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(12)],
                vec![Value::Int(2), Value::Int(3)],
                vec![Value::Int(3), Value::Null],
                vec![Value::Int(4), Value::Null],
            ]
        );
        // Empty result -> NULL.
        let (_, rows) = db.rows("SELECT (SELECT amount FROM co WHERE co.uid = 99)");
        assert_eq!(rows, vec![vec![Value::Null]]);

        // EXISTS / NOT EXISTS; multi-level nesting with middle-row refs.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("c")], vec![s("d")]]);
        let (_, rows) = db.rows(
            "SELECT cu.name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id AND EXISTS (SELECT 1 FROM cp WHERE cp.oid = co.id)) ORDER BY cu.id",
        );
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        // Outer reference without qualifier (inner table has no such column)
        // and qualified outer alias.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM cp WHERE cp.note = name) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")]]);
        let (_, rows) = db.rows("SELECT x.name FROM cu AS x WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = x.id AND co.amount = 3)");
        assert_eq!(rows, vec![vec![s("b")]]);
        // EXISTS accepts multiple columns.
        let (_, rows) = db.rows("SELECT EXISTS (SELECT uid, amount FROM co)");
        assert_eq!(rows[0][0], Value::Int(1));

        // Correlated IN / NOT IN with NULL and empty-set semantics.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id IN (SELECT uid FROM co WHERE amount > cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co) ORDER BY id");
        assert!(rows.is_empty(), "NULL in subquery makes NOT IN unknown");
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co WHERE uid IS NOT NULL) ORDER BY id");
        assert_eq!(rows, vec![vec![s("c")], vec![s("d")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co WHERE amount > 100) ORDER BY id");
        assert_eq!(rows.len(), 4, "empty subquery: NOT IN is true");

        // Inner column shadows outer column of the same name.
        db.run("CREATE TABLE shadow1 (id INT, v INT)");
        db.run("CREATE TABLE shadow2 (id INT, v INT)");
        db.run("INSERT INTO shadow1 VALUES (1, 10)");
        db.run("INSERT INTO shadow2 VALUES (1, 20)");
        let (_, rows) = db.rows("SELECT (SELECT v FROM shadow2 WHERE shadow2.id = shadow1.id) FROM shadow1");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);

        // Correlated subquery inside JOIN ON and in UPDATE/DELETE.
        let (_, rows) = db.rows(
            "SELECT cu.name, co.amount FROM cu JOIN co ON co.uid = cu.id AND co.amount = (SELECT MAX(amount) FROM co AS c2 WHERE c2.uid = cu.id) ORDER BY cu.id",
        );
        assert_eq!(
            rows,
            vec![vec![s("a"), Value::Int(7)], vec![s("b"), Value::Int(3)]]
        );
        assert_eq!(
            db.affected("UPDATE cu SET name = (SELECT note FROM cp WHERE cp.oid IN (SELECT id FROM co WHERE co.uid = cu.id) LIMIT 1) WHERE id = 2"),
            1
        );
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id = 2");
        assert_eq!(rows, vec![vec![s("q")]]);
        assert_eq!(
            db.affected("DELETE FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id)"),
            2
        );
        let (_, rows) = db.rows("SELECT id FROM cu ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);

        // Error codes: scalar multiple rows, wrong column counts, unknown
        // column, ambiguous outer reference.
        assert_eq!(db.err("SELECT (SELECT uid FROM co) AS x").code, 1242);
        assert_eq!(db.err("SELECT (SELECT uid, amount FROM co LIMIT 1)").code, 1241);
        assert_eq!(db.err("SELECT name FROM cu WHERE id IN (SELECT uid, amount FROM co)").code, 1241);
        assert_eq!(db.err("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = nope)").code, 1054);
        db.run("CREATE TABLE emptyish (v INT)");
        assert_eq!(
            db.err("SELECT shadow1.id FROM shadow1 JOIN shadow2 ON shadow1.id = shadow2.id WHERE EXISTS (SELECT 1 FROM emptyish WHERE v = id)").code,
            1052
        );
    }

    #[test]
    fn databases_users_and_privileges() {
        let mut db = Db::new();

        // Databases catalog and isolation
        db.run("CREATE DATABASE app1");
        assert_eq!(db.err("CREATE DATABASE app1").code, 1007);
        db.run("CREATE DATABASE IF NOT EXISTS app1");
        db.run("CREATE DATABASE app2");
        let (_, rows) = db.rows("SHOW DATABASES");
        for name in ["app1", "app2", "yasql", "information_schema"] {
            assert!(
                rows.iter().any(|r| r[0] == s(name)),
                "SHOW DATABASES missing {}: {:?}",
                name,
                rows
            );
        }
        let (_, rows) = db.rows("SELECT SCHEMA_NAME FROM information_schema.schemata ORDER BY SCHEMA_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("app1")],
                vec![s("app2")],
                vec![s("information_schema")],
                vec![s("yasql")],
            ]
        );
        db.run("CREATE TABLE app1.t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO app1.t VALUES (1, 'app')");
        db.run("CREATE VIEW app1.v AS SELECT v FROM app1.t");
        let (_, rows) = db.rows("SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA = 'app1' ORDER BY TABLE_NAME");
        assert_eq!(
            rows,
            vec![vec![s("app1"), s("t")], vec![s("app1"), s("v")]]
        );
        db.run("USE app1");
        db.run("CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO u VALUES (1, 'current')");
        let (_, rows) = db.rows("SELECT v FROM t");
        assert_eq!(rows, vec![vec![s("app")]]);
        let (_, rows) = db.rows("SELECT v FROM u");
        assert_eq!(rows, vec![vec![s("current")]]);
        db.run("USE yasql");
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'current')");
        let (_, rows) = db.rows("SELECT v FROM app1.t");
        assert_eq!(rows, vec![vec![s("app")]]);
        assert_eq!(db.err("CREATE TABLE nodb.t (id INT)").code, 1049);
        db.run("DROP DATABASE app1");
        assert_eq!(db.err("SELECT * FROM app1.t").code, 1146);
        assert_eq!(db.err("USE app1").code, 1049);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA = 'app1'");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(db.err("DROP DATABASE missing_db").code, 1008);
        db.run("DROP DATABASE IF EXISTS missing_db");
        // Dropping a non-empty database removes its tables.
        db.run("CREATE TABLE app2.x (a INT)");
        db.run("INSERT INTO app2.x VALUES (1)");
        db.run("DROP DATABASE app2");
        assert_eq!(db.err("SELECT * FROM app2.x").code, 1146);

        // Users, authentication data, grants and authorization checks
        db.run("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'");
        assert_eq!(
            db.err("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'").code,
            1396
        );
        db.run("CREATE USER IF NOT EXISTS 'alice'@'localhost' IDENTIFIED BY 'pw123'");
        db.run("CREATE USER 'bob' IDENTIFIED BY 'pw2'");
        let stored = db.storage.get_user("alice").expect("alice stored");
        assert_eq!(stored.password, "pw123");
        assert_eq!(stored.host, "localhost");

        let mut alice = Session::new(2, "alice");
        macro_rules! alice_err {
            ($sql:expr) => {
                db.run_as(&mut alice, $sql).unwrap_err().code
            };
        }
        assert_eq!(alice_err!("SELECT * FROM yasql.t"), 1142);
        assert_eq!(alice_err!("INSERT INTO yasql.t VALUES (9, 'x')"), 1142);
        assert_eq!(alice_err!("CREATE DATABASE denied_db"), 1044);
        assert_eq!(alice_err!("USE yasql"), 1044);
        assert_eq!(alice_err!("SHOW TABLES"), 1044);
        let (_, rows) = match db.run_as(&mut alice, "SHOW DATABASES").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("information_schema")]]);

        // Table-level grant then database-level ALL
        db.run("GRANT SELECT ON yasql.t TO 'alice'@'localhost'");
        let (_, rows) = match db.run_as(&mut alice, "SELECT v FROM yasql.t").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("current")]]);
        assert_eq!(alice_err!("INSERT INTO yasql.t VALUES (2, 'no')"), 1142);
        db.run("CREATE TABLE yasql.t2 (a INT)");
        assert_eq!(alice_err!("SELECT * FROM yasql.t2"), 1142);
        db.run("GRANT ALL ON yasql.* TO 'alice'@'localhost'");
        match db.run_as(&mut alice, "CREATE TABLE tmp_priv (a INT)").unwrap() {
            Outcome::Ok { .. } => {}
            other => panic!("unexpected {:?}", other),
        }
        db.run_as(&mut alice, "INSERT INTO tmp_priv VALUES (1)").unwrap();
        db.run_as(&mut alice, "UPDATE tmp_priv SET a = 2").unwrap();
        db.run_as(&mut alice, "CREATE INDEX tmp_idx ON tmp_priv (a)").unwrap();
        db.run_as(&mut alice, "DROP INDEX tmp_idx ON tmp_priv").unwrap();
        db.run_as(&mut alice, "DELETE FROM tmp_priv").unwrap();
        db.run_as(&mut alice, "DROP TABLE tmp_priv").unwrap();
        assert_eq!(alice_err!("GRANT SELECT ON yasql.* TO 'bob'"), 1227);
        assert_eq!(alice_err!("CREATE USER 'x' IDENTIFIED BY 'y'"), 1227);
        assert_eq!(alice_err!("DROP USER 'bob'"), 1227);
        assert_eq!(alice_err!("DROP VIEW otherdb.v"), 1142);

        // Per-database SELECT for bob; SHOW DATABASES visibility and REVOKE
        db.run("CREATE DATABASE db2");
        db.run("CREATE TABLE db2.t2 (a INT)");
        db.run("INSERT INTO db2.t2 VALUES (7)");
        db.run("GRANT SELECT ON db2.* TO 'bob'@'%'");
        let mut bob = Session::new(3, "bob");
        let (_, rows) = match db.run_as(&mut bob, "SHOW DATABASES").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("db2")], vec![s("information_schema")]]);
        match db.run_as(&mut bob, "SELECT a FROM db2.t2").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Int(7)]]),
            other => panic!("unexpected {:?}", other),
        }
        assert_eq!(
            db.run_as(&mut bob, "INSERT INTO db2.t2 VALUES (8)").unwrap_err().code,
            1142
        );
        db.run("REVOKE SELECT ON db2.* FROM 'bob'@'%'");
        assert_eq!(
            db.run_as(&mut bob, "SELECT a FROM db2.t2").unwrap_err().code,
            1142
        );

        // SHOW GRANTS
        let (_, rows) = db.rows("SHOW GRANTS");
        assert!(rows[0][0].to_text().unwrap().contains("GRANT ALL PRIVILEGES ON *.* TO 'root'@'localhost' WITH GRANT OPTION"));
        let (_, rows) = db.rows("SHOW GRANTS FOR 'alice'@'localhost'");
        let grants_text: Vec<String> = rows
            .iter()
            .map(|r| r[0].to_text().unwrap())
            .collect();
        assert!(grants_text.iter().any(|g| g.contains("GRANT ALL PRIVILEGES ON `yasql`.* TO 'alice'@'localhost'")));
        let (_, rows) = db.rows("SHOW GRANTS FOR 'bob'@'%'");
        assert!(rows[0][0].to_text().unwrap().contains("GRANT USAGE ON *.* TO 'bob'@'%'"));

        // DROP USER
        db.run("DROP USER 'alice'@'localhost'");
        assert_eq!(db.err("DROP USER 'alice'@'localhost'").code, 1396);
        db.run("DROP USER IF EXISTS 'alice'@'localhost'");
        assert_eq!(alice_err!("SELECT v FROM yasql.t"), 1142);
        db.run("DROP USER 'bob'@'%'");
    }

    #[test]
    fn fast_wal_engine_fast_paths_and_wal_recovery() {
        use std::sync::Arc;
        use yasql_storage_fast::FastWalStorage;
        let dir = std::env::temp_dir().join(format!(
            "yasql-fast-engine-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        {
            let storage = Arc::new(FastWalStorage::open(&dir).expect("open"));
            let mut session = Session::new(1, "root");
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE load (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))").unwrap();
            execute_sql(storage.as_ref(), &mut session, "CREATE INDEX idx_load_w ON load (w)").unwrap();
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE ctr (id INT PRIMARY KEY, n INT)").unwrap();
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO ctr VALUES (1, 0)").unwrap();
            for i in 0..8 {
                execute_sql(
                    storage.as_ref(),
                    &mut session,
                    &format!("INSERT INTO load (w, v) VALUES ({}, 'row-{}')", i % 2, i),
                )
                .unwrap();
            }
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT v FROM load WHERE w = 0 ORDER BY id DESC LIMIT 3",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![s("row-6")], vec![s("row-4")], vec![s("row-2")]]);
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT id, v FROM load WHERE id = 2",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(2), s("row-1")]]);
            for _ in 0..3 {
                execute_sql(
                    storage.as_ref(),
                    &mut session,
                    "UPDATE ctr SET n = n + 1 WHERE id = 1",
                )
                .unwrap();
            }
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT n FROM ctr WHERE id = 1",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(3)]]);
            execute_sql(storage.as_ref(), &mut session, "CREATE DATABASE cs_db DEFAULT CHARACTER SET latin1 COLLATE latin1_swedish_ci").unwrap();
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE cs_g (id INT PRIMARY KEY, s VARCHAR(16) CHARACTER SET gbk)").unwrap();
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO cs_g VALUES (1, '中文')").unwrap();
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE cs_b (id INT PRIMARY KEY, s VARCHAR(8) CHARACTER SET binary)").unwrap();
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO cs_b VALUES (1, X'00FF')").unwrap();
            // Simulate a crash before checkpoint: drop without running Drop so
            // recovery must replay the persisted WAL frames.
            std::mem::forget(storage);
        }
        {
            let storage = Arc::new(FastWalStorage::open(&dir).expect("reopen"));
            let mut session = Session::new(2, "root");
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT n FROM ctr WHERE id = 1",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(3)]]);
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT COUNT(*) FROM load",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(8)]]);
            let Outcome::Rows { rows, .. } = execute_sql(
                storage.as_ref(),
                &mut session,
                "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='cs_db'",
            )
            .unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![s("latin1"), s("latin1_swedish_ci")]]);
            let Outcome::Rows { rows, .. } = execute_sql(storage.as_ref(), &mut session, "SELECT HEX(s), LENGTH(s), CHARSET(s) FROM cs_g").unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![s("D6D0CEC4"), Value::Int(4), s("gbk")]]);
            let Outcome::Rows { rows, .. } = execute_sql(storage.as_ref(), &mut session, "SELECT HEX(s) FROM cs_b").unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![s("00FF")]]);
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE c_u (id INT PRIMARY KEY, u VARCHAR(8) UNIQUE COLLATE utf8mb4_general_ci)").unwrap();
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO c_u VALUES (1, 'a')").unwrap();
            assert_eq!(execute_sql(storage.as_ref(), &mut session, "INSERT INTO c_u VALUES (2, 'A')").unwrap_err().code, 1062);
            let Outcome::Rows { rows, .. } = execute_sql(storage.as_ref(), &mut session, "SELECT id FROM c_u WHERE u = 'A'").unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(1)]]);
            execute_sql(storage.as_ref(), &mut session, "CREATE TABLE c_p (id INT PRIMARY KEY, v VARCHAR(8))").unwrap();
            execute_sql(storage.as_ref(), &mut session, "CREATE UNIQUE INDEX uk_cp ON c_p (v(2))").unwrap();
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO c_p VALUES (1, 'ab1')").unwrap();
            assert_eq!(execute_sql(storage.as_ref(), &mut session, "INSERT INTO c_p VALUES (2, 'ab2')").unwrap_err().code, 1062);
            execute_sql(storage.as_ref(), &mut session, "INSERT INTO c_p VALUES (3, 'cd1')").unwrap();
            let Outcome::Rows { rows, .. } = execute_sql(storage.as_ref(), &mut session, "SELECT id FROM c_p WHERE v='ab1'").unwrap() else { panic!("expected rows") };
            assert_eq!(rows, vec![vec![Value::Int(1)]]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

