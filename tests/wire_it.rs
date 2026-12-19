//! End-to-end wire-protocol tests using a hand-written MySQL client (std only).
//! Covers handshake + auth, COM_QUERY, error packets, prepared statements with
//! binary rows, multi-statement resultsets, and concurrent connections.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;

use yasql::protocol::*;
use yasql::server::{start, Config};

// ---------------------------------------------------------------------------
// minimal client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Resp {
    Ok {
        affected: u64,
        insert_id: u64,
        status: u16,
    },
    Err {
        code: u16,
        state: String,
        msg: String,
    },
    Rows {
        cols: Vec<(String, u8)>,
        rows: Vec<Vec<Option<String>>>,
        status: u16,
    },
}

impl Resp {
    fn rows(&self) -> &Vec<Vec<Option<String>>> {
        match self {
            Resp::Rows { rows, .. } => rows,
            other => panic!("expected rows, got {:?}", other),
        }
    }

    fn cols(&self) -> &Vec<(String, u8)> {
        match self {
            Resp::Rows { cols, .. } => cols,
            other => panic!("expected rows, got {:?}", other),
        }
    }

    fn status(&self) -> u16 {
        match self {
            Resp::Ok { status, .. } => *status,
            Resp::Rows { status, .. } => *status,
            Resp::Err { .. } => 0,
        }
    }

    fn ok(&self) -> (u64, u64) {
        match self {
            Resp::Ok {
                affected,
                insert_id,
                ..
            } => (*affected, *insert_id),
            other => panic!("expected OK, got {:?}", other),
        }
    }

    fn err(&self) -> (u16, String) {
        match self {
            Resp::Err { code, msg, .. } => (*code, msg.clone()),
            other => panic!("expected ERR, got {:?}", other),
        }
    }
}

#[derive(Debug, Clone)]
enum Param {
    Int(i64),
    Str(String),
    Null,
}

impl Param {
    fn type_code(&self) -> (u8, bool) {
        match self {
            Param::Int(_) => (MYSQL_TYPE_LONGLONG, false),
            Param::Str(_) => (MYSQL_TYPE_VAR_STRING, false),
            Param::Null => (MYSQL_TYPE_NULL, false),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Param::Int(i) => out.extend_from_slice(&i.to_le_bytes()),
            Param::Str(s) => push_lenenc_bytes(out, s.as_bytes()),
            Param::Null => {}
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Param::Null)
    }
}

struct Client {
    stream: TcpStream,
    seq: u8,
    caps: u32,
    server_caps: u32,
}

impl Client {
    fn connect(addr: SocketAddr, user: &str, password: &str) -> Client {
        Client::connect_with(addr, user, password, None, 0)
    }

    fn connect_with(
        addr: SocketAddr,
        user: &str,
        password: &str,
        db: Option<&str>,
        extra_caps: u32,
    ) -> Client {
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_nodelay(true).ok();
        let mut c = Client {
            stream,
            seq: 0,
            caps: 0,
            server_caps: 0,
        };

        let hs = c.read_packet();
        assert_eq!(hs[0], 0x0a, "server must speak protocol 10");
        let mut pos = 1;
        let server_version = String::from_utf8_lossy(&read_nul_bytes(&hs, &mut pos).unwrap()).into_owned();
        assert!(server_version.contains("yasql"), "version: {}", server_version);
        let _thread_id = read_u32(&hs, &mut pos).unwrap();
        let seed1 = hs[pos..pos + 8].to_vec();
        pos += 9; // seed part 1 + filler
        let caps_low = read_u16(&hs, &mut pos).unwrap() as u32;
        assert_eq!(hs[pos], CHARSET_UTF8);
        pos += 1;
        assert_eq!(read_u16(&hs, &mut pos), Some(SERVER_STATUS_AUTOCOMMIT));
        let caps_high = read_u16(&hs, &mut pos).unwrap() as u32;
        let server_caps = (caps_high << 16) | caps_low;
        c.server_caps = server_caps;

        assert_eq!(server_caps & CAP_PROTOCOL_41, CAP_PROTOCOL_41);
        assert_eq!(server_caps & CAP_SECURE_CONNECTION, CAP_SECURE_CONNECTION);
        assert_eq!(server_caps & CAP_SSL, 0, "server must not advertise SSL");
        assert_eq!(
            server_caps & CAP_DEPRECATE_EOF,
            0,
            "server must not deprecate EOF"
        );
        assert_eq!(hs[pos], 21, "auth plugin data length");
        pos += 1 + 10;
        let seed2 = hs[pos..pos + 12].to_vec();
        pos += 13;
        let plugin = String::from_utf8_lossy(&read_nul_bytes(&hs, &mut pos).unwrap()).into_owned();
        assert_eq!(plugin, "mysql_native_password");

        let mut seed = seed1;
        seed.extend_from_slice(&seed2);
        assert_eq!(seed.len(), 20);

        let mut caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_PLUGIN_AUTH | extra_caps;
        if db.is_some() {
            caps |= CAP_CONNECT_WITH_DB;
        }
        if caps & CAP_MULTI_STATEMENTS != 0 {
            caps |= CAP_MULTI_RESULTS;
        }
        c.caps = caps;

        let auth = yasql::sha1::native_password_scramble(password.as_bytes(), &seed);
        let mut p = Vec::new();
        p.extend_from_slice(&caps.to_le_bytes());
        p.extend_from_slice(&16_777_216u32.to_le_bytes());
        p.push(CHARSET_UTF8);
        p.extend_from_slice(&[0u8; 23]);
        p.extend_from_slice(user.as_bytes());
        p.push(0);
        p.push(auth.len() as u8);
        p.extend_from_slice(&auth);
        if let Some(d) = db {
            p.extend_from_slice(d.as_bytes());
            p.push(0);
        }
        p.extend_from_slice(b"mysql_native_password");
        p.push(0);

        c.seq = 1;
        c.write_packet(&p);
        let ok = c.read_packet();
        assert_eq!(ok[0], 0x00, "login rejected: {:?}", ok);
        c
    }

    fn read_packet(&mut self) -> Vec<u8> {
        let mut hdr = [0u8; 4];
        self.stream.read_exact(&mut hdr).expect("read header");
        let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
        assert_eq!(hdr[3], self.seq, "unexpected sequence id");
        self.seq = self.seq.wrapping_add(1);
        let mut buf = vec![0u8; len];
        self.stream.read_exact(&mut buf).expect("read payload");
        buf
    }

    fn write_packet(&mut self, payload: &[u8]) {
        let hdr = [
            (payload.len() & 0xff) as u8,
            ((payload.len() >> 8) & 0xff) as u8,
            ((payload.len() >> 16) & 0xff) as u8,
            self.seq,
        ];
        self.seq = self.seq.wrapping_add(1);
        self.stream.write_all(&hdr).unwrap();
        self.stream.write_all(payload).unwrap();
        self.stream.flush().unwrap();
    }

    fn query(&mut self, sql: &str) -> Resp {
        let mut responses = self.query_all(sql);
        assert_eq!(responses.len(), 1, "expected one resultset for {:?}", sql);
        responses.pop().unwrap()
    }

    fn query_all(&mut self, sql: &str) -> Vec<Resp> {
        self.seq = 0;
        let mut p = vec![COM_QUERY];
        p.extend_from_slice(sql.as_bytes());
        self.write_packet(&p);
        let mut out = Vec::new();
        loop {
            let r = self.read_resultset(false);
            let more = r.status() & SERVER_MORE_RESULTS_EXISTS != 0;
            out.push(r);
            if !more {
                break;
            }
        }
        out
    }

    fn ping(&mut self) -> Resp {
        self.seq = 0;
        self.write_packet(&[COM_PING]);
        self.read_resultset(false)
    }

    fn init_db(&mut self, db: &str) -> Resp {
        self.seq = 0;
        let mut p = vec![COM_INIT_DB];
        p.extend_from_slice(db.as_bytes());
        self.write_packet(&p);
        self.read_resultset(false)
    }

    fn prepare(&mut self, sql: &str) -> (u32, usize, Vec<(String, u8)>) {
        self.seq = 0;
        let mut p = vec![COM_STMT_PREPARE];
        p.extend_from_slice(sql.as_bytes());
        self.write_packet(&p);
        let r = self.read_packet();
        assert_eq!(r[0], 0x00, "prepare failed: {:?}", r);
        let id = u32::from_le_bytes([r[1], r[2], r[3], r[4]]);
        let num_columns = u16::from_le_bytes([r[5], r[6]]) as usize;
        let num_params = u16::from_le_bytes([r[7], r[8]]) as usize;
        assert_eq!(r[9], 0, "filler");

        if num_params > 0 {
            for _ in 0..num_params {
                let cd = self.read_packet();
                assert_ne!(cd[0], 0xff, "param definition error: {:?}", cd);
            }
            let eof = self.read_packet();
            assert_eq!(eof[0], 0xfe);
            assert!(eof.len() < 9);
        }

        let mut cols = Vec::new();
        if num_columns > 0 {
            for _ in 0..num_columns {
                let cd = self.read_packet();
                cols.push(parse_column_def(&cd));
            }
            let eof = self.read_packet();
            assert_eq!(eof[0], 0xfe);
            assert!(eof.len() < 9);
        }
        (id, num_params, cols)
    }

    fn execute(&mut self, id: u32, params: &[Param]) -> Resp {
        self.seq = 0;
        let mut p = vec![COM_STMT_EXECUTE];
        p.extend_from_slice(&id.to_le_bytes());
        p.push(0); // flags: CURSOR_TYPE_NO_CURSOR
        p.extend_from_slice(&1u32.to_le_bytes()); // iteration count
        if !params.is_empty() {
            let bitmap_len = params.len().div_ceil(8);
            let mut bitmap = vec![0u8; bitmap_len];
            for (i, prm) in params.iter().enumerate() {
                if prm.is_null() {
                    bitmap[i / 8] |= 1 << (i % 8);
                }
            }
            p.extend_from_slice(&bitmap);
            p.push(1); // new params bound
            for prm in params {
                let (ty, unsigned) = prm.type_code();
                p.push(ty);
                p.push(if unsigned { 0x80 } else { 0 });
            }
            for prm in params {
                if !prm.is_null() {
                    prm.encode(&mut p);
                }
            }
        }
        self.write_packet(&p);
        self.read_resultset(true)
    }

    fn close_stmt(&mut self, id: u32) {
        self.seq = 0;
        let mut p = vec![COM_STMT_CLOSE];
        p.extend_from_slice(&id.to_le_bytes());
        self.write_packet(&p);
        // COM_STMT_CLOSE has no response
    }

    fn quit(&mut self) {
        self.seq = 0;
        self.write_packet(&[COM_QUIT]);
    }

    fn read_resultset(&mut self, binary: bool) -> Resp {
        let first = self.read_packet();
        match first[0] {
            0x00 => {
                let mut pos = 1;
                let affected = read_lenenc_int(&first, &mut pos).unwrap();
                let insert_id = read_lenenc_int(&first, &mut pos).unwrap();
                let status = read_u16(&first, &mut pos).unwrap();
                Resp::Ok {
                    affected,
                    insert_id,
                    status,
                }
            }
            0xff => parse_err(&first),
            _ => {
                let mut pos = 0;
                let n = read_lenenc_int(&first, &mut pos).expect("column count") as usize;
                let mut cols = Vec::with_capacity(n);
                for _ in 0..n {
                    let cd = self.read_packet();
                    assert_ne!(cd[0], 0xff, "column definition error: {:?}", cd);
                    cols.push(parse_column_def(&cd));
                }
                let eof = self.read_packet();
                assert_eq!(eof[0], 0xfe, "expected EOF after column definitions");
                assert!(eof.len() < 9);

                let mut rows = Vec::new();
                loop {
                    let p = self.read_packet();
                    if p.len() < 9 && p.first() == Some(&0xfe) {
                        let status = u16::from_le_bytes([p[3], p[4]]);
                        return Resp::Rows { cols, rows, status };
                    }
                    if p.first() == Some(&0xff) {
                        return parse_err(&p);
                    }
                    rows.push(if binary {
                        parse_binary_row(&p, &cols)
                    } else {
                        parse_text_row(&p, n)
                    });
                }
            }
        }
    }
}

fn parse_err(p: &[u8]) -> Resp {
    let code = u16::from_le_bytes([p[1], p[2]]);
    assert_eq!(p[3], b'#');
    let state = String::from_utf8_lossy(&p[4..9]).into_owned();
    let msg = String::from_utf8_lossy(&p[9..]).into_owned();
    Resp::Err { code, state, msg }
}

fn parse_column_def(p: &[u8]) -> (String, u8) {
    let mut pos = 0;
    // catalog, schema, table, org_table, name, org_name
    let mut fields = Vec::new();
    for _ in 0..6 {
        fields.push(read_lenenc_bytes(p, &mut pos).expect("lenenc field"));
    }
    assert_eq!(fields[0], b"def".to_vec());
    let name = String::from_utf8_lossy(&fields[4]).into_owned();
    assert_eq!(p[pos], 0x0c, "fixed field length marker");
    pos += 1;
    let _charset = read_u16(p, &mut pos).unwrap();
    let _length = read_u32(p, &mut pos).unwrap();
    let ty = p[pos];
    (name, ty)
}

fn parse_text_row(p: &[u8], expected: usize) -> Vec<Option<String>> {
    let mut pos = 0;
    let mut row = Vec::with_capacity(expected);
    while pos < p.len() {
        if p[pos] == 0xfb {
            pos += 1;
            row.push(None);
        } else {
            let bytes = read_lenenc_bytes(p, &mut pos).expect("row value");
            row.push(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    assert_eq!(row.len(), expected, "field count mismatch in text row");
    row
}

fn parse_binary_row(p: &[u8], cols: &[(String, u8)]) -> Vec<Option<String>> {
    assert_eq!(p[0], 0x00, "binary row must start with 0x00");
    let mut pos = 1;
    let bitmap_len = (cols.len() + 7 + 2) / 8;
    let bitmap = p[pos..pos + bitmap_len].to_vec();
    pos += bitmap_len;
    let mut out = Vec::with_capacity(cols.len());
    for (i, (_, ty)) in cols.iter().enumerate() {
        let bit = i + 2;
        if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
            out.push(None);
            continue;
        }
        match *ty {
            MYSQL_TYPE_TINY => {
                out.push(Some((p[pos] as i8).to_string()));
                pos += 1;
            }
            MYSQL_TYPE_SHORT => {
                let v = i16::from_le_bytes([p[pos], p[pos + 1]]);
                pos += 2;
                out.push(Some(v.to_string()));
            }
            MYSQL_TYPE_LONG => {
                let v = i32::from_le_bytes([p[pos], p[pos + 1], p[pos + 2], p[pos + 3]]);
                pos += 4;
                out.push(Some(v.to_string()));
            }
            MYSQL_TYPE_LONGLONG => {
                let mut b = [0u8; 8];
                b.copy_from_slice(&p[pos..pos + 8]);
                pos += 8;
                out.push(Some(i64::from_le_bytes(b).to_string()));
            }
            MYSQL_TYPE_DOUBLE => {
                let mut b = [0u8; 8];
                b.copy_from_slice(&p[pos..pos + 8]);
                pos += 8;
                let f = f64::from_le_bytes(b);
                out.push(Some(if f.fract() == 0.0 {
                    format!("{}", f as i64)
                } else {
                    format!("{}", f)
                }));
            }
            MYSQL_TYPE_DATE => {
                let len = p[pos] as usize;
                pos += 1;
                if len == 0 {
                    out.push(Some("0000-00-00".to_string()));
                } else {
                    let year = u16::from_le_bytes([p[pos], p[pos + 1]]);
                    out.push(Some(format!("{:04}-{:02}-{:02}", year, p[pos + 2], p[pos + 3])));
                    pos += len;
                }
            }
            MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP => {
                let len = p[pos] as usize;
                pos += 1;
                if len == 0 {
                    out.push(Some("0000-00-00 00:00:00".to_string()));
                } else {
                    let year = u16::from_le_bytes([p[pos], p[pos + 1]]);
                    out.push(Some(format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                        year,
                        p[pos + 2],
                        p[pos + 3],
                        p[pos + 4],
                        p[pos + 5],
                        p[pos + 6]
                    )));
                    pos += len;
                }
            }
            MYSQL_TYPE_TIME => {
                let len = p[pos] as usize;
                pos += 1;
                if len == 0 {
                    out.push(Some("00:00:00".to_string()));
                } else {
                    let neg = p[pos];
                    let days = u32::from_le_bytes([p[pos + 1], p[pos + 2], p[pos + 3], p[pos + 4]]);
                    let hours = days * 24 + p[pos + 5] as u32;
                    out.push(Some(format!(
                        "{}{:02}:{:02}:{:02}",
                        if neg == 1 { "-" } else { "" },
                        hours,
                        p[pos + 6],
                        p[pos + 7]
                    )));
                    pos += len;
                }
            }
            _ => {
                let bytes = read_lenenc_bytes(p, &mut pos).expect("binary string value");
                out.push(Some(String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    out
}

fn cfg_with_password(pw: &str) -> Config {
    Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        user: "root".to_string(),
        password: pw.to_string(),
        ..Config::default()
    }
}


fn auth_error(addr: SocketAddr, user: &str, password: &str, db: Option<&str>) -> Option<(u16, String)> {
    let stream = TcpStream::connect(addr).ok()?;
    stream.set_nodelay(true).ok();
    let mut c = Client {
        stream,
        seq: 0,
        caps: 0,
        server_caps: 0,
    };
    let hs = c.read_packet();
    let mut pos = 1;
    let _ = read_nul_bytes(&hs, &mut pos)?;
    pos += 4;
    let seed1 = hs[pos..pos + 8].to_vec();
    pos += 9;
    let _ = read_u16(&hs, &mut pos)?;
    pos += 1 + 2 + 2 + 1 + 10;
    let seed2 = hs[pos..pos + 12].to_vec();
    let mut seed = seed1;
    seed.extend_from_slice(&seed2);
    let auth = yasql::sha1::native_password_scramble(password.as_bytes(), &seed);
    let mut caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_PLUGIN_AUTH;
    if db.is_some() {
        caps |= CAP_CONNECT_WITH_DB;
    }
    c.caps = caps;
    let mut p = Vec::new();
    p.extend_from_slice(&caps.to_le_bytes());
    p.extend_from_slice(&16_777_216u32.to_le_bytes());
    p.push(CHARSET_UTF8);
    p.extend_from_slice(&[0u8; 23]);
    p.extend_from_slice(user.as_bytes());
    p.push(0);
    p.push(auth.len() as u8);
    p.extend_from_slice(&auth);
    if let Some(d) = db {
        p.extend_from_slice(d.as_bytes());
        p.push(0);
    }
    p.extend_from_slice(b"mysql_native_password");
    p.push(0);
    c.seq = 1;
    c.write_packet(&p);
    let resp = c.read_packet();
    if resp[0] == 0xff {
        let code = u16::from_le_bytes([resp[1], resp[2]]);
        Some((code, String::from_utf8_lossy(&resp[9..]).into_owned()))
    } else {
        None
    }
}

fn boot() -> SocketAddr {
    let server = start(&Config {
        port: 0,
        ..Config::default()
    })
    .expect("start server");
    let addr = server.addr;
    // the accept loop keeps running for the life of the test process
    std::mem::forget(server);
    addr
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[test]
fn handshake_and_simple_queries() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    assert_eq!(c.server_caps & CAP_MULTI_RESULTS, CAP_MULTI_RESULTS);

    let (affected, _) = c
        .query("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(32))")
        .ok();
    assert_eq!(affected, 0);

    let (affected, insert_id) = c
        .query("INSERT INTO t (name) VALUES ('alice'), ('bob')")
        .ok();
    assert_eq!(affected, 2);
    // MySQL LAST_INSERT_ID()/OK-packet id is the first generated value of a
    // multi-row INSERT (ORMs derive the remaining ids from it).
    assert_eq!(insert_id, 1);

    let r = c.query("SELECT id, name FROM t ORDER BY id");
    assert_eq!(
        r.cols(),
        &vec![
            ("id".to_string(), MYSQL_TYPE_LONG),
            ("name".to_string(), MYSQL_TYPE_VAR_STRING)
        ]
    );
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string()), Some("alice".to_string())],
            vec![Some("2".to_string()), Some("bob".to_string())],
        ]
    );

    // NULL travels as the 0xfb marker
    c.query("INSERT INTO t (name) VALUES (NULL)");
    let r = c.query("SELECT name FROM t WHERE id = 3");
    assert_eq!(r.rows(), &vec![vec![None]]);

    // SHOW TABLES / DESCRIBE
    let r = c.query("SHOW TABLES");
    assert_eq!(r.cols()[0].0, "Tables_in_yasql");
    assert_eq!(r.rows()[0][0].as_deref(), Some("t"));

    let r = c.query("DESCRIBE t");
    assert_eq!(r.rows().len(), 2);
    assert_eq!(r.rows()[0][0].as_deref(), Some("id"));
    assert_eq!(r.rows()[0][3].as_deref(), Some("PRI"));

    // multiple statements in one COM_QUERY (MULTI_STATEMENTS is advertised)
    let mut c2 = Client::connect_with(addr, "root", "", None, CAP_MULTI_STATEMENTS);
    let all = c2.query_all("INSERT INTO t (name) VALUES ('multi'); SELECT id FROM t ORDER BY id");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].ok().0, 1);
    assert_eq!(all[0].status() & SERVER_MORE_RESULTS_EXISTS, SERVER_MORE_RESULTS_EXISTS);
    assert_eq!(all[1].rows().len(), 4);
    assert_eq!(all[1].status() & SERVER_MORE_RESULTS_EXISTS, 0);

    // COM_INIT_DB + SELECT DATABASE()
    c.query("CREATE DATABASE shop");
    assert_eq!(c.init_db("shop").ok().0, 0);
    let r = c.query("SELECT DATABASE()");
    assert_eq!(r.rows()[0][0].as_deref(), Some("shop"));

    // COM_PING stays healthy
    assert_eq!(c.ping().ok().0, 0);

    c.quit();
}

#[test]
fn error_packets_keep_connection_alive() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE t (id INT)");

    let (code, msg) = c.query("SELECT * FROM missing").err();
    assert_eq!(code, 1146);
    assert!(msg.contains("missing"), "message: {}", msg);

    let (code, msg) = c.query("TOTALLY NOT SQL").err();
    assert_eq!(code, 1064);
    assert!(msg.contains("syntax"), "message: {}", msg);

    let (code, _) = c.query("SELECT nope FROM t").err();
    assert_eq!(code, 1054);

    // the connection is still usable afterwards
    assert_eq!(c.ping().ok().0, 0);
    let r = c.query("SELECT id FROM t");
    assert!(r.rows().is_empty());

    // unknown command byte yields 1047 and keeps the connection alive
    c.seq = 0;
    c.write_packet(&[0x7f, 1, 2, 3]);
    let r = c.read_resultset(false);
    assert_eq!(r.err().0, 1047);
    assert_eq!(c.ping().ok().0, 0);

    // ERR packets carry a SQLSTATE marker and 5 characters
    c.seq = 0;
    let mut q = vec![COM_QUERY];
    q.extend_from_slice(b"BOGUS");
    c.write_packet(&q);
    let raw = c.read_packet();
    assert_eq!(raw[0], 0xff);
    assert_eq!(raw[3], b'#');
    assert_eq!(&raw[4..9], b"42000");
}

#[test]
fn prepared_statements_binary_roundtrip() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(32), score DOUBLE)");
    c.query("INSERT INTO t (name, score) VALUES ('alice', 9.5), ('bob', 7.25)");

    // SELECT with an int placeholder
    let (id, num_params, cols) = c.prepare("SELECT id, name, score FROM t WHERE id = ?");
    assert_eq!(num_params, 1);
    assert_eq!(
        cols,
        vec![
            ("id".to_string(), MYSQL_TYPE_LONG),
            ("name".to_string(), MYSQL_TYPE_VAR_STRING),
            ("score".to_string(), MYSQL_TYPE_DOUBLE),
        ]
    );

    let r = c.execute(id, &[Param::Int(2)]);
    assert_eq!(r.rows(), &vec![vec![
        Some("2".to_string()),
        Some("bob".to_string()),
        Some("7.25".to_string())
    ]]);

    // a second execution with new types bound works as well
    let r = c.execute(id, &[Param::Int(1)]);
    assert_eq!(r.rows()[0][1].as_deref(), Some("alice"));

    // no matching row: still a well-formed resultset
    let r = c.execute(id, &[Param::Int(99)]);
    assert!(r.rows().is_empty());

    // NULL parameter via the null bitmap
    let (id2, _, _) = c.prepare("SELECT id FROM t WHERE name = ?");
    let r = c.execute(id2, &[Param::Null]);
    assert!(r.rows().is_empty());

    // INSERT through a prepared statement with a string parameter
    let (id3, n3, cols3) = c.prepare("INSERT INTO t (name, score) VALUES (?, ?)");
    assert_eq!(n3, 2);
    assert!(cols3.is_empty());
    let (affected, insert_id) = c.execute(id3, &[Param::Str("carol".into()), Param::Int(5)]).ok();
    assert_eq!(affected, 1);
    assert_eq!(insert_id, 3);

    let r = c.query("SELECT name, score FROM t WHERE id = 3");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("carol".to_string()), Some("5".to_string())]]
    );

    // prepared statement with a WHERE ... AND ... and two params
    let (id4, n4, _) = c.prepare("SELECT name FROM t WHERE score > ? AND id < ?");
    assert_eq!(n4, 2);
    let r = c.execute(id4, &[Param::Int(8), Param::Int(10)]);
    assert_eq!(r.rows(), &vec![vec![Some("alice".to_string())]]);

    // unknown handler
    let (code, _) = c.execute(9999, &[]).err();
    assert_eq!(code, 1243);

    // prepare-time syntax error
    c.seq = 0;
    let mut p = vec![COM_STMT_PREPARE];
    p.extend_from_slice(b"SELEC ?");
    c.write_packet(&p);
    let r = c.read_resultset(false);
    assert_eq!(r.err().0, 1064);

    // closing a statement is silent and the connection still works
    c.close_stmt(id);
    c.close_stmt(id2);
    c.close_stmt(id3);
    c.close_stmt(id4);
    assert_eq!(c.ping().ok().0, 0);
}

#[test]
fn aggregates_joins_and_subqueries_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(16))");
    c.query("CREATE TABLE o (id INT PRIMARY KEY, uid INT, amount INT)");
    c.query("INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c')");
    c.query("INSERT INTO o VALUES (10,1,5),(11,1,7),(12,2,3)");

    let r = c.query("SELECT COUNT(*), SUM(amount) FROM o");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("3".to_string()), Some("15".to_string())]]
    );

    let r = c.query("SELECT u.name, COUNT(*) FROM u JOIN o ON u.id = o.uid GROUP BY u.name ORDER BY u.name");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("a".to_string()), Some("2".to_string())],
            vec![Some("b".to_string()), Some("1".to_string())],
        ]
    );

    let r = c.query("SELECT u.name, o.amount FROM u LEFT JOIN o ON u.id = o.uid ORDER BY u.id, o.id");
    assert_eq!(r.rows().len(), 4);
    assert_eq!(r.rows()[3], vec![Some("c".to_string()), None]);

    let r = c.query("SELECT name FROM u WHERE id IN (SELECT uid FROM o) ORDER BY id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("a".to_string())],
            vec![Some("b".to_string())],
        ]
    );

    let r = c.query("SELECT (SELECT MAX(amount) FROM o) AS m");
    assert_eq!(r.rows(), &vec![vec![Some("7".to_string())]]);

    // correlated subqueries: scalar, EXISTS, IN/NOT IN with exact 3VL
    let r = c.query(
        "SELECT u.id, (SELECT SUM(o.amount) FROM o WHERE o.uid = u.id) AS total \
         FROM u ORDER BY u.id",
    );
    assert_eq!(r.cols()[1].1, MYSQL_TYPE_LONGLONG);
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string()), Some("12".to_string())],
            vec![Some("2".to_string()), Some("3".to_string())],
            vec![Some("3".to_string()), None],
        ]
    );
    let r = c.query("SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = u.id) ORDER BY id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("a".to_string())],
            vec![Some("b".to_string())],
        ]
    );
    let r = c.query("SELECT name FROM u WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.uid = u.id)");
    assert_eq!(r.rows(), &vec![vec![Some("c".to_string())]]);
    let r = c.query("SELECT name FROM u WHERE id NOT IN (SELECT uid FROM o) ORDER BY id");
    assert_eq!(r.rows(), &vec![vec![Some("c".to_string())]]);

    // errors from correlated scalar / column-count mismatch
    assert_eq!(
        c.query("SELECT (SELECT uid FROM o) AS x").err().0,
        1242
    );
    assert_eq!(
        c.query("SELECT (SELECT uid, amount FROM o LIMIT 1)").err().0,
        1241
    );
}

#[test]
fn joined_tables_right_natural_using_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE ra (id INT PRIMARY KEY, av VARCHAR(8))");
    c.query("CREATE TABLE rb (id INT PRIMARY KEY, bv VARCHAR(8))");
    c.query("INSERT INTO ra VALUES (1,'a1'),(2,'a2'),(4,'a4')");
    c.query("INSERT INTO rb VALUES (2,'b2'),(3,'b3'),(4,'b4')");

    let r = c.query("SELECT ra.id, rb.id FROM ra RIGHT JOIN rb ON ra.id = rb.id ORDER BY rb.id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("2".to_string()), Some("2".to_string())],
            vec![None, Some("3".to_string())],
            vec![Some("4".to_string()), Some("4".to_string())],
        ]
    );

    let r = c.query("SELECT * FROM ra NATURAL JOIN rb ORDER BY id");
    assert_eq!(
        r.cols().iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        vec!["id", "av", "bv"]
    );
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("2".to_string()), Some("a2".to_string()), Some("b2".to_string())],
            vec![Some("4".to_string()), Some("a4".to_string()), Some("b4".to_string())],
        ]
    );

    let r = c.query("SELECT * FROM ra RIGHT JOIN rb USING (id) ORDER BY id");
    assert_eq!(
        r.cols().iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        vec!["id", "av", "bv"]
    );
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("2".to_string()), Some("a2".to_string()), Some("b2".to_string())],
            vec![Some("3".to_string()), None, Some("b3".to_string())],
            vec![Some("4".to_string()), Some("a4".to_string()), Some("b4".to_string())],
        ]
    );

    let r = c.query(
        "SELECT ra.id, rb.id, id FROM ra AS x RIGHT JOIN rb USING (id) ORDER BY id",
    );
    // alias x is needed for the qualified left reference
    assert_eq!(r.err().0, 1054);

    let r = c.query(
        "SELECT x.id AS lid, y.id AS rid, id AS merged_id FROM ra AS x RIGHT JOIN rb AS y USING (id) ORDER BY merged_id",
    );
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("2".to_string()), Some("2".to_string()), Some("2".to_string())],
            vec![None, Some("3".to_string()), Some("3".to_string())],
            vec![Some("4".to_string()), Some("4".to_string()), Some("4".to_string())],
        ]
    );

    // correlated subquery over a LEFT JOIN using outer alias
    c.query("CREATE TABLE rc (aid INT, note VARCHAR(8))");
    c.query("INSERT INTO rc VALUES (1,'one'),(2,'two')");
    let r = c.query(
        "SELECT ra.id, (SELECT note FROM rc WHERE rc.aid = ra.id) AS note \
         FROM ra LEFT JOIN rb USING (id) ORDER BY ra.id",
    );
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string()), Some("one".to_string())],
            vec![Some("2".to_string()), Some("two".to_string())],
            vec![Some("4".to_string()), None],
        ]
    );

    assert_eq!(
        c.query("SELECT id FROM ra JOIN rb ON ra.id = rb.id").err().0,
        1052
    );
    assert_eq!(
        c.query("SELECT * FROM ra JOIN rb USING (nope)").err().0,
        1054
    );
    assert_eq!(
        c.query("SELECT * FROM ra FULL JOIN rb ON ra.id = rb.id").err().0,
        1235
    );
}

#[test]
fn real_types_roundtrip_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE ty (id INT PRIMARY KEY, price DECIMAL(10,2), d DATE, ts DATETIME, t TIME)");
    let (affected, _) = c
        .query("INSERT INTO ty VALUES (1, 12.35, '2024-02-29', '2024-02-29 10:11:12', '10:11:12')")
        .ok();
    assert_eq!(affected, 1);

    // text protocol keeps the declared scale and formats
    let r = c.query("SELECT id, price, d, ts, t FROM ty");
    assert_eq!(
        r.cols(),
        &vec![
            ("id".to_string(), MYSQL_TYPE_LONG),
            ("price".to_string(), MYSQL_TYPE_NEWDECIMAL),
            ("d".to_string(), MYSQL_TYPE_DATE),
            ("ts".to_string(), MYSQL_TYPE_DATETIME),
            ("t".to_string(), MYSQL_TYPE_TIME),
        ]
    );
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("1".to_string()),
            Some("12.35".to_string()),
            Some("2024-02-29".to_string()),
            Some("2024-02-29 10:11:12".to_string()),
            Some("10:11:12".to_string()),
        ]]
    );

    // binary protocol: packed DATE/DATETIME/TIME and NEWDECIMAL as text
    let (id, params, _) = c.prepare("SELECT id, price, d, ts, t FROM ty WHERE id = ?");
    assert_eq!(params, 1);
    let r = c.execute(id, &[Param::Int(1)]);
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("1".to_string()),
            Some("12.35".to_string()),
            Some("2024-02-29".to_string()),
            Some("2024-02-29 10:11:12".to_string()),
            Some("10:11:12".to_string()),
        ]]
    );

    // a parameter bound to a DATE column arrives intact
    let (id2, params2, _) = c.prepare("INSERT INTO ty (id, price, d, ts, t) VALUES (?, ?, ?, ?, ?)");
    assert_eq!(params2, 5);
    let (affected, _) = c
        .execute(
            id2,
            &[
                Param::Int(2),
                Param::Str("7.05".into()),
                Param::Str("2024-03-01".into()),
                Param::Str("2024-03-01 10:11:12".into()),
                Param::Str("10:11:12".into()),
            ],
        )
        .ok();
    assert_eq!(affected, 1);

    let r = c.query("SELECT price, d FROM ty WHERE id = 2");
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("7.05".to_string()),
            Some("2024-03-01".to_string()),
        ]]
    );
}

#[test]
fn autocommit_zero_rolls_back_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE ac (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(8))");

    let r = c.query("SET autocommit = 0");
    assert_eq!(r.ok().0, 0);
    c.query("INSERT INTO ac (v) VALUES ('x')");
    // the same session sees the row, then rolls it back
    let r = c.query("SELECT v FROM ac");
    assert_eq!(r.rows().len(), 1);
    c.query("ROLLBACK");
    let r = c.query("SELECT v FROM ac");
    assert!(r.rows().is_empty(), "rolled back row must be gone");

    // and a committed one survives
    c.query("SET autocommit = 0");
    c.query("INSERT INTO ac (v) VALUES ('y')");
    c.query("COMMIT");
    let r = c.query("SELECT v FROM ac");
    assert_eq!(r.rows().len(), 1);

    let r = c.query("SELECT @@autocommit");
    assert_eq!(r.rows()[0][0].as_deref(), Some("0"));
    // PDO MySQL relies on SERVER_STATUS_IN_TRANS to expose inTransaction().
    let r = c.query("BEGIN");
    assert_ne!(r.status() & SERVER_STATUS_IN_TRANS, 0, "BEGIN must set IN_TRANS");
    let r = c.query("ROLLBACK");
    assert_eq!(r.status() & SERVER_STATUS_IN_TRANS, 0, "ROLLBACK clears IN_TRANS");
    c.query("SET autocommit = 1");
    let r = c.query("SELECT @@autocommit");
    assert_eq!(r.rows()[0][0].as_deref(), Some("1"));
}

#[test]
fn connection_cap_returns_1040() {
    let server = start(&Config {
        port: 0,
        max_connections: 2,
        ..Config::default()
    })
    .expect("start");
    let addr = server.addr;

    let c1 = Client::connect(addr, "root", "");
    let c2 = Client::connect(addr, "root", "");

    // third connection: mysqld-style ERR 1040 as the very first packet
    let stream = TcpStream::connect(addr).unwrap();
    let mut raw = Client {
        stream,
        seq: 0,
        caps: 0,
        server_caps: 0,
    };
    let p = raw.read_packet();
    assert_eq!(p[0], 0xff, "expected an ERR packet, got {:?}", p);
    assert_eq!(u16::from_le_bytes([p[1], p[2]]), 1040);
    assert!(String::from_utf8_lossy(&p[9..]).contains("Too many connections"));

    // freeing a slot lets the next client in
    drop(c1);
    drop(c2);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let mut c3 = Client::connect(addr, "root", "");
    assert_eq!(c3.ping().ok().0, 0);
    c3.quit();
    std::mem::forget(server);
}

#[test]
fn password_auth() {
    let server = start(&cfg_with_password("s3cret")).expect("start");
    let addr = server.addr;
    std::mem::forget(server);

    // correct password
    let mut c = Client::connect(addr, "root", "s3cret");
    assert_eq!(c.ping().ok().0, 0);
    c.quit();

    // wrong password: ERR 1045 during the handshake
    let stream = TcpStream::connect(addr).unwrap();
    let mut raw = Client {
        stream,
        seq: 0,
        caps: 0,
        server_caps: 0,
    };
    let hs = raw.read_packet();
    let mut pos = 1;
    let _ = read_nul_bytes(&hs, &mut pos).unwrap();
    pos += 4;
    let seed1 = hs[pos..pos + 8].to_vec();
    pos += 9;
    pos += 2 + 1 + 2 + 2;
    pos += 1 + 10;
    let seed2 = hs[pos..pos + 12].to_vec();
    let mut seed = seed1;
    seed.extend_from_slice(&seed2);

    let bad = yasql::sha1::native_password_scramble(b"wrong", &seed);
    let caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_PLUGIN_AUTH;
    let mut p = Vec::new();
    p.extend_from_slice(&caps.to_le_bytes());
    p.extend_from_slice(&16_777_216u32.to_le_bytes());
    p.push(CHARSET_UTF8);
    p.extend_from_slice(&[0u8; 23]);
    p.extend_from_slice(b"root\0");
    p.push(bad.len() as u8);
    p.extend_from_slice(&bad);
    p.extend_from_slice(b"mysql_native_password\0");
    raw.seq = 1;
    raw.write_packet(&p);
    let err = raw.read_packet();
    assert_eq!(err[0], 0xff);
    assert_eq!(u16::from_le_bytes([err[1], err[2]]), 1045);
    assert!(String::from_utf8_lossy(&err[9..]).contains("Access denied"));
}

#[test]
fn ssl_request_is_rejected_cleanly() {
    let addr = boot();
    let stream = TcpStream::connect(addr).unwrap();
    let mut raw = Client {
        stream,
        seq: 0,
        caps: 0,
        server_caps: 0,
    };
    let _hs = raw.read_packet();
    // 32-byte SSLRequest packet: caps with CLIENT_SSL set
    let caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_SSL;
    let mut p = Vec::new();
    p.extend_from_slice(&caps.to_le_bytes());
    p.extend_from_slice(&16_777_216u32.to_le_bytes());
    p.push(CHARSET_UTF8);
    p.extend_from_slice(&[0u8; 23]);
    assert_eq!(p.len(), 32);
    raw.seq = 1;
    raw.write_packet(&p);
    let err = raw.read_packet();
    assert_eq!(err[0], 0xff);
    assert_eq!(u16::from_le_bytes([err[1], err[2]]), 1043);
    let msg = String::from_utf8_lossy(&err[9..]).to_lowercase();
    assert!(
        msg.contains("tls") || msg.contains("ssl"),
        "error must explain the missing TLS support: {}",
        msg
    );
}

#[test]
fn isolated_schema_per_new_server() {
    let a = boot();
    let b = boot();
    let mut ca = Client::connect(a, "root", "");
    let mut cb = Client::connect(b, "root", "");

    ca.query("CREATE TABLE t (id INT)");
    ca.query("INSERT INTO t VALUES (1)");

    let (code, _) = cb.query("SELECT * FROM t").err();
    assert_eq!(code, 1146, "each server must have its own store");

    assert_eq!(cb.query("SELECT 1").rows()[0][0].as_deref(), Some("1"));
    let _ = (&mut ca, &mut cb);
}

#[test]
fn concurrent_connections_do_not_cross_talk() {
    let addr = boot();
    {
        let mut setup = Client::connect(addr, "root", "");
        setup.query("CREATE TABLE shared (id INT PRIMARY KEY AUTO_INCREMENT, owner VARCHAR(16), seq INT)");
    }

    let mut handles = Vec::new();
    for owner in ["conn_a", "conn_b", "conn_c", "conn_d"] {
        let handle = thread::spawn(move || {
            let mut c = Client::connect(addr, "root", "");
            for i in 0..25 {
                let sql = format!(
                    "INSERT INTO shared (owner, seq) VALUES ('{}', {})",
                    owner, i
                );
                let (affected, insert_id) = c.query(&sql).ok();
                assert_eq!(affected, 1);

                let r = c.query(&format!("SELECT owner FROM shared WHERE id = {}", insert_id));
                assert_eq!(
                    r.rows()[0][0].as_deref(),
                    Some(owner),
                    "{} read back another connection's row",
                    owner
                );

                let r = c.query(&format!(
                    "SELECT seq FROM shared WHERE owner = '{}' ORDER BY seq",
                    owner
                ));
                assert_eq!(r.rows().len(), i + 1);
            }
            c.quit();
        });
        handles.push(handle);
    }
    for h in handles {
        h.join().expect("worker panicked");
    }

    let mut c = Client::connect(addr, "root", "");
    let r = c.query("SELECT seq FROM shared ORDER BY id LIMIT 1");
    assert_eq!(r.rows().len(), 1);
    let mut total = 0;
    for owner in ["conn_a", "conn_b", "conn_c", "conn_d"] {
        let r = c.query(&format!(
            "SELECT seq FROM shared WHERE owner = '{}'",
            owner
        ));
        total += r.rows().len();
    }
    assert_eq!(total, 100);
}

#[test]
fn set_ops_ctes_and_window_functions_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE q (id INT PRIMARY KEY, g VARCHAR(4), v INT)");
    c.query("INSERT INTO q VALUES (1,'a',10),(2,'a',20),(3,'b',5),(4,'b',15),(5,'c',30)");

    let r = c.query("SELECT 1 AS x UNION SELECT 2 UNION SELECT 1 ORDER BY x DESC");
    assert_eq!(r.cols()[0].0, "x");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("2".to_string())], vec![Some("1".to_string())]]
    );

    let r = c.query("SELECT id FROM q WHERE v > 10 INTERSECT SELECT id FROM q WHERE g='a' ORDER BY id");
    assert_eq!(r.rows(), &vec![vec![Some("2".to_string())]]);

    let r = c.query("SELECT id FROM q WHERE g='a' EXCEPT SELECT id FROM q WHERE id=1 ORDER BY id");
    assert_eq!(r.rows(), &vec![vec![Some("2".to_string())]]);

    let r = c.query("WITH s AS (SELECT g, SUM(v) AS total FROM q GROUP BY g) SELECT g, total FROM s ORDER BY g");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("a".to_string()), Some("30".to_string())],
            vec![Some("b".to_string()), Some("20".to_string())],
            vec![Some("c".to_string()), Some("30".to_string())],
        ]
    );

    let r = c.query("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 4) SELECT n FROM nums");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string())],
            vec![Some("2".to_string())],
            vec![Some("3".to_string())],
            vec![Some("4".to_string())],
        ]
    );

    let r = c.query(
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY v) AS rn, \
         RANK() OVER (PARTITION BY g ORDER BY v) AS rk, \
         SUM(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS run \
         FROM q ORDER BY id",
    );
    assert_eq!(r.cols().len(), 4);
    assert_eq!(
        r.rows()[2],
        vec![
            Some("3".to_string()),
            Some("1".to_string()),
            Some("1".to_string()),
            Some("35".to_string()),
        ]
    );
    // window in WHERE is rejected with 3593
    let (code, _) = c.query("SELECT id FROM q WHERE ROW_NUMBER() OVER () = 1").err();
    assert_eq!(code, 3593);
}


#[test]
fn views_triggers_routines_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE obj (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16), x INT)");
    c.query("INSERT INTO obj (name, x) VALUES ('a', 1), ('b', 2)");

    // Views: plain, OR REPLACE with column aliases, nested, metadata.
    c.query("CREATE VIEW obj_v AS SELECT id, x * 10 AS y FROM obj");
    let r = c.query("SELECT id, y FROM obj_v ORDER BY id");
    assert_eq!(r.cols()[0].0, "id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string()), Some("10".to_string())],
            vec![Some("2".to_string()), Some("20".to_string())],
        ]
    );
    c.query("CREATE OR REPLACE VIEW obj_v (uid, val) AS SELECT id, x + 100 FROM obj");
    let r = c.query("SELECT val FROM obj_v WHERE uid = 2");
    assert_eq!(r.rows(), &vec![vec![Some("102".to_string())]]);
    c.query("CREATE VIEW obj_v2 AS SELECT uid, val * 2 AS z FROM obj_v");
    let r = c.query("SELECT z FROM obj_v2 ORDER BY uid");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("202".to_string())],
            vec![Some("204".to_string())]
        ]
    );
    let r = c.query("SHOW CREATE VIEW obj_v");
    assert_eq!(r.cols()[0].0, "View");
    assert!(r.rows()[0][1].as_ref().unwrap().contains("SELECT"));
    let r = c.query("SHOW FULL TABLES LIKE 'obj%'");
    assert_eq!(r.cols()[1].0, "Table_type");
    assert!(r
        .rows()
        .iter()
        .any(|row| row[0].as_deref() == Some("obj_v") && row[1].as_deref() == Some("VIEW")));

    // User variables are session-scoped.
    c.query("SET @w = 7");
    let r = c.query("SELECT @w, @not_set");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("7".to_string()), None]]
    );

    // Triggers: multiple BEFORE/AFTER triggers with compound bodies.
    c.query("CREATE TABLE obj_log (ev VARCHAR(8), tid INT, oldx INT, newx INT)");
    c.query(
        "CREATE TRIGGER obj_bi BEFORE INSERT ON obj FOR EACH ROW BEGIN \
         SET NEW.x = COALESCE(NEW.x, 0) + 10; END",
    );
    c.query("CREATE TRIGGER obj_bi2 BEFORE INSERT ON obj FOR EACH ROW SET NEW.x = NEW.x * 2");
    c.query("CREATE TRIGGER obj_ai AFTER INSERT ON obj FOR EACH ROW INSERT INTO obj_log VALUES ('ins', NEW.id, NULL, NEW.x)");
    c.query("CREATE TRIGGER obj_au AFTER UPDATE ON obj FOR EACH ROW INSERT INTO obj_log VALUES ('upd', OLD.id, OLD.x, NEW.x)");
    c.query("CREATE TRIGGER obj_ad AFTER DELETE ON obj FOR EACH ROW INSERT INTO obj_log VALUES ('del', OLD.id, OLD.x, NULL)");
    let (affected, insert_id) = c.query("INSERT INTO obj (name, x) VALUES ('c', 5)").ok();
    assert_eq!(affected, 1);
    assert_eq!(insert_id, 3);
    let r = c.query("SELECT x FROM obj WHERE name = 'c'");
    assert_eq!(r.rows(), &vec![vec![Some("30".to_string())]]);
    let r = c.query("SELECT ev, tid, oldx, newx FROM obj_log ORDER BY tid");
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("ins".to_string()),
            Some("3".to_string()),
            None,
            Some("30".to_string()),
        ]]
    );
    c.query("UPDATE obj SET x = 7 WHERE name = 'c'");
    let r = c.query("SELECT ev, oldx, newx FROM obj_log WHERE ev = 'upd'");
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("upd".to_string()),
            Some("30".to_string()),
            Some("7".to_string()),
        ]]
    );
    c.query("DELETE FROM obj WHERE name = 'c'");
    let r = c.query("SELECT ev, oldx FROM obj_log WHERE ev = 'del'");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("del".to_string()), Some("7".to_string())]]
    );

    // Stored procedures / functions with compound statements and OUT params.
    c.query(
        "CREATE PROCEDURE obj_p(IN n INT, OUT total INT) BEGIN \
         DECLARE i INT DEFAULT 0; SET total = 0; \
         WHILE i < n DO SET i = i + 1; SET total = total + i; END WHILE; END",
    );
    c.query("SET @t = 0");
    c.query("CALL obj_p(4, @t)");
    let r = c.query("SELECT @t");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);

    c.query(
        "CREATE FUNCTION obj_fact(n INT) RETURNS INT BEGIN \
         IF n <= 1 THEN RETURN 1; END IF; \
         RETURN n * obj_fact(n - 1); END",
    );
    let r = c.query("SELECT obj_fact(5)");
    assert_eq!(r.rows(), &vec![vec![Some("120".to_string())]]);

    // Metadata and error codes.
    let r = c.query("SELECT TRIGGER_NAME FROM information_schema.triggers WHERE EVENT_OBJECT_TABLE = 'obj' ORDER BY ACTION_ORDER");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("obj_bi".to_string())],
            vec![Some("obj_bi2".to_string())],
            vec![Some("obj_ai".to_string())],
            vec![Some("obj_au".to_string())],
            vec![Some("obj_ad".to_string())],
        ]
    );
    let r = c.query("SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.routines WHERE ROUTINE_NAME IN ('obj_p','obj_fact') ORDER BY ROUTINE_NAME");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("obj_fact".to_string()), Some("FUNCTION".to_string())],
            vec![Some("obj_p".to_string()), Some("PROCEDURE".to_string())],
        ]
    );
    assert_eq!(c.query("CREATE VIEW obj_v AS SELECT 1").err().0, 1050);
    assert_eq!(c.query("DROP VIEW no_such_v").err().0, 1051);
    assert_eq!(c.query("SELECT no_such_fn(1)").err().0, 1305);
    assert_eq!(
        c.query("CREATE TRIGGER obj_bad AFTER INSERT ON obj FOR EACH ROW SET NEW.x = 1")
            .err()
            .0,
        1362
    );
    assert_eq!(c.query("CALL obj_p(1)").err().0, 1318);

    for sql in [
        "DROP TRIGGER obj_bi",
        "DROP TRIGGER obj_bi2",
        "DROP TRIGGER obj_ai",
        "DROP TRIGGER obj_au",
        "DROP TRIGGER obj_ad",
        "DROP PROCEDURE obj_p",
        "DROP FUNCTION obj_fact",
        "DROP VIEW obj_v2",
        "DROP VIEW obj_v",
    ] {
        c.query(sql);
    }
    assert_eq!(c.query("SELECT * FROM obj_v").err().0, 1146);
}


#[test]
fn foreign_keys_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE fp (id INT PRIMARY KEY)");
    c.query("CREATE TABLE fc (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_fc FOREIGN KEY (pid) REFERENCES fp(id) ON DELETE CASCADE ON UPDATE CASCADE)");
    c.query("INSERT INTO fp VALUES (1),(2)");
    c.query("INSERT INTO fc VALUES (10,1),(11,2)");

    assert_eq!(c.query("INSERT INTO fc VALUES (12,99)").err().0, 1452);
    c.query("DELETE FROM fp WHERE id = 1");
    let r = c.query("SELECT id FROM fc ORDER BY id");
    assert_eq!(r.rows(), &vec![vec![Some("11".to_string())]]);
    c.query("UPDATE fp SET id = 20 WHERE id = 2");
    let r = c.query("SELECT pid FROM fc WHERE id = 11");
    assert_eq!(r.rows(), &vec![vec![Some("20".to_string())]]);

    let r = c.query("SELECT CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME, DELETE_RULE, UPDATE_RULE FROM information_schema.referential_constraints WHERE TABLE_NAME = 'fc'");
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("fk_fc".to_string()),
            Some("fc".to_string()),
            Some("fp".to_string()),
            Some("CASCADE".to_string()),
            Some("CASCADE".to_string()),
        ]]
    );
    let r = c.query("SHOW CREATE TABLE fc");
    assert!(r.rows()[0][1]
        .as_ref()
        .unwrap()
        .contains("CONSTRAINT `fk_fc` FOREIGN KEY (`pid`) REFERENCES `fp` (`id`)"));

    // RESTRICT blocks parent delete/update.
    c.query("CREATE TABLE fr (id INT PRIMARY KEY)");
    c.query("CREATE TABLE cr (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_r FOREIGN KEY (pid) REFERENCES fr(id))");
    c.query("INSERT INTO fr VALUES (1)");
    c.query("INSERT INTO cr VALUES (1,1)");
    assert_eq!(c.query("DELETE FROM fr WHERE id = 1").err().0, 1451);
    assert_eq!(c.query("UPDATE fr SET id = 2 WHERE id = 1").err().0, 1451);

    // ALTER TABLE ADD / DROP FOREIGN KEY
    c.query("ALTER TABLE cr DROP FOREIGN KEY fk_r");
    c.query("DELETE FROM cr WHERE id = 1");
    c.query("DELETE FROM fr WHERE id = 1");
    c.query("INSERT INTO fr VALUES (5)");
    c.query("INSERT INTO cr VALUES (2,5)");
    c.query("ALTER TABLE cr ADD CONSTRAINT fk_r2 FOREIGN KEY (pid) REFERENCES fr(id) ON DELETE SET NULL");
    assert_eq!(c.query("INSERT INTO cr VALUES (3,99)").err().0, 1452);
    c.query("DELETE FROM fr WHERE id = 5");
    let r = c.query("SELECT pid FROM cr WHERE id = 2");
    assert_eq!(r.rows(), &vec![vec![None]]);
    assert_eq!(c.query("DROP TABLE fr").err().0, 3730);
    c.query("DROP TABLE cr, fr");
}


#[test]
fn indexes_and_only_full_group_by_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE wi (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))");
    let mut vals = Vec::new();
    for i in 1..=20 {
        vals.push(format!("({}, {}, {}, 'u{}')", i, i % 4, i, i));
    }
    c.query(&format!("INSERT INTO wi VALUES {}", vals.join(",")));
    c.query("CREATE INDEX wi_a ON wi (a)");
    c.query("CREATE INDEX wi_ab ON wi (a, b)");
    c.query("CREATE UNIQUE INDEX wi_c ON wi (c)");

    // SHOW INDEX / information_schema.statistics
    let r = c.query("SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE FROM information_schema.statistics WHERE TABLE_NAME='wi' AND INDEX_NAME='wi_ab' ORDER BY SEQ_IN_INDEX");
    assert_eq!(
        r.rows(),
        &vec![
            vec![
                Some("wi_ab".to_string()),
                Some("1".to_string()),
                Some("a".to_string()),
                Some("BTREE".to_string()),
            ],
            vec![
                Some("wi_ab".to_string()),
                Some("1".to_string()),
                Some("b".to_string()),
                Some("BTREE".to_string()),
            ],
        ]
    );

    // EXPLAIN: ref, composite range, const, full scan
    // (note: `KEY_NAME` is not a column; use SHOW INDEX directly)
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE a = 2");
    assert_eq!(r.rows()[0][3].as_deref(), Some("ref"));
    assert_eq!(r.rows()[0][5].as_deref(), Some("wi_a"));
    assert_eq!(r.rows()[0][6].as_deref(), Some("5"));
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE a = 2 AND b > 10 AND b <= 18");
    assert_eq!(r.rows()[0][3].as_deref(), Some("range"));
    assert_eq!(r.rows()[0][5].as_deref(), Some("wi_ab"));
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE c = 'u10'");
    assert_eq!(r.rows()[0][3].as_deref(), Some("const"));
    assert_eq!(r.rows()[0][5].as_deref(), Some("wi_c"));
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE b + 0 = 10");
    assert_eq!(r.rows()[0][3].as_deref(), Some("ALL"));

    let r = c.query("SELECT id FROM wi WHERE a = 2 ORDER BY id");
    assert_eq!(r.rows().len(), 5);
    let r = c.query("SELECT id FROM wi WHERE a = 2 AND b > 10 AND b <= 18 ORDER BY id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("14".to_string())],
            vec![Some("18".to_string())],
        ]
    );
    let r = c.query("SELECT id FROM wi WHERE c = 'u10'");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);

    assert_eq!(c.query("INSERT INTO wi VALUES (21, 1, 21, 'u1')").err().0, 1062);
    assert_eq!(c.query("CREATE INDEX wi_a ON wi (b)").err().0, 1061);
    assert_eq!(c.query("CREATE INDEX bad ON wi (nope)").err().0, 1072);
    assert_eq!(c.query("DROP INDEX nope ON wi").err().0, 1091);

    // ONLY_FULL_GROUP_BY default / disable / re-enable
    assert_eq!(c.query("SELECT a, b, COUNT(*) FROM wi GROUP BY a").err().0, 1055);
    let r = c.query("SELECT @@sql_mode");
    assert!(r.rows()[0][0].as_deref().unwrap().contains("ONLY_FULL_GROUP_BY"));
    let r = c.query("SELECT a, COUNT(*) FROM wi GROUP BY a ORDER BY a");
    assert_eq!(r.rows().len(), 4);
    let r = c.query("SELECT id, a FROM wi GROUP BY id ORDER BY id LIMIT 1");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string()), Some("1".to_string())]]);
    c.query("SET SESSION sql_mode = ''");
    let r = c.query("SELECT a, b, COUNT(*) FROM wi GROUP BY a");
    assert_eq!(r.rows().len(), 4);
    c.query("SET @@session.sql_mode = 'ONLY_FULL_GROUP_BY'");
    assert_eq!(c.query("SELECT a, b, COUNT(*) FROM wi GROUP BY a").err().0, 1055);

    c.query("DROP INDEX wi_a ON wi");
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE a = 2");
    assert_eq!(r.rows()[0][3].as_deref(), Some("ref"));
    assert_eq!(r.rows()[0][5].as_deref(), Some("wi_ab"));
    c.query("DROP INDEX wi_ab ON wi");
    c.query("DROP INDEX wi_c ON wi");
    let r = c.query("EXPLAIN SELECT * FROM wi WHERE a = 2");
    assert_eq!(r.rows()[0][3].as_deref(), Some("ALL"));
}


#[test]
fn databases_users_and_grants_over_the_wire() {
    let addr = boot();
    let mut root = Client::connect(addr, "root", "");
    root.query("CREATE DATABASE wdb");
    assert_eq!(root.query("CREATE DATABASE wdb").err().0, 1007);
    root.query("CREATE DATABASE IF NOT EXISTS wdb");
    root.query("CREATE TABLE wdb.t (id INT PRIMARY KEY, v VARCHAR(8))");
    root.query("INSERT INTO wdb.t VALUES (1, 'app')");
    root.query("CREATE TABLE yasql.other (a INT)");
    assert_eq!(root.query("CREATE TABLE nodb.t (a INT)").err().0, 1049);
    let r = root.query("SHOW DATABASES");
    assert!(r.rows().iter().any(|row| row[0].as_deref() == Some("wdb")));
    assert!(r.rows().iter().any(|row| row[0].as_deref() == Some("information_schema")));

    root.query("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'");
    assert_eq!(
        root.query("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'")
            .err()
            .0,
        1396
    );
    root.query("CREATE USER IF NOT EXISTS 'alice'@'localhost' IDENTIFIED BY 'pw123'");
    root.query("GRANT SELECT ON wdb.* TO 'alice'@'localhost'");

    assert_eq!(
        auth_error(addr, "alice", "wrong", None).map(|(c, _)| c),
        Some(1045)
    );
    assert_eq!(
        auth_error(addr, "alice", "pw123", Some("missing_db")).map(|(c, _)| c),
        Some(1049)
    );
    let mut alice = Client::connect_with(addr, "alice", "pw123", Some("wdb"), 0);
    let r = alice.query("SELECT v FROM t");
    assert_eq!(r.rows(), &vec![vec![Some("app".to_string())]]);
    assert_eq!(alice.query("INSERT INTO t VALUES (2, 'no')").err().0, 1142);
    assert_eq!(alice.query("USE yasql").err().0, 1044);
    let r = alice.query("SHOW DATABASES");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("information_schema".to_string())],
            vec![Some("wdb".to_string())],
        ]
    );
    let r = alice.query("SHOW GRANTS");
    assert!(r.rows()[0][0]
        .as_deref()
        .unwrap()
        .contains("GRANT SELECT ON `wdb`.* TO 'alice'@'localhost'"));

    root.query("GRANT ALL ON wdb.* TO 'alice'@'localhost'");
    alice.query("CREATE TABLE t2 (a INT)");
    alice.query("INSERT INTO t2 VALUES (1)");
    let r = alice.query("SELECT a FROM t2");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string())]]);
    alice.query("DROP TABLE t2");
    assert_eq!(alice.query("CREATE USER 'x' IDENTIFIED BY 'y'").err().0, 1227);
    assert_eq!(alice.query("GRANT SELECT ON wdb.* TO 'root'").err().0, 1227);
    assert_eq!(alice.query("CREATE DATABASE denied_db").err().0, 1044);
    root.query("REVOKE INSERT ON wdb.* FROM 'alice'@'localhost'");
    assert_eq!(alice.query("INSERT INTO t VALUES (3, 'no')").err().0, 1142);

    root.query("CREATE USER 'bob' IDENTIFIED BY 'pw2'");
    assert_eq!(
        auth_error(addr, "bob", "wrong", None).map(|(c, _)| c),
        Some(1045)
    );
    let mut bob = Client::connect(addr, "bob", "pw2");
    let r = bob.query("SHOW GRANTS");
    assert!(r.rows()[0][0]
        .as_deref()
        .unwrap()
        .contains("GRANT USAGE ON *.* TO 'bob'@'%'"));
    let r = bob.query("SHOW DATABASES");
    assert_eq!(r.rows(), &vec![vec![Some("information_schema".to_string())]]);
    assert_eq!(bob.query("SELECT v FROM wdb.t").err().0, 1142);
    root.query("GRANT SELECT ON *.* TO 'bob'@'%'");
    let r = bob.query("SELECT v FROM wdb.t");
    assert_eq!(r.rows(), &vec![vec![Some("app".to_string())]]);
    assert_eq!(bob.query("INSERT INTO wdb.t VALUES (4, 'no')").err().0, 1142);
    root.query("REVOKE SELECT ON *.* FROM 'bob'@'%'");
    assert_eq!(bob.query("SELECT v FROM wdb.t").err().0, 1142);

    let r = root.query("SHOW GRANTS");
    assert!(r.rows()[0][0]
        .as_deref()
        .unwrap()
        .contains("GRANT ALL PRIVILEGES ON *.* TO 'root'@'localhost' WITH GRANT OPTION"));
    let r = root.query("SHOW GRANTS FOR 'alice'@'localhost'");
    assert!(r.rows().iter().any(|row| row[0]
        .as_deref()
        .unwrap()
        .contains("ON `wdb`.* TO 'alice'@'localhost'")));
    assert!(r.rows().iter().any(|row| row[0]
        .as_deref()
        .unwrap()
        .contains("SELECT")));

    root.query("DROP USER 'bob'@'%'");
    assert_eq!(
        auth_error(addr, "bob", "pw2", None).map(|(c, _)| c),
        Some(1045)
    );
    assert_eq!(root.query("DROP USER 'bob'@'%'").err().0, 1396);
    root.query("DROP USER IF EXISTS 'bob'@'%'");

    root.query("DROP DATABASE wdb");
    assert_eq!(alice.query("SELECT v FROM t").err().0, 1146);
    assert_eq!(root.query("USE wdb").err().0, 1049);
    assert_eq!(root.query("DROP DATABASE wdb").err().0, 1008);
    root.query("DROP DATABASE IF EXISTS wdb");
    root.query("DROP USER 'alice'@'localhost'");
}


#[test]
fn isolation_levels_locks_and_deadlock_over_the_wire() {
    let addr = boot();
    let mut root = Client::connect(addr, "root", "");
    root.query("CREATE TABLE il (id INT PRIMARY KEY, v INT)");
    root.query("INSERT INTO il VALUES (1, 10), (2, 20)");

    // Isolation variable and SET forms
    let r = root.query("SELECT @@transaction_isolation");
    assert_eq!(r.rows()[0][0].as_deref(), Some("REPEATABLE-READ"));
    root.query("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED");
    let r = root.query("SELECT @@transaction_isolation");
    assert_eq!(r.rows()[0][0].as_deref(), Some("READ-COMMITTED"));
    root.query("SET GLOBAL TRANSACTION ISOLATION LEVEL SERIALIZABLE");
    let mut global_conn = Client::connect(addr, "root", "");
    let r = global_conn.query("SELECT @@transaction_isolation");
    assert_eq!(r.rows()[0][0].as_deref(), Some("SERIALIZABLE"));
    let r = root.query("SELECT @@transaction_isolation");
    assert_eq!(r.rows()[0][0].as_deref(), Some("READ-COMMITTED"));
    global_conn.query("SET GLOBAL TRANSACTION ISOLATION LEVEL REPEATABLE READ");

    // READ UNCOMMITTED dirty read and rollback
    let mut a = Client::connect(addr, "root", "");
    let mut ru = Client::connect(addr, "root", "");
    let mut rr = Client::connect(addr, "root", "");
    ru.query("SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED");
    a.query("BEGIN");
    a.query("UPDATE il SET v = 111 WHERE id = 1");
    let r = ru.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("111".to_string())]]);
    let r = rr.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);
    a.query("ROLLBACK");
    let r = ru.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);

    // READ COMMITTED non-repeatable read vs REPEATABLE READ snapshot
    let mut rc = Client::connect(addr, "root", "");
    rc.query("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED");
    rc.query("BEGIN");
    let r = rc.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);
    root.query("UPDATE il SET v = 30 WHERE id = 1");
    let r = rc.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("30".to_string())]]);
    rc.query("COMMIT");
    rr.query("BEGIN");
    let r = rr.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("30".to_string())]]);
    root.query("UPDATE il SET v = 40 WHERE id = 1");
    let r = rr.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("30".to_string())]]);
    rr.query("COMMIT");

    // FOR UPDATE wait timeout 1205, release on commit
    let mut la = Client::connect(addr, "root", "");
    let mut lb = Client::connect(addr, "root", "");
    lb.query("SET SESSION innodb_lock_wait_timeout = 0");
    la.query("BEGIN");
    la.query("SELECT v FROM il WHERE id = 1 FOR UPDATE");
    lb.query("BEGIN");
    assert_eq!(
        lb.query("SELECT v FROM il WHERE id = 1 FOR UPDATE").err().0,
        1205
    );
    assert_eq!(lb.query("UPDATE il SET v = 5 WHERE id = 1").err().0, 1205);
    la.query("COMMIT");
    lb.query("SELECT v FROM il WHERE id = 1 FOR UPDATE");
    lb.query("UPDATE il SET v = 55 WHERE id = 1");
    lb.query("COMMIT");
    let r = root.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("55".to_string())]]);

    // FOR SHARE compatible shared locks block writers
    let mut sa = Client::connect(addr, "root", "");
    let mut sb = Client::connect(addr, "root", "");
    sb.query("SET SESSION innodb_lock_wait_timeout = 0");
    sa.query("BEGIN");
    sa.query("SELECT v FROM il WHERE id = 1 FOR SHARE");
    sb.query("BEGIN");
    sb.query("SELECT v FROM il WHERE id = 1 FOR SHARE");
    assert_eq!(sb.query("UPDATE il SET v = 1 WHERE id = 1").err().0, 1205);
    sa.query("COMMIT");
    sb.query("UPDATE il SET v = 56 WHERE id = 1");
    sb.query("COMMIT");
    let r = root.query("SELECT v FROM il WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("56".to_string())]]);

    // SERIALIZABLE table lock blocks concurrent insert
    let mut ser = Client::connect(addr, "root", "");
    let mut wi = Client::connect(addr, "root", "");
    ser.query("SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE");
    wi.query("SET SESSION innodb_lock_wait_timeout = 0");
    ser.query("BEGIN");
    ser.query("SELECT COUNT(*) FROM il");
    wi.query("BEGIN");
    assert_eq!(
        wi.query("INSERT INTO il VALUES (3, 3)").err().0,
        1205
    );
    ser.query("COMMIT");
    wi.query("INSERT INTO il VALUES (3, 3)");
    wi.query("COMMIT");

    // Deadlock with two connections: one gets 1213/40001 and rolls back
    let (ready_a_tx, ready_a_rx) = std::sync::mpsc::channel();
    let (ready_b_tx, ready_b_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (go_a_tx, go_a_rx) = std::sync::mpsc::channel::<()>();
    let (res_tx, res_rx) = std::sync::mpsc::channel::<Option<(u16, String)>>();
    let tx_a = res_tx.clone();
    let ha = thread::spawn(move || {
        let mut da = Client::connect(addr, "root", "");
        da.query("BEGIN");
        da.query("SELECT v FROM il WHERE id = 1 FOR UPDATE");
        ready_a_tx.send(()).unwrap();
        let _ = go_a_rx.recv();
        let r = da.query("SELECT v FROM il WHERE id = 2 FOR UPDATE");
        let err = match r {
            Resp::Err { code, state, .. } => Some((code, state)),
            _ => None,
        };
        da.query("COMMIT");
        tx_a.send(err).unwrap();
    });
    let tx_b = res_tx.clone();
    let hb = thread::spawn(move || {
        let mut db = Client::connect(addr, "root", "");
        db.query("BEGIN");
        db.query("SELECT v FROM il WHERE id = 2 FOR UPDATE");
        ready_b_tx.send(()).unwrap();
        let _ = go_rx.recv();
        thread::sleep(std::time::Duration::from_millis(50));
        let r = db.query("SELECT v FROM il WHERE id = 1 FOR UPDATE");
        let err = match r {
            Resp::Err { code, state, .. } => Some((code, state)),
            _ => None,
        };
        let _ = db.query("ROLLBACK");
        tx_b.send(err).unwrap();
    });
    ready_a_rx.recv().unwrap();
    ready_b_rx.recv().unwrap();
    go_tx.send(()).unwrap();
    go_a_tx.send(()).unwrap();
    ha.join().unwrap();
    hb.join().unwrap();
    let ea = res_rx.recv().unwrap();
    let eb = res_rx.recv().unwrap();
    let deadlocks = [&ea, &eb]
        .iter()
        .filter(|e| matches!(e, Some((1213, st)) if st == "40001"))
        .count();
    assert_eq!(deadlocks, 1, "expected one deadlock victim: {:?} {:?}", ea, eb);
    let mut after = Client::connect(addr, "root", "");
    after.query("SET SESSION innodb_lock_wait_timeout = 0");
    after.query("BEGIN");
    after.query("SELECT v FROM il WHERE id = 1 FOR UPDATE");
    after.query("SELECT v FROM il WHERE id = 2 FOR UPDATE");
    after.query("ROLLBACK");

    // Concurrent SELECT FOR UPDATE increments are serialised without loss
    root.query("CREATE TABLE wi_ctr (id INT PRIMARY KEY, n INT)");
    root.query("INSERT INTO wi_ctr VALUES (1, 0)");
    let mut hs = Vec::new();
    for i in 0..2 {
        hs.push(thread::spawn(move || {
            let mut c = Client::connect(addr, "root", "");
            for _ in 0..5 {
                c.query("BEGIN");
                c.query("SELECT n FROM wi_ctr WHERE id = 1 FOR UPDATE");
                c.query("UPDATE wi_ctr SET n = n + 1 WHERE id = 1");
                c.query("COMMIT");
            }
            let _ = i;
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let r = root.query("SELECT n FROM wi_ctr WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("10".to_string())]]);
}

#[test]
fn large_result_set_is_split_into_valid_packets() {
    // 500 rows is well under MAX_PACKET_SIZE, but it proves row framing works
    // across many packets in both directions.
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE big (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(64))");
    let mut values = Vec::new();
    for i in 1..=500 {
        values.push(format!("({}, 'value-{}')", i, i));
    }
    c.query(&format!(
        "INSERT INTO big (id, v) VALUES {}",
        values.join(",")
    ));
    let r = c.query("SELECT id, v FROM big ORDER BY id");
    assert_eq!(r.rows().len(), 500);
    assert_eq!(r.rows()[499][0].as_deref(), Some("500"));
    assert_eq!(r.rows()[499][1].as_deref(), Some("value-500"));
}


#[test]
fn set_operation_types_and_show_tables_from_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE DATABASE d1");
    c.query("CREATE DATABASE d2");
    c.query("CREATE TABLE d1.a (x INT)");
    c.query("CREATE TABLE d2.b (x INT)");

    let r = c.query("SHOW TABLES FROM d1");
    assert_eq!(r.cols()[0].0, "Tables_in_d1");
    assert_eq!(r.rows(), &vec![vec![Some("a".to_string())]]);
    let r = c.query("SHOW FULL TABLES IN d2");
    assert_eq!(r.cols()[0].0, "Tables_in_d2");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("b".to_string()), Some("BASE TABLE".to_string())]]
    );
    let (code, _) = c.query("SHOW TABLES FROM missing_db").err();
    assert_eq!(code, 1049);

    let r = c.query("SELECT 1 AS x UNION SELECT 1.0 AS x");
    assert_eq!(r.rows().len(), 1, "numeric/decimal union must unify types");
    let r = c.query("SELECT 1 AS x UNION SELECT '1' AS x");
    assert_eq!(r.rows().len(), 1, "numeric/string union must unify types");
    assert_eq!(r.rows()[0][0].as_deref(), Some("1"));
    let r = c.query("SELECT 1 AS x UNION ALL SELECT 1.0 AS x");
    assert_eq!(r.rows().len(), 2);

    let r = c.query("(SELECT 1 AS x LIMIT 0) UNION SELECT 2 AS x");
    assert_eq!(r.rows(), &vec![vec![Some("2".to_string())]]);
    c.query("CREATE TABLE p (id INT)");
    c.query("INSERT INTO p VALUES (1),(2),(3),(4),(5)");
    let r = c.query(
        "(SELECT id FROM p ORDER BY id DESC LIMIT 1) UNION (SELECT id FROM p ORDER BY id ASC LIMIT 1)",
    );
    let mut ids: Vec<i64> = r.rows().iter().map(|r| r[0].as_ref().unwrap().parse().unwrap()).collect();
    ids.sort();
    assert_eq!(ids, vec![1, 5]);
    let r = c.query(
        "(SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1) UNION SELECT 3 AS x",
    );
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string())]]);
    let r = c.query("SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string())]]);
}


#[test]
fn go_mysql_server_compat_fixes_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE compat (id INT PRIMARY KEY, flag BOOLEAN, day DATE, ts DATETIME)");
    c.query("INSERT INTO compat VALUES (1, TRUE, '2020-01-02T03:04:05Z', '2020-01-02T03:04:05Z')");
    let r = c.query("SELECT flag, day, ts FROM compat");
    assert_eq!(r.rows()[0][0].as_deref(), Some("1"));
    assert_eq!(r.rows()[0][1].as_deref(), Some("2020-01-02"));
    assert_eq!(r.rows()[0][2].as_deref(), Some("2020-01-02 03:04:05"));
    let r = c.query("SELECT 9 FROM DUAL");
    assert_eq!(r.rows(), &vec![vec![Some("9".to_string())]]);
    let r = c.query("SELECT IF(1, 'a', 'b'), LOCATE('b','abc'), TO_BASE64('abc'), CAST(20200101 AS DATE)");
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("a".to_string()),
            Some("2".to_string()),
            Some("YWJj".to_string()),
            Some("2020-01-01".to_string()),
        ]]
    );
    c.query("CREATE TABLE fkp (id INT PRIMARY KEY, a INT, b INT)");
    c.query("CREATE INDEX idx_ab ON fkp (a,b)");
    c.query("CREATE TABLE fkc (id INT PRIMARY KEY, a INT, b INT, FOREIGN KEY (a,b) REFERENCES fkp(a,b))");
    c.query("INSERT INTO fkp VALUES (1, 2, 3)");
    c.query("INSERT INTO fkc VALUES (1, 2, 3)");
    let (code, _) = c.query("INSERT INTO fkc VALUES (2, 2, 9)").err();
    assert_eq!(code, 1452);
}


#[test]
fn gms_round14_system_variables_and_window_errors_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("SET @@auto_increment_increment = 100, sql_select_limit = 1");
    let r = c.query("SELECT @@auto_increment_increment, @@sql_select_limit");
    assert_eq!(r.rows(), &vec![vec![Some("100".into()), Some("1".into())]]);
    c.query("SET NAMES 'utf8mb3'");
    let r = c.query("SELECT @@character_set_client, @@character_set_connection, @@character_set_results");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("utf8mb3".into()), Some("utf8mb3".into()), Some("utf8mb3".into())]]
    );
    let (code, _) = c.query("SET @@does_not_exist = 1").err();
    assert_eq!(code, 1193);
    let (code, msg) = c.query("SELECT COUNT(DISTINCT v) OVER () FROM (SELECT 1 AS v) t").err();
    assert_eq!(code, 1235);
    assert!(msg.contains("This version of MySQL doesn't yet support"));
    let (code, _) = c.query("SET GLOBAL core_file = true").err();
    assert_eq!(code, 1238);
    c.query("CREATE TABLE wt (i INT)");
    c.query("INSERT INTO wt VALUES (1),(2)");
    let (code, _) = c.query("SELECT ntile(0) OVER () FROM wt").err();
    assert_eq!(code, 1210);
    let r = c.query("SELECT COUNT(CAST(18446744073709551615 AS UNSIGNED))");
    assert_eq!(r.rows(), &vec![vec![Some("1".into())]]);
    c.query("SET default_storage_engine=InnoDB");
    c.query("SET SQL_QUOTE_SHOW_CREATE=1");
    c.query("/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */");
    let r = c.query("SELECT @@default_storage_engine");
    assert_eq!(r.rows(), &vec![vec![Some("InnoDB".into())]]);
    c.query("/*M!999999 enable the sandbox mode */");
    c.query("/*M!100100 SET @@MAX_STATEMENT_TIME=1.23456 */");
    let r = c.query("SELECT @@MAX_STATEMENT_TIME");
    assert_eq!(r.rows(), &vec![vec![Some("1.23456".into())]]);
}

#[test]
fn gms_round15_auditor_regressions_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("SET @@lock_warnings = 0");
    let r = c.query("SELECT IF(CAST(1 AS BINARY), 'true', 'false'), HEX(CAST(X'9876543210' AS BINARY))");
    assert_eq!(r.rows()[0][0].as_deref(), Some("true"));
    assert_eq!(r.rows()[0][1].as_deref(), Some("9876543210"));
    let r = c.query("SELECT CAST('2020-01-01 12:34:56.1 abc' AS DATETIME), DATE('1-2-3')");
    assert_eq!(r.rows()[0][0].as_deref(), Some("2020-01-01 12:34:56"));
    assert_eq!(r.rows()[0][1].as_deref(), Some("0001-02-03"));
    c.query("CREATE TABLE wen (y YEAR, e ENUM('x','y'), s SET('x','y'))");
    c.query("INSERT INTO wen VALUES (TRUE,TRUE,TRUE),(FALSE,TRUE,FALSE)");
    let r = c.query("SELECT CAST(y AS CHAR), CAST(e AS CHAR), CAST(s AS CHAR) FROM wen ORDER BY y");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("0".into()), Some("x".into()), Some("".into())],
            vec![Some("2001".into()), Some("x".into()), Some("x".into())],
        ]
    );
    c.query("CREATE TABLE wa (a INT)");
    c.query("INSERT INTO wa VALUES (1),(2),(3)");
    let r = c.query("SELECT ANY_VALUE(a) FROM wa");
    assert_eq!(r.rows().len(), 3);
    let r = c.query("SELECT ANY_VALUE(a), COUNT(*) FROM wa");
    assert_eq!(r.rows(), &vec![vec![Some("1".into()), Some("3".into())]]);
    let r = c.query("SELECT MOD(5,2)");
    assert_eq!(r.rows(), &vec![vec![Some("1".into())]]);
    c.query("CREATE DATABASE d1");
    c.query("CREATE DATABASE d2");
    c.query("CREATE TABLE d1.same (a INT)");
    c.query("CREATE TABLE d2.same (b INT)");
    c.query("INSERT INTO d1.same VALUES (7)");
    c.query("INSERT INTO d2.same VALUES (7)");
    let r = c.query("SELECT d1.same.a, d2.same.b FROM d1.same JOIN d2.same ON d1.same.a = d2.same.b");
    assert_eq!(r.rows(), &vec![vec![Some("7".into()), Some("7".into())]]);
    let (code, _) = c.query("SELECT i FROM wa JOIN wa").err();
    assert_eq!(code, 1052);
    let (code, _) = c.query("SELECT * FROM wa JOIN wa").err();
    assert_eq!(code, 1066);
    c.query("CREATE TABLE wt (id INT PRIMARY KEY, v INT)");
    c.query("INSERT INTO wt VALUES (1,10),(2,20)");
    let (code, _) = c.query(
        "SELECT id,v FROM wt WHERE id=1 UNION ALL SELECT id,v FROM wt WHERE id=2 ORDER BY ROW_NUMBER() OVER (ORDER BY id)",
    ).err();
    assert_eq!(code, 1221);
    let (code, _) = c.query("CREATE TABLE tp (v VARCHAR(100)); CREATE TABLE tc (v VARCHAR(100), FOREIGN KEY (v) REFERENCES tp(v))").err();
    assert!(code == 1064 || code == 1822);

    // Binary-protocol prepared LIMIT / OFFSET with parameters.
    c.query("CREATE TABLE wlimit (id INT PRIMARY KEY)");
    c.query("INSERT INTO wlimit VALUES (1),(2),(3),(4)");
    let (id, nparams, _) = c.prepare("SELECT id FROM wlimit ORDER BY id LIMIT ? OFFSET ?");
    assert_eq!(nparams, 2);
    let r = c.execute(id, &[Param::Int(2), Param::Int(1)]);
    assert_eq!(
        r.rows(),
        &vec![vec![Some("2".to_string())], vec![Some("3".to_string())]]
    );
    let (id, nparams, _) = c.prepare("SELECT id FROM wlimit ORDER BY id LIMIT ?, ?");
    assert_eq!(nparams, 2);
    let r = c.execute(id, &[Param::Int(2), Param::Int(1)]);
    assert_eq!(r.rows(), &vec![vec![Some("3".to_string())]]);

    #[cfg(feature = "error-analysis")]
    {
        yasql::error_analysis::reset();
        let (code, _) = c.query("SELECT * FROM ea_missing_table").err();
        assert_eq!(code, 1146);
        let r = c.query("SHOW STATUS");
        let rows = r.rows();
        let get = |name: &str| {
            rows.iter()
                .find(|row| row.first().and_then(|v| v.as_deref()) == Some(name))
                .and_then(|row| row.get(1))
                .and_then(|v| v.as_deref())
        };
        assert_eq!(get("Error_analysis_enabled"), Some("ON"));
        assert_eq!(get("Error_code_1146"), Some("1"));
        assert!(get("Error_total").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) >= 1);
        assert!(yasql::error_analysis::snapshot_json().contains("ea_missing_table"));
    }
    #[cfg(not(feature = "error-analysis"))]
    {
        let r = c.query("SHOW STATUS");
        assert!(!r.rows().iter().any(|row| {
            row.first()
                .and_then(|v| v.as_deref())
                .map(|n| n.starts_with("Error_"))
                .unwrap_or(false)
        }));
    }
}

#[test]
fn gorm_orm_compat_over_the_wire() {
    let addr = boot();
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE orm_pets (id INT PRIMARY KEY AUTO_INCREMENT, uid INT, name VARCHAR(16), deleted_at DATETIME)");
    c.query("INSERT INTO orm_pets (uid, name) VALUES (1, 'a'), (1, 'b'), (2, 'c')");

    // Prepared SELECT over a derived table with a window alias (GORM
    // LimitPerRecord preloads) must report metadata and execute.
    let (stmt, nparams, cols) = c.prepare(
        "SELECT * FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY uid ORDER BY id DESC) AS rn FROM orm_pets WHERE uid = ?) t WHERE rn <= ?",
    );
    assert_eq!(nparams, 2);
    assert_eq!(cols.last().map(|c| c.0.as_str()), Some("rn"));
    let r = c.execute(stmt, &[Param::Int(1), Param::Int(1)]);
    assert_eq!(r.rows().len(), 1);
    assert_eq!(r.rows()[0][2].as_deref(), Some("b"));
    assert_eq!(r.rows()[0][4].as_deref(), Some("1"));
    c.close_stmt(stmt);

    // Prepared SET @user_var := ? (GORM single-connection helper).
    let (sid, sn, _) = c.prepare("SET @orm_name := ?");
    assert_eq!(sn, 1);
    c.execute(sid, &[Param::Str("gorm".to_string())]);
    c.close_stmt(sid);
    let r = c.query("SELECT @orm_name");
    assert_eq!(r.rows(), &vec![vec![Some("gorm".to_string())]]);

    // SAVEPOINT / ROLLBACK TO SAVEPOINT semantics.
    c.query("CREATE TABLE orm_sp (id INT PRIMARY KEY)");
    c.query("BEGIN");
    c.query("INSERT INTO orm_sp VALUES (1)");
    c.query("SAVEPOINT s1");
    c.query("INSERT INTO orm_sp VALUES (2)");
    c.query("ROLLBACK TO SAVEPOINT s1");
    c.query("INSERT INTO orm_sp VALUES (3)");
    c.query("COMMIT");
    let r = c.query("SELECT id FROM orm_sp ORDER BY id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("1".to_string())],
            vec![Some("3".to_string())]
        ]
    );

    // go-sql-driver/mysql metadata, changed-rows, read-only and CALL SIGNAL.
    c.query("CREATE TABLE gd_meta (tiny TINYINT(1) NOT NULL, b BIT(8), dt DATETIME(6), tm TIME(6), y YEAR NOT NULL)");
    c.query("INSERT INTO gd_meta VALUES (1, 0x42, '2011-11-20 21:27:37.123456', '-838:59:58.999999', 2006)");
    let r = c.query("SELECT tiny, b, dt, tm, y FROM gd_meta");
    assert_eq!(r.cols()[0].1, MYSQL_TYPE_TINY);
    assert_eq!(r.cols()[1].1, MYSQL_TYPE_BIT);
    assert_eq!(r.cols()[2].1, MYSQL_TYPE_DATETIME);
    assert_eq!(r.cols()[3].1, MYSQL_TYPE_TIME);
    assert_eq!(r.cols()[4].1, MYSQL_TYPE_YEAR);
    assert_eq!(
        r.rows(),
        &vec![vec![
            Some("1".to_string()),
            Some("B".to_string()),
            Some("2011-11-20 21:27:37.123456".to_string()),
            Some("-838:59:58.999999".to_string()),
            Some("2006".to_string()),
        ]]
    );

    c.query("CREATE TABLE gd_aff (id INT PRIMARY KEY, v INT)");
    c.query("INSERT INTO gd_aff VALUES (1, 0), (2, 0)");
    assert_eq!(c.query("UPDATE gd_aff SET v = 0 WHERE id = 1").ok().0, 0);
    assert_eq!(c.query("UPDATE gd_aff SET v = 1 WHERE id = 1").ok().0, 1);

    c.query("SET SESSION TRANSACTION READ ONLY");
    assert_eq!(c.query("CREATE TABLE gd_ro (id INT)").err().0, 1792);
    c.query("SET SESSION TRANSACTION READ WRITE");

    c.query("CREATE PROCEDURE gd_sig() BEGIN SELECT 42; SIGNAL SQLSTATE '45001' SET MESSAGE_TEXT = 'boom', MYSQL_ERRNO = 45001; END");
    let responses = c.query_all("CALL gd_sig()");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0].rows(), &vec![vec![Some("42".to_string())]]);
    assert_eq!(responses[1].err().0, 45001);
    c.query("DROP PROCEDURE gd_sig");
}

#[test]
fn next_key_gap_savepoint_and_rr_views_over_the_wire() {
    let addr = boot();
    let mut a = Client::connect(addr, "root", "");
    let mut b = Client::connect(addr, "root", "");
    a.query("CREATE TABLE wgap (id INT PRIMARY KEY, k INT, v INT, KEY idx_k (k))");
    a.query("INSERT INTO wgap VALUES (1, 10, 1), (2, 10, 2), (3, 20, 3)");
    b.query("SET SESSION innodb_lock_wait_timeout = 0");

    // Secondary index equality/range gap locks block phantom inserts.
    a.query("BEGIN");
    a.query("SELECT * FROM wgap WHERE k = 10 FOR UPDATE");
    b.query("BEGIN");
    assert_eq!(b.query("INSERT INTO wgap VALUES (4, 10, 99)").err().0, 1205);
    b.query("ROLLBACK");
    a.query("ROLLBACK");

    a.query("BEGIN");
    a.query("SELECT * FROM wgap WHERE k BETWEEN 10 AND 15 FOR UPDATE");
    b.query("BEGIN");
    assert_eq!(b.query("INSERT INTO wgap VALUES (5, 12, 99)").err().0, 1205);
    b.query("ROLLBACK");
    a.query("ROLLBACK");

    // SAVEPOINT rollback restores a share lock after an X upgrade.
    a.query("BEGIN");
    a.query("SELECT * FROM wgap WHERE id = 1 FOR SHARE");
    a.query("SAVEPOINT sp_up");
    a.query("SELECT * FROM wgap WHERE id = 1 FOR UPDATE");
    b.query("BEGIN");
    assert_eq!(b.query("SELECT * FROM wgap WHERE id = 1 FOR SHARE").err().0, 1205);
    b.query("ROLLBACK");
    a.query("ROLLBACK TO SAVEPOINT sp_up");
    b.query("BEGIN");
    assert!(matches!(b.query("SELECT * FROM wgap WHERE id = 1 FOR SHARE"), Resp::Rows { .. }));
    assert_eq!(b.query("SELECT * FROM wgap WHERE id = 1 FOR UPDATE").err().0, 1205);
    b.query("ROLLBACK");
    a.query("ROLLBACK");

    // RR locking read is current-read but plain reads keep old snapshot.
    a.query("BEGIN");
    let r = a.query("SELECT v FROM wgap WHERE id = 1");
    assert_eq!(r.rows()[0][0].as_deref(), Some("1"));
    b.query("UPDATE wgap SET v = 20 WHERE id = 1").ok();
    let r = a.query("SELECT v FROM wgap WHERE id = 1 FOR UPDATE");
    assert_eq!(r.rows()[0][0].as_deref(), Some("20"));
    let r = a.query("SELECT v FROM wgap WHERE id = 1");
    assert_eq!(r.rows()[0][0].as_deref(), Some("1"));
    a.query("COMMIT");

    // Savepoint-pinned read view keeps the old version after locking read.
    b.query("UPDATE wgap SET v = 30 WHERE id = 1").ok();
    a.query("BEGIN");
    let r = a.query("SELECT v FROM wgap WHERE id = 1");
    assert_eq!(r.rows()[0][0].as_deref(), Some("30"));
    b.query("UPDATE wgap SET v = 40 WHERE id = 1").ok();
    a.query("SAVEPOINT sp_gc");
    let r = a.query("SELECT v FROM wgap WHERE id = 1 FOR UPDATE");
    assert_eq!(r.rows()[0][0].as_deref(), Some("40"));
    a.query("ROLLBACK TO SAVEPOINT sp_gc");
    let r = a.query("SELECT id, v FROM wgap WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string()), Some("30".to_string())]]);
    a.query("COMMIT");

    // RR DML current reads must not advance the plain SELECT snapshot, and
    // range UPDATE/DELETE must include rows committed after the snapshot.
    a.query("CREATE TABLE wdml (id INT PRIMARY KEY, k INT, v INT)");
    a.query("INSERT INTO wdml VALUES (1, 10, 1), (2, 20, 10)");
    a.query("BEGIN");
    assert_eq!(a.query("SELECT v FROM wdml WHERE id = 2").rows()[0][0].as_deref(), Some("10"));
    b.query("UPDATE wdml SET v = 20 WHERE id = 2").ok();
    a.query("UPDATE wdml SET v = 99 WHERE id = 1");
    assert_eq!(a.query("SELECT v FROM wdml WHERE id = 2").rows()[0][0].as_deref(), Some("10"));
    assert_eq!(a.query("SELECT v FROM wdml WHERE id = 1").rows()[0][0].as_deref(), Some("99"));
    a.query("COMMIT");
    assert_eq!(b.query("SELECT v FROM wdml WHERE id = 2").rows()[0][0].as_deref(), Some("20"));

    a.query("BEGIN");
    b.query("INSERT INTO wdml VALUES (3, 15, 3)").ok();
    a.query("UPDATE wdml SET v = 77 WHERE k BETWEEN 10 AND 20");
    a.query("COMMIT");
    let r = b.query("SELECT v FROM wdml ORDER BY id");
    assert_eq!(r.rows(), &vec![
        vec![Some("77".to_string())],
        vec![Some("77".to_string())],
        vec![Some("77".to_string())],
    ]);

    a.query("CREATE TABLE wdml2 (id INT PRIMARY KEY, v INT)");
    a.query("INSERT INTO wdml2 VALUES (1, 1), (10, 10)");
    a.query("BEGIN");
    b.query("INSERT INTO wdml2 VALUES (5, 5)").ok();
    a.query("DELETE FROM wdml2 WHERE id BETWEEN 1 AND 10");
    a.query("COMMIT");
    assert_eq!(b.query("SELECT COUNT(*) FROM wdml2").rows(), &vec![vec![Some("0".to_string())]]);

    a.query("CREATE TABLE wnopk (a INT, b INT)");
    a.query("INSERT INTO wnopk VALUES (1, 1)");
    a.query("BEGIN");
    a.query("SELECT * FROM wnopk WHERE a = 1 FOR UPDATE");
    b.query("BEGIN");
    assert_eq!(b.query("INSERT INTO wnopk VALUES (1, 2)").err().0, 1205);
    b.query("ROLLBACK");
    a.query("ROLLBACK");
    b.query("BEGIN");
    assert!(b.query("INSERT INTO wnopk VALUES (1, 2)").ok().0 == 1);
    b.query("COMMIT");
}

#[test]
fn fast_wal_engine_fast_insert_select_increment_wire() {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wire-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let server = start(&Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        storage: yasql::storage::StorageKind::FastWal,
        data_dir: Some(dir.to_string_lossy().into_owned()),
        ..Config::default()
    })
    .expect("start fast server");
    let addr = server.addr;
    // keep the accept loop alive for the duration of the test process
    std::mem::forget(server);
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE fload (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))");
    c.query("CREATE INDEX idx_fload_w ON fload (w)");
    let (affected, insert_id) = c.query("INSERT INTO fload (w, v) VALUES (0, 'row-0')").ok();
    assert_eq!(affected, 1);
    assert_eq!(insert_id, 1);
    for i in 1..8 {
        c.query(&format!(
            "INSERT INTO fload (w, v) VALUES ({}, 'row-{}')",
            i % 2,
            i
        ));
    }
    let r = c.query("SELECT v FROM fload WHERE w = 0 ORDER BY id DESC LIMIT 3");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("row-6".to_string())],
            vec![Some("row-4".to_string())],
            vec![Some("row-2".to_string())],
        ]
    );
    let r = c.query("SELECT id, v FROM fload WHERE id = 2");
    assert_eq!(
        r.rows(),
        &vec![vec![Some("2".to_string()), Some("row-1".to_string())]]
    );
    c.query("CREATE TABLE fctr (id INT PRIMARY KEY, n INT)");
    c.query("INSERT INTO fctr VALUES (1, 0)");
    c.query("UPDATE fctr SET n = n + 1 WHERE id = 1");
    c.query("UPDATE fctr SET n = n + 1 WHERE id = 1");
    let r = c.query("SELECT n FROM fctr WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("2".to_string())]]);
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn fast_wal_schema_objects_transactions_constraints_wire() {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wire-objects-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let server = start(&Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        storage: yasql::storage::StorageKind::FastWal,
        data_dir: Some(dir.to_string_lossy().into_owned()),
        ..Config::default()
    })
    .expect("start fast server");
    let addr = server.addr;
    std::mem::forget(server);
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE ft (id INT PRIMARY KEY AUTO_INCREMENT, code VARCHAR(16) UNIQUE, n INT)");
    c.query("INSERT INTO ft (code, n) VALUES ('a', 1), ('b', 2)");
    let (code, _) = c.query("INSERT INTO ft (code, n) VALUES ('a', 9)").err();
    assert_eq!(code, 1062);
    c.query("CREATE VIEW fv AS SELECT id, code, n * 2 AS d FROM ft");
    let r = c.query("SELECT code, d FROM fv ORDER BY id");
    assert_eq!(
        r.rows(),
        &vec![
            vec![Some("a".to_string()), Some("2".to_string())],
            vec![Some("b".to_string()), Some("4".to_string())],
        ]
    );
    c.query("CREATE TABLE faudit (ev VARCHAR(8), tid INT)");
    c.query("CREATE TRIGGER ftr AFTER INSERT ON ft FOR EACH ROW INSERT INTO faudit VALUES ('ins', NEW.id)");
    c.query("INSERT INTO ft (code, n) VALUES ('c', 3)");
    let r = c.query("SELECT ev, tid FROM faudit");
    assert_eq!(r.rows(), &vec![vec![Some("ins".to_string()), Some("4".to_string())]]);
    c.query("CREATE PROCEDURE fp(OUT x INT) BEGIN SET x = 42; END");
    c.query("SET @x = 0");
    c.query("CALL fp(@x)");
    let r = c.query("SELECT @x");
    assert_eq!(r.rows(), &vec![vec![Some("42".to_string())]]);
    c.query("CREATE FUNCTION fdouble(n INT) RETURNS INT BEGIN RETURN n * 2; END");
    let r = c.query("SELECT fdouble(21)");
    assert_eq!(r.rows(), &vec![vec![Some("42".to_string())]]);

    c.query("BEGIN");
    c.query("INSERT INTO ft (code, n) VALUES ('rollback', 7)");
    c.query("ROLLBACK");
    let r = c.query("SELECT COUNT(*) FROM ft WHERE code = 'rollback'");
    assert_eq!(r.rows(), &vec![vec![Some("0".to_string())]]);
    c.query("BEGIN");
    c.query("INSERT INTO ft (code, n) VALUES ('committed', 8)");
    c.query("COMMIT");
    let r = c.query("SELECT n FROM ft WHERE code = 'committed'");
    assert_eq!(r.rows(), &vec![vec![Some("8".to_string())]]);
    c.query("UPDATE ft SET n = n + 1 WHERE code = 'committed'");
    let r = c.query("SELECT n FROM ft WHERE code = 'committed'");
    assert_eq!(r.rows(), &vec![vec![Some("9".to_string())]]);
    c.query("DELETE FROM ft WHERE code = 'committed'");
    let r = c.query("SELECT COUNT(*) FROM ft");
    assert_eq!(r.rows(), &vec![vec![Some("3".to_string())]]);

    c.query("CREATE TABLE fk_p (id INT PRIMARY KEY)");
    c.query("CREATE TABLE fk_c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES fk_p(id) ON DELETE CASCADE)");
    c.query("INSERT INTO fk_p VALUES (1)");
    c.query("INSERT INTO fk_c VALUES (10, 1)");
    let (code, _) = c.query("INSERT INTO fk_c VALUES (11, 99)").err();
    assert_eq!(code, 1452);
    c.query("DELETE FROM fk_p WHERE id = 1");
    let r = c.query("SELECT COUNT(*) FROM fk_c");
    assert_eq!(r.rows(), &vec![vec![Some("0".to_string())]]);
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn fast_wal_cross_database_use_cache_isolation_wire() {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wire-crossdb-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let server = start(&Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        storage: yasql::storage::StorageKind::FastWal,
        data_dir: Some(dir.to_string_lossy().into_owned()),
        ..Config::default()
    })
    .expect("start fast server");
    let addr = server.addr;
    std::mem::forget(server);
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE DATABASE a");
    c.query("CREATE DATABASE b");
    c.query("USE a");
    c.query("CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    c.query("INSERT INTO t VALUES (1, 111)");
    c.query("USE b");
    c.query("CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    c.query("INSERT INTO t VALUES (1, 222)");
    c.query("USE a");
    let r = c.query("SELECT v FROM t WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("111".to_string())]]);
    c.query("USE b");
    let r = c.query("SELECT v FROM t WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("222".to_string())]]);
    c.query("USE a");
    c.query("INSERT INTO t VALUES (2, 333)");
    c.query("USE b");
    let r = c.query("SELECT COUNT(*) FROM t");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string())]]);
    let r = c.query("SELECT v FROM t WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some("222".to_string())]]);
    c.query("USE a");
    let r = c.query("SELECT COUNT(*) FROM t");
    assert_eq!(r.rows(), &vec![vec![Some("2".to_string())]]);
    // COM_INIT_DB must isolate the cached plans too.
    assert_eq!(c.init_db("b").ok().0, 0);
    let r = c.query("SELECT COUNT(*) FROM t");
    assert_eq!(r.rows(), &vec![vec![Some("1".to_string())]]);
    c.query("INSERT INTO t VALUES (2, 444)");
    assert_eq!(c.init_db("a").ok().0, 0);
    let r = c.query("SELECT v FROM t WHERE id = 2");
    assert_eq!(r.rows(), &vec![vec![Some("333".to_string())]]);
    assert_eq!(c.init_db("b").ok().0, 0);
    let r = c.query("SELECT v FROM t WHERE id = 2");
    assert_eq!(r.rows(), &vec![vec![Some("444".to_string())]]);
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn fast_wal_parallel_ack_workers_concurrent_writers_and_readers_wire() {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wire-par-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let server = start(&Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        storage: yasql::storage::StorageKind::FastWal,
        data_dir: Some(dir.to_string_lossy().into_owned()),
        ..Config::default()
    })
    .expect("start fast server");
    let addr = server.addr;
    std::mem::forget(server);
    let mut root = Client::connect(addr, "root", "");
    root.query("CREATE TABLE pload (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))");
    root.query("CREATE INDEX idx_pload_w ON pload (w)");
    root.query("CREATE TABLE pctr (id INT PRIMARY KEY, n INT)");
    root.query("INSERT INTO pctr VALUES (1, 0)");
    let mut handles = Vec::new();
    for t in 0..4u32 {
        handles.push(thread::spawn(move || {
            let mut c = Client::connect(addr, "root", "");
            for i in 0..25u32 {
                if i % 10 == 9 {
                    c.query("UPDATE pctr SET n = n + 1 WHERE id = 1").ok();
                } else {
                    c.query(&format!(
                        "INSERT INTO pload (w, v) VALUES ({}, 'row-{}-{}')",
                        t % 2,
                        t,
                        i
                    ))
                    .ok();
                }
            }
        }));
    }
    for r in 0..2u32 {
        handles.push(thread::spawn(move || {
            let mut c = Client::connect(addr, "root", "");
            for i in 0..20u32 {
                if i % 5 == 0 {
                    let _ = c
                        .query(&format!(
                            "SELECT id, v FROM pload WHERE id = {}",
                            (i % 50) + 1
                        ))
                        .rows();
                } else {
                    let _ = c
                        .query(&format!(
                            "SELECT v FROM pload WHERE w = {} ORDER BY id DESC LIMIT 5",
                            r % 2
                        ))
                        .rows();
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let r = root.query("SELECT COUNT(*) FROM pload");
    assert_eq!(r.rows(), &vec![vec![Some((4 * 23).to_string())]]);
    let r = root.query("SELECT n FROM pctr WHERE id = 1");
    assert_eq!(r.rows(), &vec![vec![Some((4 * 2).to_string())]]);
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn fast_wal_pipelined_same_connection_responses_stay_fifo() {
    let dir = std::env::temp_dir().join(format!(
        "yasql-fast-wire-fifo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let server = start(&Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        storage: yasql::storage::StorageKind::FastWal,
        data_dir: Some(dir.to_string_lossy().into_owned()),
        ..Config::default()
    })
    .expect("start fast server");
    let addr = server.addr;
    std::mem::forget(server);
    let mut c = Client::connect(addr, "root", "");
    c.query("CREATE TABLE pipe (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
    for i in 0..60u64 {
        // Pipeline INSERT + SELECT without reading the INSERT response first.
        c.seq = 0;
        let mut p = vec![COM_QUERY];
        p.extend_from_slice(format!("INSERT INTO pipe (v) VALUES ({})", i).as_bytes());
        c.write_packet(&p);
        c.seq = 0;
        let mut p2 = vec![COM_QUERY];
        p2.extend_from_slice(format!("SELECT v FROM pipe WHERE id = {}", i + 1).as_bytes());
        c.write_packet(&p2);
        c.seq = 1;
        let first = c.read_resultset(false);
        let (affected, insert_id) = first.ok();
        assert_eq!(affected, 1);
        assert_eq!(insert_id, i + 1);
        c.seq = 1;
        let second = c.read_resultset(false);
        assert_eq!(second.rows(), &vec![vec![Some(i.to_string())]]);
    }
    let r = c.query("SELECT COUNT(*) FROM pipe");
    assert_eq!(r.rows(), &vec![vec![Some("60".to_string())]]);
    let _ = std::fs::remove_dir_all(&dir);
}
