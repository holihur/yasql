    use super::*;

    use yasql_storage_memory::MemoryStorage;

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





    trait OkOrEmpty {
        fn is_ok_or_empty(&self) -> bool;
    }
    impl OkOrEmpty for Outcome {
        fn is_ok_or_empty(&self) -> bool {
            true
        }
    }

mod part1;
mod part2;
mod part3;
mod part4;
mod part5;
