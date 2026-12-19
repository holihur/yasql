//! Redis RESP2 protocol adapter. Parses RESP, compiles commands through
//! `yasql-ir`, and executes KV operations against a persistent Storage table.

use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use yasql_ir::{IrRuntime, KvCommand, KvEntry, KvStore, RespValue};
use yasql_storage_api::{KvStorage, Storage};
use yasql_core::types::SqlResult;
use crate::commands::{handle_framework, resolve_command, validate_arity, ConnState};
use crate::resp::{encode_reply_proto, read_command};

pub struct StorageKvStore {
    storage: Arc<dyn Storage>,
    namespace: u32,
}

impl StorageKvStore {
    pub fn new(storage: Arc<dyn Storage>, namespace: u32) -> SqlResult<StorageKvStore> {
        let store = StorageKvStore { storage, namespace };
        store.storage.kv_ensure_table()?;
        Ok(store)
    }
}

impl KvStore for StorageKvStore {
    fn get_raw(&mut self, key: &[u8]) -> SqlResult<Option<KvEntry>> {
        let Some(e) = self.storage.kv_get(self.namespace, key)? else {
            return Ok(None);
        };
        Ok(Some(KvEntry { value: e.value, expire_at_ms: e.expire_at_ms }))
    }

    fn set_raw(&mut self, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.storage.kv_set(self.namespace, key, &value, expire_at_ms)?;
        Ok(())
    }

    fn del_raw(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.storage.kv_delete(self.namespace, key)
    }

    fn scan_raw(&mut self, cursor: u64, count: usize) -> SqlResult<yasql_ir::KvScanResult> {
        let page = self.storage.kv_scan(self.namespace, cursor, count)?;
        Ok((
            page.cursor,
            page.records
                .into_iter()
                .map(|r| (r.key, KvEntry { value: r.entry.value, expire_at_ms: r.entry.expire_at_ms }))
                .collect(),
        ))
    }

    fn flush_db(&mut self) -> SqlResult<()> {
        self.storage.kv_flush(self.namespace)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RedisConfig {
    pub password: String,
    pub ir_runtime: Arc<IrRuntime>,
}

pub fn accept_loop(
    listener: TcpListener,
    storage: Arc<dyn Storage>,
    cfg: Arc<RedisConfig>,
    shutdown: Arc<AtomicBool>,
    signal: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let _ = listener.set_nonblocking(true);
    let mut next_id = 1u32;
    loop {
        if shutdown.load(Ordering::SeqCst) || signal() {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let st = storage.clone();
                let cf = cfg.clone();
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                thread::spawn(move || {
                    let _ = handle_connection(stream, st, cf, id);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    storage: Arc<dyn Storage>,
    cfg: Arc<RedisConfig>,
    conn_id: u32,
) -> std::io::Result<()> {
    let addr = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let laddr = stream
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut client = ConnState::new(conn_id as u64, &cfg.password, addr, laddr);
    loop {
        let args = match read_command(&mut reader)? {
            Some(a) => a,
            None => return Ok(()),
        };
        if args.is_empty() {
            continue;
        }
        let resolved = match resolve_command(&args) {
            Ok(r) => r,
            Err(reply) => {
                write_reply(&mut writer, &reply, client.proto)?;
                continue;
            }
        };
        if let Err(reply) = validate_arity(resolved.spec, args.len()) {
            write_reply(&mut writer, &reply, client.proto)?;
            continue;
        }
        client.last_interaction = std::time::Instant::now();
        client.last_cmd = resolved.display_lower.clone();
        let allowed_pre_auth = matches!(resolved.top, "AUTH" | "HELLO" | "QUIT" | "RESET");
        if !client.authenticated && !allowed_pre_auth {
            write_reply(&mut writer, &RespValue::err("NOAUTH Authentication required."), client.proto)?;
            continue;
        }
        if let Some(reply) = handle_framework(&args, &resolved, &mut client, &cfg, &storage) {
            write_reply(&mut writer, &reply, client.proto)?;
            continue;
        }
        let cmd = match KvCommand::from_args(&args) {
            Ok(c) => c,
            Err(msg) => {
                write_reply(&mut writer, &RespValue::Error(msg), client.proto)?;
                continue;
            }
        };
        let is_quit = matches!(cmd, KvCommand::Quit);
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            match &cmd {
                KvCommand::Eval { .. }
                | KvCommand::EvalSha { .. }
                | KvCommand::ScriptLoad(_)
                | KvCommand::ScriptExists(_)
                | KvCommand::ScriptFlush
                | KvCommand::ScriptKill
                | KvCommand::ScriptDebug(_) => {
                    crate::script::execute_script_command(&cfg.ir_runtime, &storage, client.db, &cmd)
                }
                _ => match StorageKvStore::new(storage.clone(), client.db) {
                    Ok(mut store) => match cfg.ir_runtime.execute_kv(&mut store, cmd.clone()) {
                        Ok(v) => v,
                        Err(e) => {
                            let msg = if e.msg.starts_with("WRONGTYPE") || e.msg.starts_with("ERR ") {
                                e.msg
                            } else {
                                format!("ERR {}", e.msg)
                            };
                            RespValue::Error(msg)
                        }
                    },
                    Err(e) => RespValue::Error(format!("ERR storage: {}", e.msg)),
                },
            }
        };
        write_reply(&mut writer, &reply, client.proto)?;
        if is_quit {
            return Ok(());
        }
    }
}

fn write_reply(writer: &mut TcpStream, reply: &RespValue, proto: u8) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(64);
    encode_reply_proto(reply, proto, &mut out);
    writer.write_all(&out)?;
    writer.flush()
}
