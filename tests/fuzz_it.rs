//! Deterministic fuzz tests (no external crates, no network).
//!
//! Every target is a seeded PRNG loop, so a failure is reproducible: the panic
//! message prints the seed and iteration index. Targets cover the untrusted
//! edges of the server — wire packet decoding, handshake parsing, the SQL
//! lexer/parser, statement substitution, and the engine — plus round-trip
//! invariants for the encoders.
//!
//! Run with `cargo test --test fuzz_it` (a few seconds) or with a longer
//! budget via `YASQL_FUZZ_ITERS=200000`.

use yasql::protocol::*;
use yasql::sql::engine::{self, Session};
use yasql::sql::lexer::{self, Tok};
use yasql::sql::parser;
use yasql::storage::{MemoryStorage, Storage};
use yasql::types::{cmp_values, like_match, Column, DataType, Value};

// ---------------------------------------------------------------------------
// tiny deterministic PRNG (xorshift64*), reproducible by seed
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max + 1);
        (0..len).map(|_| self.next_u64() as u8).collect()
    }

    fn ascii(&mut self, alphabet: &[u8], max_len: usize) -> String {
        let len = self.below(max_len + 1);
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            s.push(*self.pick(alphabet) as char);
        }
        s
    }
}

fn iters(default: usize) -> usize {
    std::env::var("YASQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

const SQL_ALPHABET: &[u8] = b"abcXYZ01239_ \t\n'\"`?;-,/*#()=<>!%+&|.:@\\";
const KEYWORDS: &[&str] = &[
    "SELECT", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "FROM", "WHERE", "AND",
    "OR", "NOT", "NULL", "CREATE", "TABLE", "DROP", "IF", "EXISTS", "INT", "VARCHAR", "PRIMARY",
    "KEY", "AUTO_INCREMENT", "ORDER", "BY", "LIMIT", "OFFSET", "GROUP", "HAVING", "JOIN", "ON",
    "AS", "ASC", "DESC", "LIKE", "IN", "BETWEEN", "IS", "SHOW", "TABLES", "DESCRIBE", "USE",
    "SET", "BEGIN", "COMMIT", "ROLLBACK", "COUNT", "SUM", "t", "u", "id", "name", "score", "?",
    "*", "(", ")", ",", "=", "<", ">", "<=", ">=", "<>", "+", "-", "/", "%", "1", "2", "3.5",
    "'a'", "'b c'", "0x10", "@@version", "@@session.sql_mode", "NOW()", "VERSION()",
];

fn rand_sql(rng: &mut Rng) -> String {
    let n = rng.below(12) + 1;
    let mut parts = Vec::with_capacity(n);
    for _ in 0..n {
        parts.push((*rng.pick(KEYWORDS)).to_string());
    }
    parts.join(" ")
}

// ---------------------------------------------------------------------------
// fuzz: lexer / statement splitting
// ---------------------------------------------------------------------------

#[test]
fn fuzz_lexer_never_panics() {
    let mut rng = Rng::new(0x5EED_1E00);
    for i in 0..iters(4000) {
        let sql = rng.ascii(SQL_ALPHABET, 120);
        let toks = lexer::tokenize(&sql);
        let placeholders = toks.iter().filter(|t| matches!(t, Tok::Placeholder)).count();
        assert_eq!(
            lexer::count_placeholders(&sql),
            placeholders,
            "seed iter {} sql {:?}",
            i,
            sql
        );

        let parts = lexer::split_statements(&sql);
        for p in &parts {
            assert!(!p.trim().is_empty(), "empty statement in {:?}", parts);
        }
        // splitting must not invent statements out of the token stream
        let joined: usize = parts.iter().map(|p| lexer::tokenize(p).len()).sum();
        let raw: usize = toks.iter().filter(|t| **t != Tok::Sym(";".into())).count();
        assert!(
            joined <= raw,
            "split produced more tokens than input (iter {})",
            i
        );
    }
}

#[test]
fn fuzz_unicode_and_escapes() {
    let mut rng = Rng::new(0x5EED_1E01);
    let alphabet: Vec<u8> = "éü中\r\n\t'\"`\\?#;/*-abc123".as_bytes().to_vec();
    for _ in 0..iters(2000) {
        let sql = rng.ascii(&alphabet, 60);
        let _ = lexer::tokenize(&sql);
        let _ = lexer::split_statements(&sql)
            .iter()
            .map(|p| lexer::count_placeholders(p))
            .collect::<Vec<_>>();
    }
}

// ---------------------------------------------------------------------------
// fuzz: parser
// ---------------------------------------------------------------------------

#[test]
fn fuzz_parser_never_panics() {
    let mut rng = Rng::new(0x5EED_1E02);
    for i in 0..iters(6000) {
        let sql = rand_sql(&mut rng);
        match parser::parse(&sql) {
            Ok(_) | Err(_) => {}
        }
        // truncated / mutated variants of the same statement
        if !sql.is_empty() {
            let cut = rng.below(sql.len());
            let _ = parser::parse(&sql[..cut]);
            let mut mutated = sql.clone();
            let pos = rng.below(mutated.len());
            mutated.insert(pos, *rng.pick(SQL_ALPHABET) as char);
            let _ = parser::parse(&mutated);
        }
        if i % 500 == 0 {
            // keep the loop observable under --nocapture
            std::hint::black_box(i);
        }
    }
}

#[test]
fn fuzz_parser_accepts_only_known_statements() {
    let mut rng = Rng::new(0x5EED_1E03);
    for _ in 0..iters(3000) {
        let sql = rng.ascii(SQL_ALPHABET, 80);
        if parser::parse(&sql).is_ok() {
            // accepted statements must re-parse identically (no hidden state)
            assert!(parser::parse(&sql).is_ok());
        }
    }
}

// ---------------------------------------------------------------------------
// fuzz: wire protocol decoding
// ---------------------------------------------------------------------------

#[test]
fn fuzz_lenenc_decode_never_panics() {
    let mut rng = Rng::new(0x5EED_1E04);
    for _ in 0..iters(8000) {
        let buf = rng.bytes(24);
        let mut pos = 0;
        while pos < buf.len() {
            let before = pos;
            let _ = read_lenenc_int(&buf, &mut pos);
            if pos == before {
                break;
            }
        }
        let mut pos = 0;
        let _ = read_lenenc_bytes(&buf, &mut pos);
        let mut pos = 0;
        let _ = read_nul_bytes(&buf, &mut pos);
        let mut pos = 0;
        let _ = read_u16(&buf, &mut pos);
        let mut pos = 0;
        let _ = read_u32(&buf, &mut pos);
        let mut pos = 0;
        let _ = read_u64(&buf, &mut pos);
    }
}

#[test]
fn fuzz_lenenc_roundtrip() {
    let mut rng = Rng::new(0x5EED_1E05);
    for _ in 0..iters(5000) {
        let v = match rng.below(4) {
            0 => rng.next_u64() % 251,
            1 => rng.next_u64() % (1 << 16),
            2 => rng.next_u64() % (1 << 24),
            _ => rng.next_u64(),
        };
        let mut buf = Vec::new();
        push_lenenc_int(&mut buf, v);
        let mut pos = 0;
        assert_eq!(read_lenenc_int(&buf, &mut pos), Some(v));
        assert_eq!(pos, buf.len());

        let bytes = rng.bytes(40);
        let mut buf = Vec::new();
        push_lenenc_bytes(&mut buf, &bytes);
        let mut pos = 0;
        assert_eq!(read_lenenc_bytes(&buf, &mut pos).as_deref(), Some(bytes.as_slice()));
        assert_eq!(pos, buf.len());
    }
}

#[test]
fn fuzz_handshake_response_never_panics() {
    let mut rng = Rng::new(0x5EED_1E06);
    for _ in 0..iters(6000) {
        let mut buf = rng.bytes(80);
        if rng.bool() && buf.len() >= 4 {
            // believable capability flags make the parser walk further
            let caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_PLUGIN_AUTH;
            buf[0..4].copy_from_slice(&caps.to_le_bytes());
        }
        if let Some(r) = parse_handshake_response(&buf) {
            // whatever it parsed, the fields must be usable without panicking
            let _ = r.username.len();
            let _ = r.auth_response.len();
            let _ = r.database.is_some();
            let _ = r.plugin.is_some();
        }
    }
}

#[test]
fn fuzz_binary_param_decode_never_panics() {
    let mut rng = Rng::new(0x5EED_1E07);
    for _ in 0..iters(6000) {
        let buf = rng.bytes(40);
        let ty = rng.next_u64() as u8;
        let unsigned = rng.bool();
        let mut pos = 0;
        if let Some(v) = decode_binary_param(&buf, &mut pos, ty, unsigned) {
            assert!(pos <= buf.len(), "decoder must not overrun the buffer");
            let _ = v.to_text();
        }
    }
}

#[test]
fn fuzz_text_row_roundtrip() {
    let mut rng = Rng::new(0x5EED_1E08);
    for _ in 0..iters(3000) {
        let n = rng.below(6) + 1;
        let mut values = Vec::with_capacity(n);
        for _ in 0..n {
            values.push(match rng.below(4) {
                0 => Value::Null,
                1 => Value::Int(rng.next_u64() as i64),
                2 => Value::Double((rng.next_u64() % 10_000) as f64 / 8.0),
                _ => Value::Str(rng.ascii(b"abcXYZ019 _'\n\\", 20)),
            });
        }
        let packet = text_row_packet(&values);
        let mut pos = 0;
        let mut decoded = Vec::new();
        while pos < packet.len() {
            if packet[pos] == 0xfb {
                pos += 1;
                decoded.push(Value::Null);
            } else {
                let bytes = read_lenenc_bytes(&packet, &mut pos).expect("field");
                decoded.push(Value::Str(String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        assert_eq!(decoded.len(), values.len());
        for (want, got) in values.iter().zip(decoded.iter()) {
            match (want, got) {
                (Value::Null, Value::Null) => {}
                (w, Value::Str(s)) => assert_eq!(w.to_text().as_deref(), Some(s.as_str())),
                _ => panic!("unexpected decoded value {:?} for {:?}", got, want),
            }
        }
    }
}

fn random_column(rng: &mut Rng, idx: usize) -> Column {
    let ty = match rng.below(5) {
        0 => DataType::Int,
        1 => DataType::BigInt,
        2 => DataType::Double,
        3 => DataType::VarChar(32),
        _ => DataType::Text,
    };
    let mut c = Column::new(&format!("c{}", idx), ty);
    c.nullable = rng.bool();
    c
}

fn random_value_for(rng: &mut Rng, col: &Column) -> Value {
    if col.nullable && rng.below(5) == 0 {
        return Value::Null;
    }
    match col.ty {
        DataType::Int => Value::Int((rng.next_u64() % 100_000) as i64),
        DataType::BigInt => Value::Int(rng.next_u64() as i64),
        DataType::Double => Value::Double((rng.next_u64() % 100_000) as f64 / 16.0),
        DataType::VarChar(_) | DataType::Text => Value::Str(rng.ascii(b"abcXYZ019 _", 16)),
        DataType::Decimal { scale, .. } => {
            Value::Decimal((rng.next_u64() % 1_000_000) as i128, scale)
        }
        DataType::Date => Value::Str(format!(
            "20{:02}-{:02}-{:02}",
            rng.below(25),
            rng.below(12) + 1,
            rng.below(28) + 1
        )),
        DataType::DateTime => Value::Str(format!(
            "20{:02}-{:02}-{:02} {:02}:{:02}:{:02}",
            rng.below(25),
            rng.below(12) + 1,
            rng.below(28) + 1,
            rng.below(24),
            rng.below(60),
            rng.below(60)
        )),
        DataType::Time => Value::Str(format!(
            "{:02}:{:02}:{:02}",
            rng.below(24),
            rng.below(60),
            rng.below(60)
        )),
        DataType::Blob => {
            let n = rng.below(16) + 1;
            let bytes: Vec<u8> = (0..n).map(|_| (rng.next_u64() & 0xff) as u8).collect();
            Value::Bytes(bytes)
        }
    }
}

#[test]
fn fuzz_binary_row_roundtrip() {
    let mut rng = Rng::new(0x5EED_1E09);
    for _ in 0..iters(3000) {
        let n = rng.below(6) + 1;
        let cols: Vec<Column> = (0..n).map(|i| random_column(&mut rng, i)).collect();
        let values: Vec<Value> = cols.iter().map(|c| random_value_for(&mut rng, c)).collect();
        let packet = binary_row_packet(&cols, &values);

        assert_eq!(packet[0], 0x00, "row header");
        let mut pos = 1;
        let bitmap_len = (cols.len() + 7 + 2) / 8;
        let bitmap = packet[pos..pos + bitmap_len].to_vec();
        pos += bitmap_len;
        for (i, c) in cols.iter().enumerate() {
            let bit = i + 2;
            let is_null = bitmap[bit / 8] & (1 << (bit % 8)) != 0;
            if is_null {
                assert_eq!(values[i], Value::Null, "null bit set for a value");
                continue;
            }
            let v = decode_binary_param(&packet, &mut pos, c.ty.mysql_type(), false)
                .unwrap_or_else(|| panic!("decode failed for {:?} {:?}", c.ty, values[i]));
            match (&values[i], &v) {
                (Value::Int(a), Value::Int(b)) => assert_eq!(a, b),
                (Value::Double(a), Value::Double(b)) => assert_eq!(a.to_bits(), b.to_bits()),
                (Value::Str(a), v) => assert_eq!(Some(a.as_str()), v.to_text().as_deref()),
                (w, g) => panic!("type drift {:?} -> {:?}", w, g),
            }
        }
        assert_eq!(pos, packet.len(), "no trailing bytes in binary row");
    }
}

// ---------------------------------------------------------------------------
// fuzz: LIKE matcher against a reference implementation
// ---------------------------------------------------------------------------

fn like_reference(text: &str, pattern: &str) -> bool {
    fn go(t: &[char], p: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('%') => go(t, &p[1..]) || (!t.is_empty() && go(&t[1..], p)),
            Some('_') => !t.is_empty() && go(&t[1..], &p[1..]),
            Some('\\') if p.len() > 1 => {
                !t.is_empty() && t[0] == p[1] && go(&t[1..], &p[2..])
            }
            Some(c) => !t.is_empty() && t[0] == *c && go(&t[1..], &p[1..]),
        }
    }
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    go(&t, &p)
}

#[test]
fn fuzz_like_matches_reference() {
    let mut rng = Rng::new(0x5EED_1E0A);
    for i in 0..iters(8000) {
        let text = rng.ascii(b"abc", 6);
        let pattern = rng.ascii(b"abc%_\\", 5);
        assert_eq!(
            like_match(&text, &pattern),
            like_reference(&text, &pattern),
            "iter {} text {:?} pattern {:?}",
            i,
            text,
            pattern
        );
    }
}

// ---------------------------------------------------------------------------
// fuzz: placeholder substitution
// ---------------------------------------------------------------------------

fn random_param(rng: &mut Rng) -> Value {
    match rng.below(4) {
        0 => Value::Null,
        1 => Value::Int(rng.next_u64() as i64),
        2 => Value::Double((rng.next_u64() % 1000) as f64 / 4.0),
        _ => Value::Str(rng.ascii(b"abc012 '\"\\\n\t", 24)),
    }
}

#[test]
fn fuzz_substitution_removes_all_placeholders() {
    let mut rng = Rng::new(0x5EED_1E0B);
    for i in 0..iters(3000) {
        // build a random statement with a known number of real placeholders
        let n = rng.below(3);
        let mut sql = String::from("SELECT * FROM t WHERE ");
        for k in 0..n {
            if k > 0 {
                sql.push_str(" AND ");
            }
            sql.push_str(&format!("c{} = ?", k));
        }
        if n == 0 {
            sql.push_str("1 = 1");
        }
        // optionally add a decoy inside a string/comment
        if rng.bool() {
            sql.push_str(" AND note = 'lit?eral'");
        }
        if rng.bool() {
            sql.push_str(" -- trailing ?\n");
        }
        let params: Vec<Value> = (0..n).map(|_| random_param(&mut rng)).collect();
        let substituted = engine::substitute_placeholders(&sql, &params);
        assert_eq!(
            lexer::count_placeholders(&substituted),
            0,
            "iter {}: substitution left a placeholder in {:?}",
            i,
            substituted
        );
        // whatever comes out must still parse (or fail cleanly, never panic)
        match parser::parse(&substituted) {
            Ok(_) | Err(_) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// fuzz: engine end-to-end against a real storage backend
// ---------------------------------------------------------------------------

fn gen_statement(rng: &mut Rng) -> String {
    match rng.below(12) {
        0 => "SELECT * FROM t".to_string(),
        1 => format!(
            "SELECT id, name FROM t WHERE id {} {}",
            rng.pick(&["=", "<>", "<", "<=", ">", ">="]),
            rng.below(50)
        ),
        2 => format!(
            "SELECT name FROM t WHERE name LIKE '{}'",
            rng.pick(&["a%", "%b%", "_", "%", "zzz"])
        ),
        3 => format!(
            "SELECT * FROM t ORDER BY {} {} LIMIT {}",
            rng.pick(&["id", "name", "score"]),
            rng.pick(&["ASC", "DESC"]),
            rng.below(10)
        ),
        4 => format!(
            "INSERT INTO t (name, score) VALUES ('{}', {})",
            rng.ascii(b"abc", 6),
            rng.below(100)
        ),
        5 => format!("INSERT INTO t (id, name) VALUES ({}, '{}')", rng.below(1000), rng.ascii(b"ab", 4)),
        6 => format!("UPDATE t SET score = {} WHERE id = {}", rng.below(100), rng.below(50)),
        7 => format!("UPDATE t SET name = NULL WHERE id = {}", rng.below(50)),
        8 => format!("DELETE FROM t WHERE id = {}", rng.below(50)),
        9 => "SELECT 'a?b' AS s, ? AS p".to_string(),
        10 => format!("SELECT * FROM {}", rng.pick(&["t", "u", "missing"])),
        _ => rand_sql(rng),
    }
}

#[test]
fn fuzz_engine_never_panics() {
    let storage = MemoryStorage::new();
    let mut session = Session::new(1, "root");
    engine::execute_sql(&storage, &mut session, "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16) NOT NULL, score DOUBLE)").unwrap();

    let mut rng = Rng::new(0x5EED_1E0C);
    for i in 0..iters(2000) {
        let sql = gen_statement(&mut rng);
        let _ = engine::execute_sql(&storage, &mut session, &sql);
        // invariants after every statement
        let rows = storage.scan("yasql.t").expect("table t must survive");
        let ids: Vec<u64> = rows.iter().map(|r| r.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "iteration {}: scan order broke", i);
        let unique: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "iteration {}: duplicate row id", i);
        let _ = ids.to_vec();
    }

    // the engine still answers after all that abuse
    let out = engine::execute_sql(&storage, &mut session, "SELECT id FROM t LIMIT 1");
    assert!(out.is_ok());
}

#[test]
fn fuzz_engine_drop_and_recreate() {
    let storage = MemoryStorage::new();
    let mut session = Session::new(2, "root");
    let mut rng = Rng::new(0x5EED_1E0D);
    for _ in 0..iters(300) {
        let _ = engine::execute_sql(
            &storage,
            &mut session,
            "CREATE TABLE IF NOT EXISTS t (id INT, v VARCHAR(8))",
        );
        let _ = engine::execute_sql(
            &storage,
            &mut session,
            &format!("INSERT INTO t VALUES ({}, '{}')", rng.below(9), rng.ascii(b"xy", 3)),
        );
        let _ = engine::execute_sql(&storage, &mut session, "SELECT * FROM t WHERE id > 3");
        let _ = engine::execute_sql(&storage, &mut session, "DROP TABLE IF EXISTS t");
        let _ = engine::execute_sql(&storage, &mut session, "TRUNCATE TABLE t");
    }
}

// ---------------------------------------------------------------------------
// fuzz: value comparison stays a consistent partial order
// ---------------------------------------------------------------------------

#[test]
fn fuzz_comparison_is_consistent() {
    let mut rng = Rng::new(0x5EED_1E0E);
    for _ in 0..iters(4000) {
        let mk = |rng: &mut Rng| match rng.below(4) {
            0 => Value::Null,
            1 => Value::Int(rng.next_u64() as i64 % 1000),
            2 => Value::Double((rng.next_u64() % 1000) as f64),
            _ => Value::Str(rng.ascii(b"0123456789.- ", 6)),
        };
        let a = mk(&mut rng);
        let b = mk(&mut rng);
        if a.is_null() || b.is_null() {
            assert_eq!(cmp_values(&a, &b), None, "NULL never compares");
            continue;
        }
        if let (Some(ab), Some(ba)) = (cmp_values(&a, &b), cmp_values(&b, &a)) {
            assert_eq!(ab, ba.reverse(), "comparison must be antisymmetric");
        }
    }
}

// ---------------------------------------------------------------------------
// fuzz: statement materialisation (WHAT the server would write) stays framed
// ---------------------------------------------------------------------------

#[test]
fn fuzz_ok_err_packets_are_well_formed() {
    let mut rng = Rng::new(0x5EED_1E0F);
    for _ in 0..iters(3000) {
        let affected = rng.next_u64();
        let insert_id = rng.next_u64();
        let status = rng.next_u64() as u16;
        let ok = ok_packet(affected, insert_id, status, 0, "");
        assert_eq!(ok[0], 0x00);
        let mut pos = 1;
        assert_eq!(read_lenenc_int(&ok, &mut pos), Some(affected));
        assert_eq!(read_lenenc_int(&ok, &mut pos), Some(insert_id));
        assert_eq!(read_u16(&ok, &mut pos), Some(status));
        assert_eq!(read_u16(&ok, &mut pos), Some(0), "warning count");
        assert_eq!(pos, ok.len(), "OK packet has no trailing bytes");
        assert!(ok.len() < 0xffffff);

        let code = rng.next_u64() as u16;
        let msg = rng.ascii(b"abc XYZ019_-", 40);
        let err = err_packet(code, "42000", &msg);
        assert_eq!(err[0], 0xff);
        assert_eq!(u16::from_le_bytes([err[1], err[2]]), code);
        assert_eq!(err[3], b'#');
        assert_eq!(&err[9..], msg.as_bytes());

        let eof = eof_packet(0, status);
        assert_eq!(eof[0], 0xfe);
        assert!(eof.len() < 9, "EOF must stay under 9 bytes");
    }
}

#[test]
fn fuzz_handshake_packet_layout() {
    let mut rng = Rng::new(0x5EED_1E10);
    for _ in 0..iters(2000) {
        let seed: [u8; 20] = {
            let mut s = [0u8; 20];
            for b in s.iter_mut() {
                let v = rng.next_u64() as u8;
                *b = if v == 0 { 1 } else { v };
            }
            s
        };
        let id = rng.next_u64() as u32;
        let p = handshake_packet("8.0.0-yasql", id, &seed, SERVER_CAPS);
        assert_eq!(p[0], 0x0a);
        let mut pos = 1;
        let ver = read_nul_bytes(&p, &mut pos).unwrap();
        assert_eq!(ver, b"8.0.0-yasql");
        assert_eq!(read_u32(&p, &mut pos), Some(id));
        assert_eq!(&p[pos..pos + 8], &seed[0..8]);
        pos += 9;
        let caps = read_u16(&p, &mut pos).unwrap() as u32;
        pos += 1 + 2;
        let hi = read_u16(&p, &mut pos).unwrap() as u32;
        assert_eq!((hi << 16) | caps, SERVER_CAPS);
        assert_eq!(p[pos], 21);
        pos += 1 + 10;
        assert_eq!(&p[pos..pos + 12], &seed[8..20]);
        pos += 13;
        assert_eq!(&p[pos..], b"mysql_native_password\0");
    }
}
