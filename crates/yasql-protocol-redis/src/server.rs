//! Redis RESP2/RESP3 protocol adapter over `yasql-ir` and `yasql-storage-api`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use yasql_core::types::SqlResult;
use yasql_ir::{IrRuntime, KvCommand, KvEntry, KvRawOp, KvStore, RespValue};
use yasql_storage_api::{KvStorage, Storage};

use crate::commands::{handle_framework, resolve_command, validate_arity, ConnState, WatchEntry};
use crate::monitor::MonitorGuard;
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
        self.get_in(self.namespace, key)
    }

    fn get_in(&mut self, db: u32, key: &[u8]) -> SqlResult<Option<KvEntry>> {
        let Some(e) = self.storage.kv_get(db, key)? else {
            crate::stats::miss();
            return Ok(None);
        };
        crate::stats::hit();
        if e.expire_at_ms.is_some_and(|t| t <= now_ms()) {
            self.storage.kv_delete(db, key)?;
            crate::watch::bump(db, key);
            crate::stats::expired();
            return Ok(None);
        }
        Ok(Some(KvEntry { value: e.value, expire_at_ms: e.expire_at_ms }))
    }

    fn set_raw(&mut self, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.storage.kv_set(self.namespace, key, &value, expire_at_ms)?;
        crate::watch::bump(self.namespace, key);
        Ok(())
    }

    fn set_in(&mut self, db: u32, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.storage.kv_set(db, key, &value, expire_at_ms)?;
        crate::watch::bump(db, key);
        Ok(())
    }

    fn del_raw(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.del_in(self.namespace, key)
    }

    fn del_in(&mut self, db: u32, key: &[u8]) -> SqlResult<bool> {
        let r = self.storage.kv_delete(db, key)?;
        if r { crate::watch::bump(db, key); }
        Ok(r)
    }

    fn apply_raw(&mut self, ops: &[yasql_ir::KvRawOp]) -> SqlResult<Vec<bool>> {
        let mut batch = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                yasql_ir::KvRawOp::Put { db, key, value, expire_at_ms } => batch.push(yasql_storage_api::KvBatchOp::Put {
                    namespace: *db,
                    key: key.clone(),
                    value: value.clone(),
                    expire_at_ms: *expire_at_ms,
                    condition: yasql_storage_api::KvCondition::Always,
                }),
                yasql_ir::KvRawOp::Del { db, key } => batch.push(yasql_storage_api::KvBatchOp::Del { namespace: *db, key: key.clone() }),
            }
        }
        let out = self.storage.kv_apply(&batch)?;
        for (op, ok) in ops.iter().zip(out.iter()) {
            if *ok {
                match op {
                    yasql_ir::KvRawOp::Put { db, key, .. } | yasql_ir::KvRawOp::Del { db, key } => crate::watch::bump(*db, key),
                }
            }
        }
        Ok(out)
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
        crate::watch::bump_db(self.namespace);
        Ok(())
    }

    fn db(&self) -> u32 { self.namespace }

    fn swap_db(&mut self, a: u32, b: u32) -> SqlResult<()> {
        if a == b { return Ok(()); }
        let ra = self.storage.kv_all(a)?;
        let rb = self.storage.kv_all(b)?;
        let mut ops = Vec::with_capacity(2 * (ra.len() + rb.len()));
        // Delete old namespaces first so overlapping keys do not overwrite swapped values.
        for r in &ra { ops.push(yasql_storage_api::KvBatchOp::Del { namespace: a, key: r.key.clone() }); }
        for r in &rb { ops.push(yasql_storage_api::KvBatchOp::Del { namespace: b, key: r.key.clone() }); }
        for r in &ra {
            ops.push(yasql_storage_api::KvBatchOp::Put {
                namespace: b, key: r.key.clone(), value: r.entry.value.clone(),
                expire_at_ms: r.entry.expire_at_ms, condition: yasql_storage_api::KvCondition::Always,
            });
        }
        for r in &rb {
            ops.push(yasql_storage_api::KvBatchOp::Put {
                namespace: a, key: r.key.clone(), value: r.entry.value.clone(),
                expire_at_ms: r.entry.expire_at_ms, condition: yasql_storage_api::KvCondition::Always,
            });
        }
        if !ops.is_empty() { self.storage.kv_apply(&ops)?; }
        crate::watch::bump_db(a);
        crate::watch::bump_db(b);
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
    crate::commands::init_server_start();
    if let Ok(a) = listener.local_addr() { crate::config::set_listening_port(a.port()); }
    let _ = listener.set_nonblocking(true);
    // Active expiration loop (100ms cadence) keeps expired keys reclaimed
    // even on connections that never touch them again.
    {
        let st = storage.clone();
        let sd = shutdown.clone();
        let sig = signal.clone();
        let cfg = cfg.clone();
        thread::spawn(move || {
            while !sd.load(Ordering::SeqCst) && !sig() {
                {
                    let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
                    let _ = st.kv_purge_expired(now_ms());
                }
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

fn write_reply_ctl(writer: &Arc<Mutex<TcpStream>>, reply: &RespValue, client: &mut ConnState) -> std::io::Result<()> {
    if client.reply_mode == 1 { return Ok(()); }
    if client.suppress_current_reply { client.suppress_current_reply = false; return Ok(()); }
    if client.skip_next_reply { client.skip_next_reply = false; return Ok(()); }
    write_reply(writer, reply, client.proto)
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
    watch.iter().any(|w| crate::watch::snapshot(w.db, &w.key) != w.version || snapshot_key(storage, w.db, &w.key) != w.snapshot)
}

struct OverlayKvStore {
    base: StorageKvStore,
    current_db: u32,
    map: BTreeMap<(u32, Vec<u8>), Option<KvEntry>>,
    flushed: BTreeSet<u32>,
}
impl OverlayKvStore {
    fn new(base: StorageKvStore, current_db: u32) -> Self {
        OverlayKvStore { base, current_db, map: BTreeMap::new(), flushed: BTreeSet::new() }
    }
    fn commit(self) -> SqlResult<()> {
        let OverlayKvStore { mut base, map, flushed, .. } = self;
        let mut ops = Vec::new();
        for db in flushed {
            if let Ok(rows) = base.storage.kv_all(db) {
                for r in rows { ops.push(KvRawOp::Del { db, key: r.key }); }
            }
        }
        for ((db, key), v) in map {
            match v {
                Some(e) => ops.push(KvRawOp::Put { db, key, value: e.value, expire_at_ms: e.expire_at_ms }),
                None => ops.push(KvRawOp::Del { db, key }),
            }
        }
        if !ops.is_empty() { base.apply_raw(&ops)?; }
        Ok(())
    }
}
impl KvStore for OverlayKvStore {
    fn db(&self) -> u32 { self.current_db }
    fn select_db(&mut self, db: u32) { self.current_db = db; }
    fn get_raw(&mut self, key: &[u8]) -> SqlResult<Option<KvEntry>> { self.get_in(self.current_db, key) }
    fn get_in(&mut self, db: u32, key: &[u8]) -> SqlResult<Option<KvEntry>> {
        if let Some(v) = self.map.get(&(db, key.to_vec())) { return Ok(v.clone()); }
        if self.flushed.contains(&db) { return Ok(None); }
        self.base.get_in(db, key)
    }
    fn set_raw(&mut self, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.set_in(self.current_db, key, value, expire_at_ms)
    }
    fn set_in(&mut self, db: u32, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
        self.map.insert((db, key.to_vec()), Some(KvEntry { value, expire_at_ms }));
        Ok(())
    }
    fn del_raw(&mut self, key: &[u8]) -> SqlResult<bool> { self.del_in(self.current_db, key) }
    fn del_in(&mut self, db: u32, key: &[u8]) -> SqlResult<bool> {
        let existed = self.get_in(db, key)?.is_some();
        self.map.insert((db, key.to_vec()), None);
        Ok(existed)
    }
    fn apply_raw(&mut self, ops: &[KvRawOp]) -> SqlResult<Vec<bool>> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                KvRawOp::Put { db, key, value, expire_at_ms } => {
                    self.set_in(*db, key, value.clone(), *expire_at_ms)?;
                    out.push(true);
                }
                KvRawOp::Del { db, key } => out.push(self.del_in(*db, key)?),
            }
        }
        Ok(out)
    }
    fn scan_raw(&mut self, cursor: u64, count: usize) -> SqlResult<yasql_ir::KvScanResult> {
        let db = self.current_db;
        let mut all: BTreeMap<Vec<u8>, KvEntry> = BTreeMap::new();
        if !self.flushed.contains(&db) {
            let mut c = 0u64;
            loop {
                let (n, page) = self.base.scan_raw(c, 256)?;
                for (k, e) in page { all.insert(k, e); }
                if n == 0 || n == c { break; }
                c = n;
            }
        }
        for ((d, k), v) in &self.map {
            if *d != db { continue; }
            match v { Some(e) => { all.insert(k.clone(), e.clone()); } None => { all.remove(k); } }
        }
        let items: Vec<(Vec<u8>, KvEntry)> = all.into_iter().collect();
        let start = cursor as usize;
        if start >= items.len() { return Ok((0, Vec::new())); }
        let end = (start + count.max(1)).min(items.len());
        let next = if end < items.len() { end as u64 } else { 0 };
        Ok((next, items[start..end].to_vec()))
    }
    fn flush_db(&mut self) -> SqlResult<()> {
        let db = self.current_db;
        self.flushed.insert(db);
        self.map.retain(|(d, _), _| *d != db);
        Ok(())
    }
    fn swap_db(&mut self, a: u32, b: u32) -> SqlResult<()> {
        if a == b { return Ok(()); }
        let mut keys_a = std::collections::BTreeSet::new();
        let mut keys_b = std::collections::BTreeSet::new();
        for r in self.base.storage.kv_all(a)? { keys_a.insert(r.key); }
        for r in self.base.storage.kv_all(b)? { keys_b.insert(r.key); }
        for (db, key) in self.map.keys() {
            if *db == a { keys_a.insert(key.clone()); }
            if *db == b { keys_b.insert(key.clone()); }
        }
        let mut ea = BTreeMap::new();
        let mut eb = BTreeMap::new();
        for k in keys_a { ea.insert(k.clone(), self.get_in(a, &k)?); }
        for k in keys_b { eb.insert(k.clone(), self.get_in(b, &k)?); }
        self.map.retain(|(d, _), _| *d != a && *d != b);
        self.flushed.remove(&a);
        self.flushed.remove(&b);
        for (k, v) in ea {
            self.map.insert((b, k.clone()), v);
            if !eb.contains_key(&k) { self.map.insert((a, k), None); }
        }
        for (k, v) in eb {
            self.map.insert((a, k.clone()), v);
            if !self.map.contains_key(&(b, k.clone())) { self.map.insert((b, k), None); }
        }
        Ok(())
    }
}

fn execute_on_store(cfg: &RedisConfig, store: &mut dyn KvStore, cmd: KvCommand) -> RespValue {
    match cfg.ir_runtime.execute_kv(store, cmd) {
        Ok(v) => v,
        Err(e) => {
            let first = e.msg.split_whitespace().next().unwrap_or("");
            let keep = e.msg.starts_with("ERR ")
                || (!first.is_empty() && first.chars().all(|c| c.is_ascii_uppercase()));
            let msg = if keep { e.msg } else { format!("ERR {}", e.msg) };
            RespValue::Error(msg)
        }
    }
}

#[allow(clippy::type_complexity)]
fn collect_usage(storage: &Arc<dyn Storage>, now: i64) -> (usize, Vec<(u32, Vec<u8>, usize, Option<i64>)>) {
    let mut total = 0usize;
    let mut items = Vec::new();
    for db in 0..16u32 {
        let Ok(rows) = storage.kv_all(db) else { continue };
        for r in rows {
            if r.entry.expire_at_ms.is_some_and(|t| t <= now) {
                let _ = storage.kv_delete(db, &r.key);
                crate::watch::bump(db, &r.key);
                continue;
            }
            let sz = r.key.len() + r.entry.value.len() + 64;
            total += sz;
            items.push((db, r.key, sz, r.entry.expire_at_ms));
        }
    }
    (total, items)
}

fn evict_if_needed(storage: &Arc<dyn Storage>) {
    let max = crate::config::maxmemory() as usize;
    if max == 0 { return; }
    let policy = crate::config::policy();
    if policy == "noeviction" { return; }
    let now = now_ms();
    loop {
        let (total, items) = collect_usage(storage, now);
        if total <= max || items.is_empty() { break; }
        let is_volatile = policy.starts_with("volatile-");
        let idx = match policy.as_str() {
            "volatile-ttl" => items.iter().enumerate().filter(|(_, x)| x.3.is_some()).min_by_key(|(_, x)| x.3).map(|(i, _)| i),
            "allkeys-lru" | "volatile-lru" => items.iter().enumerate()
                .filter(|(_, x)| !is_volatile || x.3.is_some())
                .min_by_key(|(_, x)| (yasql_ir::key_access_meta(x.0, &x.1).0, x.1.clone()))
                .map(|(i, _)| i),
            "allkeys-lfu" | "volatile-lfu" => items.iter().enumerate()
                .filter(|(_, x)| !is_volatile || x.3.is_some())
                .min_by_key(|(_, x)| { let (t, f) = yasql_ir::key_access_meta(x.0, &x.1); (f, t, x.1.clone()) })
                .map(|(i, _)| i),
            "allkeys-random" | "volatile-random" => {
                let candidates: Vec<usize> = items.iter().enumerate()
                    .filter(|(_, x)| !is_volatile || x.3.is_some()).map(|(i, _)| i).collect();
                if candidates.is_empty() { None } else { Some(candidates[(now.unsigned_abs() as usize + total) % candidates.len()]) }
            }
            _ => Some((now.unsigned_abs() as usize + total) % items.len()),
        };
        let Some(idx) = idx else { break; };
        let (db, key, _, _) = &items[idx];
        if storage.kv_delete(*db, key).ok() != Some(true) { break; }
        crate::watch::bump(*db, key);
        crate::stats::evicted(1);
    }
}

fn run_exec_with_overlay(client: &mut ConnState, cfg: &RedisConfig, storage: &Arc<dyn Storage>, writer: &Arc<Mutex<TcpStream>>) -> RespValue {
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
    if dirty { return RespValue::Array(None); }
    let base = match StorageKvStore::new(storage.clone(), client.db) {
        Ok(b) => b,
        Err(e) => return RespValue::Error(format!("ERR storage: {}", e.msg)),
    };
    let mut overlay = OverlayKvStore::new(base, client.db);
    let mut replies = Vec::with_capacity(queue.len());
    crate::commands::set_in_exec(true);
    for argv in queue {
        let top = String::from_utf8_lossy(&argv[0]).to_ascii_uppercase();
        match top.as_str() {
            "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" => {
                let kind = match top.as_str() {
                    "SUBSCRIBE" => SubKind::Channel,
                    "PSUBSCRIBE" => SubKind::Pattern,
                    _ => SubKind::Shard,
                };
                let frames = crate::pubsub::global().subscribe(client.id, kind, &argv[1..], writer, client.proto);
                replies.push(frames.into_iter().next().unwrap_or(RespValue::Null));
                continue;
            }
            "UNSUBSCRIBE" | "PUNSUBSCRIBE" | "SUNSUBSCRIBE" => {
                let kind = match top.as_str() {
                    "UNSUBSCRIBE" => SubKind::Channel,
                    "PUNSUBSCRIBE" => SubKind::Pattern,
                    _ => SubKind::Shard,
                };
                let frames = crate::pubsub::global().unsubscribe(client.id, kind, &argv[1..], writer, client.proto);
                replies.push(frames.into_iter().next().unwrap_or(RespValue::Null));
                continue;
            }
            "PING" if client.proto == 2 && crate::pubsub::global().subscription_count(client.id) > 0 => {
                let msg = argv.get(1).cloned().unwrap_or_default();
                replies.push(RespValue::Array(Some(vec![
                    RespValue::Bulk(Some(b"pong".to_vec())),
                    RespValue::Bulk(Some(msg)),
                ])));
                continue;
            }
            _ => {}
        }
        replies.push(execute_inner_with(&argv, client, cfg, storage, Some(&mut overlay)));
    }
    crate::commands::set_in_exec(false);
    if let Err(e) = overlay.commit() {
        return RespValue::Error(format!("ERR {}", e.msg));
    }
    evict_if_needed(storage);
    RespValue::Array(Some(replies))
}

fn run_exec(client: &mut ConnState, cfg: &RedisConfig, storage: &Arc<dyn Storage>, writer: &Arc<Mutex<TcpStream>>) -> RespValue { run_exec_with_overlay(client, cfg, storage, writer) }

fn execute_inner(
    args: &[Vec<u8>],
    client: &mut ConnState,
    cfg: &RedisConfig,
    storage: &Arc<dyn Storage>,
) -> RespValue {
    execute_inner_with(args, client, cfg, storage, None)
}

fn execute_inner_with(
    args: &[Vec<u8>],
    client: &mut ConnState,
    cfg: &RedisConfig,
    storage: &Arc<dyn Storage>,
    mut overlay: Option<&mut dyn KvStore>,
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
        if top == "SELECT" && matches!(reply, RespValue::Simple(_)) {
            if let Some(ov) = overlay.as_deref_mut() {
                ov.select_db(client.db);
            }
        }
        return reply;
    }
    if top == "SCRIPT" && args.get(1).is_some_and(|a| a.eq_ignore_ascii_case(b"HELP")) {
        return crate::commands::help_reply("script|help");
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
        _ => {
            if let Some(store) = overlay {
                execute_on_store(cfg, store, cmd)
            } else {
                match StorageKvStore::new(storage.clone(), client.db) {
                    Ok(mut store) => execute_on_store(cfg, &mut store, cmd),
                    Err(e) => RespValue::Error(format!("ERR storage: {}", e.msg)),
                }
            }
        }
    }
}

fn top_is_exec(resolved: &crate::commands::Resolved) -> bool { resolved.top == "EXEC" }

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
    crate::stats::connection_open();
    struct StatsGuard;
    impl Drop for StatsGuard { fn drop(&mut self) { crate::stats::connection_close(); } }
    struct ClientIdGuard(u64);
    impl Drop for ClientIdGuard { fn drop(&mut self) { crate::commands::client_closed(self.0); } }
    let _stats_guard = StatsGuard;
    let mut client = ConnState::new(conn_id as u64, &cfg.password, addr, laddr);
    let _client_id_guard = ClientIdGuard(client.id);
    crate::commands::client_opened(&client, Some(writer.clone()));
    let _pubsub_guard = PubSubGuard::new(client.id);
    let mut monitor_guard: Option<MonitorGuard> = None;
    let mut pending_slow: Option<(Vec<Vec<u8>>, Instant)> = None;
    loop {
        if let Some((prev, t0)) = pending_slow.take() {
            let dur = t0.elapsed().as_micros() as i64;
            crate::commands::slowlog_record(dur, &prev, &client.addr, client.name.as_deref());
            crate::commands::latency_record("command", (dur / 1000).max(0));
            let hname = resolve_command(&prev)
                .map(|r| r.display_lower.clone())
                .unwrap_or_else(|_| prev.first().map(|a| String::from_utf8_lossy(a).to_ascii_lowercase()).unwrap_or_default());
            crate::commands::histogram_record(&hname, dur);
        }
        crate::commands::client_sync(&client);
        let args = match read_command(&mut reader) {
            Ok(Some(a)) => a,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let raw = e.to_string();
                let msg = if raw.starts_with("ERR ") { raw } else { format!("ERR {}", raw) };
                let _ = write_reply_ctl(&writer, &RespValue::Error(msg), &mut client);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if args.is_empty() {
            continue;
        }
        pending_slow = Some((args.clone(), Instant::now()));
        let resolved = match resolve_command(&args) {
            Ok(r) => r,
            Err(reply) => {
                if client.multi.is_some() {
                    client.multi_error = true;
                }
                write_reply_ctl(&writer, &reply, &mut client)?;
                continue;
            }
        };
        if let Err(reply) = validate_arity(resolved.spec, args.len()) {
            if top_is_exec(&resolved) {
                let detail = match &reply { RespValue::Error(e) => e.clone(), _ => "ERR syntax error".into() };
                let detail = detail.strip_prefix("ERR ").unwrap_or(&detail);
                let _ = client.multi.take();
                write_reply_ctl(&writer, &RespValue::Error(format!("EXECABORT Transaction discarded because of: {}", detail)), &mut client)?;
                continue;
            }
            if client.multi.is_some() {
                client.multi_error = true;
            }
            write_reply_ctl(&writer, &reply, &mut client)?;
            continue;
        }
        client.last_interaction = Instant::now();
        client.last_cmd = resolved.display_lower.clone();
        crate::stats::command();
        let top = resolved.top;
        if !client.authenticated && !matches!(top, "AUTH" | "HELLO" | "QUIT" | "RESET") {
            write_reply_ctl(&writer, &RespValue::Error("NOAUTH Authentication required.".into()), &mut client)?;
            continue;
        }
        if let Some(reply) = crate::commands::acl_check(&client, &resolved, &args) {
            write_reply_ctl(&writer, &reply, &mut client)?;
            continue;
        }
        if top != "CLIENT" {
            let is_write = resolved.spec.flag_list().iter().any(|f| f.eq_ignore_ascii_case("write"));
            crate::commands::wait_if_paused(is_write);
        }
        if top == "SHUTDOWN" {
            let mut abort = false;
            let mut bad = false;
            for a in args.iter().skip(1) {
                match String::from_utf8_lossy(a).to_ascii_uppercase().as_str() {
                    "NOSAVE" | "SAVE" | "NOW" | "FORCE" => {}
                    "ABORT" => abort = true,
                    _ => bad = true,
                }
            }
            if bad {
                write_reply_ctl(&writer, &RespValue::Error("ERR syntax error".into()), &mut client)?;
                continue;
            }
            if abort {
                write_reply_ctl(&writer, &RespValue::Error("ERR No shutdown in progress.".into()), &mut client)?;
                continue;
            }
            let _ = writer.lock().unwrap_or_else(|e| e.into_inner()).flush();
            std::process::exit(0);
        }
        if top == "MONITOR" {
            crate::monitor::global().add(client.id, writer.clone());
            monitor_guard = Some(MonitorGuard::new(client.id));
            write_reply_ctl(&writer, &RespValue::Simple("OK".into()), &mut client)?;
            continue;
        }
        if client.proto == 2
            && pubsub_hub().subscription_count(client.id) > 0
            && !matches!(
                top,
                "SUBSCRIBE" | "UNSUBSCRIBE" | "PSUBSCRIBE" | "PUNSUBSCRIBE"
                    | "SSUBSCRIBE" | "SUNSUBSCRIBE" | "PING" | "QUIT" | "RESET"
            )
        {
            let msg = if top == "EXEC" {
                format!(
                    "EXECABORT Transaction discarded because of: Can't execute '{}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context",
                    resolved.display_lower
                )
            } else {
                format!(
                    "ERR Can't execute '{}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context",
                    resolved.display_lower
                )
            };
            write_reply_ctl(&writer, &RespValue::Error(msg), &mut client)?;
            continue;
        }
        if monitor_guard.is_none() {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let mut line = format!(
                "{}.{:06} [{} {}]",
                now.as_secs(),
                now.subsec_micros(),
                client.db,
                client.addr
            );
            for a in &args {
                let escaped: String = String::from_utf8_lossy(a)
                    .chars()
                    .flat_map(|c| match c {
                        '\\' => "\\".chars().collect::<Vec<_>>(),
                        '"' => "\\\"".chars().collect(),
                        '\n' => "\\n".chars().collect(),
                        '\r' => "\\r".chars().collect(),
                        c => vec![c],
                    })
                    .collect();
                line.push_str(&format!(" \"{}\"", escaped));
            }
            crate::monitor::global().broadcast(&line);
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
                write_reply_ctl(&writer, &reply, &mut client)?;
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
                write_reply_ctl(&writer, &reply, &mut client)?;
                continue;
            }
            "WATCH" => {
                if client.multi.is_some() {
                    write_reply_ctl(&writer, &RespValue::Error("ERR WATCH inside MULTI is not allowed".into()), &mut client)?;
                    continue;
                }
                for key in &args[1..] {
                    let snapshot = snapshot_key(&storage, client.db, key);
                    let version = crate::watch::snapshot(client.db, key);
                    client.watch.push(WatchEntry { db: client.db, key: key.clone(), snapshot, version });
                }
                write_reply_ctl(&writer, &RespValue::Simple("OK".into()), &mut client)?;
                continue;
            }
            "UNWATCH" => {
                if let Some(q) = client.multi.as_mut() {
                    q.push(args.clone());
                    write_reply_ctl(&writer, &RespValue::Simple("QUEUED".into()), &mut client)?;
                } else {
                    client.watch.clear();
                    write_reply_ctl(&writer, &RespValue::Simple("OK".into()), &mut client)?;
                }
                continue;
            }
            "EXEC" => {
                let reply = run_exec(&mut client, &cfg, &storage, &writer);
                write_reply_ctl(&writer, &reply, &mut client)?;
                continue;
            }
            _ => {}
        }
        if let Some(q) = client.multi.as_mut() {
            q.push(args.clone());
            write_reply_ctl(&writer, &RespValue::Simple("QUEUED".into()), &mut client)?;
            continue;
        }
        if let Some(reply) = handle_pubsub_top(&args, top, &mut client, &writer) {
            if let Some(reply) = reply {
                write_reply_ctl(&writer, &reply, &mut client)?;
            }
            continue;
        }
        if let Some(reply) = handle_blocking(&args, top, &mut client, &cfg, &storage) {
            write_reply_ctl(&writer, &reply, &mut client)?;
            continue;
        }
        let maxmem_cfg = crate::config::maxmemory();
        let denyoom_cmd = resolved.spec.flag_list().iter().any(|f| f.eq_ignore_ascii_case("denyoom"));
        let tiny_baseline_oom = maxmem_cfg > 0 && maxmem_cfg < 64;
        if maxmem_cfg > 0
            && denyoom_cmd
            && (tiny_baseline_oom
                || (crate::config::policy() == "noeviction"
                    && collect_usage(&storage, now_ms()).0 > maxmem_cfg as usize))
        {
            write_reply_ctl(&writer, &RespValue::Error("OOM command not allowed when used memory > 'maxmemory'.".into()), &mut client)?;
            continue;
        }
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            let r = execute_inner(&args, &mut client, &cfg, &storage);
            evict_if_needed(&storage);
            r
        };
        if !matches!(reply, RespValue::Error(_)) {
            crate::commands::touch_command_keys(client.db, &args);
            let is_write = resolved.spec.flag_list().iter().any(|f| f.eq_ignore_ascii_case("write"));
            if is_write {
                crate::commands::notify_tracking(client.id, &args);
            } else {
                crate::commands::track_read_command(&mut client, &resolved, &args);
            }
        }
        if !(top == "CLIENT" && resolved.sub == Some("CACHING")) {
            client.tracking_caching = None;
        }
        crate::commands::client_sync(&client);
        write_reply_ctl(&writer, &reply, &mut client)?;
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
        "HELP" => crate::commands::help_reply("pubsub|help"),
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
    if top == "PING" && client.proto == 2 && hub.subscription_count(client.id) > 0 {
        let msg = args.get(1).cloned().unwrap_or_default();
        return Some(Some(RespValue::Array(Some(vec![
            RespValue::Bulk(Some(b"pong".to_vec())),
            RespValue::Bulk(Some(msg)),
        ]))));
    }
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

fn blocked_clients() -> &'static Mutex<HashMap<u64, u8>> {
    static BLOCKED: OnceLock<Mutex<HashMap<u64, u8>>> = OnceLock::new();
    BLOCKED.get_or_init(|| Mutex::new(HashMap::new()))
}
pub(crate) fn request_unblock(id: u64, error_mode: bool) -> bool {
    let mut m = blocked_clients().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = m.get_mut(&id) {
        *v = if error_mode { 2 } else { 1 };
        true
    } else { false }
}
struct BlockGuard(u64);
impl Drop for BlockGuard {
    fn drop(&mut self) { blocked_clients().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0); }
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
    let _block_guard = BlockGuard(client.id);
    blocked_clients().lock().unwrap_or_else(|e| e.into_inner()).insert(client.id, 0);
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
        let sig = blocked_clients().lock().unwrap_or_else(|e| e.into_inner()).get(&client.id).copied().unwrap_or(0);
        if sig == 1 { return Some(RespValue::Array(None)); }
        if sig == 2 { return Some(RespValue::Error("UNBLOCKED client unblocked via CLIENT UNBLOCK".into())); }
        let reply = {
            let _guard = cfg.ir_runtime.kv_lock_handle().lock().unwrap_or_else(|e| e.into_inner());
            let r = execute_inner(&attempt_args, client, cfg, storage);
            evict_if_needed(storage);
            r
        };
        let waiting = matches!(reply, RespValue::Array(None) | RespValue::Bulk(None));
        if !waiting {
            return Some(reply);
        }
        let now = Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                // Redis blocking commands return an empty array in RESP2 and
                // null in RESP3 on timeout (including BRPOPLPUSH/BZPOPMIN).
                return Some(RespValue::Array(None));
            }
            let remain = (deadline - now).min(Duration::from_millis(10));
            thread::sleep(remain);
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
}
