//! Redis RESP2/RESP3 protocol adapter over `yasql-ir` and `yasql-storage-api`.

use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use yasql_core::types::SqlResult;
use yasql_ir::{IrRuntime, KvCommand, KvEntry, KvStore, RespValue};
use yasql_storage_api::{KvStorage, Storage};

use crate::commands::{handle_framework, resolve_command, validate_arity, ConnState, WatchEntry};
use crate::pubsub::{global as pubsub_hub, PubSubGuard, SubKind};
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn accept_loop(
    listener: TcpListener,
    storage: Arc<dyn Storage>,
    cfg: Arc<RedisConfig>,
    shutdown: Arc<AtomicBool>,
    signal: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let _ = listener.set_nonblocking(true);
    // Active expiration loop (100ms cadence) keeps expired keys reclaimed
    // even on connections that never touch them again.
    {
        let st = storage.clone();
        let sd = shutdown.clone();
        let sig = signal.clone();
        thread::spawn(move || {
            while !sd.load(Ordering::SeqCst) && !sig() {
                let _ = st.kv_purge_expired(now_ms());
                thread::sleep(Duration::from_millis(100));
            }
        });
    }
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
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn write_reply(writer: &Arc<Mutex<TcpStream>>, reply: &RespValue, proto: u8) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(64);
    encode_reply_proto(reply, proto, &mut out);
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    w.write_all(&out)?;
    w.flush()
}

fn snapshot_key(storage: &Arc<dyn Storage>, db: u32, key: &[u8]) -> Option<(Vec<u8>, Option<i64>)> {
    let now = now_ms();
    match storage.kv_get(db, key) {
        Ok(Some(e)) if e.expire_at_ms.is_none_or(|t| t > now) => Some((e.value, e.expire_at_ms)),
        _ => None,
    }
}

fn watch_dirty(watch: &[WatchEntry], storage: &Arc<dyn Storage>) -> bool {
    watch.iter().any(|w| snapshot_key(storage, w.db, &w.key) != w.snapshot)
}

fn run_exec(client: &mut ConnState, cfg: &RedisConfig, storage: &Arc<dyn Storage>) -> RespValue {
    let Some(queue) = client.multi.take() else {
        return RespValue::Error("ERR EXEC without MULTI".into());
    };
    let aborted = std::mem::take(&mut client.multi_error);
    if aborted {
        client.watch.clear();
        return RespValue::Error("EXECABORT Transaction discarded because of previous errors.".into());
    }
    let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
    let dirty = watch_dirty(&client.watch, storage);
    client.watch.clear();
    if dirty {
        return RespValue::Array(None);
    }
    let mut replies = Vec::with_capacity(queue.len());
    for argv in queue {
        replies.push(execute_inner(&argv, client, cfg, storage));
    }
    RespValue::Array(Some(replies))
}

fn execute_inner(
    args: &[Vec<u8>],
    client: &mut ConnState,
    cfg: &RedisConfig,
    storage: &Arc<dyn Storage>,
) -> RespValue {
    let resolved = match resolve_command(args) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if let Err(e) = validate_arity(resolved.spec, args.len()) {
        return e;
    }
    let top = resolved.top;
    let pre_auth = matches!(top, "AUTH" | "HELLO" | "QUIT" | "RESET");
    if !client.authenticated && !pre_auth {
        return RespValue::Error("NOAUTH Authentication required.".into());
    }
    if let Some(reply) = handle_framework(args, &resolved, client, cfg, storage) {
        return reply;
    }
    if matches!(top, "PUBLISH" | "SPUBLISH" | "PUBSUB") {
        return pubsub_admin(args, top);
    }
    let cmd = match KvCommand::from_args(args) {
        Ok(c) => c,
        Err(msg) => return RespValue::Error(msg),
    };
    match &cmd {
        KvCommand::Eval { .. }
        | KvCommand::EvalSha { .. }
        | KvCommand::ScriptLoad(_)
        | KvCommand::ScriptExists(_)
        | KvCommand::ScriptFlush
        | KvCommand::ScriptKill
        | KvCommand::ScriptDebug(_) => {
            crate::script::execute_script_command(&cfg.ir_runtime, storage, client.db, &cmd)
        }
        _ => match StorageKvStore::new(storage.clone(), client.db) {
            Ok(mut store) => match cfg.ir_runtime.execute_kv(&mut store, cmd) {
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
}

fn handle_connection(
    stream: TcpStream,
    storage: Arc<dyn Storage>,
    cfg: Arc<RedisConfig>,
    conn_id: u32,
) -> std::io::Result<()> {
    let addr = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    let laddr = stream.local_addr().map(|a| a.to_string()).unwrap_or_default();
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut reader = BufReader::new(stream);
    let mut client = ConnState::new(conn_id as u64, &cfg.password, addr, laddr);
    let _pubsub_guard = PubSubGuard::new(client.id);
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
                if client.multi.is_some() {
                    client.multi_error = true;
                }
                write_reply(&writer, &reply, client.proto)?;
                continue;
            }
        };
        if let Err(reply) = validate_arity(resolved.spec, args.len()) {
            if client.multi.is_some() {
                client.multi_error = true;
            }
            write_reply(&writer, &reply, client.proto)?;
            continue;
        }
        client.last_interaction = Instant::now();
        client.last_cmd = resolved.display_lower.clone();
        let top = resolved.top;
        if !client.authenticated && !matches!(top, "AUTH" | "HELLO" | "QUIT" | "RESET") {
            write_reply(&writer, &RespValue::Error("NOAUTH Authentication required.".into()), client.proto)?;
            continue;
        }
        match top {
            "MULTI" => {
                let reply = if client.multi.is_some() {
                    RespValue::Error("ERR MULTI calls can not be nested".into())
                } else {
                    client.multi = Some(Vec::new());
                    client.multi_error = false;
                    RespValue::Simple("OK".into())
                };
                write_reply(&writer, &reply, client.proto)?;
                continue;
            }
            "DISCARD" => {
                let reply = if client.multi.take().is_none() {
                    RespValue::Error("ERR DISCARD without MULTI".into())
                } else {
                    client.multi_error = false;
                    client.watch.clear();
                    RespValue::Simple("OK".into())
                };
                write_reply(&writer, &reply, client.proto)?;
                continue;
            }
            "WATCH" => {
                if client.multi.is_some() {
                    client.multi_error = true;
                    write_reply(&writer, &RespValue::Error("ERR WATCH inside MULTI is not allowed".into()), client.proto)?;
                    continue;
                }
                for key in &args[1..] {
                    let snapshot = snapshot_key(&storage, client.db, key);
                    client.watch.push(WatchEntry { db: client.db, key: key.clone(), snapshot });
                }
                write_reply(&writer, &RespValue::Simple("OK".into()), client.proto)?;
                continue;
            }
            "UNWATCH" => {
                if let Some(q) = client.multi.as_mut() {
                    q.push(args.clone());
                    write_reply(&writer, &RespValue::Simple("QUEUED".into()), client.proto)?;
                } else {
                    client.watch.clear();
                    write_reply(&writer, &RespValue::Simple("OK".into()), client.proto)?;
                }
                continue;
            }
            "EXEC" => {
                let reply = run_exec(&mut client, &cfg, &storage);
                write_reply(&writer, &reply, client.proto)?;
                continue;
            }
            _ => {}
        }
        if let Some(q) = client.multi.as_mut() {
            q.push(args.clone());
            write_reply(&writer, &RespValue::Simple("QUEUED".into()), client.proto)?;
            continue;
        }
        if let Some(reply) = handle_pubsub_top(&args, top, &mut client, &writer) {
            if let Some(reply) = reply {
                write_reply(&writer, &reply, client.proto)?;
            }
            continue;
        }
        if let Some(reply) = handle_blocking(&args, top, &mut client, &cfg, &storage) {
            write_reply(&writer, &reply, client.proto)?;
            continue;
        }
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            execute_inner(&args, &mut client, &cfg, &storage)
        };
        write_reply(&writer, &reply, client.proto)?;
        if top == "QUIT" {
            return Ok(());
        }
    }
}

fn pubsub_admin(args: &[Vec<u8>], top: &str) -> RespValue {
    let hub = pubsub_hub();
    if top == "PUBLISH" || top == "SPUBLISH" {
        let n = hub.publish(&args[1], &args[2], top == "SPUBLISH");
        return RespValue::Integer(n);
    }
    let sub_arg = args.get(1).map(|a| String::from_utf8_lossy(a).to_ascii_uppercase()).unwrap_or_default();
    match sub_arg.as_str() {
        "CHANNELS" => hub.channels(args.get(2).map(|a| a.as_slice()), false, false),
        "SHARDCHANNELS" => hub.channels(args.get(2).map(|a| a.as_slice()), true, false),
        "NUMSUB" => hub.numsub(&args[2..], false),
        "SHARDNUMSUB" => hub.numsub(&args[2..], true),
        "NUMPAT" => RespValue::Integer(hub.numpat()),
        "HELP" => RespValue::Array(Some(vec![
            RespValue::Bulk(Some(b"PUBSUB CHANNELS [<pattern>]".to_vec())),
            RespValue::Bulk(Some(b"PUBSUB NUMSUB [<channel> ...]".to_vec())),
            RespValue::Bulk(Some(b"PUBSUB NUMPAT".to_vec())),
            RespValue::Bulk(Some(b"PUBSUB SHARDCHANNELS [<pattern>]".to_vec())),
            RespValue::Bulk(Some(b"PUBSUB SHARDNUMSUB [<shardchannel> ...]".to_vec())),
        ])),
        _ => RespValue::Error(format!("ERR Unknown subcommand '{}'", sub_arg)),
    }
}

fn handle_pubsub_top(
    args: &[Vec<u8>],
    top: &str,
    client: &mut ConnState,
    writer: &Arc<Mutex<TcpStream>>,
) -> Option<Option<RespValue>> {
    let hub = pubsub_hub();
    let kind = match top {
        "SUBSCRIBE" => Some(SubKind::Channel),
        "PSUBSCRIBE" => Some(SubKind::Pattern),
        "SSUBSCRIBE" => Some(SubKind::Shard),
        _ => None,
    };
    if let Some(kind) = kind {
        let names = args[1..].to_vec();
        let frames = hub.subscribe(client.id, kind, &names, writer, client.proto);
        for frame in frames {
            let _ = write_reply(writer, &frame, client.proto);
        }
        return Some(None);
    }
    let unkind = match top {
        "UNSUBSCRIBE" => Some(SubKind::Channel),
        "PUNSUBSCRIBE" => Some(SubKind::Pattern),
        "SUNSUBSCRIBE" => Some(SubKind::Shard),
        _ => None,
    };
    if let Some(kind) = unkind {
        let names = args[1..].to_vec();
        let frames = hub.unsubscribe(client.id, kind, &names, writer, client.proto);
        for frame in frames {
            let _ = write_reply(writer, &frame, client.proto);
        }
        return Some(None);
    }
    if matches!(top, "PUBLISH" | "SPUBLISH" | "PUBSUB") {
        return Some(Some(pubsub_admin(args, top)));
    }
    None
}

fn parse_timeout_sec(args: &[Vec<u8>], idx: usize) -> Result<f64, RespValue> {
    let raw = args.get(idx).ok_or_else(|| RespValue::Error("ERR timeout is not a float or out of range".into()))?;
    let s = std::str::from_utf8(raw).map_err(|_| RespValue::Error("ERR timeout is not a float or out of range".into()))?;
    let v = s.parse::<f64>().map_err(|_| RespValue::Error("ERR timeout is not a float or out of range".into()))?;
    if v.is_nan() || v.is_infinite() { return Err(RespValue::Error("ERR timeout is not a float or out of range".into())); }
    if v < 0.0 { return Err(RespValue::Error("ERR timeout is negative".into())); }
    Ok(v)
}

fn timeout_for(args: &[Vec<u8>], top: &str) -> Result<Option<f64>, RespValue> {
    match top {
        "BLPOP" | "BRPOP" | "BZPOPMIN" | "BZPOPMAX" => {
            if args.len() < 2 { return Err(RespValue::Error(format!("ERR wrong number of arguments for '{}' command", top.to_ascii_lowercase()))); }
            parse_timeout_sec(args, args.len() - 1).map(Some)
        }
        "BLMOVE" => {
            if args.len() != 6 { return Err(RespValue::Error("ERR syntax error".into())); }
            parse_timeout_sec(args, 5).map(Some)
        }
        "BRPOPLPUSH" => {
            if args.len() != 4 { return Err(RespValue::Error("ERR syntax error".into())); }
            parse_timeout_sec(args, 3).map(Some)
        }
        "BLMPOP" | "BZMPOP" => {
            if args.len() < 5 { return Err(RespValue::Error("ERR syntax error".into())); }
            parse_timeout_sec(args, 1).map(Some)
        }
        "XREAD" | "XREADGROUP" => {
            let mut i = 0;
            while i < args.len() {
                if args[i].eq_ignore_ascii_case(b"BLOCK") {
                    if i + 1 >= args.len() {
                        return Err(RespValue::Error("ERR syntax error".into()));
                    }
                    let s = std::str::from_utf8(&args[i + 1]).map_err(|_| RespValue::Error("ERR timeout is not an integer or out of range".into()))?;
                    let ms = s.parse::<i64>().map_err(|_| RespValue::Error("ERR timeout is not an integer or out of range".into()))?;
                    if ms < 0 { return Err(RespValue::Error("ERR timeout is negative".into())); }
                    return Ok(Some(ms as f64 / 1000.0));
                }
                if args[i].eq_ignore_ascii_case(b"STREAMS") { break; }
                i += 1;
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn handle_blocking(
    args: &[Vec<u8>],
    top: &str,
    client: &mut ConnState,
    cfg: &RedisConfig,
    storage: &Arc<dyn Storage>,
) -> Option<RespValue> {
    if !matches!(top, "BLPOP" | "BRPOP" | "BLMOVE" | "BRPOPLPUSH" | "BLMPOP" | "BZPOPMIN" | "BZPOPMAX" | "BZMPOP" | "XREAD" | "XREADGROUP") {
        return None;
    }
    let timeout = match timeout_for(args, top) {
        Ok(Some(t)) => t,
        Ok(None) => return None,
        Err(e) => return Some(e),
    };
    let deadline = if timeout == 0.0 { None } else { Some(Instant::now() + Duration::from_secs_f64(timeout)) };
    let attempt_args = if top == "XREAD" {
        let mut a = args.to_vec();
        if let Some(pos) = a.iter().position(|x| x.eq_ignore_ascii_case(b"STREAMS")) {
            let n = (a.len() - pos - 1) / 2;
            for i in 0..n {
                if a[pos + 1 + n + i] == b"$" {
                    let key = a[pos + 1 + i].clone();
                    let last = storage.kv_get(client.db, &key).ok().flatten()
                        .and_then(|e| yasql_ir::decode_value(&e.value).ok())
                        .and_then(|v| match v { yasql_ir::KvValue::Stream(s) => Some(s.last_id), _ => None })
                        .map(|(ms, seq)| format!("{}-{}", ms, seq).into_bytes())
                        .unwrap_or_else(|| b"0-0".to_vec());
                    a[pos + 1 + n + i] = last;
                }
            }
        }
        a
    } else {
        args.to_vec()
    };
    loop {
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            execute_inner(&attempt_args, client, cfg, storage)
        };
        let waiting = matches!(reply, RespValue::Array(None) | RespValue::Bulk(None));
        if !waiting {
            return Some(reply);
        }
        let now = Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                return Some(reply);
            }
            let remain = (deadline - now).min(Duration::from_millis(10));
            thread::sleep(remain);
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
}
