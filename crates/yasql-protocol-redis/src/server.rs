//! Redis RESP2 protocol adapter. Parses RESP, compiles commands through
//! `yasql-ir`, and executes KV operations against a persistent Storage table.

use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use yasql_ir::{IrRuntime, KvCommand, KvEntry, KvStore, RespValue};
use crate::resp::{encode_reply, read_command};

use yasql_storage_api::{Storage, StoredRow, TableSchema};
use yasql_core::types::{Column, DataType, SqlResult, Value};

const KV_TABLE: &str = "yasql.__yasql_kv";

pub(crate) struct StorageKvStore {
    storage: Arc<dyn Storage>,
}

impl StorageKvStore {
    pub(crate) fn new(storage: Arc<dyn Storage>) -> SqlResult<StorageKvStore> {
        let store = StorageKvStore { storage };
        store.ensure_table()?;
        Ok(store)
    }

    fn ensure_table(&self) -> SqlResult<()> {
        if self.storage.schema(KV_TABLE).is_some() {
            return Ok(());
        }
        let mut k = Column::new("k", DataType::VarChar(512));
        k.primary_key = true;
        k.nullable = false;
        let v = Column::new("v", DataType::Blob);
        let mut exp = Column::new("exp", DataType::BigInt);
        exp.nullable = true;
        let schema = TableSchema::new(KV_TABLE, vec![k, v, exp]);
        match self.storage.create_table(schema) {
            Ok(()) => Ok(()),
            Err(_e) if self.storage.schema(KV_TABLE).is_some() => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn row_to_entry(row: &StoredRow) -> SqlResult<KvEntry> {
        let value = match row.values.get(1) {
            Some(Value::Bytes(b)) => b.clone(),
            Some(Value::Str(s)) => s.as_bytes().to_vec(),
            Some(Value::Null) | None => Vec::new(),
            Some(v) => v.to_text().unwrap_or_default().into_bytes(),
        };
        let expire_at_ms = match row.values.get(2) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        };
        Ok(KvEntry { value, expire_at_ms })
    }

    fn find_id(&self, key: &str) -> SqlResult<Option<u64>> {
        self.storage
            .lookup_unique(KV_TABLE, &[0], &[Value::Str(key.to_string())])
    }
}

impl KvStore for StorageKvStore {
    fn get_entry(&mut self, key: &str) -> SqlResult<Option<KvEntry>> {
        let Some(id) = self.find_id(key)? else {
            return Ok(None);
        };
        match self.storage.get_row(KV_TABLE, id)? {
            Some(row) => Ok(Some(Self::row_to_entry(&row)?)),
            None => Ok(None),
        }
    }

    fn set_entry(&mut self, key: &str, value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        let exp = expire_at_ms.map(Value::Int).unwrap_or(Value::Null);
        if let Some(id) = self.find_id(key)? {
            self.storage.update(
                KV_TABLE,
                &[(id, vec![(1, Value::Bytes(value)), (2, exp)])],
            )?;
        } else {
            self.storage.insert(
                KV_TABLE,
                vec![vec![Value::Str(key.to_string()), Value::Bytes(value), exp]],
            )?;
        }
        Ok(())
    }

    fn del_key(&mut self, key: &str) -> SqlResult<bool> {
        let Some(id) = self.find_id(key)? else {
            return Ok(false);
        };
        Ok(self.storage.delete(KV_TABLE, &[id])? > 0)
    }

    fn list_keys(&mut self) -> SqlResult<Vec<String>> {
        let rows = self.storage.scan(KV_TABLE)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(k) = row.values.first() {
                if let Some(s) = k.to_text() {
                    keys.push(s);
                }
            }
        }
        Ok(keys)
    }

    fn flush_db(&mut self) -> SqlResult<()> {
        let rows = self.storage.scan(KV_TABLE)?;
        let ids: Vec<u64> = rows.iter().map(|r| r.id).collect();
        if !ids.is_empty() {
            self.storage.delete(KV_TABLE, &ids)?;
        }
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
            match &cmd {
                KvCommand::Eval { .. }
                | KvCommand::EvalSha { .. }
                | KvCommand::ScriptLoad(_)
                | KvCommand::ScriptExists(_)
                | KvCommand::ScriptFlush
                | KvCommand::ScriptKill
                | KvCommand::ScriptDebug(_) => {
                    crate::script::execute_script_command(&cfg.ir_runtime, &storage, &cmd)
                }
                _ => match StorageKvStore::new(storage.clone()) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_kv_backend_is_usable_from_memory_storage() {
        let storage: Arc<dyn Storage> = Arc::new(yasql_storage_memory::MemoryStorage::new());
        let mut store = StorageKvStore::new(storage).unwrap();
        assert!(store.get_entry("k").unwrap().is_none());
        store.set_entry("k", b"v".to_vec(), None).unwrap();
        assert_eq!(store.get_entry("k").unwrap().unwrap().value, b"v");
        assert_eq!(store.list_keys().unwrap(), vec!["k".to_string()]);
        assert!(store.del_key("k").unwrap());
        assert!(store.list_keys().unwrap().is_empty());
    }
}
