use super::*;

fn p(sql: &str) -> Stmt {
    parse(sql).unwrap_or_else(|e| panic!("parse failed for {:?}: {}", sql, e))
}

#[test]
fn create_table() {
    match p("CREATE TABLE IF NOT EXISTS t (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(32) DEFAULT 'x', note TEXT) ENGINE=InnoDB") {
        Stmt::CreateTable { name, if_not_exists, columns, .. } => {
            assert_eq!(name, "t");
            assert!(if_not_exists);
            assert_eq!(columns.len(), 3);
            assert_eq!(columns[0].name.as_ref(), "id");
            assert_eq!(columns[0].ty, DataType::Int);
            assert!(!columns[0].nullable);
            assert!(columns[0].auto_increment);
            assert!(columns[0].primary_key);
            assert_eq!(columns[1].ty, DataType::VarChar(32));
            assert_eq!(columns[1].default, Some(Value::Str("x".into())));
            assert_eq!(columns[2].ty, DataType::Text);
        }
        other => panic!("wrong stmt {:?}", other),
    }
}

#[test]
fn create_with_table_constraints() {
    match p("CREATE TABLE t (a INT, b INT, PRIMARY KEY (a), UNIQUE KEY uk_b (b))") {
        Stmt::CreateTable { columns, indexes, .. } => {
            assert_eq!(columns.len(), 2);
            assert_eq!(indexes.len(), 1);
            assert!(indexes[0].2);
        }
        other => panic!("wrong stmt {:?}", other),
    }
}

#[test]
fn insert_forms() {
    match p("INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')") {
        Stmt::Insert { table, columns, rows } => {
            assert_eq!(table, "t");
            assert_eq!(columns.unwrap(), vec!["a", "b"]);
            assert_eq!(rows.len(), 2);
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("INSERT INTO t SET a = 1, b = 'z'") {
        Stmt::Insert { rows, columns, .. } => {
            assert_eq!(rows.len(), 1);
            assert_eq!(columns.unwrap(), vec!["a", "b"]);
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("INSERT INTO t VALUES (NULL, -3, 1.5, TRUE)") {
        Stmt::Insert { rows, .. } => assert_eq!(rows[0].len(), 4),
        other => panic!("wrong stmt {:?}", other),
    }
}

#[test]
fn select_shapes() {
    match p("SELECT * FROM t WHERE id >= 1 AND name LIKE 'a%' ORDER BY id DESC LIMIT 2 OFFSET 1") {
        Stmt::Select(s) => {
            assert_eq!(s.items, vec![SelectItem::Star]);
            assert_eq!(s.table.as_deref(), Some("t"));
            assert!(s.filter.is_some());
            assert_eq!(s.order, vec![("id".to_string(), false)]);
            assert_eq!(s.limit, Some(2));
            assert_eq!(s.offset, 1);
        }
        other => panic!("wrong stmt {:?}", other),
    }

    match p("SELECT 1") {
        Stmt::Select(s) => {
            assert!(s.table.is_none());
            assert_eq!(s.items.len(), 1);
        }
        other => panic!("wrong stmt {:?}", other),
    }

    match p("SELECT @@version_comment LIMIT 1") {
        Stmt::Select(s) => match &s.items[0] {
            SelectItem::Expr(Expr::Func(name, _), None) => {
                assert_eq!(name, "@@version_comment")
            }
            other => panic!("wrong item {:?}", other),
        },
        other => panic!("wrong stmt {:?}", other),
    }

    match p("SELECT id AS i, COUNT(*) FROM t") {
        Stmt::Select(s) => {
            assert_eq!(s.items.len(), 2);
            match &s.items[1] {
                SelectItem::Expr(Expr::Func(f, args), None) => {
                    assert_eq!(f, "COUNT");
                    assert_eq!(args, &vec![Expr::Star]);
                }
                other => panic!("wrong item {:?}", other),
            }
        }
        other => panic!("wrong stmt {:?}", other),
    }

    match parse("SELECT * FROM a JOIN b ON a.id = b.id") {
        Ok(Stmt::Select(sel)) => {
            assert_eq!(sel.joins.len(), 1);
            assert!(sel.joins[0].on.is_some());
        }
        other => panic!("JOIN must parse, got {:?}", other),
    }
    match parse("SELECT * FROM a, b") {
        Ok(Stmt::Select(sel)) => assert_eq!(sel.joins.len(), 1),
        other => panic!("comma join must parse, got {:?}", other),
    }
    // GROUP BY and compound queries parse
    match parse("SELECT a, COUNT(*) FROM t GROUP BY a") {
        Ok(Stmt::Select(sel)) => assert_eq!(sel.group_by.len(), 1),
        other => panic!("GROUP BY must parse, got {:?}", other),
    }
    match parse("SELECT * FROM a UNION SELECT * FROM b") {
        Ok(Stmt::Select(sel)) => {
            assert_eq!(sel.set_ops.len(), 1);
            assert_eq!(sel.set_ops[0].op, SetOpKind::Union);
        }
        other => panic!("UNION must parse, got {:?}", other),
    }
}

#[test]
fn select_expr_precedence() {
    match p("SELECT * FROM t WHERE a = 1 OR b = 2 AND c = 3") {
        Stmt::Select(s) => match s.filter.unwrap() {
            Expr::Bin(_, BinOp::Or, right) => {
                assert!(matches!(*right, Expr::Bin(_, BinOp::And, _)))
            }
            other => panic!("wrong filter {:?}", other),
        },
        other => panic!("wrong stmt {:?}", other),
    }

    match p("SELECT * FROM t WHERE x BETWEEN 1 AND 5 AND y NOT IN (1, 2)") {
        Stmt::Select(s) => match s.filter.unwrap() {
            Expr::Bin(left, BinOp::And, right) => {
                assert!(matches!(*left, Expr::Between(_, _, _, false)));
                assert!(matches!(*right, Expr::In(_, _, true)));
            }
            other => panic!("wrong filter {:?}", other),
        },
        other => panic!("wrong stmt {:?}", other),
    }

    match p("SELECT * FROM t WHERE a IS NOT NULL") {
        Stmt::Select(s) => {
            assert!(matches!(s.filter.unwrap(), Expr::IsNull(_, true)))
        }
        other => panic!("wrong stmt {:?}", other),
    }
}

#[test]
fn dml_statements() {
    match p("UPDATE t SET a = a + 1, b = 'x' WHERE id = 3") {
        Stmt::Update { table, sets, filter, .. } => {
            assert_eq!(table, "t");
            assert_eq!(sets.len(), 2);
            assert!(filter.is_some());
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("DELETE FROM t WHERE id < 10") {
        Stmt::Delete { table, filter, .. } => {
            assert_eq!(table, "t");
            assert!(filter.is_some());
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("DROP TABLE IF EXISTS `t2`") {
        Stmt::DropTable { names, if_exists } => {
            assert_eq!(names, vec!["t2".to_string()]);
            assert!(if_exists);
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("DROP TABLE IF EXISTS `t2` CASCADE") {
        Stmt::DropTable { names, if_exists } => {
            assert_eq!(names, vec!["t2".to_string()]);
            assert!(if_exists);
        }
        other => panic!("wrong stmt {:?}", other),
    }
    match p("truncate table t") {
        Stmt::Truncate { name } => assert_eq!(name, "t"),
        other => panic!("wrong stmt {:?}", other),
    }
}

#[test]
fn show_and_use() {
    assert!(matches!(p("SHOW TABLES"), Stmt::ShowTables { db: None, like: None, full: false, .. }));
    assert!(matches!(
        p("SHOW FULL TABLES"),
        Stmt::ShowTables { full: true, .. }
    ));
    assert!(matches!(
        p("SHOW TABLES LIKE 'a%'"),
        Stmt::ShowTables { like: Some(_), .. }
    ));
    assert!(matches!(p("SHOW DATABASES"), Stmt::ShowDatabases));
    assert!(matches!(p("SHOW WARNINGS"), Stmt::ShowWarnings));
    assert!(matches!(
        p("SHOW VARIABLES LIKE 'version'"),
        Stmt::ShowVariables { like: Some(_), .. }
    ));
    assert!(matches!(
        p("SHOW CREATE TABLE t"),
        Stmt::ShowCreateTable { .. }
    ));
    assert!(matches!(p("SHOW COLUMNS FROM t"), Stmt::Describe { .. }));
    assert!(matches!(p("DESCRIBE t"), Stmt::Describe { .. }));
    assert!(matches!(p("USE mydb"), Stmt::Use { .. }));
    assert!(matches!(
        p("SET NAMES utf8mb4"),
        Stmt::SetNames { ref charset, .. } if charset == "utf8mb4"
    ));
    assert!(matches!(p("BEGIN"), Stmt::Begin { read_only: false }));
    assert!(matches!(p("COMMIT"), Stmt::Commit));
    assert!(matches!(p("ROLLBACK"), Stmt::Rollback));
    assert!(matches!(p("START TRANSACTION"), Stmt::Begin { read_only: false }));
    let (stmt, nparams) = parse_with_params("SELECT * FROM t ORDER BY id LIMIT ? OFFSET ?")
        .expect("parse parameterized LIMIT/OFFSET");
    assert_eq!(nparams, 2);
    match stmt {
        Stmt::Select(sel) => {
            assert_eq!(sel.limit_param, Some(0));
            assert_eq!(sel.offset_param, Some(1));
        }
        other => panic!("expected select, got {:?}", other),
    }
}

#[test]
fn syntax_errors_have_code_1064() {
    for bad in ["SELECT FROM", "CREATE TABLE", "INSERT INTO", "UPDATE t", "FOO BAR", "SELECT * FROM"] {
        match parse(bad) {
            Err(e) => assert_eq!(e.code, 1064, "for {:?} got {}", bad, e),
            Ok(other) => panic!("expected error for {:?}, parsed {:?}", bad, other),
        }
    }
}

#[test]
fn trailing_semicolons_ok() {
    assert!(parse("SELECT 1;;;").is_ok());
}
