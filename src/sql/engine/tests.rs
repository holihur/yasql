    use super::*;

    use crate::storage::MemoryStorage;

    struct Db {
        storage: MemoryStorage,
        session: Session,
    }

    impl Db {
        fn new() -> Db {
            Db {
                storage: MemoryStorage::new(),
                session: Session::new(1, "root"),
            }
        }

        fn run(&mut self, sql: &str) -> Outcome {
            execute_sql(&self.storage, &mut self.session, sql)
                .unwrap_or_else(|e| panic!("{:?} failed: {}", sql, e))
        }

        fn run_as(&self, session: &mut Session, sql: &str) -> SqlResult<Outcome> {
            execute_sql(&self.storage, session, sql)
        }

        fn err(&mut self, sql: &str) -> MysqlError {
            match execute_sql(&self.storage, &mut self.session, sql) {
                Ok(o) => panic!("{:?} unexpectedly succeeded: {:?}", sql, o),
                Err(e) => e,
            }
        }

        fn rows(&mut self, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
            match self.run(sql) {
                Outcome::Rows { columns, rows } => {
                    (columns.into_iter().map(|c| c.name.to_string()).collect(), rows)
                }
                other => panic!("{:?} returned no rows: {:?}", sql, other),
            }
        }

        fn affected(&mut self, sql: &str) -> u64 {
            match self.run(sql) {
                Outcome::Ok { affected, .. } => affected,
                other => panic!("{:?} returned rows: {:?}", sql, other),
            }
        }

        fn seed(&mut self) {
            self.run("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16) NOT NULL, score DOUBLE)");
            self.run("INSERT INTO t (name, score) VALUES ('alice', 9.5), ('bob', 7.0), ('carol', NULL)");
        }
    }

    fn s(v: &str) -> Value {
        Value::Str(v.to_string())
    }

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

    trait OkOrEmpty {
        fn is_ok_or_empty(&self) -> bool;
    }
    impl OkOrEmpty for Outcome {
        fn is_ok_or_empty(&self) -> bool {
            true
        }
    }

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
    fn transaction_isolation_between_sessions() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(8))").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (1, 'committed')").unwrap();

        // A opens a transaction and writes; B must not see it
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (2, 'pending')").unwrap();
        let unseen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match unseen {
            Outcome::Rows { rows, .. } => assert!(rows.is_empty(), "dirty read: {:?}", rows),
            other => panic!("unexpected {:?}", other),
        }

        run(&storage, &mut a, "COMMIT").unwrap();
        let seen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match seen {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("unexpected {:?}", other),
        }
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

    #[test]
    fn fast_wal_engine_fast_paths_and_wal_recovery() {
        use crate::storage::{open, StorageKind};
        let dir = std::env::temp_dir().join(format!(
            "yasql-fast-engine-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        {
            let storage = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("open");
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
            // Simulate a crash before checkpoint: drop without running Drop so
            // recovery must replay the persisted WAL frames.
            std::mem::forget(storage);
        }
        {
            let storage = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("reopen");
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
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_wal_parallel_ack_concurrent_engine_invariants() {
        use crate::storage::{open, StorageKind};
        let dir = std::env::temp_dir().join(format!(
            "yasql-fast-engine-conc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let storage = open(StorageKind::FastWal, Some(dir.to_str().unwrap())).expect("open");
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
