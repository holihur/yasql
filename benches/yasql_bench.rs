//! Dependency-free benchmarks (`cargo bench`).
//!
//! Uses `harness = false` so it runs on stable Rust without external crates.
//! Each suite reports ns/op, ops/s and — where bytes are moved — MB/s.
//! Set `YASQL_BENCH_QUICK=1` for a fast smoke run (CI), or
//! `YASQL_BENCH_ITERS=<n>` to scale every iteration count.

use std::time::Instant;

use yasql::protocol::*;
use yasql::sql::engine::{self, Session};
use yasql::sql::lexer;
use yasql::sql::parser;
use yasql::storage::{MemoryStorage, Storage};
use yasql::types::{Column, DataType, Value};

struct Report {
    rows: Vec<(String, u64, f64, f64)>, // name, iters, ns/op, bytes/op
}

impl Report {
    fn new() -> Report {
        Report { rows: Vec::new() }
    }

    fn run<F: FnMut()>(&mut self, name: &str, iters: u64, bytes_per_op: f64, mut f: F) {
        let warmup = (iters / 10).max(1);
        for _ in 0..warmup {
            f();
        }
        let mut best = f64::MAX;
        let rounds = if quick() { 1 } else { 3 };
        for _ in 0..rounds {
            let t0 = Instant::now();
            for _ in 0..iters {
                f();
            }
            let per = t0.elapsed().as_secs_f64() / iters as f64;
            if per < best {
                best = per;
            }
        }
        self.rows
            .push((name.to_string(), iters, best * 1e9, bytes_per_op));
    }

    fn print(&self) {
        println!(
            "\n{:<44}{:>10}{:>14}{:>14}{:>12}",
            "benchmark", "iters", "ns/op", "ops/s", "MB/s"
        );
        println!("{}", "-".repeat(94));
        for (name, iters, ns, bytes) in &self.rows {
            let ops = if *ns > 0.0 { 1e9 / ns } else { 0.0 };
            let mbs = if *ns > 0.0 && *bytes > 0.0 {
                format!("{:.1}", bytes / ns * 1e3)
            } else {
                "-".to_string()
            };
            println!(
                "{:<44}{:>10}{:>14.1}{:>14.0}{:>12}",
                name, iters, ns, ops, mbs
            );
        }
        println!();
    }
}

fn quick() -> bool {
    std::env::var("YASQL_BENCH_QUICK").map(|v| v == "1").unwrap_or(false)
}

fn scale(base: u64) -> u64 {
    let factor: u64 = std::env::var("YASQL_BENCH_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let scaled = base.saturating_mul(factor);
    if quick() {
        (scaled / 10).max(1)
    } else {
        scaled
    }
}

fn sample_columns(n: usize) -> Vec<Column> {
    (0..n)
        .map(|i| match i % 4 {
            0 => Column::new(&format!("c{}", i), DataType::Int),
            1 => Column::new(&format!("c{}", i), DataType::BigInt),
            2 => Column::new(&format!("c{}", i), DataType::Double),
            _ => Column::new(&format!("c{}", i), DataType::VarChar(32)),
        })
        .collect()
}

fn sample_values(cols: &[Column]) -> Vec<Value> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| match c.ty {
            DataType::Int => Value::Int(i as i64),
            DataType::BigInt => Value::Int(i as i64 * 1_000_000),
            DataType::Double => Value::Double(i as f64 + 0.5),
            _ => Value::Str(format!("value-{}", i)),
        })
        .collect()
}

fn main() {
    println!(
        "yasql benchmarks ({} mode)",
        if quick() { "quick" } else { "full" }
    );

    let mut r = Report::new();

    // -- protocol encoding -------------------------------------------------
    let col_count = 10;
    let cols = sample_columns(col_count);
    let values = sample_values(&cols);
    let text_packet = text_row_packet(&values);
    let bin_packet = binary_row_packet(&cols, &values);
    let col_packet = column_def_packet(&cols[0], "t");
    let seed = [7u8; 20];
    let hs = handshake_packet("8.0.0-yasql", 7, &seed, SERVER_CAPS);

    r.run("protocol/lenenc_int_encode(1e6 range)", scale(200_000), 0.0, || {
        let mut buf = Vec::with_capacity(16);
        for v in [1u64, 250, 251, 65_535, 65_536, 1 << 24, u64::MAX / 3] {
            push_lenenc_int(&mut buf, v);
        }
        std::hint::black_box(&buf);
    });

    let lenenc_buf = {
        let mut b = Vec::new();
        push_lenenc_int(&mut b, 1 << 24);
        b
    };
    r.run("protocol/lenenc_int_decode", scale(200_000), 0.0, || {
        let mut pos = 0;
        std::hint::black_box(read_lenenc_int(&lenenc_buf, &mut pos));
    });

    r.run(
        &format!("protocol/text_row_encode({} cols)", col_count),
        scale(100_000),
        text_packet.len() as f64,
        || {
            std::hint::black_box(text_row_packet(&values));
        },
    );

    r.run(
        &format!("protocol/text_row_decode({} cols)", col_count),
        scale(100_000),
        text_packet.len() as f64,
        || {
            let mut pos = 0;
            let mut n = 0usize;
            while pos < text_packet.len() {
                if text_packet[pos] == 0xfb {
                    pos += 1;
                } else {
                    let _ = read_lenenc_bytes(&text_packet, &mut pos);
                }
                n += 1;
            }
            std::hint::black_box(n);
        },
    );

    r.run(
        &format!("protocol/binary_row_encode({} cols)", col_count),
        scale(100_000),
        bin_packet.len() as f64,
        || {
            std::hint::black_box(binary_row_packet(&cols, &values));
        },
    );

    r.run("protocol/binary_param_decode(long)", scale(200_000), 4.0, || {
        let buf = 42i32.to_le_bytes();
        let mut pos = 0;
        std::hint::black_box(decode_binary_param(&buf, &mut pos, MYSQL_TYPE_LONG, false));
    });

    r.run("protocol/column_def_packet", scale(200_000), col_packet.len() as f64, || {
        std::hint::black_box(column_def_packet(&cols[0], "t"));
    });

    r.run("protocol/handshake_packet", scale(100_000), hs.len() as f64, || {
        std::hint::black_box(handshake_packet("8.0.0-yasql", 7, &seed, SERVER_CAPS));
    });

    // -- lexer / parser ----------------------------------------------------
    let select_sql = "SELECT id, name, score FROM t WHERE id >= 100 AND name LIKE 'a%' ORDER BY score DESC LIMIT 25";
    r.run("sql/lexer(typical select)", scale(100_000), 0.0, || {
        std::hint::black_box(lexer::tokenize(select_sql));
    });
    r.run("sql/parse(typical select)", scale(100_000), 0.0, || {
        std::hint::black_box(parser::parse(select_sql).ok());
    });
    r.run("sql/parse(insert 3 tuples)", scale(100_000), 0.0, || {
        std::hint::black_box(
            parser::parse("INSERT INTO t (name, score) VALUES ('a', 1.5), ('b', 2.5), ('c', 3.5)")
                .ok(),
        );
    });

    // -- engine ------------------------------------------------------------
    let storage = MemoryStorage::new();
    let mut session = Session::new(1, "root");
    engine::execute_sql(
        &storage,
        &mut session,
        "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(32), score DOUBLE, note TEXT)",
    )
    .expect("create table");

    let bulk = 100;
    let batches = 100; // 10k rows
    for b in 0..batches {
        let mut sql = String::from("INSERT INTO t (name, score) VALUES ");
        for k in 0..bulk {
            if k > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("('name-{}-{}', {}.5)", b, k, (b * bulk + k) % 1000));
        }
        engine::execute_sql(&storage, &mut session, &sql).expect("bulk insert");
    }
    let total_rows = (batches * bulk) as u64;

    r.run("engine/insert 1 row (autocommit)", scale(5_000), 0.0, || {
        let out = engine::execute_sql(
            &storage,
            &mut session,
            "INSERT INTO t (name, score) VALUES ('bench', 1.5)",
        );
        assert!(out.is_ok());
    });

    r.run(
        "engine/select full scan (10k rows)",
        scale(200),
        total_rows as f64 * 8.0,
        || {
            let out = engine::execute_sql(&storage, &mut session, "SELECT * FROM t");
            assert!(out.is_ok());
        },
    );

    r.run("engine/select WHERE id = N", scale(2_000), 0.0, || {
        let out = engine::execute_sql(&storage, &mut session, "SELECT name FROM t WHERE id = 500");
        assert!(out.is_ok());
    });

    r.run("engine/select filter+sort+limit", scale(100), 0.0, || {
        let out = engine::execute_sql(
            &storage,
            &mut session,
            "SELECT id, name FROM t WHERE score >= 500 ORDER BY name DESC LIMIT 50",
        );
        assert!(out.is_ok());
    });

    r.run("engine/update 1 row by id", scale(2_000), 0.0, || {
        let out = engine::execute_sql(&storage, &mut session, "UPDATE t SET score = 42 WHERE id = 77");
        assert!(out.is_ok());
    });

    r.run("engine/delete+reinsert 1 row", scale(1_000), 0.0, || {
        let out = engine::execute_sql(&storage, &mut session, "DELETE FROM t WHERE id = 88");
        assert!(out.is_ok());
        let out = engine::execute_sql(
            &storage,
            &mut session,
            "INSERT INTO t (id, name, score) VALUES (88, 'x', 1)",
        );
        assert!(out.is_ok());
    });

    // -- storage primitives ------------------------------------------------
    let s2 = MemoryStorage::new();
    s2.create_table(yasql::storage::TableSchema::new(
        "t",
        vec![
            Column::new("id", DataType::Int),
            Column::new("name", DataType::VarChar(32)),
        ],
    ))
    .expect("create");
    let row = vec![Value::Int(1), Value::Str("x".into())];
    s2.insert("t", vec![row.clone(); 1000]).expect("seed");
    let rows = s2.scan("t").expect("scan");

    r.run("storage/insert 1 row", scale(20_000), 0.0, || {
        let _ = s2.insert("t", vec![row.clone()]).expect("insert");
    });
    r.run(
        &format!("storage/scan {} rows", rows.len()),
        scale(200),
        0.0,
        || {
            std::hint::black_box(s2.scan("t").expect("scan"));
        },
    );
    r.run("storage/allocate 10 auto ids", scale(20_000), 0.0, || {
        std::hint::black_box(s2.allocate_auto_ids("t", 10).expect("ids"));
    });
    r.run("storage/update 1 row", scale(20_000), 0.0, || {
        let id = rows[0].id;
        let _ = s2
            .update("t", &[(id, vec![(1, Value::Str("y".into()))])])
            .expect("update");
    });

    r.print();
}
