use super::*;

    #[test]
    fn update_and_delete() {
        let mut db = Db::new();
        db.seed();
        assert_eq!(db.affected("UPDATE t SET score = 10.0 WHERE name = 'alice'"), 1);
        assert_eq!(db.affected("UPDATE t SET name = 'bobby' WHERE id = 2"), 1);
        let (_, rows) = db.rows("SELECT name, score FROM t WHERE id <= 2 ORDER BY id");
        assert_eq!(rows[0], vec![s("alice"), Value::Double(10.0)]);
        assert_eq!(rows[1], vec![s("bobby"), Value::Double(7.0)]);

        // expression referencing the old row value
        db.run("UPDATE t SET score = score + 1 WHERE id = 1");
        let (_, rows) = db.rows("SELECT score FROM t WHERE id = 1");
        assert_eq!(rows[0][0], Value::Double(11.0));

        assert_eq!(db.affected("DELETE FROM t WHERE id = 3"), 1);
        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    }

    #[test]
    fn distinct_case_cast() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT, grp VARCHAR(4))");
        db.run("INSERT INTO s VALUES (1,'a'),(2,'a'),(3,'b')");

        let (_, rows) = db.rows("SELECT DISTINCT grp FROM s ORDER BY grp");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT grp FROM s");
        assert_eq!(rows.len(), 3, "without DISTINCT duplicates stay");

        let (_, rows) = db.rows(
            "SELECT CASE WHEN id = 1 THEN 'one' WHEN id = 2 THEN 'two' ELSE 'many' END AS label FROM s ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![vec![s("one")], vec![s("two")], vec![s("many")]]
        );
        // CASE with an operand compares for equality
        let (_, rows) = db.rows("SELECT CASE grp WHEN 'a' THEN 1 ELSE 0 END FROM s ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(0)]]);
        // no ELSE yields NULL
        let (_, rows) = db.rows("SELECT CASE WHEN id = 99 THEN 'x' END FROM s LIMIT 1");
        assert_eq!(rows[0][0], Value::Null);

        let (_, rows) = db.rows("SELECT CAST('42' AS SIGNED) + 1, CAST(7 AS CHAR)");
        assert_eq!(rows[0][0], Value::Int(43));
        assert_eq!(rows[0][1], s("7"));
        let (_, rows) = db.rows("SELECT CAST(3.9 AS SIGNED), CAST('1.5' AS DECIMAL(10,1))");
        assert_eq!(rows[0][0], Value::Int(3));
        assert_eq!(rows[0][1], Value::Decimal(15, 1));
        // DECIMAL without a scale rounds to an integer
        let (_, rows) = db.rows("SELECT CAST('1.5' AS DECIMAL)");
        assert_eq!(rows[0][0], Value::Decimal(2, 0));
    }

    #[test]
    fn inner_and_left_joins() {
        let mut db = Db::new();
        db.run("CREATE TABLE a (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE b (id INT PRIMARY KEY, a_id INT, tag VARCHAR(8))");
        db.run("INSERT INTO a VALUES (1,'one'),(2,'two'),(3,'three')");
        db.run("INSERT INTO b VALUES (10,1,'x'),(11,1,'y'),(12,2,'z')");

        let (_, rows) = db.rows("SELECT a.name, b.tag FROM a JOIN b ON a.id = b.a_id ORDER BY a.id, b.id");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec![s("one"), s("x")]);
        assert_eq!(rows[2], vec![s("two"), s("z")]);

        let (_, rows) =
            db.rows("SELECT a.name, b.tag FROM a LEFT JOIN b ON a.id = b.a_id ORDER BY a.id, b.id");
        assert_eq!(rows.len(), 4, "LEFT JOIN keeps the unmatched row");
        assert_eq!(rows[3], vec![s("three"), Value::Null]);

        // aliases
        let (_, rows) = db.rows("SELECT x.name FROM a AS x WHERE x.id = 2");
        assert_eq!(rows[0][0], s("two"));

        // SELECT * spans both tables
        let (cols, rows) = db.rows("SELECT * FROM a JOIN b ON a.id = b.a_id ORDER BY b.id LIMIT 1");
        assert_eq!(cols.len(), 5);
        assert_eq!(rows.len(), 1);

        // ambiguous unqualified column
        assert_eq!(
            db.err("SELECT id FROM a JOIN b ON a.id = b.a_id").code,
            1052
        );
        // qualifying resolves it
        let (_, rows) =
            db.rows("SELECT a.id FROM a JOIN b ON a.id = b.a_id ORDER BY b.id LIMIT 1");
        assert_eq!(rows[0][0], Value::Int(1));

        // aggregates over a join
        let (_, rows) = db.rows(
            "SELECT a.name, COUNT(*) AS n FROM a JOIN b ON a.id = b.a_id GROUP BY a.name ORDER BY a.name",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![s("one"), Value::Int(2)]);
        assert_eq!(rows[1], vec![s("two"), Value::Int(1)]);

        // LEFT JOIN + aggregate counts the null side as a row
        let (_, rows) = db.rows(
            "SELECT COUNT(*) FROM a LEFT JOIN b ON a.id = b.a_id",
        );
        assert_eq!(rows[0][0], Value::Int(4));
    }

    #[test]
    fn real_types_decimal_dates_and_times() {
        let mut db = Db::new();
        db.run("CREATE TABLE m (id INT PRIMARY KEY, price DECIMAL(10,2), d DATE, ts DATETIME, t TIME)");
        db.run("INSERT INTO m VALUES (1, 12.345, '2024-02-29', '2024-02-29 10:11:12', '10:11:12')");

        let (_, rows) = db.rows("SELECT price, d, ts, t FROM m");
        assert_eq!(rows[0][0], Value::Decimal(1235, 2), "0.005 rounds away from zero");
        assert_eq!(rows[0][1], s("2024-02-29"));
        assert_eq!(rows[0][2], s("2024-02-29 10:11:12"));
        assert_eq!(rows[0][3], s("10:11:12"));

        // text rendering keeps the declared scale
        let (_, rows) = db.rows("SELECT price FROM m");
        assert_eq!(rows[0][0].to_text().as_deref(), Some("12.35"));
        let (_, rows) = db.rows("SELECT 1.5 + 0");
        assert_eq!(rows[0][0], Value::Double(1.5));

        // declared types show up in DESCRIBE
        let (_, rows) = db.rows("DESCRIBE m");
        assert_eq!(rows[1][1], s("decimal(10,2)"));
        assert_eq!(rows[2][1], s("date"));
        assert_eq!(rows[3][1], s("datetime"));
        assert_eq!(rows[4][1], s("time"));

        // invalid values are rejected with MySQL codes
        assert_eq!(
            db.err("INSERT INTO m (id, d) VALUES (2, '2024-13-01')").code,
            1292
        );
        assert_eq!(
            db.err("INSERT INTO m (id, price) VALUES (3, 'abc')").code,
            1292
        );
        // precision overflow
        assert_eq!(
            db.err("INSERT INTO m (id, price) VALUES (4, 123456789.01)").code,
            1264
        );

        // date functions still work on DATE columns
        let (_, rows) = db.rows("SELECT YEAR(d), DATEDIFF(ts, d) FROM m WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(2024));
        assert_eq!(rows[0][1], Value::Int(0));
    }

    #[test]
    fn commit_rechecks_unique_keys_against_live_data() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE u (id INT PRIMARY KEY)").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (1)").unwrap();

        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (2)").unwrap();
        // another session commits the same key first
        run(&storage, &mut b, "INSERT INTO u VALUES (2)").unwrap();
        let err = run(&storage, &mut a, "COMMIT").unwrap_err();
        assert_eq!(err.code, 1062, "commit must re-validate unique keys");
        // nothing from the aborted transaction is visible
        let out = run(&storage, &mut a, "SELECT id FROM u ORDER BY id").unwrap();
        match out {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn concurrent_auto_increment_is_unique() {
        use std::sync::Arc;
        use std::thread;

        let storage = Arc::new(MemoryStorage::new());
        let mut setup = Session::new(1, "root");
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)",
        )
        .unwrap();

        let mut handles = Vec::new();
        for t in 0..4 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(100 + t, "root");
                for i in 0..50 {
                    execute_sql(
                        s.as_ref(),
                        &mut sess,
                        &format!("INSERT INTO ai (v) VALUES ({})", i),
                    )
                    .expect("concurrent insert");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let mut sess = Session::new(1, "root");
        match execute_sql(storage.as_ref(), &mut sess, "SELECT id FROM ai").unwrap() {
            Outcome::Rows { rows, .. } => {
                assert_eq!(rows.len(), 200);
                let mut ids: Vec<i64> = rows.iter().filter_map(|r| r[0].as_i64()).collect();
                ids.sort_unstable();
                ids.dedup();
                assert_eq!(ids.len(), 200, "auto-increment ids must be unique");
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn drop_truncate_and_if_exists() {
        let mut db = Db::new();
        db.seed();
        db.run("CREATE TABLE IF NOT EXISTS t (x INT)");
        assert_eq!(db.rows("SELECT * FROM t").1.len(), 3);

        db.run("TRUNCATE TABLE t");
        assert!(db.rows("SELECT * FROM t").1.is_empty());
        // auto increment restarts
        match db.run("INSERT INTO t (name) VALUES ('new')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 1),
            other => panic!("unexpected {:?}", other),
        }

        db.run("DROP TABLE t");
        assert_eq!(db.err("SELECT * FROM t").code, 1146);
        db.run("DROP TABLE IF EXISTS t");
    }

    #[test]
    fn prepare_reports_params_and_columns() {
        let mut db = Db::new();
        db.seed();
        let (n, cols) = prepare(&db.storage, &db.session, "SELECT id, name FROM t WHERE id = ?").unwrap();
        assert_eq!(n, 1);
        assert_eq!(cols.iter().map(|c| c.name.to_string()).collect::<Vec<_>>(), vec!["id", "name"]);

        let (n, cols) = prepare(&db.storage, &db.session, "INSERT INTO t (name) VALUES (?)").unwrap();
        assert_eq!(n, 1);
        assert!(cols.is_empty());

        let (n, cols) = prepare(&db.storage, &db.session, "SELECT 1 FROM t WHERE name = ? AND id > ?").unwrap();
        assert_eq!(n, 2);
        assert_eq!(cols.len(), 1);

        // syntax errors surface at prepare time
        assert_eq!(prepare(&db.storage, &db.session, "SELEC ?").unwrap_err().code, 1064);
        // unknown table too
        assert_eq!(prepare(&db.storage, &db.session, "SELECT * FROM nope").unwrap_err().code, 1146);
    }

    #[test]
    fn auto_increment_counter_tracks_deleted_high_ids_in_txns() {
        let mut db = Db::new();
        db.run("CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
        db.run("INSERT INTO ai (v) VALUES (10), (20), (30)");
        db.run("DELETE FROM ai WHERE id = 3");
        db.run("INSERT INTO ai (v) VALUES (40)");
        let (_, rows) = db.rows("SELECT id FROM ai ORDER BY id");
        assert_eq!(
            rows,
            vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(4)]]
        );
        db.run("BEGIN");
        db.run("INSERT INTO ai (v) VALUES (50)");
        db.run("COMMIT");
        db.run("BEGIN");
        db.run("DELETE FROM ai WHERE id = 5");
        db.run("COMMIT");
        db.run("INSERT INTO ai (v) VALUES (60)");
        let (_, rows) = db.rows("SELECT id FROM ai ORDER BY id DESC LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(6)]]);
    }

    #[test]
    fn foreign_keys_and_cascade_actions() {
        let mut db = Db::new();
        db.run("CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE c (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_c FOREIGN KEY (pid) REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE)");
        db.run("INSERT INTO p VALUES (1,'a'),(2,'b')");
        db.run("INSERT INTO c VALUES (10,1),(11,2),(12,NULL)");
        assert_eq!(db.err("INSERT INTO c VALUES (13,99)").code, 1452);
        assert_eq!(db.affected("DELETE FROM p WHERE id = 1"), 1);
        let (_, rows) = db.rows("SELECT id FROM c ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(11)], vec![Value::Int(12)]]);
        assert_eq!(db.affected("UPDATE p SET id = 20 WHERE id = 2"), 1);
        let (_, rows) = db.rows("SELECT pid FROM c WHERE id = 11");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);
        assert_eq!(db.err("UPDATE c SET pid = 999 WHERE id = 12").code, 1452);

        // SET NULL on delete and update.
        db.run("CREATE TABLE p2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE c2 (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_c2 FOREIGN KEY (pid) REFERENCES p2(id) ON DELETE SET NULL ON UPDATE SET NULL)");
        db.run("INSERT INTO p2 VALUES (1),(2)");
        db.run("INSERT INTO c2 VALUES (1,1),(2,2)");
        db.run("DELETE FROM p2 WHERE id = 1");
        db.run("UPDATE p2 SET id = 30 WHERE id = 2");
        let (_, rows) = db.rows("SELECT pid FROM c2 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Null], vec![Value::Null]]);

        // RESTRICT and NO ACTION block parent changes.
        db.run("CREATE TABLE pr (id INT PRIMARY KEY)");
        db.run("CREATE TABLE cr (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_r FOREIGN KEY (pid) REFERENCES pr(id) ON DELETE RESTRICT ON UPDATE NO ACTION)");
        db.run("INSERT INTO pr VALUES (1)");
        db.run("INSERT INTO cr VALUES (1,1)");
        assert_eq!(db.err("DELETE FROM pr WHERE id = 1").code, 1451);
        assert_eq!(db.err("UPDATE pr SET id = 2 WHERE id = 1").code, 1451);
        assert_eq!(db.affected("DELETE FROM cr WHERE id = 1"), 1);
        assert_eq!(db.affected("DELETE FROM pr WHERE id = 1"), 1);

        // NoAction behaves like restrict; empty child table allows parent change.
        db.run("CREATE TABLE pr2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE cr2 (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES pr2(id) ON DELETE NO ACTION)");
        db.run("INSERT INTO pr2 VALUES (1)");
        db.run("INSERT INTO cr2 VALUES (1,1)");
        assert_eq!(db.err("DELETE FROM pr2 WHERE id = 1").code, 1451);
        db.run("DELETE FROM cr2 WHERE id = 1");
        db.run("DELETE FROM pr2 WHERE id = 1");

        // Multi-level cascade.
        db.run("CREATE TABLE g (id INT PRIMARY KEY)");
        db.run("CREATE TABLE mid (id INT PRIMARY KEY, gid INT, CONSTRAINT fk_mid FOREIGN KEY (gid) REFERENCES g(id) ON DELETE CASCADE)");
        db.run("CREATE TABLE leaf (id INT PRIMARY KEY, mid_id INT, CONSTRAINT fk_leaf FOREIGN KEY (mid_id) REFERENCES mid(id) ON DELETE CASCADE)");
        db.run("INSERT INTO g VALUES (1)");
        db.run("INSERT INTO mid VALUES (10,1)");
        db.run("INSERT INTO leaf VALUES (100,10)");
        db.run("DELETE FROM g WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM mid");
        assert_eq!(rows[0][0], Value::Int(0));
        let (_, rows) = db.rows("SELECT COUNT(*) FROM leaf");
        assert_eq!(rows[0][0], Value::Int(0));

        // Composite foreign key and non-PK unique referenced column.
        db.run("CREATE TABLE cp (a INT, b INT, PRIMARY KEY (a,b))");
        db.run("CREATE TABLE cc (id INT PRIMARY KEY, ca INT, cb INT, CONSTRAINT fk_cc FOREIGN KEY (ca,cb) REFERENCES cp(a,b) ON DELETE CASCADE)");
        db.run("INSERT INTO cp VALUES (1,2)");
        db.run("INSERT INTO cc VALUES (1,1,2)");
        assert_eq!(db.err("INSERT INTO cc VALUES (2,1,3)").code, 1452);
        db.run("DELETE FROM cp WHERE a = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM cc");
        assert_eq!(rows[0][0], Value::Int(0));
        db.run("CREATE TABLE pu (id INT PRIMARY KEY, code INT UNIQUE)");
        db.run("CREATE TABLE cu (id INT PRIMARY KEY, code INT, CONSTRAINT fk_cu FOREIGN KEY (code) REFERENCES pu(code) ON UPDATE CASCADE)");
        db.run("INSERT INTO pu VALUES (1, 100)");
        db.run("INSERT INTO cu VALUES (1, 100)");
        db.run("UPDATE pu SET code = 200 WHERE id = 1");
        let (_, rows) = db.rows("SELECT code FROM cu WHERE id = 1");
        assert_eq!(rows, vec![vec![Value::Int(200)]]);

        // Self-referencing table with cascade.
        db.run("CREATE TABLE selfref (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_self FOREIGN KEY (pid) REFERENCES selfref(id) ON DELETE CASCADE)");
        db.run("INSERT INTO selfref VALUES (1,NULL),(2,1),(3,2)");
        db.run("DELETE FROM selfref WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM selfref");
        assert_eq!(rows[0][0], Value::Int(0));

        // Triggers see the FK-validated final row.
        db.run("CREATE TABLE pt (id INT PRIMARY KEY)");
        db.run("CREATE TABLE ct (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_ct FOREIGN KEY (pid) REFERENCES pt(id))");
        db.run("INSERT INTO pt VALUES (1)");
        db.run("CREATE TRIGGER ct_bi BEFORE INSERT ON ct FOR EACH ROW SET NEW.pid = 1");
        db.run("INSERT INTO ct VALUES (1, 999)");
        let (_, rows) = db.rows("SELECT pid FROM ct");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);

        // Explicit transaction: a failed FK statement is rolled back without
        // discarding earlier staged work.
        db.run("CREATE TABLE ptx (id INT PRIMARY KEY)");
        db.run("CREATE TABLE ctx (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_ctx FOREIGN KEY (pid) REFERENCES ptx(id) ON DELETE RESTRICT ON UPDATE RESTRICT)");
        db.run("INSERT INTO ptx VALUES (1),(2)");
        db.run("INSERT INTO ctx VALUES (1,1)");
        db.run("BEGIN");
        db.run("INSERT INTO ptx VALUES (3)");
        assert_eq!(db.err("UPDATE ptx SET id = 9 WHERE id = 1").code, 1451);
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT id FROM ptx ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(3)]]);
    }

    #[test]
    fn isolation_levels_locks_and_deadlock() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::Duration;

        let storage = Arc::new(MemoryStorage::new());
        let run = |s: &MemoryStorage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        let mut admin = Session::new(1, "root");
        run(&storage, &mut admin, "CREATE TABLE iso (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut admin, "INSERT INTO iso VALUES (1, 10), (2, 20)").unwrap();

        // Isolation variable / SET forms
        let mut sess2 = Session::new(2, "root");
        let vals = |sess: &mut Session, sql: &str| -> Vec<Value> {
            match run(&storage, sess, sql).unwrap() {
                Outcome::Rows { rows, .. } => rows.into_iter().next().unwrap_or_default(),
                other => panic!("unexpected {:?}", other),
            }
        };
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("REPEATABLE-READ"));
        run(&storage, &mut sess2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("READ-COMMITTED"));
        assert_eq!(vals(&mut sess2, "SELECT @@tx_isolation")[0], s("READ-COMMITTED"));
        run(&storage, &mut sess2, "SET tx_isolation = 'READ-UNCOMMITTED'").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("READ-UNCOMMITTED"));
        run(&storage, &mut sess2, "SET @@session.transaction_isolation = 'SERIALIZABLE'").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("SERIALIZABLE"));
        run(&storage, &mut sess2, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut sess2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .unwrap_err()
                .code,
            1568
        );
        run(&storage, &mut sess2, "ROLLBACK").unwrap();
        run(&storage, &mut admin, "SET GLOBAL TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        assert_eq!(storage.global_isolation(), IsolationLevel::ReadCommitted);
        run(&storage, &mut sess2, "SET GLOBAL TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();

        // READ UNCOMMITTED dirty read, rollback clears overlay
        let mut a = Session::new(10, "root");
        let mut ru = Session::new(11, "root");
        let mut rr = Session::new(12, "root");
        let mut rc = Session::new(13, "root");
        run(&storage, &mut ru, "SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED").unwrap();
        run(&storage, &mut rc, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "UPDATE iso SET v = 110 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut ru, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(110));
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        run(&storage, &mut a, "ROLLBACK").unwrap();
        assert_eq!(vals(&mut ru, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));

        // READ COMMITTED sees committed changes between statements; RR does not
        run(&storage, &mut rc, "BEGIN").unwrap();
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        run(&storage, &mut admin, "UPDATE iso SET v = 30 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut rc, "COMMIT").unwrap();
        run(&storage, &mut rr, "BEGIN").unwrap();
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut admin, "UPDATE iso SET v = 40 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut rr, "COMMIT").unwrap();

        // RC rebase preserves local uncommitted writes
        run(&storage, &mut rc, "BEGIN").unwrap();
        run(&storage, &mut rc, "UPDATE iso SET v = 99 WHERE id = 2").unwrap();
        run(&storage, &mut admin, "UPDATE iso SET v = 41 WHERE id = 1").unwrap();
        let (_, rows) = match run(&storage, &mut rc, "SELECT id, v FROM iso ORDER BY id").unwrap() {
            Outcome::Rows { columns, rows } => (columns, rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(
            rows,
            vec![vec![Value::Int(1), Value::Int(41)], vec![Value::Int(2), Value::Int(99)]]
        );
        run(&storage, &mut rc, "COMMIT").unwrap();

        // Explicit lock wait timeout 1205 and lock release on commit
        let mut la = Session::new(20, "root");
        let mut lb = Session::new(21, "root");
        run(&storage, &mut lb, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut la, "BEGIN").unwrap();
        run(&storage, &mut la, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut lb, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut lb, "SELECT v FROM iso WHERE id = 1 FOR UPDATE")
                .unwrap_err()
                .code,
            1205
        );
        assert_eq!(
            run(&storage, &mut lb, "UPDATE iso SET v = 5 WHERE id = 1")
                .unwrap_err()
                .code,
            1205
        );
        run(&storage, &mut la, "COMMIT").unwrap();
        run(&storage, &mut lb, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut lb, "UPDATE iso SET v = 42 WHERE id = 1").unwrap();
        run(&storage, &mut lb, "COMMIT").unwrap();
        assert_eq!(vals(&mut admin, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(42));

        // FOR SHARE compatibility and writer blocking
        let mut sa = Session::new(22, "root");
        let mut sb = Session::new(23, "root");
        run(&storage, &mut sb, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut sa, "BEGIN").unwrap();
        run(&storage, &mut sa, "SELECT v FROM iso WHERE id = 1 FOR SHARE").unwrap();
        run(&storage, &mut sb, "BEGIN").unwrap();
        run(&storage, &mut sb, "SELECT v FROM iso WHERE id = 1 FOR SHARE").unwrap();
        assert_eq!(
            run(&storage, &mut sb, "UPDATE iso SET v = 1 WHERE id = 1")
                .unwrap_err()
                .code,
            1205
        );
        run(&storage, &mut sa, "COMMIT").unwrap();
        run(&storage, &mut sb, "UPDATE iso SET v = 43 WHERE id = 1").unwrap();
        run(&storage, &mut sb, "COMMIT").unwrap();
        assert_eq!(vals(&mut admin, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(43));

        // SERIALIZABLE plain SELECT holds table shared lock, blocks insert
        let mut ser = Session::new(30, "root");
        let mut wi = Session::new(31, "root");
        run(&storage, &mut ser, "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE").unwrap();
        run(&storage, &mut wi, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut ser, "BEGIN").unwrap();
        run(&storage, &mut ser, "SELECT COUNT(*) FROM iso").unwrap();
        run(&storage, &mut wi, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut wi, "INSERT INTO iso VALUES (3, 3)").unwrap_err().code,
            1205
        );
        run(&storage, &mut ser, "COMMIT").unwrap();
        run(&storage, &mut wi, "INSERT INTO iso VALUES (3, 3)").unwrap();
        run(&storage, &mut wi, "COMMIT").unwrap();

        // Deadlock: two transactions lock row 1 / row 2 then cross-lock
        let barrier = Arc::new(Barrier::new(2));
        let (txa, rxa) = std::sync::mpsc::channel();
        let (txb, rxb) = std::sync::mpsc::channel();
        let st_a = storage.clone();
        let bar_a = barrier.clone();
        let ha = thread::spawn(move || {
            let mut sess = Session::new(40, "root");
            execute_sql(st_a.as_ref(), &mut sess, "BEGIN").unwrap();
            execute_sql(
                st_a.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 1 FOR UPDATE",
            )
            .unwrap();
            bar_a.wait();
            let res = execute_sql(
                st_a.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 2 FOR UPDATE",
            );
            let code = res.as_ref().err().map(|e| e.code);
            let _ = execute_sql(st_a.as_ref(), &mut sess, "COMMIT");
            txa.send(code).unwrap();
        });
        let st_b = storage.clone();
        let bar_b = barrier.clone();
        let hb = thread::spawn(move || {
            let mut sess = Session::new(41, "root");
            execute_sql(st_b.as_ref(), &mut sess, "BEGIN").unwrap();
            execute_sql(
                st_b.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 2 FOR UPDATE",
            )
            .unwrap();
            bar_b.wait();
            thread::sleep(Duration::from_millis(50));
            let res = execute_sql(
                st_b.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 1 FOR UPDATE",
            );
            let code = res.as_ref().err().map(|e| e.code);
            let _ = execute_sql(st_b.as_ref(), &mut sess, "ROLLBACK");
            txb.send(code).unwrap();
        });
        ha.join().unwrap();
        hb.join().unwrap();
        let ca = rxa.recv().unwrap();
        let cb = rxb.recv().unwrap();
        assert!(
            (ca == Some(1213) && cb.is_none()) || (cb == Some(1213) && ca.is_none()),
            "expected exactly one deadlock victim, got a={:?}, b={:?}",
            ca,
            cb
        );
        // victim rolled back and both row locks are released
        let mut after = Session::new(42, "root");
        run(&storage, &mut after, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut after, "BEGIN").unwrap();
        run(&storage, &mut after, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut after, "SELECT v FROM iso WHERE id = 2 FOR UPDATE").unwrap();
        run(&storage, &mut after, "ROLLBACK").unwrap();

        // Concurrent increments with SELECT ... FOR UPDATE serialise on the row
        run(&storage, &mut admin, "CREATE TABLE lockctr (id INT PRIMARY KEY, n INT)").unwrap();
        run(&storage, &mut admin, "INSERT INTO lockctr VALUES (1, 0)").unwrap();
        let bar = Arc::new(Barrier::new(4));
        let mut hs = Vec::new();
        for i in 0..4u32 {
            let st = storage.clone();
            let b = bar.clone();
            hs.push(thread::spawn(move || {
                let mut sess = Session::new(100 + i, "root");
                b.wait();
                for _ in 0..8 {
                    execute_sql(st.as_ref(), &mut sess, "BEGIN").unwrap();
                    execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "SELECT n FROM lockctr WHERE id = 1 FOR UPDATE",
                    )
                    .unwrap();
                    execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "UPDATE lockctr SET n = n + 1 WHERE id = 1",
                    )
                    .unwrap();
                    execute_sql(st.as_ref(), &mut sess, "COMMIT").unwrap();
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(vals(&mut admin, "SELECT n FROM lockctr WHERE id = 1")[0], Value::Int(32));
    }



#[test]
fn mysql_execute_sql_routes_through_ir_cache() {
    let mut db = Db::new();
    let before = yasql_ir::runtime().stats();
    let (_, rows) = db.rows("SELECT 4242 + 1 AS yasql_ir_marker");
    assert_eq!(rows, vec![vec![Value::Int(4243)]]);
    let mid = yasql_ir::runtime().stats();
    let (_, rows2) = db.rows("SELECT 4242 + 1 AS yasql_ir_marker");
    assert_eq!(rows2, rows);
    let after = yasql_ir::runtime().stats();
    assert!(mid.executions > before.executions);
    assert!(after.executions > mid.executions);
    assert!(after.cache_hits > mid.cache_hits, "second identical SQL must hit IR plan cache: before={before:?} mid={mid:?} after={after:?}");
}

#[test]
fn unsupported_function_and_aggregate_order_regressions() {
    let mut db = Db::new();
    db.seed();
    // Scalar/hash/date/regex/JSON/UUID/compression functions.
    let (_, rows) = db.rows(
        "SELECT CRC32('123456789'), BIN(10), TO_DAYS('2024-04-15'), FROM_DAYS(739356)",
    );
    assert_eq!(rows[0][0], Value::Int(3421780262));
    assert_eq!(rows[0][1], s("1010"));
    assert_eq!(rows[0][2], Value::Int(739356));
    assert_eq!(rows[0][3], s("2024-04-15"));

    let (_, rows) = db.rows("SELECT MD5('abc'), SHA1('abc'), SHA2('abc', 256)");
    assert_eq!(rows[0][0], s("900150983cd24fb0d6963f7d28e17f72"));
    assert_eq!(rows[0][1], s("a9993e364706816aba3e25717850c26c9cd0d89d"));
    assert_eq!(
        rows[0][2],
        s("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );

    let (_, rows) = db.rows("SELECT WEEK('0000-01-01'), WEEKOFYEAR('0000-01-01'), SOUNDEX('é')");
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], Value::Int(52));
    assert_eq!(rows[0][2], s("é000"));

    let (_, rows) = db.rows("SELECT RAND(100)");
    let got = rows[0][0].as_f64().unwrap();
    assert!((got - 0.8165026937796166).abs() < 1e-15, "RAND(100)={got}");
    let (_, rows) = db.rows("SELECT RAND(100) = RAND(100), RAND() = RAND()");
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], Value::Int(0));

    let (_, rows) = db.rows(
        "SELECT LENGTH(COMPRESS(REPEAT('a', 1000))), UNCOMPRESSED_LENGTH(COMPRESS(REPEAT('a', 1000))), UNCOMPRESS(COMPRESS('thisisastring'))",
    );
    assert_eq!(rows[0][0], Value::Int(21));
    assert_eq!(rows[0][1], Value::Int(1000));
    assert_eq!(rows[0][2], Value::Bytes(b"thisisastring".to_vec()));

    let (_, rows) = db.rows(
        "SELECT REGEXP_LIKE('abc','a'), REGEXP_INSTR('abc','b'), REGEXP_SUBSTR('abc','b'), REGEXP_REPLACE('aba','a','x')",
    );
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], Value::Int(2));
    assert_eq!(rows[0][2], s("b"));
    assert_eq!(rows[0][3], s("xbx"));

    let (_, rows) = db.rows(
        "SELECT JSON_UNQUOTE(JSON_SEARCH('[\"abc\"]','one','abc')), JSON_VALUE('{\"a\":\"12\"}','$.a','signed'), JSON_PRETTY(JSON_OBJECT('id',1))",
    );
    assert_eq!(rows[0][0], s("$[0]"));
    assert_eq!(rows[0][1], Value::Int(12));
    assert_eq!(rows[0][2], s("{\n  \"id\": 1\n}"));

    let uuid = "6ccd780c-baba-1026-9564-5b8c656024db";
    let (_, rows) = db.rows(&format!(
        "SELECT IS_UUID('{uuid}'), BIN_TO_UUID(UUID_TO_BIN('{uuid}', 1), 1)"
    ));
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], s(uuid));

    let (cols, rows) = db.rows("SELECT NAME_CONST('abc', 123)");
    assert_eq!(cols, vec!["abc".to_string()]);
    assert_eq!(rows, vec![vec![Value::Int(123)]]);

    let (_, rows) = db.rows(
        "SELECT GET_LOCK('unit-func-lock', 0), IS_FREE_LOCK('unit-func-lock'), IS_USED_LOCK('unit-func-lock'), RELEASE_LOCK('unit-func-lock'), IS_FREE_LOCK('unit-func-lock')",
    );
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], Value::Int(0));
    assert_eq!(rows[0][2], Value::Int(1));
    assert_eq!(rows[0][3], Value::Int(1));
    assert_eq!(rows[0][4], Value::Int(1));

    // Aggregate in ORDER BY, select alias in HAVING/GROUP BY, and nested aggregate errors.
    db.run("CREATE TABLE nums (i INT)");
    db.run("INSERT INTO nums VALUES (1),(2),(3)");
    let (_, rows) = db.rows("SELECT i, SUM(i) FROM nums GROUP BY i ORDER BY SUM(i) DESC");
    assert_eq!(
        rows.iter().map(|r| r[0].as_i64().unwrap()).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    let (_, rows) = db.rows(
        "SELECT i AS k, COUNT(*) FROM nums GROUP BY ((k)) HAVING k >= COUNT(*) ORDER BY k",
    );
    assert_eq!(rows.len(), 3);
    let (_, rows) = db.rows(
        "SELECT FIRST(i), LAST(i) FROM (SELECT i FROM nums ORDER BY i) t",
    );
    assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(3)]]);
    assert_eq!(db.err("SELECT MAX(SUM(i)) FROM nums").code, 1111);
    let (_, rows) = db.rows("SELECT c1 FROM (SELECT i AS c1 FROM nums) x WHERE c1 = 2");
    assert_eq!(rows, vec![vec![Value::Int(2)]]);

    // LAST_INSERT_ID()/FOUND_ROWS() session state.
    db.run("CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
    db.run("INSERT INTO ai (v) VALUES (10)");
    assert_eq!(db.rows("SELECT LAST_INSERT_ID()").1[0][0], Value::Int(1));
    db.run("INSERT INTO ai (id, v) VALUES (100, 20)");
    assert_eq!(db.rows("SELECT LAST_INSERT_ID()").1[0][0], Value::Int(1));

    db.run("CREATE TABLE counts (a INT)");
    db.run("INSERT INTO counts VALUES (1),(1),(2),(3)");
    let _ = db.rows("SELECT SQL_CALC_FOUND_ROWS DISTINCT a AS x FROM counts ORDER BY a LIMIT 1");
    assert_eq!(db.rows("SELECT FOUND_ROWS()").1[0][0], Value::Int(3));
}
