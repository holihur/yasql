use super::*;

    #[test]
    fn create_insert_select() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("SELECT * FROM t ORDER BY id");
        assert_eq!(cols, vec!["id", "name", "score"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec![Value::Int(1), s("alice"), Value::Double(9.5)]);
        assert_eq!(rows[2], vec![Value::Int(3), s("carol"), Value::Null]);
    }

    #[test]
    fn where_order_limit() {
        let mut db = Db::new();
        db.seed();
        db.run("INSERT INTO t (name, score) VALUES ('dave', 5.0), ('erin', 8.0)");

        let (_, rows) = db.rows("SELECT name FROM t WHERE score >= 8.0 ORDER BY score DESC");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("erin")]]);

        let (_, rows) = db.rows("SELECT name FROM t ORDER BY score ASC, name ASC");
        // NULL sorts first ascending
        assert_eq!(
            rows,
            vec![
                vec![s("carol")],
                vec![s("dave")],
                vec![s("bob")],
                vec![s("erin")],
                vec![s("alice")]
            ]
        );

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 1");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id LIMIT 1, 2");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY 1 DESC LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(5)]]);

        // predicates
        let (_, rows) = db.rows("SELECT name FROM t WHERE name LIKE '%o%' ORDER BY name");
        assert_eq!(rows, vec![vec![s("bob")], vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE name NOT LIKE '%o%' ORDER BY name");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("dave")], vec![s("erin")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id IN (1, 3) ORDER BY id");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id NOT IN (1, 3) ORDER BY id");
        assert_eq!(rows.len(), 3);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id BETWEEN 2 AND 4 ORDER BY id");
        assert_eq!(rows.len(), 3);
        let (_, rows) = db.rows("SELECT name FROM t WHERE score IS NULL");
        assert_eq!(rows, vec![vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE score IS NOT NULL ORDER BY id");
        assert_eq!(rows.len(), 4);
        let (_, rows) = db.rows("SELECT name FROM t WHERE NOT id = 1 AND (name = 'bob' OR name = 'carol')");
        assert_eq!(rows, vec![vec![s("bob")], vec![s("carol")]]);
    }

    #[test]
    fn aggregates_and_group_by() {
        let mut db = Db::new();
        db.run("CREATE TABLE g (id INT PRIMARY KEY AUTO_INCREMENT, grp VARCHAR(4), v INT)");
        db.run("INSERT INTO g (grp, v) VALUES ('a', 1), ('a', 2), ('b', 3), ('b', NULL)");

        let (_, rows) = db.rows("SELECT COUNT(*), SUM(v), AVG(v), MIN(v), MAX(v) FROM g");
        assert_eq!(rows[0][0], Value::Int(4));
        assert_eq!(rows[0][1], Value::Int(6));
        assert_eq!(rows[0][2], Value::Double(2.0));
        assert_eq!(rows[0][3], Value::Int(1));
        assert_eq!(rows[0][4], Value::Int(3));

        let (_, rows) = db.rows("SELECT grp, COUNT(*), SUM(v) FROM g GROUP BY grp ORDER BY grp");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![s("a"), Value::Int(2), Value::Int(3)]);
        assert_eq!(rows[1], vec![s("b"), Value::Int(2), Value::Int(3)]);

        // COUNT(col) skips NULL, COUNT(*) does not
        let (_, rows) = db.rows("SELECT grp, COUNT(v) FROM g GROUP BY grp ORDER BY grp");
        assert_eq!(rows[1][1], Value::Int(1));

        // HAVING filters groups
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g GROUP BY grp HAVING COUNT(*) > 1");
        assert_eq!(rows.len(), 2);
        let (_, rows) = db.rows("SELECT grp, SUM(v) FROM g GROUP BY grp HAVING SUM(v) > 2");
        assert_eq!(rows.len(), 2);
        let (_, rows) = db.rows("SELECT grp FROM g GROUP BY grp HAVING SUM(v) > 100");
        assert!(rows.is_empty());

        // DISTINCT aggregates
        let (_, rows) = db.rows("SELECT COUNT(DISTINCT grp), COUNT(DISTINCT v) FROM g");
        assert_eq!(rows[0][0], Value::Int(2));
        assert_eq!(rows[0][1], Value::Int(3));

        // GROUP BY ordinal
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g GROUP BY 1 ORDER BY 1 DESC");
        assert_eq!(rows[0][0], s("b"));

        // ONLY_FULL_GROUP_BY is on by default; disabling it restores relaxed mode
        assert_eq!(db.err("SELECT grp, COUNT(*) FROM g").code, 1055);
        db.run("SET sql_mode = ''");
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1], Value::Int(4));
        db.run("SET sql_mode = 'ONLY_FULL_GROUP_BY'");
        assert_eq!(db.err("SELECT grp, COUNT(*) FROM g").code, 1055);

        // empty table: COUNT(*) = 0, SUM = NULL
        db.run("CREATE TABLE empty_t (x INT)");
        let (_, rows) = db.rows("SELECT COUNT(*), SUM(x), AVG(x) FROM empty_t");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(rows[0][1], Value::Null);
        assert_eq!(rows[0][2], Value::Null);

        // aggregates are rejected in WHERE
        assert_eq!(
            db.err("SELECT grp FROM g WHERE COUNT(*) > 1 GROUP BY grp").code,
            1111
        );
    }

    #[test]
    fn mvcc_snapshot_isolation_and_conflict() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &MemoryStorage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE m (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO m VALUES (1, 10)").unwrap();

        // A's transaction takes its snapshot at its first read
        run(&storage, &mut a, "BEGIN").unwrap();
        match run(&storage, &mut a, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(10)),
            other => panic!("unexpected {:?}", other),
        }

        // B changes the row while A is open
        run(&storage, &mut b, "UPDATE m SET v = 20 WHERE id = 1").unwrap();

        // A still sees the snapshot value; B sees the new value
        match run(&storage, &mut a, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(10), "snapshot read"),
            other => panic!("unexpected {:?}", other),
        }
        match run(&storage, &mut b, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(20)),
            other => panic!("unexpected {:?}", other),
        }

        // a new row committed by B is invisible to A's snapshot
        run(&storage, &mut b, "INSERT INTO m VALUES (2, 30)").unwrap();
        match run(&storage, &mut a, "SELECT id FROM m ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 1, "new row invisible to snapshot"),
            other => panic!("unexpected {:?}", other),
        }

        // A updates the same row under a row lock: UPDATE is a current read in
        // MySQL (latest committed row + lock), so it sees B's committed value
        // and the write succeeds without a write-write commit conflict.
        run(&storage, &mut a, "UPDATE m SET v = 11 WHERE id = 1").unwrap();
        run(&storage, &mut a, "COMMIT").unwrap();

        // B and a new session see A's committed value and both rows.
        match run(&storage, &mut b, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(11)),
            other => panic!("unexpected {:?}", other),
        }
        let mut c = Session::new(3, "root");
        match run(&storage, &mut c, "SELECT id FROM m ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("unexpected {:?}", other),
        }

        // an insert that duplicates a key committed after the snapshot fails
        // at COMMIT with 1062
        run(&storage, &mut a, "BEGIN").unwrap();
        let _ = run(&storage, &mut a, "SELECT id FROM m").unwrap();
        run(&storage, &mut b, "INSERT INTO m VALUES (3, 30)").unwrap();
        run(&storage, &mut a, "INSERT INTO m VALUES (3, 40)").unwrap();
        let err = run(&storage, &mut a, "COMMIT").unwrap_err();
        assert_eq!(err.code, 1062, "commit-time unique check: {}", err);
    }

    #[test]
    fn range_scan_uses_the_index() {
        let mut db = Db::new();
        db.seed(); // ids 1,2,3

        let (_, rows) = db.rows("SELECT id FROM t WHERE id >= 2 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
        let (_, rows) = db.rows("SELECT id FROM t WHERE id < 2");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        // literal on the left side: the operator is flipped
        let (_, rows) = db.rows("SELECT id FROM t WHERE 2 > id");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT id FROM t WHERE id <= 1 AND name IS NOT NULL");
        assert_eq!(rows.len(), 1);

        // the index path and the scan path must agree
        let indexed = db.rows("SELECT id FROM t WHERE id > 1").1;
        let scanned = db.rows("SELECT id FROM t WHERE id + 0 > 1").1;
        assert_eq!(indexed.len(), scanned.len());
        assert_eq!(indexed, scanned);

        // EXPLAIN reports the range access method and the matched row count
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE id > 1");
        assert_eq!(rows[0][3].to_text().unwrap(), "range");
        assert_eq!(rows[0][5].to_text().unwrap(), "PRIMARY");
        assert_eq!(rows[0][6].to_text().unwrap(), "2");
    }

    #[test]
    fn describe_reports_key_kinds() {
        let mut db = Db::new();
        db.run("CREATE TABLE k (id INT PRIMARY KEY, code VARCHAR(8) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk (tag, n))");
        let (_, rows) = db.rows("DESCRIBE k");
        let key_of = |name: &str| -> String {
            rows.iter()
                .find(|r| r[0] == s(name))
                .map(|r| r[3].to_text().unwrap_or_default())
                .unwrap_or_else(|| panic!("no column {}", name))
        };
        assert_eq!(key_of("id"), "PRI");
        assert_eq!(key_of("code"), "UNI");
        assert_eq!(key_of("tag"), "MUL");
        let (_, create) = db.rows("SHOW CREATE TABLE k");
        let sql = create[0][1].to_text().unwrap();
        assert!(sql.contains("UNIQUE KEY"), "{}", sql);
    }

    #[test]
    fn default_noop_statements() {
        let mut db = Db::new();
        for sql in [
            "SET NAMES utf8mb4",
            "SET autocommit=1",
            "BEGIN",
            "START TRANSACTION",
            "COMMIT",
            "ROLLBACK",
            "FLUSH PRIVILEGES",
            "CREATE DATABASE shop",
            "DROP DATABASE shop",
        ] {
            assert!(matches!(db.run(sql), Outcome::Ok { .. }), "{}", sql);
        }
    }

    #[test]
    fn substitution_quotes_safely() {
        let out = substitute_placeholders(
            "INSERT INTO t VALUES (?, ?, ?, ?)",
            &[
                Value::Str("a'b".into()),
                Value::Null,
                Value::Int(-3),
                Value::Double(1.5),
            ],
        );
        assert_eq!(out, "INSERT INTO t VALUES ('a\\'b', NULL, -3, 1.5)");

        // placeholders inside strings/comments are left alone
        let out = substitute_placeholders("SELECT '?' -- ?\n, ?", &[Value::Int(1)]);
        assert_eq!(out, "SELECT '?' -- ?\n, 1");
    }

    #[test]
    fn right_natural_and_using_joins() {
        let mut db = Db::new();
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, av VARCHAR(8))");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, bv VARCHAR(8))");
        db.run("CREATE TABLE jc (id INT PRIMARY KEY, cv VARCHAR(8))");
        db.run("INSERT INTO ja VALUES (1,'a1'),(2,'a2'),(4,'a4')");
        db.run("INSERT INTO jb VALUES (2,'b2'),(3,'b3'),(4,'b4')");
        db.run("INSERT INTO jc VALUES (2,'c2'),(3,'c3'),(4,'c4')");

        // RIGHT [OUTER] JOIN keeps unmatched right rows with NULL left side.
        let (cols, rows) = db.rows("SELECT ja.id, ja.av, jb.id, jb.bv FROM ja RIGHT JOIN jb ON ja.id = jb.id ORDER BY jb.id");
        assert_eq!(cols, vec!["id", "av", "id", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), Value::Int(2), s("b2")],
                vec![Value::Null, Value::Null, Value::Int(3), s("b3")],
                vec![Value::Int(4), s("a4"), Value::Int(4), s("b4")],
            ]
        );
        let (_, rows) = db.rows("SELECT jb.id FROM ja RIGHT JOIN jb ON ja.id = jb.id ORDER BY jb.id");
        assert_eq!(
            rows,
            vec![vec![Value::Int(2)], vec![Value::Int(3)], vec![Value::Int(4)]]
        );

        // NATURAL JOIN merges common columns (one output column, exposed first).
        let (cols, rows) = db.rows("SELECT * FROM ja NATURAL JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (cols, rows) = db.rows("SELECT * FROM ja NATURAL LEFT JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), s("a1"), Value::Null],
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (cols, rows) = db.rows("SELECT id, ja.id, jb.id, av, bv FROM ja NATURAL RIGHT JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "id", "id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), Value::Int(2), Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(3), Value::Null, Value::Int(3), Value::Null, s("b3")],
                vec![Value::Int(4), Value::Int(4), Value::Int(4), s("a4"), s("b4")],
            ]
        );

        // JOIN ... USING (cols): merged columns, aliases, qualifiers.
        let (cols, rows) = db.rows("SELECT * FROM ja JOIN jb USING (id) ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (_, rows) = db.rows("SELECT x.id, x.av, y.bv, id AS merged_id FROM ja AS x RIGHT JOIN jb AS y USING (id) ORDER BY merged_id");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2"), Value::Int(2)],
                vec![Value::Null, Value::Null, s("b3"), Value::Int(3)],
                vec![Value::Int(4), s("a4"), s("b4"), Value::Int(4)],
            ]
        );
        // Multiple USING joins keep all qualified references working and
        // still expose one merged column.
        let (cols, rows) = db.rows(
            "SELECT ja.id, jb.id, jc.id, id, cv FROM ja JOIN jb USING (id) JOIN jc USING (id) ORDER BY id",
        );
        assert_eq!(cols, vec!["id", "id", "id", "id", "cv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), Value::Int(2), Value::Int(2), Value::Int(2), s("c2")],
                vec![Value::Int(4), Value::Int(4), Value::Int(4), Value::Int(4), s("c4")],
            ]
        );
        let (cols, _) = db.rows("SELECT * FROM ja JOIN jb USING (id) JOIN jc USING (id)");
        assert_eq!(cols, vec!["id", "av", "bv", "cv"]);

        // Alias ambiguity and errors.
        assert_eq!(db.err("SELECT id FROM ja JOIN jb ON ja.id = jb.id").code, 1052);
        assert_eq!(db.err("SELECT * FROM ja JOIN jb USING (nope)").code, 1054);
        assert!(db.err("SELECT * FROM ja NATURAL JOIN jb ON ja.id = jb.id").code == 1064);
        assert_eq!(db.err("SELECT * FROM ja FULL JOIN jb ON ja.id = jb.id").code, 1235);
    }

    #[test]
    fn indexes_optimizer_and_only_full_group_by() {
        let mut db = Db::new();
        db.run("CREATE TABLE ix (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))");
        let mut vals = Vec::new();
        for i in 1..=100 {
            vals.push(format!("({}, {}, {}, 'u{}')", i, i % 5, i, i));
        }
        db.run(&format!("INSERT INTO ix VALUES {}", vals.join(",")));

        db.run("CREATE INDEX idx_a ON ix (a)");
        db.run("CREATE INDEX idx_ab ON ix (a, b)");
        db.run("CREATE UNIQUE INDEX idx_c ON ix (c)");
        db.run("CREATE INDEX idx_b ON ix (b)");

        // Metadata
        let (_, rows) = db.rows("SHOW INDEX FROM ix");
        assert!(rows.iter().any(|r| r[2] == s("idx_a") && r[1] == Value::Int(1) && r[10] == s("BTREE")));
        assert!(rows.iter().any(|r| r[2] == s("idx_c") && r[1] == Value::Int(0)));
        let (_, rows) = db.rows("SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE FROM information_schema.statistics WHERE TABLE_NAME='ix' AND INDEX_NAME='idx_ab' ORDER BY SEQ_IN_INDEX");
        assert_eq!(
            rows,
            vec![
                vec![s("idx_ab"), Value::Int(1), s("a"), s("BTREE")],
                vec![s("idx_ab"), Value::Int(1), s("b"), s("BTREE")],
            ]
        );
        let (_, rows) = db.rows("SHOW CREATE TABLE ix");
        let create = rows[0][1].to_text().unwrap();
        assert!(create.contains("KEY `idx_a` (`a`)"), "{}", create);
        assert!(create.contains("KEY `idx_ab` (`a`,`b`)"), "{}", create);
        assert!(create.contains("UNIQUE KEY `idx_c` (`c`)"), "{}", create);

        // Optimizer + EXPLAIN: ref / composite range / const / ALL
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2");
        assert_eq!(rows[0][3], s("ref"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][6], Value::Int(20));
        assert_eq!(rows[0][7], s(""));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 ORDER BY id");
        assert_eq!(got.len(), 20);
        assert_eq!(got[0], vec![Value::Int(2)]);
        // Covering index scan (only indexed column projected) reports Using index
        let (_, rows) = db.rows("EXPLAIN SELECT a FROM ix WHERE a = 2");
        assert_eq!(rows[0][3], s("ref"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index"));
        // Real index-condition pushdown: residual predicate on indexed column a
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2 AND a + 0 = 2");
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index condition"));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND a + 0 = 2 ORDER BY id");
        assert_eq!(got.len(), 20);
        // Index-ordered scan avoids filesort and reports it in EXPLAIN
        let (_, rows) = db.rows("EXPLAIN SELECT id FROM ix ORDER BY a DESC");
        assert_eq!(rows[0][3], s("index"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index for order by"));
        let (_, got) = db.rows("SELECT a FROM ix ORDER BY a DESC LIMIT 2");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0][0], Value::Int(4));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40");
        assert_eq!(rows[0][3], s("range"));
        assert_eq!(rows[0][5], s("idx_ab"));
        assert_eq!(rows[0][6], Value::Int(4));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40 ORDER BY id");
        assert_eq!(
            got,
            vec![vec![Value::Int(22)], vec![Value::Int(27)], vec![Value::Int(32)], vec![Value::Int(37)]]
        );

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a >= 3 AND a <= 4");
        assert_eq!(rows[0][3], s("range"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][6], Value::Int(40));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE id = 50");
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("PRIMARY"));
        assert_eq!(rows[0][6], Value::Int(1));
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE c = 'u50'");
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("idx_c"));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE b + 0 = 50");
        assert_eq!(rows[0][3], s("ALL"));
        assert_eq!(rows[0][6], Value::Int(100));

        // Join path selection + EXPLAIN shows every table in the join
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, v INT)");
        db.run("INSERT INTO ja VALUES (1,10),(2,20)");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))");
        db.run("INSERT INTO jb VALUES (10,1,'x'),(11,2,'y'),(12,2,'z')");
        db.run("CREATE INDEX idx_jb_a ON jb (a_id)");
        let (_, rows) = db.rows("EXPLAIN SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1");
        assert_eq!(rows.len(), 2, "EXPLAIN join must show both tables");
        assert_eq!(rows[0][2], s("ja"));
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("PRIMARY"));
        assert_eq!(rows[1][2], s("jb"));
        assert_eq!(rows[1][3], s("ref"));
        assert_eq!(rows[1][5], s("idx_jb_a"));
        assert_eq!(rows[1][6], Value::Int(1));
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1");
        assert_eq!(got, vec![vec![Value::Int(1), s("x")]]);
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id ORDER BY jb.id");
        assert_eq!(got.len(), 3);
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja LEFT JOIN jb ON jb.a_id = ja.id WHERE ja.id = 2 ORDER BY jb.id");
        assert_eq!(got.len(), 2);

        // Index maintenance on UPDATE/DELETE and unique enforcement.
        db.run("UPDATE ix SET a = 9 WHERE id = 2");
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND id = 2");
        assert!(got.is_empty());
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 9");
        assert_eq!(got, vec![vec![Value::Int(2)]]);
        db.run("DELETE FROM ix WHERE id = 7");
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND b = 7");
        assert!(got.is_empty());
        assert_eq!(db.err("INSERT INTO ix VALUES (101, 1, 1, 'u1')").code, 1062);
        assert_eq!(db.err("UPDATE ix SET c = 'u1' WHERE id = 3").code, 1062);
        db.run("UPDATE ix SET c = 'changed' WHERE id = 3");
        let (_, got) = db.rows("SELECT id FROM ix WHERE c = 'changed'");
        assert_eq!(got, vec![vec![Value::Int(3)]]);

        // Index DDL errors and DROP INDEX.
        assert_eq!(db.err("CREATE INDEX bad ON ix (nope)").code, 1072);
        assert_eq!(db.err("CREATE INDEX idx_a ON ix (b)").code, 1061);
        db.run("CREATE TABLE dup (x INT)");
        db.run("INSERT INTO dup VALUES (1),(1)");
        assert_eq!(db.err("CREATE UNIQUE INDEX ux ON dup (x)").code, 1062);
        assert_eq!(db.err("DROP INDEX nope ON ix").code, 1091);
        db.run("DROP INDEX idx_b ON ix");
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE b = 50");
        assert_eq!(rows[0][3], s("ALL"));

        // rows_scanned: index equality counts fetched/index rows, full scan
        // counts every examined row.
        let before = db.storage.rows_scanned();
        db.rows("SELECT id FROM ix WHERE c = 'u50'");
        let after_unique = db.storage.rows_scanned();
        assert_eq!(after_unique - before, 1);
        db.rows("SELECT id FROM ix WHERE a = 2");
        let after_ref = db.storage.rows_scanned();
        assert_eq!(after_ref - after_unique, 18);
        db.rows("SELECT id FROM ix WHERE a >= 3 AND a <= 4");
        let after_range = db.storage.rows_scanned();
        assert_eq!(after_range - after_ref, 40);
        db.rows("SELECT id FROM ix WHERE b + 0 = 50");
        let after_scan = db.storage.rows_scanned();
        assert_eq!(after_scan - after_range, 99);

        // ONLY_FULL_GROUP_BY default and overrides.
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert!(rows[0][0].to_text().unwrap().contains("ONLY_FULL_GROUP_BY"));
        let (_, rows) = db.rows("SELECT a, COUNT(*) FROM ix GROUP BY a ORDER BY a");
        assert_eq!(rows.len(), 6);
        assert_eq!(db.err("SELECT a, b, COUNT(*) FROM ix GROUP BY a").code, 1055);
        assert_eq!(db.err("SELECT a FROM ix GROUP BY a HAVING b > 1").code, 1055);
        assert_eq!(db.err("SELECT a, COUNT(*) FROM ix GROUP BY a ORDER BY b").code, 1055);
        // Primary-key functional dependency allows all columns of the table.
        let (_, rows) = db.rows("SELECT id, a, b FROM ix GROUP BY id ORDER BY id LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(1), Value::Int(1)]]);
        // Expressions composed of grouped columns are allowed.
        let (_, rows) = db.rows("SELECT a + 1 AS k, COUNT(*) FROM ix GROUP BY a ORDER BY k LIMIT 1");
        assert_eq!(rows[0][0], Value::Int(1));
        db.run("SET SESSION sql_mode = ''");
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert_eq!(rows[0][0], s(""));
        let (_, rows) = db.rows("SELECT a, b, COUNT(*) FROM ix GROUP BY a");
        assert_eq!(rows.len(), 6);
        db.run("SET @@session.sql_mode = 'ONLY_FULL_GROUP_BY'");
        assert_eq!(db.err("SELECT a, b, COUNT(*) FROM ix GROUP BY a").code, 1055);
        db.run("SET sql_mode = DEFAULT");
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert!(rows[0][0].to_text().unwrap().contains("ONLY_FULL_GROUP_BY"));
    }

    #[test]
    fn fast_wal_parallel_ack_concurrent_engine_invariants() {
        use std::sync::Arc;
        use yasql_storage_fast::FastWalStorage;
        let dir = std::env::temp_dir().join(format!(
            "yasql-fast-engine-conc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let storage = Arc::new(FastWalStorage::open(&dir).expect("open"));
        let mut setup = Session::new(1, "root");
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE load (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))",
        )
        .unwrap();
        execute_sql(storage.as_ref(), &mut setup, "CREATE INDEX idx_load_w ON load (w)").unwrap();
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ctr (id INT PRIMARY KEY, n INT)",
        )
        .unwrap();
        execute_sql(storage.as_ref(), &mut setup, "INSERT INTO ctr VALUES (1, 0)").unwrap();
        let mut handles = Vec::new();
        for t in 0..4 {
            let st = storage.clone();
            handles.push(std::thread::spawn(move || {
                let mut sess = Session::new(100 + t, "root");
                for i in 0..40 {
                    if i % 10 == 9 {
                        execute_sql(st.as_ref(), &mut sess, "UPDATE ctr SET n = n + 1 WHERE id = 1")
                            .unwrap();
                    } else {
                        execute_sql(
                            st.as_ref(),
                            &mut sess,
                            &format!("INSERT INTO load (w, v) VALUES ({}, 'row-{}-{}')", t % 2, t, i),
                        )
                        .unwrap();
                    }
                }
            }));
        }
        for r in 0..2 {
            let st = storage.clone();
            handles.push(std::thread::spawn(move || {
                let mut sess = Session::new(200 + r, "root");
                for i in 0..30 {
                    if i % 5 == 0 {
                        let out = execute_sql(
                            st.as_ref(),
                            &mut sess,
                            &format!("SELECT id, v FROM load WHERE id = {}", (i % 50) + 1),
                        )
                        .unwrap();
                        assert!(matches!(out, Outcome::Rows { .. }));
                    } else {
                        let out = execute_sql(
                            st.as_ref(),
                            &mut sess,
                            &format!("SELECT v FROM load WHERE w = {} ORDER BY id DESC LIMIT 5", r % 2),
                        )
                        .unwrap();
                        assert!(matches!(out, Outcome::Rows { .. }));
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let Outcome::Rows { rows, .. } =
            execute_sql(storage.as_ref(), &mut setup, "SELECT COUNT(*) FROM load").unwrap()
        else { panic!("expected rows") };
        assert_eq!(rows, vec![vec![Value::Int(4 * 36)]]);
        let Outcome::Rows { rows, .. } =
            execute_sql(storage.as_ref(), &mut setup, "SELECT n FROM ctr WHERE id = 1").unwrap()
        else { panic!("expected rows") };
        assert_eq!(rows, vec![vec![Value::Int(4 * 4)]]);
        drop(storage);
        let _ = std::fs::remove_dir_all(&dir);
    }

