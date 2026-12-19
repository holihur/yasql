use super::*;

    #[test]
    fn insert_column_lists_and_defaults() {
        let mut db = Db::new();
        db.run("CREATE TABLE d (id INT, name VARCHAR(8) DEFAULT 'anon', flag INT DEFAULT 1)");
        db.run("INSERT INTO d (id) VALUES (7)");
        let (_, rows) = db.rows("SELECT * FROM d");
        assert_eq!(rows[0], vec![Value::Int(7), s("anon"), Value::Int(1)]);

        db.run("INSERT INTO d VALUES (8, 'x', 2)");
        let (_, rows) = db.rows("SELECT * FROM d WHERE id = 8");
        assert_eq!(rows[0], vec![Value::Int(8), s("x"), Value::Int(2)]);

        // INSERT ... SET form
        db.run("INSERT INTO d SET id = 9, name = 'setform'");
        let (_, rows) = db.rows("SELECT name FROM d WHERE id = 9");
        assert_eq!(rows[0][0], s("setform"));
    }

    #[test]
    fn null_semantics() {
        let mut db = Db::new();
        db.seed();
        // comparisons with NULL never match
        let (_, rows) = db.rows("SELECT name FROM t WHERE score = NULL");
        assert!(rows.is_empty());
        let (_, rows) = db.rows("SELECT name FROM t WHERE score <> 9.5 OR score IS NULL");
        assert_eq!(rows.len(), 2);
        // aggregate-free projection of NULL
        let (_, rows) = db.rows("SELECT NULL FROM t LIMIT 1");
        assert_eq!(rows[0][0], Value::Null);
    }

    #[test]
    fn ctes_and_recursive_ctes() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT PRIMARY KEY, g VARCHAR(8), v INT)");
        db.run("INSERT INTO s VALUES (1,'a',10),(2,'a',20),(3,'b',5),(4,'b',15),(5,'c',30)");
        let (_, rows) = db.rows("WITH a AS (SELECT g, SUM(v) s FROM s GROUP BY g), b AS (SELECT g, s*2 AS s2 FROM a) SELECT g, s2 FROM b ORDER BY g");
        assert_eq!(
            rows,
            vec![
                vec![s("a"), Value::Int(60)],
                vec![s("b"), Value::Int(40)],
                vec![s("c"), Value::Int(60)],
            ]
        );
        let (_, rows) = db.rows("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n < 5) SELECT n FROM nums");
        assert_eq!(
            rows,
            (1..=5).map(|n| vec![Value::Int(n)]).collect::<Vec<_>>()
        );
        let (_, rows) = db.rows("WITH RECURSIVE nodes(n) AS (SELECT 1 UNION SELECT CASE WHEN n < 3 THEN n+1 ELSE 1 END FROM nodes) SELECT n FROM nodes ORDER BY n");
        assert_eq!(
            rows,
            (1..=3).map(|n| vec![Value::Int(n)]).collect::<Vec<_>>()
        );
        let (_, rows) = db.rows("WITH c(x, y) AS (SELECT id, v FROM s WHERE id <= 2) SELECT x, y FROM c ORDER BY x");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(2), Value::Int(20)],
            ]
        );
        // CTE visible inside subqueries
        let (_, rows) = db.rows("WITH c AS (SELECT id, v FROM s WHERE v >= 15) SELECT id FROM s WHERE id IN (SELECT id FROM c) ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(4)], vec![Value::Int(5)]]);
        let (_, rows) = db.rows("WITH a AS (SELECT id FROM s WHERE id <= 2), b AS (SELECT s.id FROM s JOIN a ON s.id = a.id) SELECT id FROM b ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let err = db.err("WITH c(x, y) AS (SELECT id FROM s) SELECT * FROM c");
        assert_eq!(err.code, 1353);
    }

    #[test]
    fn multi_database_isolation() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'yasql')");

        db.run("CREATE DATABASE other");
        db.run("USE other");
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'other')");

        // same name, different namespace
        let (_, rows) = db.rows("SELECT v FROM t");
        assert_eq!(rows, vec![vec![s("other")]]);
        let (_, rows) = db.rows("SELECT v FROM yasql.t");
        assert_eq!(rows, vec![vec![s("yasql")]]);

        let (_, dbs) = db.rows("SHOW DATABASES");
        assert!(
            dbs.iter().any(|r| r[0] == s("yasql")) && dbs.iter().any(|r| r[0] == s("other")),
            "both namespaces are visible: {:?}",
            dbs
        );
        assert!(dbs.iter().any(|r| r[0] == s("information_schema")));

        // writes stay in the current database
        db.run("UPDATE t SET v = 'changed'");
        let (_, rows) = db.rows("SELECT v FROM yasql.t");
        assert_eq!(rows[0][0], s("yasql"));
        let (_, rows) = db.rows("SELECT v FROM other.t");
        assert_eq!(rows[0][0], s("changed"));

        // dropping only affects the current database
        db.run("DROP TABLE t");
        assert!(db.rows("SHOW TABLES").1.is_empty());
        assert_eq!(db.rows("SELECT v FROM yasql.t").1.len(), 1);

        // DDL inside a transaction implicitly commits (MySQL semantics)
        db.run("BEGIN");
        db.run("CREATE TABLE tx (a INT)");
        db.run("ROLLBACK");
        assert_eq!(
            db.rows("SHOW TABLES").1.len(),
            1,
            "CREATE TABLE committed the open transaction"
        );
    }

    #[test]
    fn string_and_date_functions() {
        let mut db = Db::new();
        let (_, rows) = db.rows("SELECT UPPER('abc'), LOWER('ABC'), LENGTH('abcd'), CHAR_LENGTH('ab')");
        assert_eq!(
            rows[0],
            vec![s("ABC"), s("abc"), Value::Int(4), Value::Int(2)]
        );

        let (_, rows) = db.rows("SELECT CONCAT('a', 'b', 1), CONCAT_WS('-', 'x', 'y')");
        assert_eq!(rows[0][0], s("ab1"));
        assert_eq!(rows[0][1], s("x-y"));

        let (_, rows) = db.rows("SELECT SUBSTRING('abcdef', 2, 3), SUBSTR('abcdef', 3), LEFT('abc', 2), RIGHT('abc', 2)");
        assert_eq!(
            rows[0],
            vec![s("bcd"), s("cdef"), s("ab"), s("bc")]
        );

        let (_, rows) = db.rows("SELECT TRIM('  x  '), LTRIM('  x'), RTRIM('x  '), REPLACE('a-b-a', 'a', 'z')");
        assert_eq!(
            rows[0],
            vec![s("x"), s("x"), s("x"), s("z-b-z")]
        );

        let (_, rows) = db.rows("SELECT ABS(-5), ROUND(2.71828, 2), CEIL(1.2), FLOOR(1.8), MOD(7, 3), POW(2, 10)");
        assert_eq!(rows[0][0], Value::Int(5));
        assert_eq!(rows[0][1], Value::Double(2.72));
        assert_eq!(rows[0][2], Value::Int(2));
        assert_eq!(rows[0][3], Value::Int(1));
        assert_eq!(rows[0][4], Value::Int(1));
        assert_eq!(rows[0][5], Value::Double(1024.0));

        // NOW() / CURDATE() produce well-formed current values
        let (_, rows) = db.rows(
            "SELECT CURDATE(), NOW(), NOW() IS NOT NULL, LENGTH(CURDATE()), YEAR(CURDATE()) >= 2020",
        );
        assert_eq!(rows[0][2], Value::Int(1));
        assert_eq!(rows[0][3], Value::Int(10));
        assert_eq!(rows[0][4], Value::Int(1));
        let d = rows[0][0].to_text().unwrap();
        let ts = rows[0][1].to_text().unwrap();
        assert_eq!(d.len(), 10, "CURDATE() must be YYYY-MM-DD, got {}", d);
        assert!(ts.len() >= 19, "NOW() must be a datetime, got {}", ts);
        assert!(ts.starts_with(&d), "NOW() date part matches CURDATE(): {} vs {}", ts, d);

        let (_, rows) = db.rows(
            "SELECT YEAR('2024-03-15'), MONTH('2024-03-15'), DAY('2024-03-15'), DATEDIFF('2024-03-20', '2024-03-15')",
        );
        assert_eq!(
            rows[0],
            vec![Value::Int(2024), Value::Int(3), Value::Int(15), Value::Int(5)]
        );

        let (_, rows) = db.rows("SELECT DATE_ADD('2024-01-31', INTERVAL 1 MONTH), DATE_SUB('2024-03-01', INTERVAL 1 DAY)");
        assert_eq!(rows[0][0], s("2024-02-29"));
        assert_eq!(rows[0][1], s("2024-02-29"));
        // datetime input keeps its time part
        let (_, rows) = db.rows("SELECT DATE_ADD('2024-01-31 10:00:00', INTERVAL 2 HOUR)");
        assert_eq!(rows[0][0], s("2024-01-31 12:00:00"));

        let (_, rows) = db.rows("SELECT DATE_FORMAT('2024-03-05', '%Y/%m/%d')");
        assert_eq!(rows[0][0], s("2024/03/05"));

        // unknown functions still report 1305
        assert_eq!(db.err("SELECT NOPE(1)").code, 1305);
    }

    #[test]
    fn blob_real_type_roundtrip_and_metadata() {
        let mut db = Db::new();
        db.run("CREATE TABLE bl (id INT PRIMARY KEY, b BLOB)");
        db.run("INSERT INTO bl VALUES (1, 0x00fffe8061626301)");
        let data = vec![0x00u8, 0xff, 0xfe, 0x80, b'a', b'b', b'c', 0x01];
        let (_, rows) = db.rows("SELECT b FROM bl WHERE id = 1");
        assert_eq!(rows[0][0], Value::Bytes(data.clone()));
        let (_, rows) = db.rows("SELECT LENGTH(b) FROM bl WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(8));
        let (_, desc) = db.rows("DESCRIBE bl");
        let b_row = desc
            .iter()
            .find(|r| r[0].to_text().as_deref() == Some("b"))
            .expect("column b in DESCRIBE");
        assert_eq!(b_row[1].to_text().as_deref(), Some("blob"));
    }

    #[test]
    fn indexed_lookup_stays_consistent() {
        let mut db = Db::new();
        db.seed();
        db.run("UPDATE t SET name = 'zz' WHERE id = 2");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE id = 2").1[0][0],
            s("zz")
        );
        db.run("DELETE FROM t WHERE id = 2");
        assert!(db.rows("SELECT name FROM t WHERE id = 2").1.is_empty());
        db.run("INSERT INTO t (id, name) VALUES (2, 're')");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE id = 2").1[0][0],
            s("re")
        );
        // an indexed lookup must agree with a full scan
        let indexed = db.rows("SELECT id FROM t WHERE id = 3");
        let scanned = db.rows("SELECT id FROM t WHERE id + 0 = 3");
        assert_eq!(indexed.1, scanned.1);
    }

    #[test]
    fn no_from_selects_and_variables() {
        let mut db = Db::new();
        let (_, rows) = db.rows("SELECT 1");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT 1 + 2, 3 * 4, 10 / 4, 10 % 3");
        assert_eq!(
            rows[0],
            vec![
                Value::Int(3),
                Value::Int(12),
                Value::Double(2.5),
                Value::Int(1)
            ]
        );
        let (_, rows) = db.rows("SELECT @@version_comment LIMIT 1");
        assert_eq!(rows[0][0], s(SERVER_VERSION_COMMENT));
        let (_, rows) = db.rows("SELECT VERSION()");
        assert_eq!(rows[0][0], s(SERVER_VERSION));
        let (_, rows) = db.rows("SELECT CONNECTION_ID()");
        assert_eq!(rows[0][0], Value::Int(1));
        let (_, rows) = db.rows("SELECT USER()");
        assert_eq!(rows[0][0], s("root@localhost"));
        // unknown variable and function
        assert_eq!(db.err("SELECT @@nope").code, 1193);
        let (_, rows) = db.rows("SELECT COUNT(*)");
        assert_eq!(rows[0][0], Value::Int(1));
        // LIMIT 0 on a no-FROM select
        let (_, rows) = db.rows("SELECT 1 LIMIT 0");
        assert!(rows.is_empty());
    }

    #[test]
    fn trigger_errors_roll_back_the_statement() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY, x INT NOT NULL)");
        db.run("CREATE TABLE log (msg VARCHAR(8))");
        db.run("CREATE TRIGGER tbi BEFORE INSERT ON t FOR EACH ROW BEGIN IF NEW.id = 2 THEN INSERT INTO missing_table VALUES (1); END IF; END");
        db.run("CREATE TRIGGER tai AFTER INSERT ON t FOR EACH ROW INSERT INTO log VALUES ('ok')");

        // autocommit statement failure discards the row and the AFTER trigger
        assert_eq!(db.err("INSERT INTO t VALUES (2, 20)").code, 1146);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM t");
        assert_eq!(rows[0][0], Value::Int(0));
        let (_, rows) = db.rows("SELECT COUNT(*) FROM log");
        assert_eq!(rows[0][0], Value::Int(0));

        // with an explicit transaction, a failed statement is rolled back
        // atomically while earlier staged statements remain until COMMIT
        db.run("BEGIN");
        db.run("INSERT INTO t VALUES (1, 10)");
        assert_eq!(db.err("INSERT INTO t VALUES (2, 20)").code, 1146);
        db.run("INSERT INTO t VALUES (3, 30)");
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM log");
        assert_eq!(rows[0][0], Value::Int(2));

        // a BEFORE trigger assigning NULL to a NOT NULL column fails 1048
        db.run("CREATE TRIGGER tnull BEFORE UPDATE ON t FOR EACH ROW SET NEW.x = NULL");
        assert_eq!(db.err("UPDATE t SET x = 5 WHERE id = 1").code, 1048);
        let (_, rows) = db.rows("SELECT x FROM t WHERE id = 1");
        assert_eq!(rows, vec![vec![Value::Int(10)]]);
        db.run("DROP TRIGGER tnull");
        db.run("DROP TRIGGER tbi");
        db.run("DROP TRIGGER tai");
    }

    #[test]
    fn foreign_key_ddl_metadata_and_errors() {
        let mut db = Db::new();
        db.run("CREATE TABLE fp (id INT PRIMARY KEY, code INT UNIQUE)");
        db.run("CREATE TABLE fc (id INT PRIMARY KEY, pid INT, pcode INT, CONSTRAINT fk_named FOREIGN KEY (pid) REFERENCES fp(id) ON DELETE CASCADE ON UPDATE SET NULL, CONSTRAINT fk_code FOREIGN KEY (pcode) REFERENCES fp(code))");
        db.run("INSERT INTO fp VALUES (1,10)");
        db.run("INSERT INTO fc VALUES (1,1,10)");

        // SHOW CREATE TABLE and information_schema metadata.
        let (_, rows) = db.rows("SHOW CREATE TABLE fc");
        let create = rows[0][1].to_text().unwrap();
        assert!(
            create.contains(
                "CONSTRAINT `fk_named` FOREIGN KEY (`pid`) REFERENCES `fp` (`id`) ON DELETE CASCADE ON UPDATE SET NULL"
            ),
            "{}",
            create
        );
        assert!(create.contains("fk_code"), "{}", create);
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME, UPDATE_RULE, DELETE_RULE FROM information_schema.referential_constraints ORDER BY CONSTRAINT_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("fk_code"), s("fc"), s("fp"), s("RESTRICT"), s("RESTRICT")],
                vec![s("fk_named"), s("fc"), s("fp"), s("SET NULL"), s("CASCADE")],
            ]
        );
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, CONSTRAINT_TYPE FROM information_schema.table_constraints WHERE TABLE_NAME = 'fc' ORDER BY CONSTRAINT_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("PRIMARY"), s("PRIMARY KEY")],
                vec![s("fk_code"), s("FOREIGN KEY")],
                vec![s("fk_named"), s("FOREIGN KEY")],
            ]
        );
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, COLUMN_NAME, ORDINAL_POSITION, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME FROM information_schema.key_column_usage WHERE TABLE_NAME = 'fc' AND CONSTRAINT_NAME = 'fk_named'");
        assert_eq!(
            rows,
            vec![vec![
                s("fk_named"),
                s("pid"),
                Value::Int(1),
                s("fp"),
                s("id")
            ]]
        );
        let (_, rows) = db.rows("SELECT COLUMN_NAME, COLUMN_KEY FROM information_schema.columns WHERE TABLE_NAME = 'fc' ORDER BY ORDINAL_POSITION");
        assert_eq!(
            rows,
            vec![
                vec![s("id"), s("PRI")],
                vec![s("pid"), s("MUL")],
                vec![s("pcode"), s("MUL")],
            ]
        );

        // ALTER TABLE ADD / DROP FOREIGN KEY on existing data.
        db.run("CREATE TABLE fp2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE fc2 (id INT PRIMARY KEY, pid INT)");
        db.run("INSERT INTO fp2 VALUES (1)");
        db.run("INSERT INTO fc2 VALUES (1,1)");
        db.run("ALTER TABLE fc2 ADD CONSTRAINT fk2 FOREIGN KEY (pid) REFERENCES fp2(id) ON DELETE CASCADE");
        assert_eq!(db.err("INSERT INTO fc2 VALUES (2,9)").code, 1452);
        db.run("DELETE FROM fp2 WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM fc2");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(db.err("ALTER TABLE fc2 DROP FOREIGN KEY nope").code, 1091);
        db.run("ALTER TABLE fc2 DROP FOREIGN KEY fk2");
        db.run("INSERT INTO fc2 VALUES (2,9)");
        db.run("CREATE TABLE orphan (id INT PRIMARY KEY, pid INT)");
        db.run("INSERT INTO orphan VALUES (1,99)");
        assert_eq!(
            db.err("ALTER TABLE orphan ADD CONSTRAINT fko FOREIGN KEY (pid) REFERENCES fp2(id)")
                .code,
            1452
        );

        // Inline column REFERENCES and omitted referenced column list (-> PK).
        db.run("CREATE TABLE inl (id INT PRIMARY KEY)");
        db.run("CREATE TABLE inl_c (id INT PRIMARY KEY, pid INT REFERENCES inl(id) ON DELETE CASCADE)");
        db.run("INSERT INTO inl VALUES (1)");
        db.run("INSERT INTO inl_c VALUES (1,1)");
        assert_eq!(db.err("INSERT INTO inl_c VALUES (2,2)").code, 1452);
        db.run("DELETE FROM inl WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM inl_c");
        assert_eq!(rows[0][0], Value::Int(0));
        db.run("CREATE TABLE inl2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE inl2_c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES inl2)");
        db.run("INSERT INTO inl2 VALUES (5)");
        db.run("INSERT INTO inl2_c VALUES (1,5)");
        assert_eq!(db.err("INSERT INTO inl2_c VALUES (2,6)").code, 1452);
        let (_, rows) = db.rows("SHOW CREATE TABLE inl2_c");
        assert!(rows[0][1].to_text().unwrap().contains("inl2_c_ibfk_1"));

        // DDL errors.
        assert_eq!(
            db.err("CREATE TABLE bad1 (id INT, pid INT, FOREIGN KEY (pid) REFERENCES no_such_parent(id))")
                .code,
            1824
        );
        db.run("CREATE TABLE bf (id INT PRIMARY KEY, a INT)");
        assert_eq!(
            db.err("CREATE TABLE bad2 (id INT, pid INT, FOREIGN KEY (pid) REFERENCES bf(a))")
                .code,
            1822
        );
        assert_eq!(
            db.err("CREATE TABLE bad3 (x INT, y INT, FOREIGN KEY (x,y) REFERENCES bf(id))")
                .code,
            1215
        );
        assert_eq!(
            db.err("CREATE TABLE bad4 (x INT, FOREIGN KEY (nope) REFERENCES bf(id))")
                .code,
            1072
        );
        assert_eq!(
            db.err("CREATE TABLE bad5 (x INT, CONSTRAINT dup FOREIGN KEY (x) REFERENCES bf(id), CONSTRAINT dup FOREIGN KEY (x) REFERENCES bf(id))")
                .code,
            1826
        );
        assert_eq!(
            db.err("CREATE TABLE bad6 (x INT NOT NULL, CONSTRAINT fk6 FOREIGN KEY (x) REFERENCES bf(id) ON DELETE SET NULL)")
                .code,
            1830
        );
        db.run("CREATE TABLE bf_child (x INT, CONSTRAINT fkbc FOREIGN KEY (x) REFERENCES bf(id))");
        assert_eq!(db.err("DROP TABLE bf").code, 3730);
        db.run("DROP TABLE bf_child, bf");
        assert_eq!(db.err("SELECT * FROM bf").code, 1146);
    }

    #[test]
    fn set_operations_types_and_show_tables_from() {
        let mut db = Db::new();
        db.run("CREATE DATABASE d1");
        db.run("CREATE DATABASE d2");
        db.run("CREATE TABLE d1.a (x INT)");
        db.run("CREATE TABLE d2.b (x INT)");
        let (cols, rows) = db.rows("SHOW TABLES FROM d1");
        assert_eq!(cols, vec!["Tables_in_d1"]);
        assert_eq!(rows, vec![vec![s("a")]]);
        let (cols, rows) = db.rows("SHOW FULL TABLES IN d2");
        assert_eq!(cols, vec!["Tables_in_d2", "Table_type"]);
        assert_eq!(rows, vec![vec![s("b"), s("BASE TABLE")]]);
        let (cols, rows) = db.rows("SHOW TABLES FROM d1 LIKE 'a%'");
        assert_eq!(cols, vec!["Tables_in_d1"]);
        assert_eq!(rows, vec![vec![s("a")]]);
        assert_eq!(db.err("SHOW TABLES FROM nope").code, 1049);

        // Set-operation types are unified before duplicate elimination:
        // numeric/decimal promotion and numeric/string promotion.
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 1.0 AS x");
        assert_eq!(rows.len(), 1, "1 UNION 1.0 must dedup after type promotion");
        assert_eq!(rows[0][0].as_f64(), Some(1.0));
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT '1' AS x");
        assert_eq!(rows.len(), 1, "1 UNION '1' must dedup after string promotion");
        assert_eq!(rows[0][0], s("1"));
        let (_, rows) = db.rows("SELECT 1 AS x UNION ALL SELECT 1.0 AS x");
        assert_eq!(rows.len(), 2, "UNION ALL preserves both typed branches");
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 AS x");
        assert_eq!(rows.len(), 2);

        // Parenthesized branches retain their own ORDER BY / LIMIT.
        let (_, rows) = db.rows("(SELECT 1 AS x LIMIT 0) UNION SELECT 2 AS x");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        db.run("CREATE TABLE p (id INT)");
        db.run("INSERT INTO p VALUES (1),(2),(3),(4),(5)");
        let (_, rows) = db.rows(
            "(SELECT id FROM p ORDER BY id DESC LIMIT 1) UNION (SELECT id FROM p ORDER BY id ASC LIMIT 1)",
        );
        let mut ids: Vec<i64> = rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 5]);
        // MySQL moves ORDER BY/LIMIT from a parenthesized compound branch to
        // the enclosing set operation (matches go-mysql-server QueryTests:1169).
        let (_, rows) = db.rows(
            "(SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1) UNION SELECT 3 AS x",
        );
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
    }

    #[test]
    fn gms_audit_fixes_dates_like_join_alter_indexes() {
        let mut db = Db::new();
        db.run("CREATE TABLE dt (i INT PRIMARY KEY, d DATE, ts DATETIME)");
        db.run("INSERT INTO dt VALUES (1,'2019-12-31','2020-01-02 12:00:00')");
        let (_, rows) = db.rows("SELECT i FROM dt WHERE d = '2019/12/31'");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT i FROM dt WHERE ts = '2020-01-02T12:00:00'");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT LENGTH('a\\_b'), 'a\\_b', 'axb' LIKE 'a\\_b', 'axyb' LIKE 'a\\%b'");
        assert_eq!(rows[0][0], Value::Int(4));
        assert_eq!(rows[0][1], Value::Str("a\\_b".into()));
        assert_eq!(rows[0][2], Value::Int(0));
        assert_eq!(rows[0][3], Value::Int(0));
        db.run("CREATE TABLE test (pk INT PRIMARY KEY, mk INT, INDEX (mk))");
        db.run("ALTER TABLE test MODIFY COLUMN mk INT AUTO_INCREMENT");
        let (_, rows) = db.rows("DESCRIBE test");
        assert_eq!(rows[1][2], Value::Str("NO".into()));
        assert_eq!(rows[1][3], Value::Str("MUL".into()));
        assert_eq!(rows[1][5], Value::Str("auto_increment".into()));
        db.run("CREATE TABLE auto (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
        db.run("INSERT INTO auto (id,v) VALUES (2,20)");
        db.run("INSERT INTO auto (v) VALUES (30)");
        let (_, rows) = db.rows("SELECT id FROM auto ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
        db.run("CREATE TABLE u (id INT PRIMARY KEY, x INT)");
        db.run("INSERT INTO u VALUES (1,1)");
        db.run("UPDATE u SET x = x + 1, x = x * 2");
        let (_, rows) = db.rows("SELECT x FROM u");
        assert_eq!(rows, vec![vec![Value::Int(4)]]);
        db.run("CREATE TABLE c (id INT PRIMARY KEY, v CHAR(3))");
        db.run("INSERT INTO c VALUES (1,'a'),(2,'a ')");
        let (_, rows) = db.rows("SELECT DISTINCT v FROM c ORDER BY v");
        assert_eq!(rows, vec![vec![Value::Str("a".into())]]);
    }

#[test]
fn gms_round14_system_vars_numeric_and_window_validation() {
    let mut db = Db::new();
    db.run("SET @@auto_increment_increment = 100, sql_select_limit = 1");
    let (_, rows) = db.rows("SELECT @@auto_increment_increment, @@sql_select_limit");
    assert_eq!(rows, vec![vec![Value::Int(100), Value::Int(1)]]);
    db.run("SET NAMES 'utf8mb3'");
    let (_, rows) = db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results");
    assert_eq!(
        rows,
        vec![vec![s("utf8mb3"), s("utf8mb3"), s("utf8mb3")]]
    );
    db.run("SET CHARACTER SET utf8");
    let (_, rows) = db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results");
    assert_eq!(
        rows,
        vec![vec![s("utf8"), s("utf8mb4"), s("utf8")]]
    );
    db.run("SET @@autocommit = ON, sql_mode = ''");
    let (_, rows) = db.rows("SELECT @@autocommit, @@session.sql_mode");
    assert_eq!(rows, vec![vec![Value::Int(1), s("")]]);
    db.run("SET sql_mode = ',,,,STRICT_TRANS_TABLES,,,,,NO_AUTO_VALUE_ON_ZERO,,,,NO_ENGINE_SUBSTITUTION,,,,,,'");
    let (_, rows) = db.rows("SELECT @@sql_mode");
    assert_eq!(
        rows,
        vec![vec![s("NO_AUTO_VALUE_ON_ZERO,STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION")]]
    );
    assert_eq!(db.err("SET @@does_not_exist = 100").code, 1193);
    assert_eq!(db.err("SET @@sql_mode = true").code, 1231);
    assert_eq!(db.err("SET @@sql_mode = 'NOT_AN_OPTION'").code, 1265);
    assert_eq!(db.err("SET GLOBAL core_file = true").code, 1238);
    assert_eq!(db.err("SELECT @@SESSION.innodb_adaptive_hash_index").code, 1229);
    assert_eq!(db.err("SET @@innodb_autoinc_lock_mode = 1").code, 1238);
    assert_eq!(db.err("SET SESSION innodb_adaptive_hash_index = ON").code, 1229);
    db.run("SET @myvar = 123.4");
    let (_, rows) = db.rows("SELECT @myvar");
    assert_eq!(rows, vec![vec![s("123.4")]]);
    db.run("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY");
    db.run("SET GLOBAL TRANSACTION READ WRITE, ISOLATION LEVEL READ UNCOMMITTED");
    let (_, rows) = db.rows("SELECT @@transaction_isolation, @@transaction_read_only");
    assert_eq!(rows, vec![vec![s("SERIALIZABLE"), Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT @@global.transaction_isolation, @@global.transaction_read_only");
    assert_eq!(rows, vec![vec![s("READ-UNCOMMITTED"), Value::Int(0)]]);

    // Exact signed/unsigned decimal comparisons, BIT columns, and casts.
    let (_, rows) = db.rows("SELECT 9223372036854775807 = 9223372036854775808, 9223372036854775807 < 9223372036854775808");
    assert_eq!(rows, vec![vec![Value::Int(0), Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT CAST(CAST(18446744073709551615 AS UNSIGNED) AS SIGNED)");
    assert_eq!(rows, vec![vec![Value::Int(-1)]]);
    db.run("CREATE TABLE bit_t (b BIT(1))");
    db.run("INSERT INTO bit_t VALUES (1)");
    let (_, rows) = db.rows("SELECT b FROM bit_t");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    let (cols, rows) = db.rows("SELECT -(-128)");
    assert_eq!(cols, vec!["-(-128)"]);
    assert_eq!(rows, vec![vec![Value::Int(128)]]);

    // Window DISTINCT rejection and NTILE argument validation.
    let e = db.err("SELECT COUNT(DISTINCT v) OVER () FROM (SELECT 1 AS v) t");
    assert_eq!(e.code, 1235);
    assert!(e.msg.contains("This version of MySQL doesn't yet support"));
    db.run("CREATE TABLE nt (i INT)");
    db.run("INSERT INTO nt VALUES (1),(2)");
    assert_eq!(db.err("SELECT ntile(0) OVER () FROM nt").code, 1210);
    let (_, rows) = db.rows("SELECT i, ntile(2) OVER (ORDER BY i) FROM nt ORDER BY i");
    assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(1)], vec![Value::Int(2), Value::Int(2)]]);

    // Unquoted enum-like system variable values, mysqldump compatibility, and
    // executable comment handling.
    db.run("SET default_storage_engine=InnoDB");
    let (_, rows) = db.rows("SELECT @@default_storage_engine");
    assert_eq!(rows, vec![vec![s("InnoDB")]]);
    db.run("SET SQL_QUOTE_SHOW_CREATE=1");
    db.run("/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */");
    db.run("/*M!999999 enable the sandbox mode */");
    db.run("/*M!100100 SET @@MAX_STATEMENT_TIME=1.23456 */");
    let (_, rows) = db.rows("SELECT @@MAX_STATEMENT_TIME");
    assert_eq!(rows, vec![vec![Value::Decimal(123456, 5)]]);
}



#[test]
fn charset_metadata_show_information_schema_and_set_names() {
    let mut db = Db::new();
    assert_eq!(
        db.rows("SELECT @@character_set_server, @@collation_server, @@character_set_connection, @@collation_connection, @@character_set_database, @@collation_database, @@character_set_filesystem").1,
        vec![vec![s("utf8mb4"), s("utf8mb4_0900_bin"), s("utf8mb4"), s("utf8mb4_0900_bin"), s("utf8mb4"), s("utf8mb4_0900_bin"), s("binary")]]
    );
    db.run("SET NAMES gbk");
    assert_eq!(db.rows("SELECT LENGTH('中文'), CHAR_LENGTH('中文')").1, vec![vec![Value::Int(4), Value::Int(2)]]);
    db.run("SET NAMES utf8mb4");
    let (_, rows) = db.rows("SHOW CHARACTER SET LIKE 'utf8mb4'");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].to_text().as_deref(), Some("utf8mb4"));
    assert_eq!(rows[0][1].to_text().as_deref(), Some("utf8mb4 character set"));
    assert_eq!(rows[0][2].to_text().as_deref(), Some("utf8mb4_0900_ai_ci"));
    let (_, rows) = db.rows("SHOW COLLATION LIKE 'utf8mb4_0900_bin'");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1].to_text().as_deref(), Some("utf8mb4"));
    assert_eq!(rows[0][2].to_text().as_deref(), Some("309"));
    let (_, rows) = db.rows("SELECT CHARACTER_SET_NAME, DEFAULT_COLLATE_NAME FROM information_schema.character_sets WHERE CHARACTER_SET_NAME = 'gbk'");
    assert_eq!(rows, vec![vec![s("gbk"), s("gbk_chinese_ci")]]);
    let (_, rows) = db.rows("SELECT COLLATION_NAME, ID FROM information_schema.collations WHERE COLLATION_NAME = 'latin1_swedish_ci'");
    assert_eq!(rows, vec![vec![s("latin1_swedish_ci"), Value::Int(8)]]);
    db.run("SET NAMES utf8mb4 COLLATE utf8mb4_general_ci");
    let (_, rows) = db.rows("SELECT @@character_set_client, @@collation_connection");
    assert_eq!(rows, vec![vec![s("utf8mb4"), s("utf8mb4_general_ci")]]);
    assert_eq!(db.err("SET NAMES dec8").code, 1115);
    assert_eq!(db.err("SET NAMES utf8mb4 COLLATE latin1_swedish_ci").code, 1253);
    assert_eq!(db.err("SET NAMES utf8mb4 COLLATE no_such_collation").code, 1273);
    db.run("CREATE TABLE cs_t (i INT PRIMARY KEY, v VARCHAR(16)) DEFAULT CHARSET=latin1 COLLATE=latin1_swedish_ci");
    let (_, rows) = db.rows("SHOW CREATE TABLE cs_t");
    let ddl = rows[0][1].to_text().unwrap();
    assert!(ddl.contains("DEFAULT CHARSET=latin1 COLLATE=latin1_swedish_ci"), "ddl={ddl}");
    let (_, rows) = db.rows("SELECT TABLE_COLLATION FROM information_schema.tables WHERE TABLE_NAME = 'cs_t'");
    assert_eq!(rows, vec![vec![s("latin1_swedish_ci")]]);
    assert_eq!(db.err("CREATE DATABASE bad_cs CHARACTER SET dec8").code, 1115);
    assert_eq!(db.err("CREATE DATABASE bad_coll DEFAULT CHARSET utf8mb4 COLLATE latin1_bin").code, 1253);
    assert_eq!(db.err("CREATE DATABASE bad_coll2 COLLATE no_such").code, 1273);
    db.run("CREATE DATABASE cs_db DEFAULT CHARACTER SET latin1 COLLATE latin1_swedish_ci");
    let (_, rows) = db.rows("SHOW CREATE DATABASE cs_db");
    let ddl = rows[0][1].to_text().unwrap();
    assert!(ddl.contains("latin1") && ddl.contains("latin1_swedish_ci"), "ddl={ddl}");
    let (_, rows) = db.rows("SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='cs_db'");
    assert_eq!(rows, vec![vec![s("latin1"), s("latin1_swedish_ci")]]);
    db.run("USE cs_db");
    db.run("CREATE TABLE inherited (id INT PRIMARY KEY, v VARCHAR(16))");
    let (_, rows) = db.rows("SHOW CREATE TABLE inherited");
    let ddl = rows[0][1].to_text().unwrap();
    assert!(ddl.contains("latin1") && ddl.contains("latin1_swedish_ci"), "ddl={ddl}");
    db.run("USE yasql");
    let (_, rows) = db.rows("SHOW COLLATION LIKE 'utf8mb4_bin'");
    assert_eq!(rows[0][6].to_text().as_deref(), Some("PAD SPACE"));
    let (_, rows) = db.rows("SHOW COLLATION LIKE 'latin1_bin'");
    assert_eq!(rows[0][6].to_text().as_deref(), Some("PAD SPACE"));
    let (_, rows) = db.rows("SHOW COLLATION LIKE 'utf8mb4_0900_bin'");
    assert_eq!(rows[0][6].to_text().as_deref(), Some("NO PAD"));
    assert_eq!(db.rows("SELECT 'a ' = 'a' COLLATE utf8mb4_bin").1, vec![vec![Value::Int(1)]]);
    assert_eq!(db.rows("SELECT 'a ' = 'a' COLLATE utf8mb4_0900_bin").1, vec![vec![Value::Int(0)]]);
    db.run("CREATE TABLE u_nopad (id INT PRIMARY KEY, v VARCHAR(8) UNIQUE COLLATE utf8mb4_0900_bin)");
    db.run("INSERT INTO u_nopad VALUES (1, 'a'), (2, 'a ')");
    assert_eq!(db.rows("SELECT LENGTH(v) FROM u_nopad ORDER BY id").1, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    db.run("CREATE TABLE u_pad (id INT PRIMARY KEY, v VARCHAR(8) UNIQUE COLLATE utf8mb4_bin)");
    db.run("INSERT INTO u_pad VALUES (1, 'a')");
    assert_eq!(db.err("INSERT INTO u_pad VALUES (2, 'a ')").code, 1062);
    db.run("CREATE TABLE bc (id INT PRIMARY KEY, s VARCHAR(8) CHARACTER SET binary)");
    db.run("INSERT INTO bc VALUES (1, X'00FF')");
    assert_eq!(db.rows("SELECT HEX(s) FROM bc WHERE id=1").1, vec![vec![s("00FF")]]);
    assert_eq!(db.rows("SELECT CHARSET(_gbk'abc'), COLLATION(_gbk'abc'), CHARSET(CONVERT('中文' USING gbk)), CHARSET(CAST('abc' AS CHAR CHARACTER SET latin1)), COLLATION(CAST('abc' AS CHAR CHARACTER SET latin1))").1, vec![vec![s("gbk"), s("gbk_chinese_ci"), s("gbk"), s("latin1"), s("latin1_swedish_ci")]]);
    db.run("CREATE TABLE gbk_t (id INT PRIMARY KEY, s VARCHAR(8) CHARACTER SET gbk)");
    db.run("INSERT INTO gbk_t VALUES (1, '中文')");
    assert_eq!(db.err("INSERT INTO gbk_t VALUES (2, '😀')").code, 1366);
    assert_eq!(db.rows("SELECT HEX(s), LENGTH(s), CHARSET(s), COLLATION(s) FROM gbk_t").1, vec![vec![s("D6D0CEC4"), Value::Int(4), s("gbk"), s("gbk_chinese_ci")]]);
    db.run("CREATE TABLE pfx (id INT PRIMARY KEY, v VARCHAR(16))");
    db.run("CREATE UNIQUE INDEX uk_pfx ON pfx (v(2))");
    db.run("INSERT INTO pfx VALUES (1, 'ab1')");
    assert_eq!(db.err("INSERT INTO pfx VALUES (2, 'ab2')").code, 1062);
    db.run("INSERT INTO pfx VALUES (3, 'cd1')");
    assert_eq!(db.rows("SELECT id FROM pfx WHERE v='ab1'").1, vec![vec![Value::Int(1)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM pfx WHERE v LIKE 'ab%'").1, vec![vec![Value::Int(1)]]);
    db.run("CREATE INDEX k_pfx ON pfx (v(3))");
    assert_eq!(db.err("SET character_set_client = dec8").code, 1115);
    assert_eq!(db.err("SET character_set_client = not_a_charset").code, 1115);
    assert_eq!(db.err("SET character_set_results = dec8").code, 1115);
    assert_eq!(db.err("SET character_set_connection = keybcs2").code, 1115);
    assert_eq!(db.err("SET character_set_filesystem = swe7").code, 1115);
    assert_eq!(db.err("SET collation_connection = latin1_german1_ci").code, 1273);
    assert_eq!(db.err("SET collation_connection = utf8mb4_0900_as_cs").code, 1273);
    assert_eq!(db.err("SET collation_server = no_such_collation").code, 1273);
    db.run("SET character_set_connection = gbk");
    assert_eq!(db.rows("SELECT @@character_set_connection, @@collation_connection").1, vec![vec![s("gbk"), s("gbk_chinese_ci")]]);
    db.run("SET collation_connection = gbk_bin");
    assert_eq!(db.rows("SELECT @@character_set_connection, @@collation_connection").1, vec![vec![s("gbk"), s("gbk_bin")]]);
    db.run("SET NAMES utf8mb4");
    assert_eq!(db.rows("SELECT 1").1, vec![vec![Value::Int(1)]]);
    db.run("CREATE TABLE t4 (a VARCHAR(16) CHARACTER SET latin1 COLLATE latin1_bin, b VARCHAR(16) CHARACTER SET gbk, c VARCHAR(16) COLLATE utf8mb4_bin) DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci");
    let (_, rows) = db.rows("SHOW CREATE TABLE t4");
    let ddl = rows[0][1].to_text().unwrap();
    assert!(ddl.contains("`a` varchar(16) CHARACTER SET latin1 COLLATE latin1_bin"), "ddl={ddl}");
    assert!(ddl.contains("`b` varchar(16) CHARACTER SET gbk COLLATE gbk_chinese_ci"), "ddl={ddl}");
    assert!(ddl.contains("`c` varchar(16) COLLATE utf8mb4_bin"), "ddl={ddl}");
    assert!(ddl.contains("DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci"), "ddl={ddl}");
    db.run("CREATE TABLE def_t (id INT PRIMARY KEY, v VARCHAR(8) UNIQUE)");
    let (_, rows) = db.rows("SHOW CREATE TABLE def_t");
    let ddl = rows[0][1].to_text().unwrap();
    assert!(ddl.contains("DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin"), "ddl={ddl}");
    db.run("INSERT INTO def_t VALUES (1, 'a')");
    db.run("INSERT INTO def_t VALUES (2, 'A')");
    assert_eq!(db.rows("SELECT COUNT(*) FROM def_t").1, vec![vec![Value::Int(2)]]);
    db.run("CREATE TABLE def_ci (id INT PRIMARY KEY, v VARCHAR(8) UNIQUE COLLATE utf8mb4_0900_ai_ci)");
    db.run("INSERT INTO def_ci VALUES (1, 'a')");
    assert_eq!(db.err("INSERT INTO def_ci VALUES (2, 'A')").code, 1062);
    let (cols, rows) = db.rows("SHOW FULL COLUMNS FROM t4");
    let coll_idx = cols.iter().position(|c| c == "Collation").unwrap();
    let field_idx = cols.iter().position(|c| c == "Field").unwrap();
    let coll_of = |name: &str| rows.iter().find(|r| r[field_idx].to_text().as_deref() == Some(name)).unwrap()[coll_idx].to_text().unwrap();
    assert_eq!(coll_of("a"), "latin1_bin");
    assert_eq!(coll_of("b"), "gbk_chinese_ci");
    assert_eq!(coll_of("c"), "utf8mb4_bin");
    let (cols, rows) = db.rows("SHOW TABLE STATUS LIKE 't4'");
    let tcoll = cols.iter().position(|c| c == "Collation").unwrap();
    assert_eq!(rows[0][tcoll].to_text().as_deref(), Some("utf8mb4_0900_ai_ci"));
    db.run("CREATE DATABASE dchars CHARACTER SET gbk COLLATE gbk_bin");
    db.run("USE dchars");
    assert_eq!(db.rows("SELECT @@character_set_database, @@collation_database").1, vec![vec![s("gbk"), s("gbk_bin")]]);
    db.run("CREATE TABLE dft (a VARCHAR(10))");
    let (cols, rows) = db.rows("SHOW FULL COLUMNS FROM dft");
    let coll_idx = cols.iter().position(|c| c == "Collation").unwrap();
    assert_eq!(rows[0][coll_idx].to_text().as_deref(), Some("gbk_bin"));
    let (cols, rows) = db.rows("SHOW TABLE STATUS LIKE 'dft'");
    let tcoll = cols.iter().position(|c| c == "Collation").unwrap();
    assert_eq!(rows[0][tcoll].to_text().as_deref(), Some("gbk_bin"));
    db.run("SET CHARACTER SET gbk");
    assert_eq!(db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results, @@collation_connection").1, vec![vec![s("gbk"), s("gbk"), s("gbk"), s("gbk_bin")]]);
    assert_eq!(db.rows("SELECT CHARSET('x'), COLLATION('x')").1, vec![vec![s("gbk"), s("gbk_bin")]]);
    db.run("SET CHARACTER SET DEFAULT");
    assert_eq!(db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results, @@collation_connection").1, vec![vec![s("gbk"), s("gbk"), s("gbk"), s("gbk_bin")]]);
    db.run("SET NAMES DEFAULT");
    assert_eq!(db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results, @@collation_connection").1, vec![vec![s("gbk"), s("gbk"), s("gbk"), s("gbk_bin")]]);
    db.run("USE yasql");
    db.run("SET NAMES DEFAULT");
    assert_eq!(db.rows("SELECT @@character_set_client, @@character_set_connection, @@character_set_results, @@collation_connection").1, vec![vec![s("utf8mb4"), s("utf8mb4"), s("utf8mb4"), s("utf8mb4_0900_bin")]]);
    assert_eq!(db.err("CREATE TABLE mm2 (a VARCHAR(4) CHARACTER SET utf8mb4 COLLATE gbk_bin)").code, 1253);
    assert_eq!(db.err("CREATE TABLE tt1 (a VARCHAR(4) CHARACTER SET gbk COLLATE latin1_swedish_ci)").code, 1253);
    assert_eq!(db.err("CREATE TABLE ord1 (a VARCHAR(4) COLLATE latin1_bin CHARACTER SET gbk)").code, 1253);
    assert_eq!(db.err("CREATE TABLE uc1 (a VARCHAR(4) CHARACTER SET dec8)").code, 1115);
    assert_eq!(db.err("CREATE TABLE uc2 (a VARCHAR(4) COLLATE no_such_collation)").code, 1273);
    assert_eq!(db.err("CREATE TABLE uc3 (a VARCHAR(4) COLLATE latin1_german1_ci)").code, 1273);
    db.run("CREATE TABLE altchk (v VARCHAR(4))");
    assert_eq!(db.err("ALTER TABLE altchk MODIFY COLUMN v VARCHAR(10) CHARACTER SET utf8mb4 COLLATE gbk_bin").code, 1253);
}


#[test]
fn column_collation_compare_and_like() {
    let mut db = Db::new();
    db.run("CREATE TABLE coll_t (id INT PRIMARY KEY, ci VARCHAR(16) COLLATE utf8mb4_general_ci, bin VARCHAR(16) COLLATE utf8mb4_bin)");
    db.run("INSERT INTO coll_t VALUES (1, 'a', 'a')");
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci = 'A'");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE bin = 'A'");
    assert!(rows.is_empty());
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci LIKE 'A%'");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE bin LIKE 'A%'");
    assert!(rows.is_empty());
    db.run("INSERT INTO coll_t VALUES (2, 'B', 'B'), (3, 'c', 'c')");
    let (_, rows) = db.rows("SELECT ci FROM coll_t ORDER BY ci");
    assert_eq!(rows.iter().map(|r| r[0].to_text().unwrap().to_ascii_lowercase()).collect::<Vec<_>>(), vec!["a", "b", "c"]);
    assert_eq!(db.rows("SELECT CONVERT('abc' USING latin1)").1, vec![vec![s("abc")]]);
    assert_eq!(db.rows("SELECT _latin1'abc'").1, vec![vec![s("abc")]]);
    assert_eq!(db.rows("SELECT CAST('abc' AS CHAR CHARACTER SET latin1)").1, vec![vec![s("abc")]]);
    assert_eq!(db.err("SELECT _dec8'abc'").code, 1115);
    db.run("CREATE TABLE uq_t (id INT PRIMARY KEY, u VARCHAR(16) UNIQUE COLLATE utf8mb4_general_ci)");
    db.run("INSERT INTO uq_t VALUES (1, 'a')");
    assert_eq!(db.err("INSERT INTO uq_t VALUES (2, 'A')").code, 1062);
    let (_, rows) = db.rows("SELECT id FROM uq_t WHERE u = 'A'");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    assert_eq!(db.err("SELECT id FROM coll_t WHERE ci = bin").code, 1267);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci = 'A' COLLATE utf8mb4_general_ci");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci = 'A' COLLATE utf8mb4_bin");
    assert!(rows.is_empty());
    assert_eq!(db.err("SELECT id FROM coll_t WHERE ci = 'A' COLLATE no_such").code, 1273);
    db.run("INSERT INTO coll_t VALUES (4, 'A', 'A')");
    let (_, rows) = db.rows("SELECT COUNT(*) FROM coll_t GROUP BY ci ORDER BY 1");
    assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(2)]]);
    let (_, rows) = db.rows("SELECT COUNT(*) FROM coll_t GROUP BY bin ORDER BY 1");
    assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(1)]]);
    let (_, rows) = db.rows("SELECT DISTINCT ci FROM coll_t");
    assert_eq!(rows.len(), 3);
    let (_, rows) = db.rows("SELECT DISTINCT bin FROM coll_t");
    assert_eq!(rows.len(), 4);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci IN ('A', 'c') ORDER BY id");
    assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(3)], vec![Value::Int(4)]]);
    let (_, rows) = db.rows("SELECT id FROM coll_t WHERE ci BETWEEN 'A' AND 'b' ORDER BY id");
    assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(4)]]);
    let (_, rows) = db.rows("SELECT CASE ci WHEN 'A' THEN 1 ELSE 0 END FROM coll_t WHERE id=1");
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    assert_eq!(db.rows("SELECT COUNT(DISTINCT ci), COUNT(DISTINCT bin) FROM coll_t").1, vec![vec![Value::Int(3), Value::Int(4)]]);
    assert_eq!(db.rows("SELECT SUM(v) FROM (SELECT SUM(v) OVER (PARTITION BY ci) AS v FROM (SELECT ci, 1 AS v FROM coll_t) s) t").1, vec![vec![Value::Int(6)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM coll_t t1 JOIN coll_t t2 ON t1.ci = t2.ci").1, vec![vec![Value::Int(6)]]);
    assert_eq!(db.err("SELECT COUNT(*) FROM coll_t t1 JOIN coll_t t2 ON t1.ci = t2.bin").code, 1267);
    db.run("SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    assert_eq!(
        db.rows("SELECT 'abc' = 'ABC', 'abc' LIKE 'A%', 'x' IN ('X'), 'x' BETWEEN 'X' AND 'Y', CASE 'a' WHEN 'A' THEN 1 ELSE 0 END, _latin1'x' = _latin1'X'").1,
        vec![vec![Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(1)]]
    );
    db.run("CREATE TABLE ci1 (v VARCHAR(20) COLLATE utf8mb4_0900_ai_ci)");
    db.run("INSERT INTO ci1 VALUES ('Café'), ('cafe'), ('CAFE')");
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 WHERE v = 'cafe'").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 WHERE CONCAT(v, '') = 'cafe'").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 WHERE UPPER(v) = 'CAFE'").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 WHERE UPPER(v) LIKE 'caf%'").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 GROUP BY UPPER(v)").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT DISTINCT UPPER(v) FROM ci1").1.len(), 1);
    assert_eq!(db.rows("SELECT COUNT(*) FROM ci1 WHERE TRIM(v) = 'CAFE'").1, vec![vec![Value::Int(3)]]);
    assert_eq!(db.rows("SELECT UPPER(v) = 'CAFE' FROM ci1 ORDER BY v").1, vec![vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(1)]]);
    db.run("CREATE TABLE ord3 (id INT PRIMARY KEY, v VARCHAR(10) COLLATE utf8mb4_0900_ai_ci)");
    db.run("INSERT INTO ord3 VALUES (1, 'a'), (2, 'B')");
    assert_eq!(db.rows("SELECT v FROM ord3 ORDER BY v").1, vec![vec![s("a")], vec![s("B")]]);
    assert_eq!(db.rows("SELECT v FROM ord3 ORDER BY v COLLATE utf8mb4_0900_ai_ci").1, vec![vec![s("a")], vec![s("B")]]);
    assert_eq!(db.rows("SELECT v FROM ord3 ORDER BY v COLLATE utf8mb4_bin").1, vec![vec![s("B")], vec![s("a")]]);
    assert_eq!(db.rows("SELECT v FROM ord3 ORDER BY UPPER(v)").1, vec![vec![s("a")], vec![s("B")]]);
    assert_eq!(db.rows("SELECT v FROM ord3 ORDER BY CONCAT(v, '')").1, vec![vec![s("a")], vec![s("B")]]);
    let (_, rows) = db.rows("SELECT id, v, ROW_NUMBER() OVER (ORDER BY v) rn FROM ord3 ORDER BY id");
    assert_eq!(rows, vec![vec![Value::Int(1), s("a"), Value::Int(1)], vec![Value::Int(2), s("B"), Value::Int(2)]]);
    db.run("CREATE TABLE ord2 (v VARCHAR(10) COLLATE utf8mb4_0900_ai_ci)");
    db.run("INSERT INTO ord2 VALUES ('A'), ('é'), ('f'), ('z')");
    let expect_ord2 = vec![vec![s("A")], vec![s("é")], vec![s("f")], vec![s("z")]];
    assert_eq!(db.rows("SELECT v FROM ord2 ORDER BY v").1, expect_ord2);
    assert_eq!(db.rows("SELECT v FROM ord2 ORDER BY UPPER(v)").1, expect_ord2);
    assert_eq!(db.rows("SELECT v FROM ord2 ORDER BY CONCAT(v, '')").1, expect_ord2);
    assert_eq!(db.rows("SELECT 'é' < 'f' COLLATE utf8mb4_0900_ai_ci").1, vec![vec![Value::Int(1)]]);
    db.run("CREATE TABLE bl (b BLOB)");
    db.run("INSERT INTO bl VALUES (X'00')");
    assert_eq!(db.rows("SELECT CHARSET(b), COLLATION(b) FROM bl").1, vec![vec![s("binary"), s("binary")]]);
}

#[test]
fn sqlancer_compatibility_regressions() {
    let mut db = Db::new();
    // Three-valued WHERE must not treat !NULL / NULL as TRUE (fast predicate path).
    db.run("CREATE TABLE sc_t (id INT PRIMARY KEY, v INT)");
    db.run("INSERT INTO sc_t VALUES (1, 10)");
    assert!(db.rows("SELECT id FROM sc_t WHERE NULL").1.is_empty());
    assert!(db.rows("SELECT id FROM sc_t WHERE !NULL").1.is_empty());
    assert_eq!(db.rows("SELECT id FROM sc_t WHERE (NULL) IS UNKNOWN").1, vec![vec![Value::Int(1)]]);
    db.run("INSERT HIGH_PRIORITY IGNORE INTO sc_t VALUES (2, 20)");
    db.run("UPDATE LOW_PRIORITY IGNORE sc_t SET v = 30 WHERE id = 2");
    db.run("DELETE LOW_PRIORITY QUICK IGNORE FROM sc_t WHERE id = 2");
    assert_eq!(db.rows("SELECT id FROM sc_t ORDER BY id").1, vec![vec![Value::Int(1)]]);
    db.run("CREATE TABLE sc_opt (c0 DECIMAL ZEROFILL COLUMN_FORMAT DYNAMIC NULL STORAGE DISK COMMENT 'x', c1 VARCHAR(8) STORAGE MEMORY)");
    db.run("CREATE TABLE sc_u (c0 INT UNIQUE)");
    db.run("DROP INDEX c0 ON sc_u ALGORITHM=INPLACE LOCK=SHARED");
    assert_eq!(db.rows("SELECT BIT_COUNT(15), BIT_COUNT(NULL)").1, vec![vec![Value::Int(4), Value::Null]]);
    assert_eq!(db.rows("SELECT @@license, @@performance_schema, @@query_cache_type").1, vec![vec![s("GPL"), Value::Int(0), s("OFF")]]);
    db.run("SET GLOBAL concurrent_insert = 1");
    db.run("SET SESSION preload_buffer_size = 4096");
    db.run("CREATE TABLE sc_n (id INT PRIMARY KEY, v FLOAT)");
    db.run("INSERT INTO sc_n VALUES (1, 0), (2, 1), (3, NULL)");
    assert_eq!(db.rows("SELECT id FROM sc_n WHERE v").1, vec![vec![Value::Int(2)]]);
    assert_eq!(db.rows("SELECT id FROM sc_n WHERE NOT (v)").1, vec![vec![Value::Int(1)]]);
    assert_eq!(db.rows("SELECT id FROM sc_n WHERE (v) IS UNKNOWN").1, vec![vec![Value::Int(3)]]);
    let (_, rows) = db.rows("SELECT id FROM sc_n WHERE v UNION ALL SELECT id FROM sc_n WHERE NOT (v) UNION ALL SELECT id FROM sc_n WHERE (v) IS UNKNOWN");
    assert_eq!(rows.len(), 3);
    db.run("CREATE TABLE sc_idx (id INT PRIMARY KEY, c0 INT)");
    db.run("CREATE UNIQUE INDEX i0 ON sc_idx((IF(CAST(c0 AS SIGNED), c0, 0))) ALGORITHM COPY");
    db.run("INSERT INTO sc_idx VALUES (1, 5), (2, 6)");
    db.run("DROP INDEX i0 ON sc_idx");
}


#[test]
fn gorm_compatibility_regressions() {
    let mut db = Db::new();
    // Multi-row INSERT reports the first auto-generated id (MySQL/GORM).
    db.run("CREATE TABLE g_auto (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16), n INT DEFAULT 7)");
    match db.run("INSERT INTO g_auto (name, n) VALUES ('a', DEFAULT), ('b', 2)") {
        Outcome::Ok { affected, last_insert_id, .. } => {
            assert_eq!(affected, 2);
            assert_eq!(last_insert_id, 1);
        }
        other => panic!("unexpected {:?}", other),
    }
    assert_eq!(
        db.rows("SELECT id, name, n FROM g_auto ORDER BY id").1,
        vec![
            vec![Value::Int(1), s("a"), Value::Int(7)],
            vec![Value::Int(2), s("b"), Value::Int(2)],
        ]
    );
    // Multi-row ON DUPLICATE KEY UPDATE also reports the first inserted id.
    db.run("CREATE TABLE g_dup (id INT PRIMARY KEY AUTO_INCREMENT, k INT UNIQUE, v INT)");
    match db.run("INSERT INTO g_dup (k, v) VALUES (1, 10), (2, 20) ON DUPLICATE KEY UPDATE v = VALUES(v)") {
        Outcome::Ok { affected, last_insert_id, .. } => {
            assert_eq!(affected, 2);
            assert_eq!(last_insert_id, 1);
        }
        other => panic!("unexpected {:?}", other),
    }
    // Empty tuple inserts a default row (GORM Create of an empty struct).
    db.run("CREATE TABLE g_empty (id INT PRIMARY KEY AUTO_INCREMENT)");
    db.run("INSERT INTO g_empty VALUES ()");
    assert_eq!(db.rows("SELECT id FROM g_empty").1, vec![vec![Value::Int(1)]]);
    // HAVING may use select aliases without GROUP BY.
    db.run("CREATE TABLE g_having (name VARCHAR(16), age INT)");
    db.run("INSERT INTO g_having VALUES ('groupby', 10), ('groupby1', 330)");
    assert_eq!(
        db.rows("SELECT name, age AS total FROM g_having WHERE name LIKE 'group%' HAVING total > 300").1,
        vec![vec![s("groupby1"), Value::Int(330)]]
    );
    // Qualified star + derived-table join.
    db.run("CREATE TABLE g_join_a (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(8))");
    db.run("CREATE TABLE g_join_b (id INT PRIMARY KEY, w VARCHAR(8))");
    db.run("INSERT INTO g_join_a VALUES (1, 'a1'), (2, 'a2')");
    db.run("INSERT INTO g_join_b VALUES (1, 'b1'), (2, 'b2')");
    assert_eq!(
        db.rows("SELECT a.*, b.w FROM g_join_a a LEFT JOIN (SELECT id, w FROM g_join_b) AS b ON b.id = a.id ORDER BY a.id").1,
        vec![
            vec![Value::Int(1), s("a1"), s("b1")],
            vec![Value::Int(2), s("a2"), s("b2")],
        ]
    );
    // Savepoints roll back only the inner part; commit persists the rest.
    db.run("CREATE TABLE g_sp (id INT PRIMARY KEY)");
    db.run("BEGIN");
    db.run("INSERT INTO g_sp VALUES (1)");
    db.run("SAVEPOINT s1");
    db.run("INSERT INTO g_sp VALUES (2)");
    db.run("ROLLBACK TO SAVEPOINT s1");
    db.run("INSERT INTO g_sp VALUES (3)");
    db.run("COMMIT");
    assert_eq!(
        db.rows("SELECT id FROM g_sp ORDER BY id").1,
        vec![vec![Value::Int(1)], vec![Value::Int(3)]]
    );
    // FOREIGN_KEY_CHECKS=0 permits dropping a referenced parent table.
    db.run("CREATE TABLE g_fk_p (id INT PRIMARY KEY)");
    db.run("CREATE TABLE g_fk_c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES g_fk_p(id))");
    db.run("SET FOREIGN_KEY_CHECKS = 0");
    db.run("DROP TABLE g_fk_p CASCADE");
    db.run("SET FOREIGN_KEY_CHECKS = 1");
    assert_eq!(db.rows("SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_NAME = 'g_fk_p'").1, vec![vec![Value::Int(0)]]);
    // DDL rename table/column/index, index comments, datetime precision metadata.
    db.run("CREATE TABLE g_ren (id INT, v INT, ts DATETIME(2), INDEX idx_old (v) COMMENT 'idx comment') COMMENT='tbl comment'");
    db.run("ALTER TABLE g_ren RENAME COLUMN id TO rid");
    db.run("ALTER TABLE g_ren RENAME INDEX idx_old TO idx_new");
    db.run("ALTER TABLE g_ren RENAME TO g_ren2");
    assert_eq!(
        db.rows("SELECT DATETIME_PRECISION, COLUMN_NAME FROM information_schema.columns WHERE TABLE_NAME = 'g_ren2' AND COLUMN_NAME = 'ts'").1,
        vec![vec![Value::Int(2), s("ts")]]
    );
    assert_eq!(
        db.rows("SELECT INDEX_NAME FROM information_schema.statistics WHERE TABLE_NAME = 'g_ren2'").1,
        vec![vec![s("idx_new")]]
    );
    assert_eq!(
        db.rows("SELECT TABLE_COMMENT FROM information_schema.tables WHERE TABLE_NAME = 'g_ren2'").1,
        vec![vec![s("tbl comment")]]
    );
    assert!(db.rows("SELECT rid FROM g_ren2").1.is_empty());
}


#[test]
fn orm_client_compatibility_regressions() {
    let mut db = Db::new();
    // Fully-qualified information_schema column references (SQLAlchemy/ORM reflection).
    db.run("CREATE TABLE orm_q (id INT PRIMARY KEY, name VARCHAR(16), ts DATETIME(3))");
    db.run("INSERT INTO orm_q VALUES (1, 'a', NULL)");
    let (_, rows) = db.rows(
        "SELECT information_schema.columns.table_name, information_schema.columns.column_name, information_schema.columns.datetime_precision FROM information_schema.columns WHERE information_schema.columns.table_name = 'orm_q' AND lower(information_schema.columns.column_name) = 'ts'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], s("ts"));
    assert_eq!(rows[0][2], Value::Int(3));
    // Three-part DML column qualification (Prisma query engine).
    db.run("CREATE DATABASE ormdb");
    db.run("CREATE TABLE ormdb.orm_u (id INT PRIMARY KEY, name VARCHAR(16))");
    db.run("INSERT INTO ormdb.orm_u VALUES (1, 'old')");
    db.run("UPDATE ormdb.orm_u SET name = 'new' WHERE ormdb.orm_u.id = 1");
    assert_eq!(
        db.rows("SELECT name FROM ormdb.orm_u WHERE ormdb.orm_u.id = 1").1,
        vec![vec![s("new")]]
    );
    // Laravel/MySQL DDL edge syntax: quoted COLLATE string, DATETIME(3) CURRENT_TIMESTAMP default.
    db.run("CREATE TABLE orm_l (id INT PRIMARY KEY AUTO_INCREMENT, created_at DATETIME(3) NULL DEFAULT CURRENT_TIMESTAMP(3)) DEFAULT CHARACTER SET utf8mb4 COLLATE 'utf8mb4_unicode_ci'");
    db.run("INSERT INTO orm_l VALUES ()");
    assert_eq!(db.rows("SELECT COUNT(*) FROM orm_l").1, vec![vec![Value::Int(1)]]);
    assert_eq!(
        db.rows("SELECT DATETIME_PRECISION FROM information_schema.columns WHERE TABLE_NAME = 'orm_l' AND COLUMN_NAME = 'created_at'").1,
        vec![vec![Value::Int(3)]]
    );
    // Rename column keeps stored values while ADD appends defaults.
    db.run("CREATE TABLE orm_rn (i INT PRIMARY KEY, b BLOB)");
    db.run("INSERT INTO orm_rn VALUES (1, 'first row'), (2, 'second row')");
    db.run("ALTER TABLE orm_rn RENAME COLUMN b TO v, ADD v1 INT");
    assert_eq!(
        db.rows("SELECT i, v, v1 FROM orm_rn ORDER BY i").1,
        vec![
            vec![Value::Int(1), Value::Bytes(b"first row".to_vec()), Value::Null],
            vec![Value::Int(2), Value::Bytes(b"second row".to_vec()), Value::Null],
        ]
    );
    // Explicit auto-increment values are reported as insert ids; mixed
    // multi-row inserts report the first generated id.
    db.run("CREATE TABLE orm_ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
    match db.run("INSERT INTO orm_ai VALUES (5, 44)") {
        Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 5),
        other => panic!("unexpected {:?}", other),
    }
    match db.run("INSERT INTO orm_ai (v) VALUES (55), (66)") {
        Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 6),
        other => panic!("unexpected {:?}", other),
    }
    // DROP FOREIGN KEY only drops an FK; DROP CONSTRAINT may drop an index/unique.
    db.run("CREATE TABLE orm_fkp (id INT PRIMARY KEY)");
    db.run("CREATE TABLE orm_fkc (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_rn FOREIGN KEY (pid) REFERENCES orm_fkp(id))");
    db.run("ALTER TABLE orm_fkc DROP FOREIGN KEY fk_rn");
    assert_eq!(db.err("ALTER TABLE orm_fkc DROP FOREIGN KEY fk_rn").code, 1091);
    db.run("CREATE TABLE orm_dc (id INT PRIMARY KEY, name VARCHAR(10), UNIQUE KEY uni_dc (name))");
    db.run("ALTER TABLE orm_dc DROP CONSTRAINT uni_dc");
    assert_eq!(db.rows("SELECT COUNT(*) FROM information_schema.statistics WHERE TABLE_NAME = 'orm_dc' AND INDEX_NAME = 'uni_dc'").1, vec![vec![Value::Int(0)]]);
    // Multi-row UPDATE with ORDER BY + LIMIT (xorm).
    db.run("CREATE TABLE orm_upd (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16), age INT)");
    db.run("INSERT INTO orm_upd (name, age) VALUES ('test1', 35), ('test2', 35)");
    match db.run("UPDATE orm_upd SET age = 30 ORDER BY name DESC LIMIT 1") {
        Outcome::Ok { affected, .. } => assert_eq!(affected, 1),
        other => panic!("unexpected {:?}", other),
    }
    assert_eq!(
        db.rows("SELECT id, name, age FROM orm_upd ORDER BY id").1,
        vec![
            vec![Value::Int(1), s("test1"), Value::Int(35)],
            vec![Value::Int(2), s("test2"), Value::Int(30)],
        ]
    );
    // CURRENT_TIMESTAMP default metadata and execution (xorm DBMetas / inserts).
    db.run("CREATE TABLE orm_ts (id INT PRIMARY KEY, created DATETIME DEFAULT CURRENT_TIMESTAMP)");
    assert_eq!(
        db.rows("SELECT COLUMN_DEFAULT FROM information_schema.columns WHERE TABLE_NAME = 'orm_ts' AND COLUMN_NAME = 'created'").1,
        vec![vec![s("CURRENT_TIMESTAMP")]]
    );
    assert!(db.rows("SHOW CREATE TABLE orm_ts").1[0][1]
        .to_text()
        .unwrap_or_default()
        .contains("DEFAULT CURRENT_TIMESTAMP"));
    db.run("INSERT INTO orm_ts (id) VALUES (1)");
    assert!(!db.rows("SELECT created FROM orm_ts WHERE id = 1").1[0][0].is_null());

    // go-sql-driver/mysql compatibility regressions.
    db.run("CREATE TABLE gd_aff (id INT PRIMARY KEY, v INT)");
    db.run("INSERT INTO gd_aff VALUES (1, 0), (2, 0)");
    assert_eq!(db.affected("UPDATE gd_aff SET v = 0 WHERE id = 1"), 0);
    db.session.found_rows = true;
    assert_eq!(db.affected("UPDATE gd_aff SET v = 0 WHERE id = 1"), 1);
    db.session.found_rows = false;

    db.session.read_only = true;
    assert_eq!(db.err("CREATE TABLE gd_ro (id INT)").code, 1792);
    assert_eq!(db.rows("SELECT 1").1, vec![vec![Value::Int(1)]]);
    db.session.read_only = false;

    db.run("CREATE PROCEDURE gd_sig() BEGIN SELECT 42; SIGNAL SQLSTATE '45001' SET MESSAGE_TEXT = 'boom', MYSQL_ERRNO = 45001; END");
    match db.run("CALL gd_sig()") {
        Outcome::Multi { results, error } => {
            assert_eq!(results.len(), 1);
            match &results[0] {
                Outcome::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Value::Int(42)]]),
                other => panic!("unexpected {:?}", other),
            }
            assert_eq!(error.as_ref().map(|e| e.code), Some(45001));
        }
        other => panic!("unexpected {:?}", other),
    }
    db.run("DROP PROCEDURE gd_sig");

    assert_eq!(
        db.rows("SELECT CAST('838:59:59' AS TIME), CAST('2011-11-20 21:27:37.1' AS DATETIME(1))").1,
        vec![vec![s("838:59:59"), s("2011-11-20 21:27:37.1")]]
    );
}
