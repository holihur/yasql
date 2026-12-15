//! Load generator: 8 writers + 16 readers by default, each doing N statements
//! over real MySQL-protocol connections (std only).
//!
//! Usage: cargo run --release --example loadgen -- [--port P] [--writers W]
//!        [--readers R] [--ops N]
//!
//! Prints one `loadgen ...` line per phase and a final `summary` line with
//! QPS and p50/p95/p99 latency. Exits non-zero if any statement failed.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

const HANDSHAKE_CAPS: u32 = 0x0000_0200 | 0x0000_8000 | 0x0008_0000; // 41 | secure | plugin auth

struct Conn {
    stream: TcpStream,
    seq: u8,
}

impl Conn {
    fn connect(host: &str, port: u16) -> std::io::Result<Conn> {
        let stream = TcpStream::connect((host, port))?;
        stream.set_nodelay(true).ok();
        let mut c = Conn { stream, seq: 0 };

        // server greeting
        let hs = c.read_packet()?;
        if hs.first() != Some(&0x0a) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not a MySQL handshake",
            ));
        }

        // minimal HandshakeResponse41 with an empty password
        let mut p = Vec::new();
        p.extend_from_slice(&HANDSHAKE_CAPS.to_le_bytes());
        p.extend_from_slice(&16_777_216u32.to_le_bytes());
        p.push(33); // utf8_general_ci
        p.extend_from_slice(&[0u8; 23]);
        p.extend_from_slice(b"root\0");
        p.push(0); // empty auth response
        p.extend_from_slice(b"mysql_native_password\0");
        c.seq = 1;
        c.write_packet(&p)?;
        let ok = c.read_packet()?;
        if ok.first() != Some(&0x00) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "login rejected",
            ));
        }
        Ok(c)
    }

    fn read_packet(&mut self) -> std::io::Result<Vec<u8>> {
        let mut hdr = [0u8; 4];
        self.stream.read_exact(&mut hdr)?;
        let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
        self.seq = hdr[3].wrapping_add(1);
        let mut buf = vec![0u8; len];
        self.stream.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn write_packet(&mut self, payload: &[u8]) -> std::io::Result<()> {
        let hdr = [
            (payload.len() & 0xff) as u8,
            ((payload.len() >> 8) & 0xff) as u8,
            ((payload.len() >> 16) & 0xff) as u8,
            self.seq,
        ];
        self.seq = self.seq.wrapping_add(1);
        self.stream.write_all(&hdr)?;
        self.stream.write_all(payload)?;
        self.stream.flush()
    }

    /// Run one COM_QUERY and consume the whole response.
    fn query(&mut self, sql: &str) -> std::io::Result<()> {
        self.seq = 0;
        let mut p = vec![0x03u8];
        p.extend_from_slice(sql.as_bytes());
        self.write_packet(&p)?;

        let first = self.read_packet()?;
        match first.first() {
            Some(0x00) => Ok(()),
            Some(0xff) => Err(std::io::Error::other(format!(
                "query error: {}",
                String::from_utf8_lossy(&first[3..])
            ))),
            Some(_) => {
                // resultset: column count, defs, EOF, rows, EOF
                let mut pos = 0usize;
                let n = lenenc_int(&first, &mut pos).unwrap_or(0) as usize;
                for _ in 0..n {
                    let _ = self.read_packet()?;
                }
                let _ = self.read_packet()?; // EOF after columns
                loop {
                    let p = self.read_packet()?;
                    match p.first() {
                        Some(0xfe) if p.len() < 9 => return Ok(()),
                        Some(0xff) => return Err(std::io::Error::other("row error")),
                        _ => continue,
                    }
                }
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty response",
            )),
        }
    }

    /// Run one COM_QUERY and return the first column of the first row (as
    /// text) when the response is a result set.
    fn query_value(&mut self, sql: &str) -> std::io::Result<Option<String>> {
        self.seq = 0;
        let mut p = vec![0x03u8];
        p.extend_from_slice(sql.as_bytes());
        self.write_packet(&p)?;

        let first = self.read_packet()?;
        match first.first() {
            Some(0x00) => Ok(None),
            Some(0xff) => Err(std::io::Error::other(format!(
                "query error: {}",
                String::from_utf8_lossy(&first[3..])
            ))),
            Some(_) => {
                let mut pos = 0usize;
                let n = lenenc_int(&first, &mut pos).unwrap_or(0) as usize;
                for _ in 0..n {
                    let _ = self.read_packet()?;
                }
                let _ = self.read_packet()?; // EOF after columns
                let mut value: Option<String> = None;
                loop {
                    let p = self.read_packet()?;
                    match p.first() {
                        Some(0xfe) if p.len() < 9 => break,
                        Some(0xff) => return Err(std::io::Error::other("row error")),
                        _ => {
                            if value.is_none() {
                                let mut p0 = 0usize;
                                let len = lenenc_int(&p, &mut p0).unwrap_or(0) as usize;
                                let bytes = p.get(p0..p0 + len).unwrap_or(&[]);
                                value = Some(String::from_utf8_lossy(bytes).into_owned());
                            }
                        }
                    }
                }
                Ok(value)
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty response",
            )),
        }
    }
}

fn lenenc_int(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let b = *buf.get(*pos)?;
    *pos += 1;
    match b {
        0xfc => {
            let v = u16::from_le_bytes([*buf.get(*pos)?, *buf.get(*pos + 1)?]) as u64;
            *pos += 2;
            Some(v)
        }
        0xfd => {
            let v = u32::from_le_bytes([
                *buf.get(*pos)?,
                *buf.get(*pos + 1)?,
                *buf.get(*pos + 2)?,
                0,
            ]) as u64;
            *pos += 3;
            Some(v)
        }
        0xfe => {
            let mut a = [0u8; 8];
            a.copy_from_slice(buf.get(*pos..*pos + 8)?);
            *pos += 8;
            Some(u64::from_le_bytes(a))
        }
        n => Some(n as u64),
    }
}

struct Args {
    host: String,
    port: u16,
    writers: u64,
    readers: u64,
    ops: u64,
}

fn parse_args() -> Args {
    let mut a = Args {
        host: "127.0.0.1".into(),
        port: 3306,
        writers: 8,
        readers: 16,
        ops: 1000,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().unwrap_or_default();
        match flag.as_str() {
            "--host" => a.host = value,
            "--port" => a.port = value.parse().unwrap_or(a.port),
            "--writers" => a.writers = value.parse().unwrap_or(a.writers),
            "--readers" => a.readers = value.parse().unwrap_or(a.readers),
            "--ops" => a.ops = value.parse().unwrap_or(a.ops),
            other => eprintln!("loadgen: ignoring unknown flag {}", other),
        }
    }
    a
}

fn percentile(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p / 100.0).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() {
    let args = parse_args();
    let errors = Arc::new(AtomicU64::new(0));
    let latencies = Arc::new(std::sync::Mutex::new(Vec::<u128>::new()));

    // schema
    {
        let mut c = Conn::connect(&args.host, args.port).expect("connect for setup");
        c.query("CREATE TABLE IF NOT EXISTS load (id INT PRIMARY KEY AUTO_INCREMENT, w INT, v VARCHAR(32))")
            .expect("create table");
        // The hot reader predicate filters by w; the secondary index lets the
        // optimizer use a ref/range access path instead of a full scan.
        c.query("CREATE INDEX idx_load_w ON load (w)")
            .expect("create load index");
        // shared counter row: every 10th writer statement is an UPDATE that
        // increments it; the final value must equal the number of updates.
        c.query("DROP TABLE IF EXISTS ctr").expect("drop ctr");
        c.query("CREATE TABLE ctr (id INT PRIMARY KEY, n INT)")
            .expect("create ctr");
        c.query("INSERT INTO ctr VALUES (1, 0)").expect("seed ctr");
    }

    let started = Instant::now();
    let mut handles = Vec::new();

    for w in 0..args.writers {
        let (host, port, ops, errors, latencies) = (
            args.host.clone(),
            args.port,
            args.ops,
            errors.clone(),
            latencies.clone(),
        );
        handles.push(std::thread::spawn(move || {
            let mut c = match Conn::connect(&host, port) {
                Ok(c) => c,
                Err(_) => {
                    errors.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            };
            let mut mine = Vec::with_capacity(ops as usize);
            for i in 0..ops {
                let sql = if i % 10 == 9 {
                    "UPDATE ctr SET n = n + 1 WHERE id = 1".to_string()
                } else {
                    format!("INSERT INTO load (w, v) VALUES ({}, 'row-{}')", w, i)
                };
                let t = Instant::now();
                let ok = c.query(&sql).is_ok();
                mine.push(t.elapsed().as_micros());
                if !ok {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            latencies.lock().unwrap().extend(mine);
        }));
    }

    for r in 0..args.readers {
        let (host, port, ops, errors, latencies) = (
            args.host.clone(),
            args.port,
            args.ops,
            errors.clone(),
            latencies.clone(),
        );
        handles.push(std::thread::spawn(move || {
            let mut c = match Conn::connect(&host, port) {
                Ok(c) => c,
                Err(_) => {
                    errors.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            };
            let mut mine = Vec::with_capacity(ops as usize);
            for i in 0..ops {
                let sql = if i % 10 == 0 {
                    format!("SELECT id, v FROM load WHERE id = {}", (i % 1000) + 1)
                } else {
                    format!("SELECT v FROM load WHERE w = {} ORDER BY id DESC LIMIT 5", r)
                };
                let t = Instant::now();
                let ok = c.query(&sql).is_ok();
                mine.push(t.elapsed().as_micros());
                if !ok {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            latencies.lock().unwrap().extend(mine);
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    let elapsed = started.elapsed().as_secs_f64();

    let mut all = latencies.lock().unwrap().clone();
    all.sort_unstable();
    let total = all.len() as u64;
    let errs = errors.load(Ordering::Relaxed);
    let qps = if elapsed > 0.0 { total as f64 / elapsed } else { 0.0 };

    println!(
        "loadgen writers={} readers={} ops={} statements={} errors={}",
        args.writers, args.readers, args.ops, total, errs
    );
    println!(
        "summary qps={:.1} p50_us={} p95_us={} p99_us={} max_us={}",
        qps,
        percentile(&all, 50.0),
        percentile(&all, 95.0),
        percentile(&all, 99.0),
        all.last().copied().unwrap_or(0)
    );

    // No lost updates: the counter equals the number of UPDATE statements
    // issued by all writers (each was `SET n = n + 1` under contention).
    let per_writer_updates = (0..args.ops).filter(|i| i % 10 == 9).count() as u64;
    let expected_updates = args.writers * per_writer_updates;
    let mut verify_err = false;
    if args.writers > 0 {
        let mut vc = match Conn::connect(&args.host, args.port) {
            Ok(c) => c,
            Err(_) => {
                eprintln!("loadgen: verify connection failed");
                std::process::exit(1);
            }
        };
        let counter = match vc.query_value("SELECT n FROM ctr WHERE id = 1") {
            Ok(Some(v)) => v.parse::<u64>().unwrap_or(u64::MAX),
            Ok(None) => {
                eprintln!("loadgen: counter row missing");
                verify_err = true;
                0
            }
            Err(e) => {
                eprintln!("loadgen: counter query failed: {}", e);
                verify_err = true;
                0
            }
        };
        let ok = !verify_err && counter == expected_updates;
        println!(
            "verify updates={} counter={} {}",
            expected_updates,
            counter,
            if ok { "ok" } else { "FAILED" }
        );
        if !ok {
            verify_err = true;
        }
    }

    if verify_err || errs > 0 {
        eprintln!("loadgen: {} statement(s) failed", errs);
        std::process::exit(1);
    }
}
