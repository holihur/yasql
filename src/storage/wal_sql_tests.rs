//! SQL-level WAL replay/checkpoint regressions moved from the engine crate so
//! the storage crate remains independent from the SQL executor.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sql::engine::{execute_sql, Outcome, Session};
use yasql_core::types::Value;
use yasql_storage_wal::WalStorage;

use crate::storage::Storage;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "yasql-wal-sql-{}-{}-{}",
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
fn schema_objects_survive_replay_and_checkpoint() {
        let dir = TempDir::new("schema-objects");
    {
        let storage = open(&dir);
        let mut session = Session::new(1, "root");
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, x INT)",
            "CREATE VIEW v AS SELECT id, x * 2 AS y FROM t",
            "CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW SET NEW.x = COALESCE(NEW.x, 0) + 10",
            "CREATE PROCEDURE p(IN a INT, OUT b INT) BEGIN SET b = a * 3; END",
            "CREATE FUNCTION f(a INT) RETURNS INT BEGIN RETURN a + 1; END",
            "INSERT INTO t (x) VALUES (5)",
        ] {
            execute_sql(&storage, &mut session, sql)
                .unwrap_or_else(|e| panic!("{}: {}", sql, e));
        }
        // simulate kill -9 before graceful shutdown
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(2, "root");
        let rows = match execute_sql(&storage, &mut session, "SELECT id, y FROM v ORDER BY id")
            .unwrap()
        {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1], Value::Int(30));
        let rows = match execute_sql(&storage, &mut session, "SELECT x FROM t ORDER BY id").unwrap()
        {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(15)]]);

        execute_sql(&storage, &mut session, "INSERT INTO t (x) VALUES (7)").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT x FROM t ORDER BY id").unwrap()
        {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(
            rows,
            vec![vec![Value::Int(15)], vec![Value::Int(17)]],
            "trigger must still fire after WAL replay"
        );

        execute_sql(&storage, &mut session, "SET @o = 0").unwrap();
        execute_sql(&storage, &mut session, "CALL p(7, @o)").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT @o, f(4)").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0], vec![Value::Int(21), Value::Int(5)]);

        // Force a checkpoint so recovery now comes from snapshot.dat
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(3, "root");
        let rows = match execute_sql(&storage, &mut session, "SELECT COUNT(*) FROM v").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0][0], Value::Int(2));
        execute_sql(&storage, &mut session, "INSERT INTO t (x) VALUES (1)").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT SUM(x) FROM t").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0][0], Value::Int(43)); // 15 + 17 + 11
        execute_sql(&storage, &mut session, "SET @o = 0").unwrap();
        execute_sql(&storage, &mut session, "CALL p(2, @o)").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT @o, f(9)").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0], vec![Value::Int(6), Value::Int(10)]);
        execute_sql(&storage, &mut session, "DROP TRIGGER bi").unwrap();
        execute_sql(&storage, &mut session, "DROP PROCEDURE p").unwrap();
        execute_sql(&storage, &mut session, "DROP FUNCTION f").unwrap();
        execute_sql(&storage, &mut session, "DROP VIEW v").unwrap();
    }
}


#[test]
fn foreign_keys_survive_replay_and_checkpoint() {
        use yasql_core::types::FkAction;
    let dir = TempDir::new("fk");
    {
        let storage = open(&dir);
        let mut session = Session::new(1, "root");
        for sql in [
            "CREATE TABLE fp (id INT PRIMARY KEY)",
            "CREATE TABLE fc (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_fc FOREIGN KEY (pid) REFERENCES fp(id) ON DELETE CASCADE ON UPDATE CASCADE)",
            "INSERT INTO fp VALUES (1),(2)",
            "INSERT INTO fc VALUES (10,1),(11,2)",
            "CREATE TABLE fad (id INT PRIMARY KEY, pid INT)",
            "INSERT INTO fad VALUES (1,2)",
        ] {
            execute_sql(&storage, &mut session, sql)
                .unwrap_or_else(|e| panic!("{}: {}", sql, e));
        }
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(2, "root");
        let sch = storage.schema("yasql.fc").expect("fc survived");
        assert_eq!(sch.foreign_keys.len(), 1);
        assert_eq!(sch.foreign_keys[0].name, "fk_fc");
        assert_eq!(sch.foreign_keys[0].on_delete, FkAction::Cascade);
        execute_sql(&storage, &mut session, "DELETE FROM fp WHERE id = 1").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT id FROM fc ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(11)]]);
        let err = execute_sql(&storage, &mut session, "INSERT INTO fc VALUES (12,99)").unwrap_err();
        assert_eq!(err.code, 1452);
        execute_sql(
            &storage,
            &mut session,
            "ALTER TABLE fad ADD CONSTRAINT fk_fad FOREIGN KEY (pid) REFERENCES fp(id) ON DELETE SET NULL",
        )
        .unwrap();
        // Leave AlterTable in the WAL (no checkpoint) to test replay.
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(3, "root");
        let sch = storage.schema("yasql.fad").expect("fad survived");
        assert_eq!(sch.foreign_keys.len(), 1);
        assert_eq!(sch.foreign_keys[0].name, "fk_fad");
        assert_eq!(sch.foreign_keys[0].on_delete, FkAction::SetNull);
        let err = execute_sql(&storage, &mut session, "INSERT INTO fad VALUES (2,99)").unwrap_err();
        assert_eq!(err.code, 1452);
        execute_sql(&storage, &mut session, "DELETE FROM fp WHERE id = 2").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT pid FROM fad WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Null]]);
        let rows = match execute_sql(&storage, &mut session, "SELECT COUNT(*) FROM fc").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0][0], Value::Int(0));
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(4, "root");
        assert_eq!(storage.schema("yasql.fc").unwrap().foreign_keys.len(), 1);
        assert_eq!(storage.schema("yasql.fad").unwrap().foreign_keys[0].name, "fk_fad");
        execute_sql(&storage, &mut session, "INSERT INTO fp VALUES (5)").unwrap();
        execute_sql(&storage, &mut session, "INSERT INTO fc VALUES (20,5)").unwrap();
        execute_sql(&storage, &mut session, "DELETE FROM fp WHERE id = 5").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT COUNT(*) FROM fc").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows[0][0], Value::Int(0));
        execute_sql(&storage, &mut session, "DROP TABLE fad").unwrap();
        execute_sql(&storage, &mut session, "DROP TABLE fc").unwrap();
        execute_sql(&storage, &mut session, "DROP TABLE fp").unwrap();
    }
}


#[test]
fn indexes_survive_replay_and_checkpoint() {
        let dir = TempDir::new("indexes");
    {
        let storage = open(&dir);
        let mut session = Session::new(1, "root");
        execute_sql(
            &storage,
            &mut session,
            "CREATE TABLE ix (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))",
        )
        .unwrap();
        let mut vals = Vec::new();
        for i in 1..=50 {
            vals.push(format!("({}, {}, {}, 'u{}')", i, i % 5, i, i));
        }
        execute_sql(
            &storage,
            &mut session,
            &format!("INSERT INTO ix VALUES {}", vals.join(",")),
        )
        .unwrap();
        execute_sql(&storage, &mut session, "CREATE INDEX idx_a ON ix (a)").unwrap();
        execute_sql(&storage, &mut session, "CREATE UNIQUE INDEX idx_c ON ix (c)").unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(2, "root");
        let sch = storage.schema("yasql.ix").expect("ix survived");
        assert_eq!(sch.indexes.len(), 2);
        assert_eq!(sch.indexes[0].name, "idx_a");
        assert_eq!(sch.indexes[1].name, "idx_c");
        assert!(sch.indexes[1].unique);
        let rows = match execute_sql(&storage, &mut session, "SELECT id FROM ix WHERE a = 2 ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows.len(), 10);
        let rows = match execute_sql(&storage, &mut session, "SELECT id FROM ix WHERE c = 'u25'").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(25)]]);
        let err = execute_sql(&storage, &mut session, "INSERT INTO ix VALUES (51, 1, 51, 'u25')").unwrap_err();
        assert_eq!(err.code, 1062);
        execute_sql(&storage, &mut session, "CREATE INDEX idx_ab ON ix (a, b)").unwrap();
        execute_sql(&storage, &mut session, "DROP INDEX idx_a ON ix").unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(3, "root");
        let sch = storage.schema("yasql.ix").expect("ix survived");
        assert_eq!(sch.indexes.len(), 2);
        assert_eq!(sch.indexes[0].name, "idx_c");
        assert_eq!(sch.indexes[1].name, "idx_ab");
        let rows = match execute_sql(
            &storage,
            &mut session,
            "SELECT id FROM ix WHERE a = 2 AND b > 20 ORDER BY id",
        )
        .unwrap()
        {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(22)],
                vec![Value::Int(27)],
                vec![Value::Int(32)],
                vec![Value::Int(37)],
                vec![Value::Int(42)],
                vec![Value::Int(47)],
            ]
        );
        execute_sql(&storage, &mut session, "UPDATE ix SET a = 9 WHERE id = 2").unwrap();
        execute_sql(&storage, &mut session, "DELETE FROM ix WHERE id = 7").unwrap();
        let rows = match execute_sql(&storage, &mut session, "SELECT id FROM ix WHERE a = 9").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut session = Session::new(4, "root");
        assert_eq!(storage.schema("yasql.ix").unwrap().indexes.len(), 2);
        let err = execute_sql(&storage, &mut session, "INSERT INTO ix VALUES (52, 1, 52, 'u1')").unwrap_err();
        assert_eq!(err.code, 1062);
        execute_sql(&storage, &mut session, "DROP INDEX idx_ab ON ix").unwrap();
        execute_sql(&storage, &mut session, "DROP INDEX idx_c ON ix").unwrap();
    }
}


#[test]
fn databases_users_and_grants_survive_replay_and_checkpoint() {
        let dir = TempDir::new("permissions");
    {
        let storage = open(&dir);
        let mut root = Session::new(1, "root");
        for sql in [
            "CREATE DATABASE appdb",
            "CREATE TABLE appdb.t (id INT PRIMARY KEY, v VARCHAR(16))",
            "INSERT INTO appdb.t VALUES (1, 'hello')",
            "CREATE DATABASE csdb DEFAULT CHARACTER SET gbk COLLATE gbk_chinese_ci",
            "CREATE TABLE csdb.g (id INT PRIMARY KEY, s VARCHAR(16) CHARACTER SET gbk)",
            "INSERT INTO csdb.g VALUES (1, '中文')",
            "CREATE TABLE csdb.bin (id INT PRIMARY KEY, s VARCHAR(8) CHARACTER SET binary)",
            "INSERT INTO csdb.bin VALUES (1, X'00FF')",
            "CREATE USER 'u1'@'localhost' IDENTIFIED BY 'secret'",
            "GRANT SELECT ON appdb.* TO 'u1'@'localhost'",
            "CREATE USER 'u2'@'%' IDENTIFIED BY 'pw2'",
            "GRANT UPDATE ON appdb.t TO 'u2'@'%'",
        ] {
            execute_sql(&storage, &mut root, sql).unwrap_or_else(|e| panic!("{}: {}", sql, e));
        }
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut root = Session::new(2, "root");
        assert!(storage.database_exists("appdb"));
        let u1 = storage.get_user("u1").expect("u1 survived");
        assert_eq!(u1.password, "secret");
        assert_eq!(u1.grants.len(), 1);
        let mut s1 = Session::new(3, "u1");
        let rows = match execute_sql(&storage, &mut s1, "SELECT v FROM appdb.t").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Str("hello".into())]]);
        let err = execute_sql(&storage, &mut s1, "INSERT INTO appdb.t VALUES (2, 'no')").unwrap_err();
        assert_eq!(err.code, 1142);
        let mut s2 = Session::new(4, "u2");
        execute_sql(&storage, &mut s2, "UPDATE appdb.t SET v = 'changed' WHERE id = 1").unwrap();
        let err = execute_sql(&storage, &mut s2, "SELECT v FROM appdb.t").unwrap_err();
        assert_eq!(err.code, 1142);
        execute_sql(&storage, &mut root, "CREATE DATABASE empty_db").unwrap();
        execute_sql(&storage, &mut root, "CREATE TABLE appdb.x (a INT)").unwrap();
        execute_sql(&storage, &mut root, "DROP USER 'u1'@'localhost'").unwrap();
        execute_sql(&storage, &mut root, "REVOKE UPDATE ON appdb.t FROM 'u2'@'%'").unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut root = Session::new(5, "root");
        assert!(storage.get_user("u1").is_none());
        assert!(storage.database_exists("empty_db"));
        assert!(storage.schema("appdb.x").is_some());
        let u2 = storage.get_user("u2").expect("u2 survived");
        assert!(u2.grants.is_empty());
        let mut s2 = Session::new(6, "u2");
        assert_eq!(
            execute_sql(&storage, &mut s2, "SELECT * FROM appdb.t").unwrap_err().code,
            1142
        );
        execute_sql(&storage, &mut root, "CREATE USER 'u3'@'%' IDENTIFIED BY 'pw3'").unwrap();
        execute_sql(&storage, &mut root, "GRANT SELECT ON appdb.* TO 'u3'@'%'").unwrap();
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        let mut root = Session::new(7, "root");
        assert!(storage.database_exists("appdb"));
        assert!(storage.database_exists("empty_db"));
        assert!(storage.schema("appdb.x").is_some());
        let rows = match execute_sql(&storage, &mut root, "SELECT v FROM appdb.t").unwrap() {
            Outcome::Rows { rows, .. } => rows,
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![Value::Str("changed".into())]]);
        let Outcome::Rows { rows, .. } = execute_sql(
            &storage,
            &mut root,
            "SELECT HEX(s), LENGTH(s), CHARSET(s), COLLATION(s) FROM csdb.g",
        )
        .unwrap() else { panic!("expected rows") };
        assert_eq!(rows, vec![vec![Value::Str("D6D0CEC4".into()), Value::Int(4), Value::Str("gbk".into()), Value::Str("gbk_chinese_ci".into())]]);
        let Outcome::Rows { rows, .. } = execute_sql(
            &storage,
            &mut root,
            "SELECT HEX(s) FROM csdb.bin",
        )
        .unwrap() else { panic!("expected rows") };
        assert_eq!(rows, vec![vec![Value::Str("00FF".into())]]);
        let Outcome::Rows { rows, .. } = execute_sql(
            &storage,
            &mut root,
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='csdb'",
        )
        .unwrap() else { panic!("expected rows") };
        assert_eq!(rows, vec![vec![Value::Str("gbk".into()), Value::Str("gbk_chinese_ci".into())]]);
        let u3 = storage.get_user("u3").expect("u3 in snapshot");
        assert_eq!(u3.password, "pw3");
        let mut s3 = Session::new(8, "u3");
        execute_sql(&storage, &mut s3, "SELECT v FROM appdb.t").unwrap();
        execute_sql(&storage, &mut root, "DROP DATABASE appdb").unwrap();
        assert!(!storage.database_exists("appdb"));
        assert!(storage.schema("appdb.t").is_none());
        execute_sql(&storage, &mut root, "DROP USER 'u3'@'%'").unwrap();
        execute_sql(&storage, &mut root, "DROP DATABASE empty_db").unwrap();
    }
}


#[test]
fn global_isolation_survives_replay_and_checkpoint() {
    use yasql_core::types::IsolationLevel;
    let dir = TempDir::new("isolation");
    {
        let storage = open(&dir);
        storage
            .set_global_isolation(IsolationLevel::Serializable)
            .unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        assert_eq!(storage.global_isolation(), IsolationLevel::Serializable);
        storage
            .set_global_isolation(IsolationLevel::ReadCommitted)
            .unwrap();
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        assert_eq!(storage.global_isolation(), IsolationLevel::ReadCommitted);
        storage
            .set_global_isolation(IsolationLevel::RepeatableRead)
            .unwrap();
        storage.checkpoint().unwrap();
        std::mem::forget(storage);
    }
    {
        let storage = open(&dir);
        assert_eq!(storage.global_isolation(), IsolationLevel::RepeatableRead);
    }
}


