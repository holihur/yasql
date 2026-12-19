//! In-process MONITOR stream fan-out for Redis compatibility.
use std::collections::HashMap;
use std::io::Write;
use std::net::TcpStream;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
pub struct MonitorHub {
    sinks: Mutex<HashMap<u64, Arc<Mutex<TcpStream>>>>,
}

static GLOBAL: OnceLock<Arc<MonitorHub>> = OnceLock::new();

pub fn global() -> Arc<MonitorHub> {
    GLOBAL.get_or_init(|| Arc::new(MonitorHub::default())).clone()
}

impl MonitorHub {
    pub fn add(&self, conn: u64, writer: Arc<Mutex<TcpStream>>) {
        self.sinks.lock().unwrap_or_else(|e| e.into_inner()).insert(conn, writer);
    }

    pub fn remove(&self, conn: u64) {
        self.sinks.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn);
    }

    pub fn broadcast(&self, line: &str) {
        let targets: Vec<Arc<Mutex<TcpStream>>> = {
            let sinks = self.sinks.lock().unwrap_or_else(|e| e.into_inner());
            if sinks.is_empty() { return; }
            sinks.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(line.len() + 3);
        out.push(b'+');
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
        for w in targets {
            if let Ok(mut stream) = w.lock() {
                let _ = stream.write_all(&out);
                let _ = stream.flush();
            }
        }
    }
}

pub struct MonitorGuard { conn: u64 }
impl MonitorGuard {
    pub fn new(conn: u64) -> MonitorGuard { MonitorGuard { conn } }
}
impl Drop for MonitorGuard {
    fn drop(&mut self) { global().remove(self.conn); }
}
