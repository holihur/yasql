use super::*;
use super::conn::{log_query_error, AckGate};
use super::query::session_status;

/// Strict scanner for the common single-row literal INSERT shape. Returns
/// `None` (caller falls back to the full parser/executor) on any syntax or
/// value shape not covered, preserving all error messages and semantics.
fn pin_thread_cpu(cpu: usize) {
    if let Ok(link) = std::fs::read_link("/proc/thread-self") {
        if let Some(tid) = link.file_name().and_then(|s| s.to_str()) {
            let _ = std::process::Command::new("taskset")
                .args(["-pc", &cpu.to_string(), tid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

fn pin_roles_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let env_on = std::env::var("YASQL_PIN_ROLES")
            .map(|v| v == "1")
            .unwrap_or(false);
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        env_on && cpus >= 2
    })
}

struct InlineText {
    buf: [u8; 128],
    len: u8,
    heap: Option<String>,
}

impl InlineText {
    fn new(s: &str) -> InlineText {
        if s.len() <= 128 {
            let mut buf = [0u8; 128];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            InlineText { buf, len: s.len() as u8, heap: None }
        } else {
            InlineText { buf: [0u8; 128], len: 0, heap: Some(s.to_string()) }
        }
    }
    fn as_str(&self) -> &str {
        match &self.heap {
            Some(s) => s.as_str(),
            None => utf8_slice(&self.buf[..self.len as usize]),
        }
    }
}

fn utf8_slice(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or("")
}

thread_local! {
    static DEFERRED_HANDOFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(super) fn mark_deferred_handoff() {
    DEFERRED_HANDOFF.with(|c| c.set(true));
}
pub(super) fn take_deferred_handoff() -> bool {
    DEFERRED_HANDOFF.with(|c| c.replace(false))
}

pub(super) struct SimpleInsertScan<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> SimpleInsertScan<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn kw(&mut self, word: &str) -> bool {
        self.ws();
        let w = word.as_bytes();
        if self.i + w.len() <= self.b.len()
            && self.b[self.i..self.i + w.len()].eq_ignore_ascii_case(w)
        {
            let after = self.b.get(self.i + w.len()).copied();
            if after.is_none() || !after.unwrap().is_ascii_alphanumeric() {
                self.i += w.len();
                return true;
            }
        }
        false
    }
    fn byte(&mut self, c: u8) -> bool {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn ident(&mut self) -> Option<&'a str> {
        self.ws();
        let start = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_alphanumeric() || c == b'_' {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start {
            return None;
        }
        std::str::from_utf8(&self.b[start..self.i]).ok()
    }
    fn value(&mut self) -> Option<Value> {
        self.ws();
        if self.b.get(self.i) == Some(&b'\'') {
            self.i += 1;
            let start = self.i;
            while let Some(&c) = self.b.get(self.i) {
                if c == b'\'' {
                    let s = std::str::from_utf8(&self.b[start..self.i]).ok()?.to_string();
                    self.i += 1;
                    return Some(Value::Str(s));
                }
                if c == b'\\' {
                    return None;
                }
                self.i += 1;
            }
            return None;
        }
        let start = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        let digits = self.i;
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_digit() {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == digits {
            self.i = start;
            return None;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).ok()?;
        s.parse::<i64>().ok().map(Value::Int)
    }
}

pub(super) enum FastInsertResult {
    Respond(SqlResult<(u64, u64)>),
    Deferred,
}

pub(super) enum FastUpdateResult {
    Respond(SqlResult<u64>),
    Deferred,
}

struct RatePacer {
    interval_ns: u64,
    next_ns: std::sync::atomic::AtomicU64,
    origin: std::time::Instant,
}

fn rate_pacer() -> Option<&'static RatePacer> {
    static PACER: std::sync::OnceLock<Option<RatePacer>> = std::sync::OnceLock::new();
    PACER
        .get_or_init(|| {
            let rate: u64 = std::env::var("YASQL_READ_RATE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if rate == 0 {
                None
            } else {
                Some(RatePacer {
                    interval_ns: 1_000_000_000 / rate.max(1),
                    next_ns: std::sync::atomic::AtomicU64::new(0),
                    origin: std::time::Instant::now(),
                })
            }
        })
        .as_ref()
}

impl RatePacer {
    fn pace(&self) {
        let now = self.origin.elapsed().as_nanos() as u64;
        let mut cur = self.next_ns.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            let slot = cur.max(now);
            let next = slot + self.interval_ns;
            match self.next_ns.compare_exchange_weak(
                cur,
                next,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if slot > now {
                        std::thread::sleep(std::time::Duration::from_nanos(slot - now));
                    }
                    return;
                }
                Err(c) => cur = c,
            }
        }
    }
}

struct ReaderPacer {
    limit: usize,
    hold_us: u64,
    active: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

fn reader_pacer() -> &'static ReaderPacer {
    static PACER: std::sync::OnceLock<ReaderPacer> = std::sync::OnceLock::new();
    PACER.get_or_init(|| {
        let limit = std::env::var("YASQL_READ_SLOTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1usize);
        let hold_us = std::env::var("YASQL_READ_HOLD_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10u64);
        ReaderPacer {
            limit,
            hold_us,
            active: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
        }
    })
}

impl ReaderPacer {
    fn enter(&self) {
        if self.limit == 0 {
            return;
        }
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *guard >= self.limit {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        *guard += 1;
    }
    fn leave(&self) {
        if self.limit == 0 {
            return;
        }
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        self.cv.notify_one();
    }
}

fn encode_ok_raw_packet(affected: u64, last_insert_id: u64, status: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.push(0x00);
    push_lenenc_int(&mut buf, affected);
    push_lenenc_int(&mut buf, last_insert_id);
    buf.extend_from_slice(&status.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    let len = buf.len() - 4;
    buf[0] = (len & 0xff) as u8;
    buf[1] = ((len >> 8) & 0xff) as u8;
    buf[2] = ((len >> 16) & 0xff) as u8;
    buf
}

fn encode_raw_packet(payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut buf = Vec::with_capacity(len + 4);
    buf.push((len & 0xff) as u8);
    buf.push(((len >> 8) & 0xff) as u8);
    buf.push(((len >> 16) & 0xff) as u8);
    buf.push(1);
    buf.extend_from_slice(payload);
    buf
}

pub(super) struct FastInsertPlan {
    storage: usize,
    version: u64,
    db: String,
    table: String,
    qual: String,
    schema: Arc<crate::storage::TableSchema>,
    auto_idx: Option<usize>,
    auto_pk_safe: bool,
}

pub(super) fn auto_pk_safe_schema(schema: &crate::storage::TableSchema) -> bool {
    if !schema.foreign_keys.is_empty() || !schema.uniques.is_empty() {
        return false;
    }
    if schema.indexes.iter().any(|ix| ix.unique) {
        return false;
    }
    let mut pk = None;
    let mut count = 0usize;
    for (i, c) in schema.columns.iter().enumerate() {
        if c.primary_key {
            pk = Some(i);
            count += 1;
        }
    }
    if count != 1 {
        return false;
    }
    matches!(schema.auto_increment_column(), Some(ai) if pk == Some(ai))
}

thread_local! {
    static FAST_INSERT_PLAN: RefCell<Option<Rc<FastInsertPlan>>> = const { RefCell::new(None) };
}

/// Fast path for a single-row literal INSERT when running as root in
/// autocommit mode on a table without triggers/foreign keys. Returns `None`
/// to fall back to the generic engine whenever any condition is not met or an
/// error needs exact generic handling.
pub(super) fn fast_root_insert(
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
    cfg: &Arc<Config>,
    ack_stream: Option<&Arc<std::net::TcpStream>>,
    ack_gate: Option<&Arc<AckGate>>,
) -> Option<FastInsertResult> {
    if !session.autocommit || session.txn.is_some() || !session.user.eq_ignore_ascii_case("root") {
        return None;
    }
    if pin_roles_enabled() {
        thread_local! {
            static PINNED_W: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if !PINNED_W.with(|c| c.get()) {
            PINNED_W.with(|c| c.set(true));
            pin_thread_cpu(0);
        }
    }
    let mut sc = SimpleInsertScan { b: sql.as_bytes(), i: 0 };
    if !sc.kw("INSERT") || !sc.kw("INTO") {
        return None;
    }
    let table = sc.ident()?;
    if storage.has_active_locks() {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    let version = storage.metadata_version();
    let plan = if let Some(ver) = version {
        let cached = FAST_INSERT_PLAN.with(|c| c.borrow().clone());
        if let Some(p) = cached {
            if p.storage == sid
                && p.version == ver
                && p.table == table
                && p.db == session.db_name()
            {
                p
            } else {
                let qual = format!("{}.{}", session.db_name(), table);
                let schema = storage.schema_arc(&qual)?;
                if !schema.foreign_keys.is_empty()
                    || schema
                        .indexes
                        .iter()
                        .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
                    || storage.needs_implicit_txn(&qual)
                {
                    return None;
                }
                let auto_idx = schema.auto_increment_column();
                let auto_pk_safe = auto_pk_safe_schema(&schema);
                let p = Rc::new(FastInsertPlan {
                    storage: sid,
                    version: ver,
                    db: session.db_name().to_string(),
                    table: table.to_string(),
                    qual,
                    schema,
                    auto_idx,
                    auto_pk_safe,
                });
                FAST_INSERT_PLAN.with(|c| *c.borrow_mut() = Some(p.clone()));
                p
            }
        } else {
            let qual = format!("{}.{}", session.db_name(), table);
            let schema = storage.schema_arc(&qual)?;
            if !schema.foreign_keys.is_empty()
                || schema
                    .indexes
                    .iter()
                    .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
                || storage.needs_implicit_txn(&qual)
            {
                return None;
            }
            let auto_idx = schema.auto_increment_column();
            let auto_pk_safe = auto_pk_safe_schema(&schema);
            let p = Rc::new(FastInsertPlan {
                storage: sid,
                version: ver,
                db: session.db_name().to_string(),
                table: table.to_string(),
                qual,
                schema,
                auto_idx,
                auto_pk_safe,
            });
            FAST_INSERT_PLAN.with(|c| *c.borrow_mut() = Some(p.clone()));
            p
        }
    } else {
        let qual = format!("{}.{}", session.db_name(), table);
        let schema = storage.schema_arc(&qual)?;
        if !schema.foreign_keys.is_empty()
            || schema
                .indexes
                .iter()
                .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
            || storage.needs_implicit_txn(&qual)
        {
            return None;
        }
        let auto_idx = schema.auto_increment_column();
        let auto_pk_safe = auto_pk_safe_schema(&schema);
        Rc::new(FastInsertPlan {
            storage: sid,
            version: 0,
            db: session.db_name().to_string(),
            table: table.to_string(),
            qual,
            schema,
            auto_idx,
            auto_pk_safe,
        })
    };
    let qual = &plan.qual;
    let schema = &plan.schema;
    let cols = &schema.columns;
    let mut row: Vec<Value> = cols
        .iter()
        .map(|c| c.default.clone().unwrap_or(Value::Null))
        .collect();
    let mut seen: [usize; 16] = [usize::MAX; 16];
    let mut nseen = 0usize;
    if !sc.byte(b'(') {
        return None;
    }
    loop {
        let name = sc.ident()?;
        let idx = schema.find_column(name)?;
        if nseen >= seen.len() || seen[..nseen].contains(&idx) {
            return None;
        }
        seen[nseen] = idx;
        nseen += 1;
        if sc.byte(b',') {
            continue;
        }
        if sc.byte(b')') {
            break;
        }
        return None;
    }
    if !sc.kw("VALUES") || !sc.byte(b'(') {
        return None;
    }
    let mut nvals = 0usize;
    loop {
        let val = sc.value()?;
        if nvals >= nseen {
            return None;
        }
        let idx = seen[nvals];
        let col = &cols[idx];
        let tn = col.type_name.as_bytes();
        let starts_ci = |prefix: &str| {
            tn.len() >= prefix.len()
                && tn[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        };
        if starts_ci("set(") || starts_ci("enum(") || starts_ci("year") {
            return None;
        }
        row[idx] = match (col.ty, val) {
            (DataType::Int | DataType::BigInt, Value::Int(n)) => Value::Int(n),
            (DataType::VarChar(n), Value::Str(s)) if s.chars().count() <= n as usize => {
                Value::Str(s)
            }
            (DataType::Text, Value::Str(s)) => Value::Str(s),
            _ => return None,
        };
        nvals += 1;
        if sc.byte(b',') {
            continue;
        }
        if sc.byte(b')') {
            break;
        }
        return None;
    }
    if nvals != nseen {
        return None;
    }
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    for (i, c) in cols.iter().enumerate() {
        if !c.nullable && row[i].is_null() && !c.auto_increment {
            return None;
        }
    }
    let auto_idx = plan.auto_idx;
    if let (Some(ai), Some(stream), true) = (
        auto_idx,
        ack_stream,
        storage.supports_deferred_insert(),
    ) {
        let status = session_status(session);
        let cfg2 = cfg.clone();
        let db2 = InlineText::new(session.db_name());
        let sql2 = InlineText::new(sql);
        let stream2 = stream.clone();
        let hold = ack_gate.map(|gate| gate.hold());
        let reactor_shard = super::conn::reactor_sink_shard();
        let callback = Box::new(move |res: SqlResult<(u64, u64)>| {
            let bytes = match res {
                Ok((affected, last)) => encode_ok_raw_packet(affected, last, status),
                Err(e) => {
                    log_query_error(&cfg2, &e, db2.as_str(), sql2.as_str());
                    let payload = err_packet(e.code, e.state, &e.msg);
                    encode_raw_packet(&payload)
                }
            };
            if let Some(shard) = reactor_shard {
                super::conn::reactor_push_ack(shard, stream2.clone(), bytes);
            } else {
                let mut s = stream2.as_ref();
                let _ = s.write_all(&bytes);
                let _ = s.flush();
            }
            drop(hold);
        });
        let auto_assigned = crate::storage::needs_auto_value(row.get(ai));
        let auto_only = plan.auto_pk_safe && auto_assigned;
        return match storage.insert_auto_row_deferred(qual, row, ai, auto_only, callback) {
            Ok(true) => {
                mark_deferred_handoff();
                Some(FastInsertResult::Deferred)
            }
            Ok(false) => None,
            Err(e) => Some(FastInsertResult::Respond(Err(e))),
        };
    }
    let result = match auto_idx {
        Some(ai) => storage.insert_auto(qual, vec![row], ai).map(|o| {
            let last = o.auto_ids.last().copied().unwrap_or(0).max(0) as u64;
            (o.row_ids.len() as u64, last)
        }),
        None => storage.insert(qual, vec![row]).map(|o| (o.row_ids.len() as u64, 0)),
    };
    Some(FastInsertResult::Respond(result))
}

/// Fast path for root autocommit simple `UPDATE t SET c = c +/- lit WHERE k = lit`
/// on non-indexed integer columns with a single-column unique/PK key.
pub(super) fn fast_root_update(
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
    cfg: &Arc<Config>,
    ack_stream: Option<&Arc<std::net::TcpStream>>,
    ack_gate: Option<&Arc<AckGate>>,
) -> Option<FastUpdateResult> {
    if !session.autocommit || session.txn.is_some() || !session.user.eq_ignore_ascii_case("root") {
        return None;
    }
    let mut sc = SimpleInsertScan { b: sql.as_bytes(), i: 0 };
    if !sc.kw("UPDATE") {
        return None;
    }
    let table = sc.ident()?;
    if !sc.kw("SET") {
        return None;
    }
    let set_col = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let src_col = sc.ident()?;
    if !set_col.eq_ignore_ascii_case(src_col) {
        return None;
    }
    sc.ws();
    let sign: i64 = match sc.b.get(sc.i) {
        Some(b'+') => {
            sc.i += 1;
            1
        }
        Some(b'-') => {
            sc.i += 1;
            -1
        }
        _ => return None,
    };
    let delta = match sc.value()? {
        Value::Int(n) => n.checked_mul(sign)?,
        _ => return None,
    };
    if !sc.kw("WHERE") {
        return None;
    }
    let key_col = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let key_val = match sc.value()? {
        Value::Int(n) => n,
        _ => return None,
    };
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    let qual = format!("{}.{}", session.db_name(), table);
    if storage.has_views() || storage.has_active_locks() || storage.needs_implicit_txn(&qual) {
        return None;
    }
    let schema = storage.schema_arc(&qual)?;
    let col_idx = schema.find_column(set_col)?;
    let key_idx = schema.find_column(key_col)?;
    let col = schema.columns.get(col_idx)?;
    if !matches!(col.ty, DataType::Int | DataType::BigInt)
        || col.primary_key
        || col.unique
        || col.auto_increment
    {
        return None;
    }
    if schema.uniques.iter().any(|g| g.contains(&col_idx))
        || schema.indexes.iter().any(|ix| ix.columns.contains(&col_idx))
        || schema.columns[key_idx].primary_key
            && schema.columns.iter().filter(|c| c.primary_key).count() != 1
    {
        return None;
    }
    let key_unique = (schema.columns.iter().filter(|c| c.primary_key).count() == 1
        && schema.columns[key_idx].primary_key)
        || schema.column_is_unique(key_idx);
    if !key_unique {
        return None;
    }
    if let (Some(stream), true) = (ack_stream, storage.supports_deferred_increment()) {
        let status = session_status(session);
        let cfg2 = cfg.clone();
        let db2 = session.db_name().to_string();
        let sql2 = sql.to_string();
        let stream2 = stream.clone();
        let hold = ack_gate.map(|gate| gate.hold());
        let reactor_shard = super::conn::reactor_sink_shard();
        let callback = Box::new(move |res: SqlResult<u64>| {
            let bytes = match res {
                Ok(affected) => encode_ok_raw_packet(affected, 0, status),
                Err(e) => {
                    log_query_error(&cfg2, &e, &db2, &sql2);
                    let payload = err_packet(e.code, e.state, &e.msg);
                    encode_raw_packet(&payload)
                }
            };
            if let Some(shard) = reactor_shard {
                super::conn::reactor_push_ack(shard, stream2.clone(), bytes);
            } else {
                let mut s = stream2.as_ref();
                let _ = s.write_all(&bytes);
                let _ = s.flush();
            }
            drop(hold);
        });
        return match storage.increment_by_unique_deferred(
            &qual,
            &[key_idx],
            &[Value::Int(key_val)],
            &[(col_idx, delta)],
            callback,
        ) {
            Ok(true) => {
                mark_deferred_handoff();
                Some(FastUpdateResult::Deferred)
            }
            Ok(false) => None,
            Err(e) => Some(FastUpdateResult::Respond(Err(e))),
        };
    }
    match storage.increment_by_unique(
        &qual,
        &[key_idx],
        &[Value::Int(key_val)],
        &[(col_idx, delta)],
    ) {
        Ok(Some(affected)) => Some(FastUpdateResult::Respond(Ok(affected))),
        Ok(None) => None,
        Err(_) => None,
    }
}

pub(super) struct FastSelectPlan {
    storage: usize,
    version: u64,
    db: String,
    sql: String,
    qual: String,
    table: String,
    proj_names: Vec<String>,
    proj_idx: Vec<usize>,
    out_cols: Vec<Column>,
    filter_col: usize,
    filter_name: String,
    filter_key: Value,
    order_name: Option<String>,
    order: Option<(usize, bool)>,
    limit: Option<usize>,
    header: Vec<u8>,
    next_seq: u8,
}

thread_local! {
    static FAST_SELECT_PLANS: RefCell<Vec<Rc<FastSelectPlan>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn store_select_plan(plan: Rc<FastSelectPlan>) {
    FAST_SELECT_PLANS.with(|c| {
        let mut cache = c.borrow_mut();
        cache.retain(|p| p.sql != plan.sql || p.db != plan.db);
        cache.insert(0, plan);
        cache.truncate(4);
    });
}

pub(super) fn push_select_header_packet(buf: &mut Vec<u8>, seq: &mut u8, payload: &[u8]) {
    let len = payload.len();
    buf.push((len & 0xff) as u8);
    buf.push(((len >> 8) & 0xff) as u8);
    buf.push(((len >> 16) & 0xff) as u8);
    buf.push(*seq);
    *seq = seq.wrapping_add(1);
    buf.extend_from_slice(payload);
}

pub(super) fn build_select_header(cols: &[Column], status: u16) -> (Vec<u8>, u8) {
    let mut buf = Vec::with_capacity(128);
    let mut seq = 1u8;
    let mut count = Vec::with_capacity(9);
    push_lenenc_int(&mut count, cols.len() as u64);
    push_select_header_packet(&mut buf, &mut seq, &count);
    for c in cols {
        push_select_header_packet(&mut buf, &mut seq, &column_def_packet_with_charset(c, "", Some(255)));
    }
    push_select_header_packet(&mut buf, &mut seq, &eof_packet(0, status));
    (buf, seq)
}

pub(super) fn execute_select_plan(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    plan: &FastSelectPlan,
    filter_key: &Value,
) -> io::Result<()> {
    let ts = storage.current_ts();
    let key = std::slice::from_ref(filter_key);
    let status = session_status(session);
    if status != SERVER_STATUS_AUTOCOMMIT
        || !io.try_write_result_header(&plan.header, plan.next_seq)
    {
        io.write_column_count(plan.out_cols.len() as u64)?;
        for c in &plan.out_cols {
            io.write_column_def_with_charset(c, "", Some(super::query::result_charset_id(session)))?;
        }
        io.write_eof_packet(0, status)?;
    }
    let visited = if let Some((order_col, desc)) = plan.order {
        storage.visit_eq_topk_by_col_at(
            &plan.qual,
            &[plan.filter_col],
            key,
            ts,
            order_col,
            desc,
            plan.limit.unwrap_or(usize::MAX),
            &mut |vals| {
                io.write_text_row_projected_cols(vals, &plan.proj_idx, &plan.out_cols)
            },
        )
    } else {
        storage.visit_unique_row_at(
            &plan.qual,
            &[plan.filter_col],
            key,
            ts,
            &mut |vals| {
                io.write_text_row_projected_cols(vals, &plan.proj_idx, &plan.out_cols)
            },
        )
    };
    if let Some(res) = visited {
        res?;
    } else {
        let rows = if let Some((order_col, desc)) = plan.order {
            storage
                .index_eq_topk_by_col_at(
                    &plan.qual,
                    &[plan.filter_col],
                    key,
                    ts,
                    order_col,
                    desc,
                    plan.limit.unwrap_or(usize::MAX),
                )
                .unwrap_or_default()
        } else {
            match storage.unique_row_at(&plan.qual, &[plan.filter_col], key, ts) {
                Ok(Some(r)) => vec![r],
                _ => Vec::new(),
            }
        };
        for row in &rows {
            io.write_text_row_projected_cols(&row.values, &plan.proj_idx, &plan.out_cols)?;
        }
    }
    io.write_eof_packet(0, status)
}

/// Text-level fast path for the common literal single-table SELECT form
/// (`SELECT c... FROM t WHERE col = int [ORDER BY pk [DESC|ASC] LIMIT n]`).
/// It avoids AST parsing/query-cache moves and, for repeated structural
/// queries with different literal keys, reuses a schema-validated plan.
pub(super) fn fast_root_select_text(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
) -> Option<io::Result<()>> {
    let fast_wal = storage.kind() == crate::storage::StorageKind::FastWal;
    if fast_wal {
        if pin_roles_enabled() {
            thread_local! {
                static PINNED_R: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            }
            if !PINNED_R.with(|c| c.get()) {
                PINNED_R.with(|c| c.set(true));
                pin_thread_cpu(1);
            }
        }
        loop {
            if let Some(gate) = storage.reader_gate() {
                gate.wait();
            }
            if let Some(pacer) = rate_pacer() {
                pacer.pace();
            }
            if let Some(gate) = storage.reader_gate() {
                if !gate.is_open() {
                    continue;
                }
            }
            break;
        }
        reader_pacer().enter();
    }
    let result = fast_root_select_text_inner(io, storage, session, sql);
    if fast_wal {
        if let Some(Ok(())) = &result {
            let pacer = reader_pacer();
            let _ = io.flush_pending();
            if pacer.hold_us > 0 {
                static SPIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let spin = *SPIN.get_or_init(|| {
                    std::env::var("YASQL_READ_SPIN")
                        .map(|v| v == "1")
                        .unwrap_or(false)
                });
                if spin && pacer.hold_us <= 200 {
                    let start = std::time::Instant::now();
                    let dur = std::time::Duration::from_micros(pacer.hold_us);
                    while start.elapsed() < dur {
                        std::hint::spin_loop();
                    }
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(pacer.hold_us));
                }
            }
        }
        reader_pacer().leave();
    }
    result
}

fn fast_root_select_text_inner(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    sql: &str,
) -> Option<io::Result<()>> {
    if !session.autocommit
        || session.txn.is_some()
        || !session.user.eq_ignore_ascii_case("root")
        || session.isolation == crate::types::IsolationLevel::Serializable
        || session.isolation == crate::types::IsolationLevel::ReadUncommitted
        || crate::storage::dirty_view_conn().is_some()
        || storage.has_views()
        || storage.has_active_locks()
    {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    let version = storage.metadata_version();
    if let Some(ver) = version {
        let cached = FAST_SELECT_PLANS.with(|c| {
            c.borrow()
                .iter()
                .find(|p| {
                    p.storage == sid
                        && p.version == ver
                        && p.sql == sql
                        && p.db == session.db_name()
                })
                .cloned()
        });
        if let Some(plan) = cached {
            return Some(execute_select_plan(
                io,
                storage,
                session,
                &plan,
                &plan.filter_key,
            ));
        }
    }
    let mut sc = SimpleInsertScan {
        b: sql.as_bytes(),
        i: 0,
    };
    if !sc.kw("SELECT") {
        return None;
    }
    let mut proj_names = [""; 16];
    let mut nproj = 0usize;
    loop {
        let name = sc.ident()?;
        if nproj >= proj_names.len() {
            return None;
        }
        proj_names[nproj] = name;
        nproj += 1;
        if sc.byte(b',') {
            continue;
        }
        break;
    }
    if !sc.kw("FROM") {
        return None;
    }
    let table = sc.ident()?;
    if !sc.kw("WHERE") {
        return None;
    }
    let filter_name = sc.ident()?;
    if !sc.byte(b'=') {
        return None;
    }
    let filter_int = match sc.value()? {
        Value::Int(n) => n,
        _ => return None,
    };
    let order_opt = if sc.kw("ORDER") {
        if !sc.kw("BY") {
            return None;
        }
        let oname = sc.ident()?;
        let desc = if sc.kw("DESC") {
            true
        } else {
            let _ = sc.kw("ASC");
            false
        };
        if !sc.kw("LIMIT") {
            return None;
        }
        let limit = match sc.value()? {
            Value::Int(n) if n >= 0 => n as usize,
            _ => return None,
        };
        Some((oname, desc, limit))
    } else {
        None
    };
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    if let Some(ver) = version {
        let cached = FAST_SELECT_PLANS.with(|c| {
            let cache = c.borrow();
            cache
                .iter()
                .find(|p| {
                    if p.storage != sid
                        || p.version != ver
                        || p.db != session.db_name()
                        || p.table != table
                        || p.filter_name != filter_name
                        || p.order_name.as_deref() != order_opt.map(|o| o.0)
                        || p.proj_names.len() != nproj
                        || !p
                            .proj_names
                            .iter()
                            .zip(proj_names[..nproj].iter())
                            .all(|(a, b)| a == b)
                    {
                        return false;
                    }
                    match (p.order.as_ref(), order_opt) {
                        (None, None) => p.limit.is_none(),
                        (Some((_, pd)), Some((_, desc, lim))) => *pd == desc && p.limit == Some(lim),
                        _ => false,
                    }
                })
                .cloned()
        });
        if let Some(plan) = cached {
            let key = Value::Int(filter_int);
            return Some(execute_select_plan(io, storage, session, &plan, &key));
        }
    }
    let qual = format!("{}.{}", session.db_name(), table);
    let schema = storage.schema_arc(&qual)?;
    let filter_col = schema.find_column(filter_name)?;
    if !matches!(
        schema.columns[filter_col].ty,
        DataType::Int | DataType::BigInt
    ) {
        return None;
    }
    let mut proj_idx: Vec<usize> = Vec::with_capacity(nproj);
    let mut out_cols: Vec<Column> = Vec::with_capacity(nproj);
    for &name in &proj_names[..nproj] {
        let idx = schema.find_column(name)?;
        let mut c = schema.columns[idx].clone();
        if c.name.as_ref() != name {
            c.name = name.into();
        }
        proj_idx.push(idx);
        out_cols.push(c);
    }
    let order_info = match order_opt {
        None => {
            let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
            let unique_single = (pk_count == 1 && schema.columns[filter_col].primary_key)
                || schema.column_is_unique(filter_col);
            if !unique_single {
                return None;
            }
            None
        }
        Some((oname, desc, limit)) => {
            let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
            if pk_count != 1 {
                return None;
            }
            let order_col = schema.find_column(oname)?;
            if !schema.columns[order_col].primary_key {
                return None;
            }
            Some((order_col, desc, limit))
        }
    };
    let status = session_status(session);
    let (header, next_seq) = build_select_header(&out_cols, status);
    let order_name = order_opt.map(|o| o.0.to_string());
    let plan = Rc::new(FastSelectPlan {
        storage: sid,
        version: version.unwrap_or(0),
        db: session.db_name().to_string(),
        sql: sql.to_string(),
        qual,
        table: table.to_string(),
        proj_names: proj_names[..nproj].iter().map(|s| s.to_string()).collect(),
        proj_idx,
        out_cols,
        filter_col,
        filter_name: filter_name.to_string(),
        filter_key: Value::Int(filter_int),
        order_name,
        order: order_info.as_ref().map(|(oc, desc, _)| (*oc, *desc)),
        limit: order_info.as_ref().map(|(_, _, l)| *l),
        header,
        next_seq,
    });
    if version.is_some() {
        store_select_plan(plan.clone());
    }
    let key = Value::Int(filter_int);
    Some(execute_select_plan(io, storage, session, &plan, &key))
}

/// Fast path for root autocommit simple single-table SELECTs after the
/// statement has been parsed/cached. Writes the result set directly to the
/// connection buffer; returns `None` before writing anything when the shape
/// is not fully covered so the generic engine handles it.
pub(super) fn fast_root_select(
    io: &mut PacketIo,
    storage: &dyn Storage,
    session: &Session,
    stmt: &crate::sql::ast::Stmt,
    sql: &str,
) -> Option<io::Result<()>> {
    if !session.autocommit
        || session.txn.is_some()
        || !session.user.eq_ignore_ascii_case("root")
        || session.isolation == crate::types::IsolationLevel::Serializable
        || session.isolation == crate::types::IsolationLevel::ReadUncommitted
        || crate::storage::dirty_view_conn().is_some()
        || storage.has_views()
        || storage.has_active_locks()
    {
        return None;
    }
    let sid = (storage as *const dyn Storage) as *const () as usize;
    if let Some(ver) = storage.metadata_version() {
        let cached = FAST_SELECT_PLANS.with(|c| {
            c.borrow()
                .iter()
                .find(|p| {
                    p.storage == sid
                        && p.version == ver
                        && p.sql == sql
                        && p.db == session.db_name()
                })
                .cloned()
        });
        if let Some(plan) = cached {
            return Some(execute_select_plan(
                io,
                storage,
                session,
                &plan,
                &plan.filter_key,
            ));
        }
    }
    let crate::sql::ast::Stmt::Select(sel) = stmt else {
        return None;
    };
    if !sel.ctes.is_empty()
        || !sel.set_ops.is_empty()
        || sel.left_branch.is_some()
        || sel.derived.is_some()
        || sel.values.is_some()
        || !sel.joins.is_empty()
        || sel.table_alias.is_some()
        || !sel.table_alias_cols.is_empty()
        || sel.distinct
        || !sel.group_by.is_empty()
        || sel.having.is_some()
        || sel.lock.is_some()
        || sel.into.is_some()
        || sel.limit_param.is_some()
        || sel.offset_param.is_some()
        || sel.offset != 0
    {
        return None;
    }
    let table = sel.table.as_deref()?;
    if table.contains('.') {
        return None;
    }
    let filter = sel.filter.as_ref()?;
    let (filter_col_name, filter_val) = match filter {
        crate::sql::ast::Expr::Bin(l, crate::sql::ast::BinOp::Eq, r) => match (&**l, &**r) {
            (crate::sql::ast::Expr::Col(c), crate::sql::ast::Expr::Lit(v)) => (c.as_str(), v),
            (crate::sql::ast::Expr::Lit(v), crate::sql::ast::Expr::Col(c)) => (c.as_str(), v),
            _ => return None,
        },
        _ => return None,
    };
    let filter_int = match filter_val {
        Value::Int(n) => *n,
        _ => return None,
    };
    let qual = format!("{}.{}", session.db_name(), table);
    let schema = storage.schema_arc(&qual)?;
    if filter_col_name.contains('.') {
        return None;
    }
    let filter_col = schema.find_column(filter_col_name)?;
    if !matches!(
        schema.columns[filter_col].ty,
        DataType::Int | DataType::BigInt
    ) {
        return None;
    }
    let mut proj_idx: Vec<usize> = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        let crate::sql::ast::SelectItem::Col(name) = item else {
            return None;
        };
        if name.contains('.') {
            return None;
        }
        proj_idx.push(schema.find_column(name)?);
    }
    if proj_idx.is_empty() {
        return None;
    }
    let order_info = if sel.order.is_empty() {
        if sel.limit.is_some() {
            return None;
        }
        let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
        let unique_single = (pk_count == 1 && schema.columns[filter_col].primary_key)
            || schema.column_is_unique(filter_col);
        if !unique_single {
            return None;
        }
        None
    } else {
        let limit = sel.limit? as usize;
        if sel.order.len() != 1 {
            return None;
        }
        let (order_name, asc) = &sel.order[0];
        if order_name.contains('.') || order_name.starts_with("__expr:") {
            return None;
        }
        let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
        if pk_count != 1 {
            return None;
        }
        let order_col = schema.find_column(order_name)?;
        if !schema.columns[order_col].primary_key {
            return None;
        }
        Some((order_col, !*asc, limit))
    };
    let mut out_cols: Vec<Column> = Vec::with_capacity(proj_idx.len());
    for (i, item) in sel.items.iter().enumerate() {
        let crate::sql::ast::SelectItem::Col(name) = item else {
            return None;
        };
        let mut c = schema.columns[proj_idx[i]].clone();
        if c.name.as_ref() != name.as_str() {
            c.name = name.clone().into();
        }
        out_cols.push(c);
    }
    let status = session_status(session);
    let (header, next_seq) = build_select_header(&out_cols, status);
    let plan = Rc::new(FastSelectPlan {
        storage: sid,
        version: storage.metadata_version().unwrap_or(0),
        db: session.db_name().to_string(),
        sql: sql.to_string(),
        qual,
        table: table.to_string(),
        proj_names: sel
            .items
            .iter()
            .filter_map(|item| match item {
                crate::sql::ast::SelectItem::Col(name) => Some(name.clone()),
                _ => None,
            })
            .collect(),
        proj_idx,
        out_cols,
        filter_col,
        filter_name: filter_col_name.to_string(),
        filter_key: Value::Int(filter_int),
        order_name: sel.order.first().map(|(name, _)| name.clone()),
        order: order_info.map(|(oc, desc, _)| (oc, desc)),
        limit: order_info.map(|(_, _, l)| l),
        header,
        next_seq,
    });
    if storage.metadata_version().is_some() {
        store_select_plan(plan.clone());
    }
    Some(execute_select_plan(
        io,
        storage,
        session,
        &plan,
        &plan.filter_key,
    ))
}

