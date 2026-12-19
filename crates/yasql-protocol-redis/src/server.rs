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
use crate::resp::{encode_reply, read_command};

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
    fn get_entry(&mut self, key: &str) -> SqlResult<Option<KvEntry>> {
        let Some(e) = self.storage.kv_get(self.namespace, key.as_bytes())? else {
            return Ok(None);
        };
        Ok(Some(KvEntry { value: e.value, expire_at_ms: e.expire_at_ms }))
    }

    fn set_entry(&mut self, key: &str, value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.storage
            .kv_set(self.namespace, key.as_bytes(), &value, expire_at_ms)?;
        Ok(())
    }

    fn del_key(&mut self, key: &str) -> SqlResult<bool> {
        self.storage.kv_delete(self.namespace, key.as_bytes())
    }

    fn list_keys(&mut self) -> SqlResult<Vec<String>> {
        let records = self.storage.kv_all(self.namespace)?;
        let mut keys = Vec::with_capacity(records.len());
        for r in records {
            keys.push(String::from_utf8_lossy(&r.key).into_owned());
        }
        Ok(keys)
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
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut authed = cfg.password.is_empty();
    let mut namespace = 0u32;
    loop {
        let args = match read_command(&mut reader)? {
            Some(a) => a,
            None => return Ok(()),
        };
        if args.is_empty() {
            continue;
        }
        let cmd = match KvCommand::from_args(&args) {
            Ok(c) => c,
            Err(msg) => {
                write_reply(&mut writer, &RespValue::Error(msg))?;
                continue;
            }
        };
        let is_quit = matches!(cmd, KvCommand::Quit);
        if !authed {
            match &cmd {
                KvCommand::Auth(pass) => {
                    let supplied = pass.as_deref().unwrap_or(b"");
                    if supplied == cfg.password.as_bytes() {
                        authed = true;
                    } else {
                        write_reply(&mut writer, &RespValue::err("WRONGPASS invalid username-password pair"))?;
                        continue;
                    }
                }
                KvCommand::Quit => {
                    write_reply(&mut writer, &RespValue::ok())?;
                    return Ok(());
                }
                _ => {
                    write_reply(&mut writer, &RespValue::err("NOAUTH Authentication required."))?;
                    continue;
                }
            }
        }
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            if let KvCommand::Select(db) = &cmd {
                namespace = (*db).min(u32::MAX as u64) as u32;
            }
            match &cmd {
                KvCommand::Eval { .. }
                | KvCommand::EvalSha { .. }
                | KvCommand::ScriptLoad(_)
                | KvCommand::ScriptExists(_)
                | KvCommand::ScriptFlush
                | KvCommand::ScriptKill
                | KvCommand::ScriptDebug(_) => {
                    crate::script::execute_script_command(&cfg.ir_runtime, &storage, namespace, &cmd)
                }
                _ => match StorageKvStore::new(storage.clone(), namespace) {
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
        write_reply(&mut writer, &reply)?;
        if is_quit {
            let _ = conn_id;
            return Ok(());
        }
    }
}

fn write_reply(writer: &mut TcpStream, reply: &RespValue) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(64);
    encode_reply(reply, &mut out);
    writer.write_all(&out)?;
    writer.flush()
}
