//! Redis KV adapter and Lua script regression against the generic storage interface.
#![cfg(feature = "storage-memory")]

use std::sync::Arc;

use yasql_ir::{IrRuntime, KvCommand, RespValue};
use yasql_protocol_redis::script::execute_script_command;
use yasql_protocol_redis::server::StorageKvStore;
use yasql_storage_api::{KvEntry, KvStorage, Storage};
use yasql_storage_memory::MemoryStorage;

#[test]
fn storage_kv_backend_is_usable_from_memory_storage() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let mut store = StorageKvStore::new(storage, 0).unwrap();
    let _ = &mut store;
    // Exercise the generic KvStorage backend directly as the adapter does.
    let raw = Arc::new(MemoryStorage::new());
    assert_eq!(raw.kv_get(0, b"k").unwrap(), None);
    raw.kv_set(0, b"k", b"v", None).unwrap();
    assert_eq!(raw.kv_get(0, b"k").unwrap(), Some(KvEntry { value: b"v".to_vec(), expire_at_ms: None }));
    assert_eq!(raw.kv_scan(0, 0, 10).unwrap().records.len(), 1);
    assert!(raw.kv_delete(0, b"k").unwrap());
    assert!(raw.kv_all(0).unwrap().is_empty());
    let _ = execute_script_command;
}

fn run_script(rt: &Arc<IrRuntime>, st: &Arc<dyn Storage>, argv: &[&[u8]]) -> RespValue {
    let args: Vec<Vec<u8>> = argv.iter().map(|a| a.to_vec()).collect();
    let cmd = KvCommand::from_args(&args).unwrap();
    match &cmd {
        KvCommand::Eval { .. }
        | KvCommand::EvalSha { .. }
        | KvCommand::ScriptLoad(_)
        | KvCommand::ScriptExists(_)
        | KvCommand::ScriptFlush
        | KvCommand::ScriptKill
        | KvCommand::ScriptDebug(_) => execute_script_command(rt, st, 0, &cmd),
        _ => {
            let mut store = StorageKvStore::new(st.clone(), 0).unwrap();
            rt.execute_kv(&mut store, cmd).unwrap_or_else(|e| RespValue::Error(e.msg))
        }
    }
}

#[test]
fn eval_set_get_and_script_cache() {
    let rt = Arc::new(IrRuntime::new());
    let st: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let script = b"return redis.call('set', KEYS[1], ARGV[1])";
    let r = run_script(&rt, &st, &[b"EVAL", script, b"1", b"sk", b"sv"]);
    assert_eq!(r, RespValue::Simple("OK".into()));
    let sha = yasql_ir::sha1_hex(script);
    let r = run_script(&rt, &st, &[b"EVALSHA", sha.as_bytes(), b"1", b"sk", b"sv"]);
    assert_eq!(r, RespValue::Simple("OK".into()));
    let r = run_script(&rt, &st, &[b"GET", b"sk"]);
    assert_eq!(r, RespValue::Bulk(Some(b"sv".to_vec())));
    let r = run_script(&rt, &st, &[b"SCRIPT", b"EXISTS", sha.as_bytes(), b"0000000000000000000000000000000000000000"]);
    assert_eq!(r, RespValue::Array(Some(vec![RespValue::Integer(1), RespValue::Integer(0)])));
    let r = run_script(&rt, &st, &[b"SCRIPT", b"FLUSH"]);
    assert_eq!(r, RespValue::ok());
    let r = run_script(&rt, &st, &[b"EVALSHA", sha.as_bytes(), b"0"]);
    assert!(matches!(r, RespValue::Error(e) if e.starts_with("NOSCRIPT")));
}

#[test]
fn eval_type_conversion_and_pcall() {
    let rt = Arc::new(IrRuntime::new());
    let st: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let r = run_script(&rt, &st, &[b"EVAL", b"return {1, 'two', false, true}", b"0"]);
    assert_eq!(
        r,
        RespValue::Array(Some(vec![
            RespValue::Integer(1),
            RespValue::Bulk(Some(b"two".to_vec())),
            RespValue::Bulk(None),
            RespValue::Integer(1),
        ]))
    );
    let r = run_script(&rt, &st, &[b"EVAL", b"return redis.status_reply('HI')", b"0"]);
    assert_eq!(r, RespValue::Simple("HI".into()));
    let r = run_script(
        &rt,
        &st,
        &[b"EVAL", b"local e = redis.pcall('nope'); return type(e) .. ':' .. e.err", b"0"],
    );
    assert_eq!(r, RespValue::Bulk(Some(b"table:ERR unknown command 'nope'".to_vec())));
}
