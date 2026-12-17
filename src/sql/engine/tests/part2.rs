use super::*;

    #[test]
    fn auto_increment_and_last_insert_id() {
        let mut db = Db::new();
        db.seed();
        match db.run("INSERT INTO t (name) VALUES ('dave')") {
            Outcome::Ok {
                affected,
                last_insert_id,
                ..
            } => {
                assert_eq!(affected, 1);
                assert_eq!(last_insert_id, 4);
            }
            other => panic!("unexpected {:?}", other),
        }
        // explicit id pushes the counter forward
        db.run("INSERT INTO t (id, name) VALUES (100, 'eve')");
        match db.run("INSERT INTO t (name) VALUES ('frank')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 101),
            other => panic!("unexpected {:?}", other),
        }
        // NULL / 0 trigger auto assignment
        match db.run("INSERT INTO t (id, name) VALUES (NULL, 'gina')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 102),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn set_operations_union_intersect_except() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT PRIMARY KEY, g VARCHAR(8), v INT)");
        db.run("INSERT INTO s VALUES (1,'a',10),(2,'a',20),(3,'b',5),(4,'b',15),(5,'c',30)");
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 UNION SELECT 1 ORDER BY x DESC");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT id FROM s WHERE v > 10 INTERSECT SELECT id FROM s WHERE g='a' ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        let (_, rows) = db.rows("SELECT id FROM s WHERE g='a' EXCEPT SELECT id FROM s WHERE id=1 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        // INTERSECT binds tighter than UNION
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 INTERSECT SELECT 2");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let (_, rows) = db.rows("(SELECT 1 AS x UNION ALL SELECT 1 AS x UNION ALL SELECT 1 AS x) INTERSECT ALL (SELECT 1 AS x UNION ALL SELECT 1 AS x)");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)]]);
        let (_, rows) = db.rows("(SELECT 1 AS x UNION ALL SELECT 1 AS x UNION ALL SELECT 2 AS x) EXCEPT ALL (SELECT 1 AS x)");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let (cols, rows) = db.rows("SELECT id, g FROM s WHERE id=1 UNION SELECT id, v FROM s WHERE id=2");
        assert_eq!(cols, vec!["id".to_string(), "g".to_string()]);
        assert_eq!(rows.len(), 2);
        let err = db.err("SELECT id, g FROM s UNION SELECT id FROM s");
        assert_eq!(err.code, 1222);
        // ORDER BY / LIMIT apply to the combined result
        let (_, rows) = db.rows("SELECT id FROM s UNION SELECT id FROM s WHERE id <= 2 ORDER BY id DESC LIMIT 3");
        assert_eq!(rows, vec![vec![Value::Int(5)], vec![Value::Int(4)], vec![Value::Int(3)]]);
    }

    #[test]
    fn window_functions_and_frames() {
        let mut db = Db::new();
        db.run("CREATE TABLE w (id INT PRIMARY KEY, g VARCHAR(4), v INT)");
        db.run("INSERT INTO w VALUES (1,'a',10),(2,'a',10),(3,'a',20),(4,'b',5),(5,'b',NULL)");
        let (_, rows) = db.rows(
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY v) rn,              RANK() OVER (PARTITION BY g ORDER BY v) rk,              DENSE_RANK() OVER (PARTITION BY g ORDER BY v) dr              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(1)],
                vec![Value::Int(2), Value::Int(2), Value::Int(1), Value::Int(1)],
                vec![Value::Int(3), Value::Int(3), Value::Int(3), Value::Int(2)],
                vec![Value::Int(4), Value::Int(2), Value::Int(2), Value::Int(2)],
                vec![Value::Int(5), Value::Int(1), Value::Int(1), Value::Int(1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) s,              COUNT(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) c              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(20), Value::Int(2)],
                vec![Value::Int(2), Value::Int(40), Value::Int(3)],
                vec![Value::Int(3), Value::Int(35), Value::Int(3)],
                vec![Value::Int(4), Value::Int(25), Value::Int(2)],
                vec![Value::Int(5), Value::Int(5), Value::Int(1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, LAG(v) OVER (ORDER BY id) p, LEAD(v, 2, -1) OVER (ORDER BY id) n              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Null, Value::Int(20)],
                vec![Value::Int(2), Value::Int(10), Value::Int(5)],
                vec![Value::Int(3), Value::Int(10), Value::Null],
                vec![Value::Int(4), Value::Int(20), Value::Int(-1)],
                vec![Value::Int(5), Value::Int(5), Value::Int(-1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, FIRST_VALUE(v) OVER (PARTITION BY g ORDER BY id) fv,              LAST_VALUE(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) lv              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10), Value::Int(20)],
                vec![Value::Int(2), Value::Int(10), Value::Int(20)],
                vec![Value::Int(3), Value::Int(10), Value::Int(20)],
                vec![Value::Int(4), Value::Int(5), Value::Null],
                vec![Value::Int(5), Value::Int(5), Value::Null],
            ]
        );
        // Grouped query with window over aggregate values
        let (_, rows) = db.rows(
            "SELECT g, SUM(v) s, SUM(SUM(v)) OVER () total,              RANK() OVER (ORDER BY SUM(v) DESC) rk              FROM w GROUP BY g ORDER BY g",
        );
        assert_eq!(
            rows,
            vec![
                vec![s("a"), Value::Int(40), Value::Int(45), Value::Int(1)],
                vec![s("b"), Value::Int(5), Value::Int(45), Value::Int(2)],
            ]
        );
        // Empty partition / empty result
        let (_, rows) = db.rows("SELECT id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY id) rn FROM w WHERE g='zzz'");
        assert_eq!(rows.len(), 0);
        // Window functions are rejected in WHERE
        let err = db.err("SELECT id FROM w WHERE ROW_NUMBER() OVER () = 1");
        assert_eq!(err.code, 3593);
    }

    #[test]
    fn transaction_commit_rollback_and_visibility() {
        let mut db = Db::new();
        db.seed();

        // rollback: the table is exactly as before
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('txn-rollback')");
        db.run("UPDATE t SET score = 1.0 WHERE name = 'alice'");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'txn-rollback'").1.len(),
            1,
            "a transaction sees its own writes"
        );
        db.run("ROLLBACK");
        assert!(
            db.rows("SELECT name FROM t WHERE name = 'txn-rollback'").1.is_empty(),
            "rollback discarded the insert"
        );
        let (_, rows) = db.rows("SELECT score FROM t WHERE name = 'alice'");
        assert_eq!(rows[0][0], Value::Double(9.5), "rollback reverted the update");

        // commit: writes become durable in the engine
        db.run("BEGIN");
        db.run("INSERT INTO t (name, score) VALUES ('txn-commit', 2.0)");
        db.run("UPDATE t SET score = 3.0 WHERE name = 'txn-commit'");
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT score FROM t WHERE name = 'txn-commit'");
        assert_eq!(rows[0][0], Value::Double(3.0));

        // DELETE inside a transaction is also reverted
        db.run("BEGIN");
        db.run("DELETE FROM t");
        assert!(db.rows("SELECT id FROM t").1.is_empty());
        db.run("ROLLBACK");
        assert_eq!(db.rows("SELECT id FROM t").1.len(), 4);

        // DDL implicitly commits (MySQL semantics)
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('before-ddl')");
        db.run("CREATE TABLE ddl_side (a INT)");
        db.run("ROLLBACK");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'before-ddl'").1.len(),
            1,
            "CREATE TABLE committed the open transaction"
        );

        // BEGIN twice commits the first transaction
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('first-begin')");
        db.run("BEGIN");
        db.run("ROLLBACK");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'first-begin'").1.len(), 1);
    }

    #[test]
    fn show_index_and_status() {
        let mut db = Db::new();
        db.run("CREATE TABLE k (id INT PRIMARY KEY, code VARCHAR(8) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk (tag, n))");
        let (cols, rows) = db.rows("SHOW INDEX FROM k");
        assert!(cols.contains(&"Key_name".to_string()));
        assert!(rows.iter().any(|r| r[2].to_text().as_deref() == Some("PRIMARY")));
        assert!(
            rows.iter().filter(|r| r[2].to_text().as_deref() == Some("code")).count() == 1,
            "column-level UNIQUE appears as its own index"
        );
        // composite named unique index contributes two rows
        let uk_rows = rows
            .iter()
            .filter(|r| r[2].to_text().as_deref() == Some("uk"))
            .count();
        assert_eq!(uk_rows, 2);

        let (_, rows) = db.rows("SHOW STATUS");
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("rows_scanned")));
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("rows")));
    }

    #[test]
    fn unique_constraints_are_enforced() {
        let mut db = Db::new();
        db.run("CREATE TABLE u (id INT, email VARCHAR(32) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk_tag_n (tag, n))");
        db.run("INSERT INTO u VALUES (1, 'a@x', 't1', 1)");

        // single-column unique
        assert_eq!(db.err("INSERT INTO u VALUES (2, 'a@x', 't9', 9)").code, 1062);
        // NULLs never conflict
        db.run("INSERT INTO u VALUES (3, NULL, 't3', 3)");
        db.run("INSERT INTO u VALUES (4, NULL, 't4', 4)");
        // composite unique: (tag, n) must be unique as a pair
        db.run("INSERT INTO u VALUES (5, 'b@x', 't1', 2)");
        assert_eq!(db.err("INSERT INTO u VALUES (6, 'c@x', 't1', 2)").code, 1062);
        // update path is checked too
        assert_eq!(db.err("UPDATE u SET email = 'a@x' WHERE id = 5").code, 1062);
        db.run("UPDATE u SET email = 'b@x' WHERE id = 5");
        // and the rejected rows were not inserted
        let (_, rows) = db.rows("SELECT id FROM u ORDER BY id");
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn type_coercion() {
        let mut db = Db::new();
        db.run("CREATE TABLE c (i INT, d DOUBLE, v VARCHAR(4), t TEXT)");
        db.run("INSERT INTO c VALUES ('42', '1.5', 7, 8)");
        let (_, rows) = db.rows("SELECT * FROM c");
        assert_eq!(
            rows[0],
            vec![Value::Int(42), Value::Double(1.5), s("7"), s("8")]
        );
        // over-long varchar is truncated to the declared length
        db.run("INSERT INTO c (v) VALUES ('abcdefg')");
        let (_, rows) = db.rows("SELECT v FROM c WHERE i IS NULL");
        assert_eq!(rows[0][0], s("abcd"));
        // bad integer text is rejected
        assert_eq!(db.err("INSERT INTO c (i) VALUES ('abc')").code, 1366);
        // mixed-type comparisons
        let (_, rows) = db.rows("SELECT i FROM c WHERE i = '42'");
        assert_eq!(rows[0][0], Value::Int(42));
        let (_, rows) = db.rows("SELECT i FROM c WHERE v = 7");
        assert_eq!(rows[0][0], Value::Int(42));
    }

    #[test]
    fn views_triggers_routines_and_user_vars() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16), x INT)");
        db.run("INSERT INTO t (name, x) VALUES ('a', 1), ('b', 2)");

        // Views: creation, expansion, column aliases, OR REPLACE, nested views.
        db.run("CREATE VIEW v AS SELECT id, x * 10 AS y FROM t");
        let (cols, rows) = db.rows("SELECT id, y FROM v ORDER BY id");
        assert_eq!(cols, vec!["id", "y"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(2), Value::Int(20)],
            ]
        );
        db.run("CREATE OR REPLACE VIEW v (uid, val) AS SELECT id, x + 100 FROM t");
        let (cols, rows) = db.rows("SELECT val FROM v WHERE uid = 2");
        assert_eq!(cols, vec!["val"]);
        assert_eq!(rows, vec![vec![Value::Int(102)]]);
        db.run("CREATE VIEW v2 AS SELECT uid, val * 2 AS z FROM v");
        let (_, rows) = db.rows("SELECT z FROM v2 WHERE uid = 1");
        assert_eq!(rows, vec![vec![Value::Int(202)]]);
        let (_, rows) = db.rows("SHOW CREATE VIEW v");
        assert!(rows[0][1].to_text().unwrap().contains("SELECT"));
        let (tcols, trows) = db.rows("SHOW FULL TABLES");
        assert_eq!(tcols, vec!["Tables_in_yasql", "Table_type"]);
        assert!(trows
            .iter()
            .any(|r| r[0] == s("v") && r[1] == s("VIEW")));
        assert_eq!(db.err("CREATE VIEW v AS SELECT 1").code, 1050);
        assert_eq!(db.err("CREATE VIEW v3 (a, b) AS SELECT id FROM t").code, 1353);
        assert_eq!(db.err("DROP VIEW nope").code, 1051);
        db.run("DROP VIEW IF EXISTS nope");
        let (_, rows) = db.rows("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.tables WHERE TABLE_TYPE = 'VIEW' ORDER BY TABLE_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("v"), s("VIEW")],
                vec![s("v2"), s("VIEW")],
            ]
        );

        // User variables.
        db.run("SET @a = 5");
        db.run("SET @b := @a * 2");
        let (_, rows) = db.rows("SELECT @a, @b, @missing");
        assert_eq!(
            rows[0],
            vec![Value::Int(5), Value::Int(10), Value::Null]
        );

        // Triggers: BEFORE/AFTER, OLD/NEW, multiple triggers in creation order.
        db.run("CREATE TABLE audit (ev VARCHAR(8), tid INT, oldx INT, newx INT)");
        db.run("CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW SET NEW.x = COALESCE(NEW.x, 0) + 1");
        db.run("CREATE TRIGGER bi2 BEFORE INSERT ON t FOR EACH ROW SET NEW.x = NEW.x + 100");
        db.run("CREATE TRIGGER ai AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('ins', NEW.id, NULL, NEW.x)");
        db.run("CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW SET NEW.x = NEW.x * 2");
        db.run("CREATE TRIGGER au AFTER UPDATE ON t FOR EACH ROW INSERT INTO audit VALUES ('upd', OLD.id, OLD.x, NEW.x)");
        db.run("CREATE TRIGGER ad AFTER DELETE ON t FOR EACH ROW INSERT INTO audit VALUES ('del', OLD.id, OLD.x, NULL)");

        match db.run("INSERT INTO t (name, x) VALUES ('c', 5)") {
            Outcome::Ok {
                affected,
                last_insert_id,
                ..
            } => {
                assert_eq!(affected, 1);
                assert_eq!(last_insert_id, 3);
            }
            other => panic!("unexpected {:?}", other),
        }
        let (_, rows) = db.rows("SELECT x FROM t WHERE name = 'c'");
        assert_eq!(rows, vec![vec![Value::Int(106)]]);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit ORDER BY tid");
        assert_eq!(
            rows,
            vec![vec![s("ins"), Value::Int(3), Value::Null, Value::Int(106)]]
        );

        assert_eq!(db.affected("UPDATE t SET x = 10 WHERE name = 'b'"), 1);
        let (_, rows) = db.rows("SELECT x FROM t WHERE name = 'b'");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit WHERE ev = 'upd'");
        assert_eq!(
            rows,
            vec![vec![s("upd"), Value::Int(2), Value::Int(2), Value::Int(20)]]
        );

        assert_eq!(db.affected("DELETE FROM t WHERE name = 'c'"), 1);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit WHERE ev = 'del'");
        assert_eq!(
            rows,
            vec![vec![s("del"), Value::Int(3), Value::Int(106), Value::Null]]
        );

        // Trigger metadata and errors.
        let (_, rows) = db.rows("SELECT TRIGGER_NAME, EVENT_MANIPULATION, ACTION_TIMING FROM information_schema.triggers ORDER BY ACTION_ORDER");
        assert_eq!(rows[0], vec![s("bi"), s("INSERT"), s("BEFORE")]);
        assert_eq!(rows.len(), 6);
        assert_eq!(db.err("CREATE TRIGGER bi AFTER INSERT ON t FOR EACH ROW SET NEW.x = 1").code, 1359);
        assert_eq!(db.err("DROP TRIGGER nope").code, 1360);
        db.run("DROP TRIGGER IF EXISTS nope");
        assert_eq!(db.err("CREATE TRIGGER bad1 BEFORE INSERT ON t FOR EACH ROW SET NEW.nope = 1").code, 1054);
        assert_eq!(db.err("CREATE TRIGGER bad1b BEFORE INSERT ON t FOR EACH ROW SET NEW.x = NEW.nope").code, 1054);
        assert_eq!(db.err("CREATE TRIGGER bad2 AFTER INSERT ON t FOR EACH ROW SET NEW.x = 1").code, 1362);
        assert_eq!(db.err("CREATE TRIGGER bad3 BEFORE DELETE ON t FOR EACH ROW SET NEW.x = 1").code, 1363);
        assert_eq!(db.err("CREATE TRIGGER bad4 BEFORE INSERT ON t FOR EACH ROW SET NEW.x = OLD.x").code, 1363);
        db.run("DROP TRIGGER bi");
        db.run("DROP TRIGGER bi2");
        db.run("DROP TRIGGER ai");

        // Stored routines: parameters, DECLARE, IF/ELSE, WHILE/LEAVE/ITERATE,
        // labeled blocks, SELECT ... INTO, functions and user variables.
        db.run(
            "CREATE PROCEDURE p(IN a INT, INOUT b INT, OUT c INT) BEGIN \
             DECLARE i INT DEFAULT 0; SET c = 0; \
             lbl: WHILE i < a DO SET i = i + 1; \
               IF i = 2 THEN ITERATE lbl; END IF; \
               SET c = c + i; \
             END WHILE; SET b = b + c; END",
        );
        db.run("SET @b = 10");
        db.run("CALL p(4, @b, @c)");
        let (_, rows) = db.rows("SELECT @b, @c");
        assert_eq!(rows[0], vec![Value::Int(18), Value::Int(8)]);

        db.run(
            "CREATE PROCEDURE p2(IN pid INT, OUT v INT) BEGIN \
             DECLARE tmp INT DEFAULT 0; \
             SELECT x INTO tmp FROM t WHERE id = pid; \
             SET v = tmp + 1; \
             lbl2: BEGIN LEAVE lbl2; SET v = 999; END; \
             END",
        );
        db.run("CALL p2(1, @v)");
        let (_, rows) = db.rows("SELECT @v");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);

        db.run("CREATE FUNCTION fact(n INT) RETURNS INT BEGIN IF n <= 1 THEN RETURN 1; END IF; RETURN n * fact(n - 1); END");
        let (_, rows) = db.rows("SELECT fact(5), fact(1)");
        assert_eq!(rows[0], vec![Value::Int(120), Value::Int(1)]);
        db.run("CREATE FUNCTION countt() RETURNS INT BEGIN DECLARE n INT DEFAULT 0; SELECT COUNT(*) INTO n FROM t; RETURN n; END");
        let (_, rows) = db.rows("SELECT countt()");
        assert_eq!(rows[0][0], Value::Int(2));

        let (_, rows) = db.rows("SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.routines ORDER BY ROUTINE_TYPE, ROUTINE_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("countt"), s("FUNCTION")],
                vec![s("fact"), s("FUNCTION")],
                vec![s("p"), s("PROCEDURE")],
                vec![s("p2"), s("PROCEDURE")],
            ]
        );

        // Routine errors.
        assert_eq!(db.err("CREATE PROCEDURE p() BEGIN END").code, 1304);
        assert_eq!(db.err("DROP PROCEDURE nope").code, 1305);
        db.run("DROP PROCEDURE IF EXISTS nope");
        assert_eq!(db.err("SELECT nope_fn(1)").code, 1305);
        assert_eq!(db.err("CALL p(1, 2, 3)").code, 1414);
        assert_eq!(db.err("CALL p(1)").code, 1318);
        assert_eq!(db.err("CALL nope()").code, 1305);
        assert_eq!(db.err("RETURN 1").code, 1064);
        db.run("DROP PROCEDURE p");
        db.run("DROP PROCEDURE p2");
        db.run("DROP FUNCTION fact");
        db.run("DROP FUNCTION countt");
        assert_eq!(db.err("SELECT fact(5)").code, 1305);

        db.run("DROP TRIGGER bu");
        db.run("DROP TRIGGER au");
        db.run("DROP TRIGGER ad");
        db.run("DROP VIEW v2");
        db.run("DROP VIEW v");
    }

    #[test]
    fn outer_join_where_null_rejection_and_antijoin() {
        let mut db = Db::new();
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, v INT)");
        db.run("INSERT INTO ja VALUES (1,10),(2,20)");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))");
        db.run("INSERT INTO jb VALUES (10,1,'x'),(11,NULL,'y')");
        db.run("CREATE INDEX idx_jb_a ON jb (a_id)");
        let (_, rows) = db.rows(
            "SELECT ja.id, jb.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id WHERE jb.id IS NULL ORDER BY ja.id",
        );
        assert_eq!(rows, vec![vec![Value::Int(2), Value::Null]]);
        let (_, rows) = db.rows(
            "SELECT jb.id FROM ja RIGHT JOIN jb ON jb.a_id=ja.id WHERE ja.id IS NULL ORDER BY jb.id",
        );
        assert_eq!(rows, vec![vec![Value::Int(11)]]);
        let (_, rows) = db.rows(
            "SELECT ja.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id AND jb.note='x' WHERE jb.id IS NULL",
        );
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        let (_, rows) = db.rows(
            "SELECT ja.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id WHERE jb.note IS NULL",
        );
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        // INNER JOIN keeps WHERE pushdown semantics
        let (_, rows) = db.rows(
            "SELECT ja.id, jb.id FROM ja JOIN jb ON jb.a_id=ja.id WHERE jb.id=10",
        );
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(10)]]);
    }

    #[test]
    fn go_mysql_server_compat_fixes() {
        let mut db = Db::new();
        // BOOLEAN alias and ISO datetime literal with trailing Z.
        db.run("CREATE TABLE gm (id INT PRIMARY KEY, b BOOLEAN, d DATE, dt DATETIME)");
        db.run("INSERT INTO gm VALUES (1, TRUE, '2019-12-31T12:00:00Z', '2020-01-01T12:00:00Z')");
        let (_, rows) = db.rows("SELECT b, d, dt FROM gm");
        assert_eq!(rows[0][0], Value::Int(1));
        assert_eq!(rows[0][1], s("2019-12-31"));
        assert_eq!(rows[0][2], s("2020-01-01 12:00:00"));

        // DUAL virtual table and basic compatibility functions.
        let (_, rows) = db.rows("SELECT 7 FROM DUAL");
        assert_eq!(rows, vec![vec![Value::Int(7)]]);
        let (_, rows) = db.rows("SELECT CAST(20200101 AS DATE), DATE(20010000 + 0200 + 03)");
        assert_eq!(rows[0][0], s("2020-01-01"));
        assert_eq!(rows[0][1], s("2001-02-03"));
        let (_, rows) = db.rows(
            "SELECT IF(1 < 2, 'yes', 'no'), SIGN(-5), GREATEST(1, 5, 3), LEAST(4, 2, 9), \
             LOCATE('bc', 'abcd'), TRUNCATE(1.239, 2), OCT(8), HEX(255), \
             MAKE_SET(5, 'a', 'b', 'c'), EXPORT_SET(5, 'Y', 'N', '', 3), \
             TO_BASE64('abc'), FROM_BASE64('YWJj'), \
             STR_TO_DATE('2001-02-03', '%Y-%m-%d'), \
             UNIX_TIMESTAMP('1970-01-02 00:00:00'), FROM_UNIXTIME(86400)",
        );
        assert_eq!(rows[0][0], s("yes"));
        assert_eq!(rows[0][1], Value::Int(-1));
        assert_eq!(rows[0][2], Value::Int(5));
        assert_eq!(rows[0][3], Value::Int(2));
        assert_eq!(rows[0][4], Value::Int(2));
        assert_eq!(rows[0][5], s("1.23"));
        assert_eq!(rows[0][6], s("10"));
        assert_eq!(rows[0][7], s("FF"));
        assert_eq!(rows[0][8], s("a,c"));
        assert_eq!(rows[0][9], s("YNY"));
        assert_eq!(rows[0][10], s("YWJj"));
        assert_eq!(rows[0][11], Value::Bytes(b"abc".to_vec()));
        assert_eq!(rows[0][12], s("2001-02-03"));
        assert_eq!(rows[0][13], Value::Int(86400));
        assert_eq!(rows[0][14], s("1970-01-02 00:00:00"));
        let (_, rows) = db.rows("SELECT ANY_VALUE(d) FROM gm GROUP BY id");
        assert_eq!(rows[0][0], s("2019-12-31"));

        // FK may reference the leading columns of a non-unique parent index.
        db.run("CREATE TABLE gmp (id INT PRIMARY KEY, a INT, b INT)");
        db.run("CREATE INDEX idx_ab ON gmp (a, b)");
        db.run("CREATE TABLE gmc (id INT PRIMARY KEY, a INT, b INT, CONSTRAINT fk_gmc FOREIGN KEY (a,b) REFERENCES gmp(a,b))");
        db.run("INSERT INTO gmp VALUES (1, 10, 20)");
        db.run("INSERT INTO gmc VALUES (1, 10, 20)");
        assert_eq!(db.err("INSERT INTO gmc VALUES (2, 10, 99)").code, 1452);

        // Index key prefix lengths parse and behave as a full-column index.
        db.run("CREATE TABLE gmi (id INT PRIMARY KEY, name VARCHAR(16))");
        db.run("CREATE INDEX idx_gmi_name ON gmi (name(4))");
        db.run("INSERT INTO gmi VALUES (1, 'abcdef')");
        let (_, rows) = db.rows("SELECT id FROM gmi WHERE name = 'abcdef'");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
    }

#[test]
fn gms_round15_auditor_regressions() {
    let mut db = Db::new();
    db.run("CREATE TABLE t5 (pk INT PRIMARY KEY)");
    db.run("ALTER TABLE t5 ADD COLUMN col2 TEXT NOT NULL");
    db.run("ALTER TABLE t5 ADD CONSTRAINT constraint_check CHECK (col2 LIKE '%myregex%')");
    db.run("ALTER TABLE t5 DROP COLUMN col2");

    db.run("CREATE TABLE t27(pk BIGINT PRIMARY KEY, v1 DOUBLE DEFAULT -1.1)");
    let (_, rows) = db.rows("DESCRIBE t27");
    assert_eq!(rows[1][4], Value::Decimal(-11, 1));

    db.run("CREATE TABLE trg(pk INT PRIMARY KEY)");
    assert_eq!(
        db.err("CREATE TRIGGER foo AFTER UPDATE ON trg FOR EACH ROW BEGIN CREATE TABLE bar AS SELECT 1; END").code,
        1064
    );

    db.run("CREATE TABLE ty (pk INT PRIMARY KEY, e ENUM('a','b','c'), INDEX ed (e DESC))");
    db.run("CREATE TABLE pp (v VARCHAR(100), INDEX(v(1)))");
    assert_eq!(
        db.err("CREATE TABLE pc (v VARCHAR(100), FOREIGN KEY (v) REFERENCES pp(v))").code,
        1822
    );

    let (_, rows) = db.rows("SELECT MOD(5,2), DATE('1-2-3')");
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], s("0001-02-03"));

    db.run("CREATE TABLE bp (b BINARY(3) PRIMARY KEY)");
    db.run("INSERT INTO bp VALUES ('abc'),('def')");
    let (_, rows) = db.rows("SELECT CAST(b AS CHAR) FROM bp WHERE b < CAST('def' AS BINARY(3))");
    assert_eq!(rows, vec![vec![s("abc")]]);

    db.run("CREATE TABLE dup (id INT PRIMARY KEY, v INT)");
    db.run("INSERT INTO dup VALUES (1,1)");
    assert_eq!(
        db.err("INSERT INTO dup VALUES (1,2) ON DUPLICATE KEY UPDATE notExist = 1").code,
        1054
    );

    db.run("CREATE DATABASE db1");
    db.run("CREATE DATABASE db2");
    db.run("CREATE TABLE db1.ot (s2 INT)");
    db.run("CREATE TABLE db2.ot (txt VARCHAR(10))");
    db.run("INSERT INTO db1.ot VALUES (1)");
    db.run("INSERT INTO db2.ot VALUES ('x')");
    let (_, rows) = db.rows("SELECT db2.ot.txt FROM db1.ot JOIN db2.ot ON db1.ot.s2 = 1");
    assert_eq!(rows, vec![vec![s("x")]]);
    db.run("USE db1");
    assert_eq!(
        db.err("SELECT * FROM db1.ot JOIN db2.ot ON ot.txt = 'x'").code,
        1054
    );
    db.run("USE yasql");

    db.run("CREATE TABLE j (i INT)");
    assert_eq!(db.err("SELECT i FROM j JOIN j").code, 1052);
    assert_eq!(db.err("SELECT * FROM j JOIN j").code, 1066);
    db.run("CREATE TABLE u (s INT)");
    db.run("INSERT INTO u VALUES (1)");
    assert_eq!(db.err("UPDATE u one, u two SET s = NULL").code, 1052);

    db.run("SET @@lock_warnings = 0");
    let (_, rows) = db.rows("SELECT ANY_VALUE(a) FROM (SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 3) t");
    assert_eq!(rows.len(), 3);
    let (_, rows) = db.rows("SELECT ANY_VALUE(a), COUNT(*) FROM (SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 3) t");
    assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(3)]]);

    db.run("CREATE TABLE en (y YEAR, e ENUM('x','y'), s SET('x','y'))");
    db.run("INSERT INTO en VALUES (TRUE,TRUE,TRUE),(FALSE,TRUE,FALSE)");
    let (_, rows) = db.rows("SELECT CAST(y AS CHAR), CAST(e AS CHAR), CAST(s AS CHAR) FROM en ORDER BY y");
    assert_eq!(
        rows,
        vec![
            vec![s("0"), s("x"), s("")],
            vec![s("2001"), s("x"), s("x")],
        ]
    );

    let (_, rows) = db.rows("SELECT IF(CAST(1 AS BINARY), 'true', 'false')");
    assert_eq!(rows, vec![vec![s("true")]]);
    let (_, rows) = db.rows("SELECT CAST(X'9876543210' AS BINARY)");
    assert_eq!(rows, vec![vec![Value::Bytes(vec![0x98, 0x76, 0x54, 0x32, 0x10])]]);
    let (_, rows) = db.rows("SELECT CAST('2020-01-01 12:34:56.1 abc' AS DATETIME)");
    assert_eq!(rows, vec![vec![s("2020-01-01 12:34:56")]]);

    db.run("CREATE TABLE su (id INT PRIMARY KEY, v INT)");
    db.run("INSERT INTO su VALUES (1,10),(2,20)");
    let e = db.err(
        "SELECT id,v FROM su WHERE id=1 UNION ALL SELECT id,v FROM su WHERE id=2 ORDER BY ROW_NUMBER() OVER (ORDER BY id)",
    );
    assert_eq!(e.code, 1221);

    // Parameterized LIMIT / OFFSET through SQL-level PREPARE/EXECUTE.
    db.run("CREATE TABLE lim_t (id INT PRIMARY KEY)");
    db.run("INSERT INTO lim_t VALUES (1),(2),(3),(4)");
    db.run("PREPARE lim_s FROM 'SELECT id FROM lim_t ORDER BY id LIMIT ? OFFSET ?'");
    let (_, rows) = db.rows("EXECUTE lim_s USING 2, 1");
    assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
    db.run("PREPARE lim_s2 FROM 'SELECT id FROM lim_t ORDER BY id LIMIT ?, ?'");
    let (_, rows) = db.rows("EXECUTE lim_s2 USING 1, 1");
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
    db.run("PREPARE lim_s3 FROM 'SELECT id FROM lim_t ORDER BY id LIMIT 1 OFFSET ?'");
    let (_, rows) = db.rows("EXECUTE lim_s3 USING 3");
    assert_eq!(rows, vec![vec![Value::Int(4)]]);

    #[cfg(feature = "error-analysis")]
    {
        crate::error_analysis::reset();
        let a = crate::error_analysis::analyze(1062, "23000", "Duplicate entry");
        assert_eq!(a.category, "constraint");
        crate::error_analysis::record(1062, "23000", "Duplicate entry '1'", "db", "INSERT INTO t VALUES (1)");
        crate::error_analysis::record(1064, "42000", "You have an error in your SQL syntax", "db", "SELEC 1");
        let snap = crate::error_analysis::snapshot_json();
        assert!(snap.contains("\"total\":2"), "snapshot: {}", snap);
        assert!(snap.contains("\"category\":\"constraint\""));
        let (_, rows) = db.rows("SHOW STATUS");
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("Error_analysis_enabled")
            && r[1].to_text().as_deref() == Some("ON")));
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("Error_total")
            && r[1].to_text().as_deref() == Some("2")));
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("Error_code_1062")
            && r[1].to_text().as_deref() == Some("1")));
        crate::error_analysis::reset();
    }
    #[cfg(not(feature = "error-analysis"))]
    {
        let (_, rows) = db.rows("SHOW STATUS");
        assert!(!rows.iter().any(|r| {
            r[0].to_text()
                .map(|n| n.starts_with("Error_"))
                .unwrap_or(false)
        }));
    }
}

