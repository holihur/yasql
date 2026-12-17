//! Crash-safe storage engine: append-only write-ahead log + snapshot.
//!
//! Layout of a data directory:
//!
//! * `snapshot.dat` — full state as of the last checkpoint (written atomically
//!   via `snapshot.tmp` + rename, then fsynced).
//! * `wal.log` — every mutation since that checkpoint, framed and checksummed.
//!
//! Guarantees:
//!
//! * A mutation is durable before it is acknowledged: the record is appended
//!   and `fsync`ed, then applied in memory. `kill -9` therefore never loses a
//!   committed row.
//! * A half-written tail record (torn write, crash mid-`write`) is detected by
//!   magic/length/CRC and truncated; the rest of the log still replays.
//! * Replay is idempotent: inserts carry explicit row ids and are written as
//!   absolute records, so applying the same log twice yields the same state.
//!
//! Concurrency: one `RwLock` around state + log. Reads never block each other;
//! writers serialise (single-writer semantics, matching the goal).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use super::fast_state::FastState as State;
use yasql_storage_api::locks::{DbLockMode, LockManager};
use yasql_storage_api::{
    table_not_found, Grant, IndexDef, InsertOutcome, RoutineDef, RowId, Storage, StorageKind,
    StoredRow, TableSchema, TableCommit, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{Column, DataType, FkAction, ForeignKey, IsolationLevel, MysqlError, SqlResult, Value};

pub const WAL_NAME: &str = "wal.log";
pub const SNAPSHOT_NAME: &str = "snapshot.dat";
const SNAPSHOT_MAGIC: &[u8; 8] = b"YSNAP005";
const RECORD_MAGIC: [u8; 4] = *b"YWAL";
const FRAME_HEADER: usize = 12; // magic + len + crc
const MAX_RECORD: usize = 64 * 1024 * 1024;

fn io_err<E: std::fmt::Display>(e: E) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: {}", e))
}

fn corruption(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: corrupt record: {}", msg.into()))
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-32 (IEEE 802.3), used to detect torn or bit-rotted records.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

// ---------------------------------------------------------------------------
// records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum WalRecord {
    CreateTable(TableSchema),
    DropTable(String),
    Truncate(String),
    Insert {
        table: String,
        rows: Vec<(RowId, Vec<Value>)>,
    },
    Update {
        table: String,
        changes: Vec<(RowId, Vec<(usize, Value)>)>,
    },
    Delete {
        table: String,
        ids: Vec<RowId>,
    },
    AllocateIds {
        table: String,
        first: i64,
        count: u64,
    },
    Increment {
        table: String,
        key_cols: Vec<usize>,
        key_values: Vec<Value>,
        changes: Vec<(usize, i64)>,
    },
    /// Atomic transaction commit (all ops share one commit timestamp).
    Txn(Vec<WalRecord>),
    CreateView {
        name: String,
        columns: Vec<String>,
        query_sql: String,
    },
    ReplaceView {
        name: String,
        columns: Vec<String>,
        query_sql: String,
    },
    DropView {
        name: String,
    },
    CreateTrigger {
        name: String,
        table: String,
        timing: String,
        event: String,
        body_sql: String,
    },
    DropTrigger {
        name: String,
    },
    CreateRoutine {
        name: String,
        kind: String,
        params_sql: String,
        returns_sql: Option<String>,
        body_sql: String,
    },
    DropRoutine {
        name: String,
        kind: String,
    },
    /// ALTER TABLE schema replacement (currently used for foreign keys).
    AlterTable(TableSchema),
    CreateDatabase {
        name: String,
    },
    DropDatabase {
        name: String,
    },
    CreateUser(UserDef),
    DropUser {
        name: String,
    },
    ReplaceUser(UserDef),
    SetGlobalIsolation {
        level: u8,
    },
}

const KIND_CREATE: u8 = 1;
const KIND_DROP: u8 = 2;
const KIND_TRUNCATE: u8 = 3;
const KIND_INSERT: u8 = 4;
const KIND_UPDATE: u8 = 5;
const KIND_DELETE: u8 = 6;
const KIND_ALLOCATE: u8 = 7;
const KIND_TXN: u8 = 8;
const KIND_CREATE_VIEW: u8 = 9;
const KIND_REPLACE_VIEW: u8 = 10;
const KIND_DROP_VIEW: u8 = 11;
const KIND_CREATE_TRIGGER: u8 = 12;
const KIND_DROP_TRIGGER: u8 = 13;
const KIND_CREATE_ROUTINE: u8 = 14;
const KIND_DROP_ROUTINE: u8 = 15;
const KIND_ALTER_TABLE: u8 = 16;
const KIND_CREATE_DATABASE: u8 = 17;
const KIND_DROP_DATABASE: u8 = 18;
const KIND_CREATE_USER: u8 = 19;
const KIND_DROP_USER: u8 = 20;
const KIND_REPLACE_USER: u8 = 21;
const KIND_SET_ISOLATION: u8 = 22;
const KIND_INCREMENT: u8 = 23;

impl WalRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        self.encode_into(&mut out);
        out
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let mut w = Writer { buf: std::mem::take(out) };
        match self {
            WalRecord::CreateTable(schema) => {
                w.u8(KIND_CREATE);
                w.schema(schema);
            }
            WalRecord::DropTable(name) => {
                w.u8(KIND_DROP);
                w.str(name);
            }
            WalRecord::Truncate(name) => {
                w.u8(KIND_TRUNCATE);
                w.str(name);
            }
            WalRecord::Insert { table, rows } => {
                w.u8(KIND_INSERT);
                w.str(table);
                w.u32(rows.len() as u32);
                for (id, values) in rows {
                    w.u64(*id);
                    w.u32(values.len() as u32);
                    for v in values {
                        w.value(v);
                    }
                }
            }
            WalRecord::Update { table, changes } => {
                w.u8(KIND_UPDATE);
                w.str(table);
                w.u32(changes.len() as u32);
                for (id, patch) in changes {
                    w.u64(*id);
                    w.u32(patch.len() as u32);
                    for (idx, v) in patch {
                        w.u32(*idx as u32);
                        w.value(v);
                    }
                }
            }
            WalRecord::Delete { table, ids } => {
                w.u8(KIND_DELETE);
                w.str(table);
                w.u32(ids.len() as u32);
                for id in ids {
                    w.u64(*id);
                }
            }
            WalRecord::AllocateIds { table, first, count } => {
                w.u8(KIND_ALLOCATE);
                w.str(table);
                w.i64(*first);
                w.u64(*count);
            }
            WalRecord::Increment { table, key_cols, key_values, changes } => {
                w.u8(KIND_INCREMENT);
                w.str(table);
                w.u32(key_cols.len() as u32);
                for c in key_cols { w.u32(*c as u32); }
                w.u32(key_values.len() as u32);
                for v in key_values { w.value(v); }
                w.u32(changes.len() as u32);
                for (col, delta) in changes { w.u32(*col as u32); w.i64(*delta); }
            }
            WalRecord::Txn(ops) => {
                w.u8(KIND_TXN);
                w.u32(ops.len() as u32);
                for op in ops {
                    w.bytes(&op.encode());
                }
            }
            WalRecord::CreateView {
                name,
                columns,
                query_sql,
            }
            | WalRecord::ReplaceView {
                name,
                columns,
                query_sql,
            } => {
                w.u8(if matches!(self, WalRecord::CreateView { .. }) {
                    KIND_CREATE_VIEW
                } else {
                    KIND_REPLACE_VIEW
                });
                w.str(name);
                w.u32(columns.len() as u32);
                for c in columns {
                    w.str(c);
                }
                w.str(query_sql);
            }
            WalRecord::DropView { name } => {
                w.u8(KIND_DROP_VIEW);
                w.str(name);
            }
            WalRecord::CreateTrigger {
                name,
                table,
                timing,
                event,
                body_sql,
            } => {
                w.u8(KIND_CREATE_TRIGGER);
                w.str(name);
                w.str(table);
                w.str(timing);
                w.str(event);
                w.str(body_sql);
            }
            WalRecord::DropTrigger { name } => {
                w.u8(KIND_DROP_TRIGGER);
                w.str(name);
            }
            WalRecord::CreateRoutine {
                name,
                kind,
                params_sql,
                returns_sql,
                body_sql,
            } => {
                w.u8(KIND_CREATE_ROUTINE);
                w.str(name);
                w.str(kind);
                w.str(params_sql);
                w.str(returns_sql.as_deref().unwrap_or(""));
                w.str(body_sql);
            }
            WalRecord::DropRoutine { name, kind } => {
                w.u8(KIND_DROP_ROUTINE);
                w.str(name);
                w.str(kind);
            }
            WalRecord::AlterTable(schema) => {
                w.u8(KIND_ALTER_TABLE);
                w.schema(schema);
            }
            WalRecord::CreateDatabase { name } => {
                w.u8(KIND_CREATE_DATABASE);
                w.str(name);
            }
            WalRecord::DropDatabase { name } => {
                w.u8(KIND_DROP_DATABASE);
                w.str(name);
            }
            WalRecord::CreateUser(user) => {
                w.u8(KIND_CREATE_USER);
                w.user(user);
            }
            WalRecord::DropUser { name } => {
                w.u8(KIND_DROP_USER);
                w.str(name);
            }
            WalRecord::ReplaceUser(user) => {
                w.u8(KIND_REPLACE_USER);
                w.user(user);
            }
            WalRecord::SetGlobalIsolation { level } => {
                w.u8(KIND_SET_ISOLATION);
                w.u8(*level);
            }
        }
        *out = w.buf;
    }

    pub fn decode(buf: &[u8]) -> SqlResult<WalRecord> {
        let mut r = Reader::new(buf);
        let kind = r.u8()?;
        let rec = match kind {
            KIND_CREATE => WalRecord::CreateTable(r.schema()?),
            KIND_DROP => WalRecord::DropTable(r.str()?),
            KIND_TRUNCATE => WalRecord::Truncate(r.str()?),
            KIND_INSERT => {
                let table = r.str()?;
                let n = r.u32()? as usize;
                let mut rows = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let id = r.u64()?;
                    let nvals = r.u32()? as usize;
                    let mut values = Vec::with_capacity(nvals.min(1024));
                    for _ in 0..nvals {
                        values.push(r.value()?);
                    }
                    rows.push((id, values));
                }
                WalRecord::Insert { table, rows }
            }
            KIND_UPDATE => {
                let table = r.str()?;
                let n = r.u32()? as usize;
                let mut changes = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let id = r.u64()?;
                    let npatch = r.u32()? as usize;
                    let mut patch = Vec::with_capacity(npatch.min(1024));
                    for _ in 0..npatch {
                        let idx = r.u32()? as usize;
                        patch.push((idx, r.value()?));
                    }
                    changes.push((id, patch));
                }
                WalRecord::Update { table, changes }
            }
            KIND_DELETE => {
                let table = r.str()?;
                let n = r.u32()? as usize;
                let mut ids = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    ids.push(r.u64()?);
                }
                WalRecord::Delete { table, ids }
            }
            KIND_ALLOCATE => WalRecord::AllocateIds {
                table: r.str()?,
                first: r.i64()?,
                count: r.u64()?,
            },
            KIND_INCREMENT => {
                let table = r.str()?;
                let nc = r.u32()? as usize;
                if nc > 1024 { return Err(corruption("implausible increment key columns")); }
                let mut key_cols = Vec::with_capacity(nc);
                for _ in 0..nc { key_cols.push(r.u32()? as usize); }
                let nv = r.u32()? as usize;
                if nv > 1024 { return Err(corruption("implausible increment key values")); }
                let mut key_values = Vec::with_capacity(nv);
                for _ in 0..nv { key_values.push(r.value()?); }
                let nch = r.u32()? as usize;
                if nch > 1024 { return Err(corruption("implausible increment changes")); }
                let mut changes = Vec::with_capacity(nch);
                for _ in 0..nch { let col = r.u32()? as usize; changes.push((col, r.i64()?)); }
                WalRecord::Increment { table, key_cols, key_values, changes }
            }
            KIND_TXN => {
                let n = r.u32()? as usize;
                if n > 4096 {
                    return Err(corruption("implausible txn op count"));
                }
                let mut ops = Vec::with_capacity(n);
                for _ in 0..n {
                    let raw = r.bytes()?;
                    ops.push(WalRecord::decode(&raw)?);
                }
                WalRecord::Txn(ops)
            }
            KIND_CREATE_VIEW | KIND_REPLACE_VIEW => {
                let name = r.str()?;
                let n = r.u32()? as usize;
                if n > 1024 {
                    return Err(corruption("implausible view column count"));
                }
                let mut columns = Vec::with_capacity(n);
                for _ in 0..n {
                    columns.push(r.str()?);
                }
                let query_sql = r.str()?;
                if kind == KIND_CREATE_VIEW {
                    WalRecord::CreateView {
                        name,
                        columns,
                        query_sql,
                    }
                } else {
                    WalRecord::ReplaceView {
                        name,
                        columns,
                        query_sql,
                    }
                }
            }
            KIND_DROP_VIEW => WalRecord::DropView { name: r.str()? },
            KIND_CREATE_TRIGGER => WalRecord::CreateTrigger {
                name: r.str()?,
                table: r.str()?,
                timing: r.str()?,
                event: r.str()?,
                body_sql: r.str()?,
            },
            KIND_DROP_TRIGGER => WalRecord::DropTrigger { name: r.str()? },
            KIND_CREATE_ROUTINE => {
                let name = r.str()?;
                let kind = r.str()?;
                let params_sql = r.str()?;
                let rs = r.str()?;
                let returns_sql = if rs.is_empty() { None } else { Some(rs) };
                let body_sql = r.str()?;
                WalRecord::CreateRoutine {
                    name,
                    kind,
                    params_sql,
                    returns_sql,
                    body_sql,
                }
            }
            KIND_DROP_ROUTINE => WalRecord::DropRoutine {
                name: r.str()?,
                kind: r.str()?,
            },
            KIND_ALTER_TABLE => WalRecord::AlterTable(r.schema()?),
            KIND_CREATE_DATABASE => WalRecord::CreateDatabase { name: r.str()? },
            KIND_DROP_DATABASE => WalRecord::DropDatabase { name: r.str()? },
            KIND_CREATE_USER => WalRecord::CreateUser(r.user()?),
            KIND_DROP_USER => WalRecord::DropUser { name: r.str()? },
            KIND_REPLACE_USER => WalRecord::ReplaceUser(r.user()?),
            KIND_SET_ISOLATION => WalRecord::SetGlobalIsolation { level: r.u8()? },
            other => return Err(corruption(format!("unknown record kind {}", other))),
        };
        if r.remaining() != 0 {
            return Err(corruption(format!("{} trailing bytes", r.remaining())));
        }
        Ok(rec)
    }
}

// -- binary encoding --------------------------------------------------------

const TYPE_INT: u8 = 1;
const TYPE_BIGINT: u8 = 2;
const TYPE_DOUBLE: u8 = 3;
const TYPE_VARCHAR: u8 = 4;
const TYPE_TEXT: u8 = 5;
const TYPE_DATE: u8 = 6;
const TYPE_DATETIME: u8 = 7;
const TYPE_TIME: u8 = 8;
const TYPE_DECIMAL: u8 = 9;
const TYPE_BLOB: u8 = 10;

const VAL_NULL: u8 = 0;
const VAL_INT: u8 = 1;
const VAL_DOUBLE: u8 = 2;
const VAL_STR: u8 = 3;
const VAL_DECIMAL: u8 = 4;
const VAL_BYTES: u8 = 5;

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v);
    }

    fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }

    fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.u8(VAL_NULL),
            Value::Int(i) => {
                self.u8(VAL_INT);
                self.i64(*i);
            }
            Value::Double(d) => {
                self.u8(VAL_DOUBLE);
                self.f64(*d);
            }
            Value::Decimal(digits, scale) => {
                self.u8(VAL_DECIMAL);
                self.i128(*digits);
                self.u8(*scale);
            }
            Value::Str(s) => {
                self.u8(VAL_STR);
                self.str(s);
            }
            Value::Bytes(b) => {
                self.u8(VAL_BYTES);
                self.bytes(b);
            }
        }
    }

    fn i128(&mut self, v: i128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn column(&mut self, c: &Column) {
        self.str(&c.name);
        match c.ty {
            DataType::Int => {
                self.u8(TYPE_INT);
                self.u32(0);
            }
            DataType::BigInt => {
                self.u8(TYPE_BIGINT);
                self.u32(0);
            }
            DataType::Decimal { precision, scale } => {
                self.u8(TYPE_DECIMAL);
                self.u32(precision as u32);
                self.u8(scale);
            }
            DataType::Date => {
                self.u8(TYPE_DATE);
                self.u32(0);
            }
            DataType::DateTime => {
                self.u8(TYPE_DATETIME);
                self.u32(0);
            }
            DataType::Time => {
                self.u8(TYPE_TIME);
                self.u32(0);
            }
            DataType::Double => {
                self.u8(TYPE_DOUBLE);
                self.u32(0);
            }
            DataType::VarChar(n) => {
                self.u8(TYPE_VARCHAR);
                self.u32(n);
            }
            DataType::Text => {
                self.u8(TYPE_TEXT);
                self.u32(0);
            }
            DataType::Blob => {
                self.u8(TYPE_BLOB);
                self.u32(0);
            }
        }
        let mut flags = 0u8;
        if c.nullable {
            flags |= 0b001;
        }
        if c.auto_increment {
            flags |= 0b010;
        }
        if c.primary_key {
            flags |= 0b100;
        }
        if c.unique {
            flags |= 0b1000;
        }
        self.u8(flags);
        match &c.default {
            Some(v) => {
                self.u8(1);
                self.value(v);
            }
            None => self.u8(0),
        }
        self.str(&c.type_name);
        self.str(&c.comment);
    }

    fn grant(&mut self, g: &Grant) {
        match &g.db {
            Some(db) => {
                self.u8(1);
                self.str(db);
            }
            None => self.u8(0),
        }
        match &g.table {
            Some(t) => {
                self.u8(1);
                self.str(t);
            }
            None => self.u8(0),
        }
        self.u32(g.privileges.len() as u32);
        for p in &g.privileges {
            self.str(p);
        }
        self.u8(g.grant_option as u8);
    }

    fn user(&mut self, u: &UserDef) {
        self.str(&u.name);
        self.str(&u.host);
        self.str(&u.password);
        self.u32(u.grants.len() as u32);
        for g in &u.grants {
            self.grant(g);
        }
    }

    fn schema(&mut self, s: &TableSchema) {
        self.str(&s.name);
        self.u32(s.columns.len() as u32);
        for c in &s.columns {
            self.column(c);
        }
        self.u32(s.uniques.len() as u32);
        for group in &s.uniques {
            self.u32(group.len() as u32);
            for idx in group {
                self.u32(*idx as u32);
            }
        }
        self.u32(s.foreign_keys.len() as u32);
        for fk in &s.foreign_keys {
            self.str(&fk.name);
            self.u32(fk.columns.len() as u32);
            for c in &fk.columns {
                self.str(c);
            }
            self.str(&fk.ref_table);
            self.u32(fk.ref_columns.len() as u32);
            for c in &fk.ref_columns {
                self.str(c);
            }
            self.u8(fk.on_delete.as_u8());
            self.u8(fk.on_update.as_u8());
        }
        self.str(&s.comment);
        self.u32(s.indexes.len() as u32);
        for idx in &s.indexes {
            self.str(&idx.name);
            self.u8(idx.unique as u8);
            self.u32(idx.columns.len() as u32);
            for c in &idx.columns {
                self.u32(*c as u32);
            }
            self.u32(idx.prefixes.len() as u32);
            for p in &idx.prefixes {
                match p {
                    Some(v) => {
                        self.u8(1);
                        self.u32(*v);
                    }
                    None => self.u8(0),
                }
            }
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> SqlResult<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(corruption("unexpected end of record"));
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u8(&mut self) -> SqlResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> SqlResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> SqlResult<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn i64(&mut self) -> SqlResult<i64> {
        Ok(self.u64()? as i64)
    }

    fn f64(&mut self) -> SqlResult<f64> {
        Ok(f64::from_bits(self.u64()?))
    }

    fn bytes(&mut self) -> SqlResult<Vec<u8>> {
        let len = self.u32()? as usize;
        if len > MAX_RECORD || len > self.remaining() {
            return Err(corruption("implausible length"));
        }
        Ok(self.take(len)?.to_vec())
    }

    fn str(&mut self) -> SqlResult<String> {
        let b = self.bytes()?;
        String::from_utf8(b).map_err(|_| corruption("invalid utf-8"))
    }

    fn value(&mut self) -> SqlResult<Value> {
        match self.u8()? {
            VAL_NULL => Ok(Value::Null),
            VAL_INT => Ok(Value::Int(self.i64()?)),
            VAL_DOUBLE => Ok(Value::Double(self.f64()?)),
            VAL_DECIMAL => {
                let b = self.take(16)?;
                let mut arr = [0u8; 16];
                arr.copy_from_slice(b);
                Ok(Value::Decimal(i128::from_le_bytes(arr), self.u8()?))
            }
            VAL_STR => Ok(Value::Str(self.str()?)),
            VAL_BYTES => Ok(Value::Bytes(self.bytes()?)),
            other => Err(corruption(format!("unknown value tag {}", other))),
        }
    }

    fn column(&mut self) -> SqlResult<Column> {
        let name = self.str()?;
        let tag = self.u8()?;
        let len = self.u32()?;
        let ty = match tag {
            TYPE_INT => DataType::Int,
            TYPE_BIGINT => DataType::BigInt,
            TYPE_DOUBLE => DataType::Double,
            TYPE_VARCHAR => DataType::VarChar(len),
            TYPE_TEXT => DataType::Text,
            TYPE_BLOB => DataType::Blob,
            TYPE_DATE => DataType::Date,
            TYPE_DATETIME => DataType::DateTime,
            TYPE_TIME => DataType::Time,
            TYPE_DECIMAL => DataType::Decimal {
                precision: len as u8,
                scale: self.u8()?,
            },
            other => return Err(corruption(format!("unknown type tag {}", other))),
        };
        let flags = self.u8()?;
        let default = if self.u8()? == 1 {
            Some(self.value()?)
        } else {
            None
        };
        let type_name = self.str()?;
        let comment = self.str()?;
        Ok(Column {
            qualifier: Arc::from(""),
            qualifier_full: Arc::from(""),
            name: name.into(),
            ty,
            nullable: flags & 0b001 != 0,
            auto_increment: flags & 0b010 != 0,
            primary_key: flags & 0b100 != 0,
            unique: flags & 0b1000 != 0,
            default,
            type_name: type_name.into(),
            comment: comment.into(),
            merged_away: false,
        })
    }

    fn grant(&mut self) -> SqlResult<Grant> {
        let db = if self.u8()? != 0 {
            Some(self.str()?)
        } else {
            None
        };
        let table = if self.u8()? != 0 {
            Some(self.str()?)
        } else {
            None
        };
        let n = self.u32()? as usize;
        if n > 256 {
            return Err(corruption("implausible privilege count"));
        }
        let mut privileges = Vec::with_capacity(n);
        for _ in 0..n {
            privileges.push(self.str()?);
        }
        let grant_option = self.u8()? != 0;
        Ok(Grant {
            db,
            table,
            privileges,
            grant_option,
        })
    }

    fn user(&mut self) -> SqlResult<UserDef> {
        let name = self.str()?;
        let host = self.str()?;
        let password = self.str()?;
        let n = self.u32()? as usize;
        if n > 4096 {
            return Err(corruption("implausible grant count"));
        }
        let mut grants = Vec::with_capacity(n);
        for _ in 0..n {
            grants.push(self.grant()?);
        }
        Ok(UserDef {
            name,
            host,
            password,
            grants,
        })
    }

    fn schema(&mut self) -> SqlResult<TableSchema> {
        let name = self.str()?;
        let n = self.u32()? as usize;
        if n > 4096 {
            return Err(corruption("implausible column count"));
        }
        let mut columns = Vec::with_capacity(n);
        for _ in 0..n {
            columns.push(self.column()?);
        }
        let ngroups = self.u32()? as usize;
        if ngroups > 4096 {
            return Err(corruption("implausible unique-key count"));
        }
        let mut uniques = Vec::with_capacity(ngroups);
        for _ in 0..ngroups {
            let len = self.u32()? as usize;
            if len > n {
                return Err(corruption("unique key references unknown column"));
            }
            let mut group = Vec::with_capacity(len);
            for _ in 0..len {
                let idx = self.u32()? as usize;
                if idx >= n {
                    return Err(corruption("unique key references unknown column"));
                }
                group.push(idx);
            }
            uniques.push(group);
        }
        let nfks = self.u32()? as usize;
        if nfks > 1024 {
            return Err(corruption("implausible foreign key count"));
        }
        let mut fks = Vec::with_capacity(nfks);
        for _ in 0..nfks {
            let fk_name = self.str()?;
            let ncols = self.u32()? as usize;
            if ncols > 256 {
                return Err(corruption("implausible foreign key column count"));
            }
            let mut cols = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                cols.push(self.str()?);
            }
            let ref_table = self.str()?;
            let nref = self.u32()? as usize;
            if nref > 256 {
                return Err(corruption("implausible foreign key reference count"));
            }
            let mut ref_cols = Vec::with_capacity(nref);
            for _ in 0..nref {
                ref_cols.push(self.str()?);
            }
            let on_delete = FkAction::from_u8(self.u8()?)
                .ok_or_else(|| corruption("invalid ON DELETE action"))?;
            let on_update = FkAction::from_u8(self.u8()?)
                .ok_or_else(|| corruption("invalid ON UPDATE action"))?;
            fks.push(ForeignKey {
                name: fk_name,
                columns: cols,
                ref_table,
                ref_columns: ref_cols,
                on_delete,
                on_update,
            });
        }
        let comment = self.str()?;
        let nidx = self.u32()? as usize;
        if nidx > 1024 {
            return Err(corruption("implausible index count"));
        }
        let mut indexes = Vec::with_capacity(nidx);
        for _ in 0..nidx {
            let idx_name = self.str()?;
            let unique = self.u8()? != 0;
            let ncols = self.u32()? as usize;
            if ncols > 256 {
                return Err(corruption("implausible index column count"));
            }
            let mut cols = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                cols.push(self.u32()? as usize);
            }
            let np = if self.remaining() >= 4 { self.u32()? as usize } else { 0 };
            let mut prefixes = Vec::with_capacity(np.min(256));
            for _ in 0..np.min(256) {
                let has = self.u8()? != 0;
                let v = if has { Some(self.u32()?) } else { None };
                prefixes.push(v);
            }
            if prefixes.len() < cols.len() {
                prefixes.resize(cols.len(), None);
            }
            indexes.push(IndexDef {
                name: idx_name,
                columns: cols,
                unique,
                prefixes,
            });
        }
        Ok(TableSchema::new(&name, columns)
            .with_uniques(uniques)
            .with_foreign_keys(fks)
            .with_indexes(indexes)
            .with_comment(comment))
    }
}

// -- framing ----------------------------------------------------------------

fn append_frame(buf: &mut Vec<u8>, rec: &WalRecord) {
    let start = buf.len();
    buf.extend_from_slice(&[0u8; FRAME_HEADER]);
    rec.encode_into(buf);
    let payload_len = buf.len() - start - FRAME_HEADER;
    let crc = crc32(&buf[start + FRAME_HEADER..]);
    buf[start..start + 4].copy_from_slice(&RECORD_MAGIC);
    buf[start + 4..start + 8].copy_from_slice(&(payload_len as u32).to_le_bytes());
    buf[start + 8..start + 12].copy_from_slice(&crc.to_le_bytes());
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEADER);
    out.extend_from_slice(&RECORD_MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Parse as many valid frames as possible; also return the length of the valid
/// prefix so a torn tail can be truncated.
fn parse_frames(buf: &[u8]) -> (Vec<WalRecord>, usize) {
    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos + FRAME_HEADER <= buf.len() {
        if buf[pos..pos + 4] != RECORD_MAGIC {
            break;
        }
        let len = u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]])
            as usize;
        if len > MAX_RECORD {
            break;
        }
        let crc = u32::from_le_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]]);
        let start = pos + FRAME_HEADER;
        if start + len > buf.len() {
            break;
        }
        let payload = &buf[start..start + len];
        if crc32(payload) != crc {
            break;
        }
        match WalRecord::decode(payload) {
            Ok(rec) => records.push(rec),
            Err(_) => break,
        }
        pos = start + len;
    }
    (records, pos)
}

// ---------------------------------------------------------------------------
// engine
// ---------------------------------------------------------------------------

/// Success payload returned for a commit job.
#[derive(Debug, Clone)]
enum OkVal {
    Unit,
    Count(u64),
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

type AckFn = Box<dyn FnOnce(SqlResult<OkVal>) + Send>;
enum Reply {
    Id(u64),
    Callback(AckFn),
}
type Outbox = Vec<(Reply, SqlResult<OkVal>)>;

enum JobBody {
    /// Prepared mutation record (row ids / auto ids already allocated).
    Prepared(WalRecord),
    /// Optimistic UPDATE: conflict check happens in the elected batch leader
    /// against the live state plus any earlier job in the same batch.
    UpdateChecked {
        table: String,
        changes: Vec<(RowId, Vec<(usize, Value)>)>,
        snapshot_ts: u64,
    },
    Increment {
        table: String,
        key_cols: Vec<usize>,
        key_values: Vec<Value>,
        changes: Vec<(usize, i64)>,
    },
    /// Explicit transaction: planned, logged and applied under the batch
    /// leader so first-committer-wins conflict detection sees prior commits.
    Txn {
        commits: Vec<TableCommit>,
        snapshot_ts: u64,
    },
    Checkpoint,
}

enum JobPayload {
    Unit,
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

struct Job {
    id: Reply,
    body: JobBody,
    payload: JobPayload,
}

struct CommitState {
    jobs: Vec<Job>,
    results: HashMap<u64, SqlResult<OkVal>>,
    inflight: usize,
    closed: bool,
    next_id: u64,
    waiting_empty: bool,
    waiting_batch: bool,
    first_job_at: Option<std::time::Instant>,
}

fn take_wake(cs: &mut CommitState, target: usize, n: usize) -> bool {
    if n == 1 && cs.waiting_empty {
        cs.waiting_empty = false;
        return true;
    }
    if n >= target && cs.waiting_batch {
        cs.waiting_batch = false;
        return true;
    }
    false
}

struct WalFile {
    file: File,
    len: u64,
    /// Preallocated logical file length (sparse tail of zeroes). Appends
    /// overwrite within this allocation, avoiding per-append ext4 metadata
    /// journaling; recovery stops at the first invalid/zero frame.
    cap: u64,
    syncs: u64,
    records: u64,
}

const WAL_PREALLOC_MIN: u64 = 1024 * 1024;
const WAL_ZERO_CHUNK: usize = 32 * 1024;

fn wal_cap_for(len: u64) -> u64 {
    let mut cap = len.max(1).next_power_of_two();
    if cap < WAL_PREALLOC_MIN {
        cap = WAL_PREALLOC_MIN;
    }
    cap
}

/// Extend the WAL file to `to` and write zeroes over `[from, to)` so the
/// following appends overwrite already-materialised ext4 blocks in place
/// instead of allocating new extents on every fdatasync.
fn preallocate_zeroed(file: &File, from: u64, to: u64) -> io::Result<()> {
    if to <= from {
        return Ok(());
    }
    file.set_len(to)?;
    let zeros = [0u8; WAL_ZERO_CHUNK];
    let mut pos = from;
    while pos < to {
        let n = ((to - pos) as usize).min(WAL_ZERO_CHUNK);
        file.write_all_at(&zeros[..n], pos)?;
        pos += n as u64;
    }
    Ok(())
}

fn wal_write_synced(guard: &mut WalFile, buf: &[u8]) -> SqlResult<()> {
    let end = guard.len + buf.len() as u64;
    if end > guard.cap {
        let new_cap = wal_cap_for(end);
        let from = guard.cap;
        preallocate_zeroed(&guard.file, from, new_cap).map_err(io_err)?;
        guard.cap = new_cap;
    }
    guard
        .file
        .write_all_at(buf, guard.len)
        .map_err(io_err)?;
    guard.file.sync_data().map_err(io_err)?;
    guard.len = end;
    guard.syncs += 1;
    guard.records += 1;
    Ok(())
}

struct ActiveAckBatch {
    callbacks: Vec<Option<(AckFn, SqlResult<OkVal>)>>,
    next: usize,
    remaining: usize,
}

struct AckQueueState {
    queue: std::collections::VecDeque<Vec<(AckFn, SqlResult<OkVal>)>>,
    active: Option<ActiveAckBatch>,
    pending_batches: usize,
    closed: bool,
}

struct AckQueue {
    state: Mutex<AckQueueState>,
    work_cv: std::sync::Condvar,
    done_cv: std::sync::Condvar,
}

impl AckQueue {
    fn new() -> AckQueue {
        AckQueue {
            state: Mutex::new(AckQueueState {
                queue: std::collections::VecDeque::new(),
                active: None,
                pending_batches: 0,
                closed: false,
            }),
            work_cv: std::sync::Condvar::new(),
            done_cv: std::sync::Condvar::new(),
        }
    }

    fn push_callbacks(&self, callbacks: Vec<(AckFn, SqlResult<OkVal>)>) {
        if callbacks.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.queue.push_back(callbacks);
        st.pending_batches += 1;
        self.work_cv.notify_all();
    }

    fn flush(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.pending_batches > 0 {
            st = self.done_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        self.work_cv.notify_all();
        self.done_cv.notify_all();
    }

    fn pop_task(&self) -> Option<(AckFn, SqlResult<OkVal>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(act) = st.active.as_mut() {
                if act.next < act.callbacks.len() {
                    let idx = act.next;
                    act.next += 1;
                    let (cb, res) = act.callbacks[idx].take().expect("active callback");
                    return Some((cb, res));
                }
                st = self
                    .done_cv
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if let Some(batch) = st.queue.pop_front() {
                if batch.is_empty() {
                    continue;
                }
                let len = batch.len();
                st.active = Some(ActiveAckBatch {
                    callbacks: batch.into_iter().map(Some).collect(),
                    next: 0,
                    remaining: len,
                });
                continue;
            }
            if st.closed {
                return None;
            }
            st = self
                .work_cv
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn complete_task(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut finished = false;
        if let Some(act) = st.active.as_mut() {
            act.remaining = act.remaining.saturating_sub(1);
            if act.remaining == 0 {
                st.active = None;
                st.pending_batches = st.pending_batches.saturating_sub(1);
                finished = true;
            }
        }
        if finished {
            self.done_cv.notify_all();
            self.work_cv.notify_all();
        }
    }
}

#[cfg(target_os = "linux")]
fn pin_current_thread(cpu: usize) {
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

#[cfg(not(target_os = "linux"))]
fn pin_current_thread(cpu: usize) {
    let _ = cpu;
}

fn parse_cpu_list(raw: &str) -> Vec<usize> {
    raw.split(',')
        .filter_map(|part| part.trim().parse::<usize>().ok())
        .collect()
}

struct Inner {
    state: RwLock<State>,
    wal: Mutex<WalFile>,
    scanned: AtomicU64,
    dir: PathBuf,
    locks: LockManager,
    /// Multi-writer group-commit coordinator: writers enqueue prepared jobs;
    /// a dedicated applier thread drains a batch, appends+fsyncs once, applies
    /// in order and delivers results/acks.
    commit: Mutex<CommitState>,
    applier_cv: std::sync::Condvar,
    result_cv: std::sync::Condvar,
    applier: Mutex<Option<std::thread::JoinHandle<()>>>,
    ack_queue: Arc<AckQueue>,
    ack_threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Global monotonic row-id allocator (row ids are internal identities; a
    /// process-wide counter avoids a global lock on the insert hot path).
    next_row: AtomicU64,
    /// Per-table auto-increment reservation table; synchronised to state after
    /// DDL/checkpoint/replay so deleted high ids are not reused.
    auto_allocs: RwLock<HashMap<String, Arc<AtomicI64>>>,
    /// Number of group-commit batches (prepared jobs batched together).
    wal_batches: AtomicU64,
    /// Cached latest commit timestamp (updated after each applied batch).
    commit_ts: AtomicU64,
    /// Metadata cache for lock-free-ish reader access (separate from state lock).
    meta: RwLock<HashMap<String, Arc<TableMeta>>>,
    /// True when at least one view exists (updated with the metadata cache).
    has_views: AtomicBool,
    /// Bumped whenever table metadata/schema changes (thread-local cache key).
    meta_version: AtomicU64,
    group_target: usize,
    group_window_us: u64,
    group_probe_us: u64,
}

pub struct FastWalStorage {
    inner: Arc<Inner>,
}

fn closed() -> MysqlError {
    MysqlError::new(1105, "HY000", "storage is shutting down")
}

thread_local! {
    static WAL_ENCODE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn append_encoded<F>(wal: &Mutex<WalFile>, count: usize, encode: F) -> SqlResult<()>
where
    F: FnOnce(&mut Vec<u8>),
{
    WAL_ENCODE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        encode(&mut buf);
        let mut guard = wal.lock().unwrap_or_else(|e| e.into_inner());
        wal_write_synced(&mut guard, &buf)?;
        guard.records += count.saturating_sub(1) as u64;
        Ok(())
    })
}

fn append_batch(wal: &Mutex<WalFile>, recs: &[WalRecord]) -> SqlResult<()> {
    append_encoded(wal, recs.len(), |buf| {
        for rec in recs {
            append_frame(buf, rec);
        }
    })
}

fn append_batch_refs(wal: &Mutex<WalFile>, recs: &[&WalRecord]) -> SqlResult<()> {
    append_encoded(wal, recs.len(), |buf| {
        for rec in recs {
            append_frame(buf, rec);
        }
    })
}

#[derive(Debug)]
struct TableMeta {
    schema: Arc<TableSchema>,
    row_count: AtomicU64,
    needs_implicit: bool,
}

thread_local! {
    static META_TL: RefCell<(u64, HashMap<String, Arc<TableMeta>>)> =
        RefCell::new((0, HashMap::new()));
    static AUTO_TL: RefCell<(u64, HashMap<String, Arc<AtomicI64>>)> =
        RefCell::new((0, HashMap::new()));
    static AUTO_LAST_TL: RefCell<Option<(u64, String, Arc<AtomicI64>)>> =
        const { RefCell::new(None) };
}

fn build_meta_map(state: &State) -> HashMap<String, Arc<TableMeta>> {
    let mut map = HashMap::new();
    for t in state.tables.values() {
        let name = t.schema.name.clone();
        let k = super::fast_state::key_dir(&name);
        let has_triggers = state.has_triggers_for_table(&name);
        let has_fk = state.has_fk_involvement(&name);
        map.insert(
            k,
            Arc::new(TableMeta {
                schema: Arc::new(t.schema.clone()),
                row_count: AtomicU64::new(t.rows.len() as u64),
                needs_implicit: has_triggers || has_fk,
            }),
        );
    }
    map
}

fn refresh_meta(inner: &Inner, state: &State) {
    *inner.meta.write().unwrap_or_else(|e| e.into_inner()) = build_meta_map(state);
    inner
        .has_views
        .store(!state.views.is_empty(), std::sync::atomic::Ordering::Relaxed);
    inner
        .meta_version
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn update_row_counts(inner: &Inner, state: &State, tables: &[String]) {
    if tables.is_empty() {
        return;
    }
    let map = inner.meta.read().unwrap_or_else(|e| e.into_inner());
    for t in tables {
        let kc = super::fast_state::table_key(t);
        if let Some(meta) = map.get(kc.as_ref()) {
            meta.row_count
                .store(state.table_row_count(t), std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Apply one record by value (avoids cloning inserted rows on the commit hot path).
fn apply_record_owned(state: &mut State, rec: WalRecord) -> SqlResult<u64> {
    match rec {
        WalRecord::CreateTable(schema) => state.create_table(schema).map(|_| 0),
        WalRecord::DropTable(name) => state.drop_table(&name).map(|_| 0),
        WalRecord::Truncate(name) => state.truncate(&name).map(|_| 0),
        WalRecord::Insert { table, rows } => {
            let n = rows.len() as u64;
            state
                .insert_with_ids_unchecked(&table, rows)
                .map(|_| n)
        }
        WalRecord::Update { table, changes } => state.update_unchecked(&table, &changes),
        WalRecord::Delete { table, ids } => state.delete(&table, &ids),
        WalRecord::AllocateIds { table, first, count } => {
            state.set_auto_after(&table, first, count).map(|_| 0)
        }
        WalRecord::Increment { table, key_cols, key_values, changes } => {
            state.increment_by_key(&table, &key_cols, &key_values, &changes)
        }
        WalRecord::Txn(ops) => {
            state.apply_txn_ops(&ops)?;
            Ok(0)
        }
        WalRecord::CreateView { name, columns, query_sql } => state
            .create_view(ViewDef { name, columns, query_sql })
            .map(|_| 0),
        WalRecord::ReplaceView { name, columns, query_sql } => state
            .replace_view(ViewDef { name, columns, query_sql })
            .map(|_| 0),
        WalRecord::DropView { name } => state.drop_view(&name).map(|_| 0),
        WalRecord::CreateTrigger { name, table, timing, event, body_sql } => state
            .create_trigger(TriggerDef { name, table, timing, event, body_sql })
            .map(|_| 0),
        WalRecord::DropTrigger { name } => state.drop_trigger(&name).map(|_| 0),
        WalRecord::CreateRoutine { name, kind, params_sql, returns_sql, body_sql } => state
            .create_routine(RoutineDef { name, kind, params_sql, returns_sql, body_sql })
            .map(|_| 0),
        WalRecord::DropRoutine { name, kind } => state.drop_routine(&name, &kind).map(|_| 0),
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema).map(|_| 0),
        WalRecord::CreateDatabase { name } => state.create_database(&name, false).map(|_| 0),
        WalRecord::DropDatabase { name } => state.drop_database(&name, false).map(|_| 0),
        WalRecord::CreateUser(user) => state.create_user(user).map(|_| 0),
        WalRecord::DropUser { name } => state.drop_user(&name).map(|_| 0),
        WalRecord::ReplaceUser(user) => state.replace_user(user).map(|_| 0),
        WalRecord::SetGlobalIsolation { level } => {
            let lvl = IsolationLevel::from_u8(level)
                .ok_or_else(|| corruption("invalid isolation level"))?;
            state.set_global_isolation(lvl);
            Ok(0)
        }
    }
}

/// Apply one record and return the number of affected rows (used for
/// OK-packet affected_rows).
#[allow(dead_code)]
fn apply_record(state: &mut State, rec: &WalRecord) -> SqlResult<u64> {
    match rec {
        WalRecord::CreateTable(schema) => state.create_table(schema.clone()).map(|_| 0),
        WalRecord::DropTable(name) => state.drop_table(name).map(|_| 0),
        WalRecord::Truncate(name) => state.truncate(name).map(|_| 0),
        WalRecord::Insert { table, rows } => {
            let n = rows.len() as u64;
            state
                .insert_with_ids_unchecked(table, rows.clone())
                .map(|_| n)
        }
        WalRecord::Update { table, changes } => state.update(table, changes),
        WalRecord::Delete { table, ids } => state.delete(table, ids),
        WalRecord::AllocateIds { table, first, count } => {
            state.set_auto_after(table, *first, *count).map(|_| 0)
        }
        WalRecord::Increment { table, key_cols, key_values, changes } => {
            state.increment_by_key(table, key_cols, key_values, changes)
        }
        WalRecord::Txn(ops) => {
            state.apply_txn_ops(ops)?;
            Ok(0)
        }
        WalRecord::CreateView {
            name,
            columns,
            query_sql,
        } => state
            .create_view(ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::ReplaceView {
            name,
            columns,
            query_sql,
        } => state
            .replace_view(ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropView { name } => state.drop_view(name).map(|_| 0),
        WalRecord::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => state
            .create_trigger(TriggerDef {
                name: name.clone(),
                table: table.clone(),
                timing: timing.clone(),
                event: event.clone(),
                body_sql: body_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropTrigger { name } => state.drop_trigger(name).map(|_| 0),
        WalRecord::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => state
            .create_routine(RoutineDef {
                name: name.clone(),
                kind: kind.clone(),
                params_sql: params_sql.clone(),
                returns_sql: returns_sql.clone(),
                body_sql: body_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropRoutine { name, kind } => state.drop_routine(name, kind).map(|_| 0),
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema.clone()).map(|_| 0),
        WalRecord::CreateDatabase { name } => state.create_database(name, false).map(|_| 0),
        WalRecord::DropDatabase { name } => state.drop_database(name, false).map(|_| 0),
        WalRecord::CreateUser(user) => state.create_user(user.clone()).map(|_| 0),
        WalRecord::DropUser { name } => state.drop_user(name).map(|_| 0),
        WalRecord::ReplaceUser(user) => state.replace_user(user.clone()).map(|_| 0),
        WalRecord::SetGlobalIsolation { level } => {
            let lvl = IsolationLevel::from_u8(*level)
                .ok_or_else(|| corruption("invalid isolation level"))?;
            state.set_global_isolation(lvl);
            Ok(0)
        }
    }
}

fn do_checkpoint(inner: &Inner) -> SqlResult<()> {
    {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        write_snapshot(&inner.dir, &state)?;
    }
    let mut wal = inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    // Drop all frames. The next append re-preallocates the sparse tail lazily
    // so a quiescent/shutdown server keeps an empty, inspectable wal.log.
    wal.file.set_len(0).map_err(io_err)?;
    wal.file.sync_data().map_err(io_err)?;
    wal.len = 0;
    wal.cap = 0;
    Ok(())
}

fn collect_tables_rec(rec: &WalRecord, inserts: &mut Vec<String>, reset: &mut Vec<String>) {
    match rec {
        WalRecord::CreateTable(schema) => reset.push(schema.name.clone()),
        WalRecord::DropTable(n) | WalRecord::Truncate(n) => reset.push(n.clone()),
        WalRecord::Insert { table, .. } => inserts.push(table.clone()),
        WalRecord::AllocateIds { table, .. } => inserts.push(table.clone()),
        WalRecord::Increment { table, .. } => inserts.push(table.clone()),
        WalRecord::Txn(ops) => {
            for op in ops {
                collect_tables_rec(op, inserts, reset);
            }
        }
        _ => {}
    }
}

/// Keep the parallel auto-increment reservation table coherent with applied
/// WAL records without ever lowering a concurrent reservation.
fn sync_auto_allocs(inner: &Inner, recs: &[WalRecord]) {
    let mut inserted = Vec::new();
    let mut reset = Vec::new();
    for r in recs {
        collect_tables_rec(r, &mut inserted, &mut reset);
    }
    if inserted.is_empty() && reset.is_empty() {
        return;
    }
    let mut desired: Vec<(String, i64)> = Vec::new();
    if !inserted.is_empty() {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        for t in &inserted {
            if let Some(v) = st.auto_counter(t) {
                desired.push((t.clone(), v));
            }
        }
    }
    let mut map = inner.auto_allocs.write().unwrap_or_else(|e| e.into_inner());
    for t in reset {
        map.remove(&t);
    }
    for (t, v) in desired {
        if let Some(cur) = map.get(&t) {
            cur.fetch_max(v, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn reply_result(payload: JobPayload, n: u64) -> OkVal {
    match payload {
        JobPayload::Unit => OkVal::Count(n),
        JobPayload::Insert(o) => OkVal::Insert(o),
        JobPayload::Ids(ids) => OkVal::Ids(ids),
    }
}

/// Process a batch of prepared single-statement / optimistic-update jobs with
/// one WAL append+fsync when the whole batch validates.
fn process_prepared_batch(inner: &Arc<Inner>, jobs: Vec<Job>, outbox: &mut Outbox) {
    let job_count = jobs.len();
    let mut planned: Vec<(WalRecord, JobPayload, Reply)> = Vec::with_capacity(job_count);
    let mut errors: Vec<(Reply, SqlResult<OkVal>)> = Vec::new();
    let valid = {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        let mut batch_changed: std::collections::HashSet<(String, RowId)> =
            std::collections::HashSet::new();
        for job in jobs {
            match job.body {
                JobBody::Prepared(rec) => {
                    match &rec {
                        WalRecord::Update { table, changes } => {
                            for (id, _) in changes {
                                batch_changed.insert((table.clone(), *id));
                            }
                        }
                        WalRecord::Delete { table, ids } => {
                            for id in ids {
                                batch_changed.insert((table.clone(), *id));
                            }
                        }
                        _ => {}
                    }
                    planned.push((rec, job.payload, job.id));
                }
                JobBody::UpdateChecked {
                    table,
                    changes,
                    snapshot_ts,
                } => {
                    let conflict = changes.iter().any(|(id, _)| {
                        state.row_changed_since(&table, *id, snapshot_ts)
                            || batch_changed.contains(&(table.clone(), *id))
                    });
                    if conflict {
                        errors.push((job.id, Err(super::fast_state::conflict_error())));
                    } else {
                        for (id, _) in &changes {
                            batch_changed.insert((table.clone(), *id));
                        }
                        planned.push((
                            WalRecord::Update { table, changes },
                            job.payload,
                            job.id,
                        ));
                    }
                }
                JobBody::Increment { table, key_cols, key_values, changes } => {
                    planned.push((
                        WalRecord::Increment { table, key_cols, key_values, changes },
                        job.payload,
                        job.id,
                    ));
                }
                JobBody::Txn { .. } | JobBody::Checkpoint => {
                    outbox.push((
                        job.id,
                        Err(MysqlError::new(
                            1105,
                            "HY000",
                            "internal commit job ordering error",
                        )),
                    ));
                }
            }
        }
        if planned.is_empty() {
            false
        } else {
            let recs: Vec<&WalRecord> = planned.iter().map(|(r, _, _)| r).collect();
            state.validate_batch_refs(&recs).is_ok()
        }
    };
    if planned.is_empty() {
        outbox.extend(errors);
        return;
    }
    let recs: Vec<&WalRecord> = planned.iter().map(|(r, _, _)| r).collect();
    if valid {
        inner.wal_batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = append_batch_refs(&inner.wal, &recs) {
            for (_, _, reply) in planned {
                outbox.push((reply, Err(e.clone())));
            }
            outbox.extend(errors);
            return;
        }
        let mut reset_tables: Vec<String> = Vec::new();
        let mut touched_tables: Vec<String> = Vec::new();
        let mut has_ddl = false;
        for rec in &recs {
            match *rec {
                WalRecord::CreateTable(sc) => {
                    reset_tables.push(sc.name.clone());
                    has_ddl = true;
                }
                WalRecord::DropTable(n) | WalRecord::Truncate(n) => {
                    reset_tables.push(n.clone());
                    has_ddl = true;
                }
                WalRecord::AlterTable(_)
                | WalRecord::CreateView { .. }
                | WalRecord::ReplaceView { .. }
                | WalRecord::DropView { .. }
                | WalRecord::CreateTrigger { .. }
                | WalRecord::DropTrigger { .. }
                | WalRecord::CreateRoutine { .. }
                | WalRecord::DropRoutine { .. }
                | WalRecord::CreateDatabase { .. }
                | WalRecord::DropDatabase { .. }
                | WalRecord::CreateUser(_)
                | WalRecord::DropUser { .. }
                | WalRecord::ReplaceUser(_)
                | WalRecord::SetGlobalIsolation { .. } => has_ddl = true,
                WalRecord::Insert { table, .. }
                | WalRecord::Update { table, .. }
                | WalRecord::Delete { table, .. }
                | WalRecord::Increment { table, .. }
                | WalRecord::AllocateIds { table, .. } => {
                    if !touched_tables.iter().any(|t| t == table) {
                        touched_tables.push(table.clone());
                    }
                }
                WalRecord::Txn(_) => {}
            }
        }
        let incremental = errors.is_empty()
            && !has_ddl
            && reset_tables.is_empty()
            && !planned.is_empty()
            && planned.iter().all(|(rec, _, reply)| {
                matches!(reply, Reply::Callback(_))
                    && matches!(rec, WalRecord::Insert { .. } | WalRecord::Increment { .. })
            });
        if incremental {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let meta_map = inner.meta.read().unwrap_or_else(|e| e.into_inner());
            let mut callbacks = Vec::with_capacity(planned.len());
            for (rec, payload, reply) in planned {
                let (n, inserted_table, inserted_count) = match rec {
                    WalRecord::Insert { table, rows } => {
                        let sql_len = rows.len() as u64;
                        let _ = st.insert_with_ids_unchecked(&table, rows);
                        (sql_len, Some(table), sql_len)
                    }
                    other => (
                        apply_record_owned(&mut st, other).unwrap_or(0),
                        None,
                        0,
                    ),
                };
                inner
                    .commit_ts
                    .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
                if let Some(table) = inserted_table {
                    let kc = super::fast_state::table_key(&table);
                    if let Some(meta) = meta_map.get(kc.as_ref()) {
                        meta.row_count
                            .fetch_add(inserted_count, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let out = reply_result(payload, n);
                if let Reply::Callback(cb) = reply {
                    callbacks.push((cb, Ok(out)));
                }
            }
            drop(meta_map);
            drop(st);
            inner.ack_queue.push_callbacks(callbacks);
            return;
        }
        {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let mut applied = Vec::with_capacity(planned.len());
            let mut replies_meta: Vec<(JobPayload, Reply)> = Vec::with_capacity(planned.len());
            let mut iter = planned.into_iter().peekable();
            while let Some((rec, payload, reply)) = iter.next() {
                if let WalRecord::Insert { table, rows } = rec {
                    let mut all_rows = rows;
                    let mut group: Vec<(JobPayload, Reply, u64)> =
                        vec![(payload, reply, all_rows.len() as u64)];
                    while matches!(
                        iter.peek(),
                        Some((WalRecord::Insert { table: t, .. }, _, _)) if t == &table
                    ) {
                        if let Some((WalRecord::Insert { rows: r2, .. }, p2, r2id)) = iter.next() {
                            let cnt = r2.len() as u64;
                            all_rows.extend(r2);
                            group.push((p2, r2id, cnt));
                        }
                    }
                    let _ = st.insert_with_ids_unchecked(&table, all_rows);
                    for (p, r, cnt) in group {
                        replies_meta.push((p, r));
                        applied.push(cnt);
                    }
                } else {
                    let n = apply_record_owned(&mut st, rec).unwrap_or(0);
                    applied.push(n);
                    replies_meta.push((payload, reply));
                }
            }
            inner
                .commit_ts
                .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
            if has_ddl {
                refresh_meta(inner, &st);
            } else {
                update_row_counts(inner, &st, &touched_tables);
            }
            drop(st);
            for (idx, (payload, reply)) in replies_meta.into_iter().enumerate() {
                let out = reply_result(payload, applied.get(idx).copied().unwrap_or(0));
                outbox.push((reply, Ok(out)));
            }
        }
        if !reset_tables.is_empty() {
            let mut map = inner
                .auto_allocs
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for t in reset_tables {
                map.remove(&t);
            }
        }
        outbox.extend(errors);
        return;
    }

    // Fallback: validate/append/apply one by one so one bad statement does not
    // fail its neighbours.
    outbox.extend(errors);
    for (rec, payload, reply) in planned {
        let ok = {
            let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
            st.validate_batch_refs(&[&rec])
        };
        if let Err(e) = ok {
            outbox.push((reply, Err(e)));
            continue;
        }
        if let Err(e) = append_batch_refs(&inner.wal, &[&rec]) {
            outbox.push((reply, Err(e)));
            continue;
        }
        let n = {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let res = match apply_record_owned(&mut st, rec) {
                Ok(n) => n,
                Err(e) => {
                    outbox.push((reply, Err(e)));
                    continue;
                }
            };
            inner
                .commit_ts
                .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
            refresh_meta(inner, &st);
            res
        };
        outbox.push((reply, Ok(reply_result(payload, n))));
    }
}

fn process_txn_job(inner: &Arc<Inner>, commits: Vec<TableCommit>, snapshot_ts: u64, reply: Reply, outbox: &mut Outbox) {
    let planned = {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        st.plan_txn(&commits, snapshot_ts)
    };
    let ops = match planned {
        Err(e) => {
            outbox.push((reply, Err(e)));
            return;
        }
        Ok(ops) => ops,
    };
    let rec = WalRecord::Txn(ops.clone());
    if let Err(e) = append_batch(&inner.wal, std::slice::from_ref(&rec)) {
        outbox.push((reply, Err(e)));
        return;
    }
    let res = {
        let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
        let r = st.apply_txn_ops(&ops);
        inner
            .commit_ts
            .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
        if r.is_ok() {
            refresh_meta(inner, &st);
        }
        r
    };
    if res.is_ok() {
        sync_auto_allocs(inner, std::slice::from_ref(&rec));
    }
    outbox.push((reply, res.map(|_| OkVal::Unit)));
}

fn process_jobs(inner: &Arc<Inner>, jobs: Vec<Job>) {
    let total = jobs.len();
    let mut outbox: Outbox = Vec::with_capacity(total);
    let mut prepared = Vec::with_capacity(total);
    for job in jobs {
        let Job { id, body, payload } = job;
        match body {
            JobBody::Prepared(_) | JobBody::UpdateChecked { .. } | JobBody::Increment { .. } => {
                prepared.push(Job { id, body, payload });
            }
            JobBody::Txn {
                commits,
                snapshot_ts,
            } => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared), &mut outbox);
                }
                let _ = payload;
                process_txn_job(inner, commits, snapshot_ts, id, &mut outbox);
            }
            JobBody::Checkpoint => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared), &mut outbox);
                }
                let res = do_checkpoint(inner);
                outbox.push((id, res.map(|_| OkVal::Unit)));
            }
        }
    }
    if !prepared.is_empty() {
        process_prepared_batch(inner, prepared, &mut outbox);
    }
    let has_sync_reply = outbox.iter().any(|(r, _)| matches!(r, Reply::Id(_)));
    if has_sync_reply {
        // Preserve ordering with any earlier async ACKs before releasing a
        // synchronous result to its waiting connection thread.
        inner.ack_queue.flush();
        for (reply, res) in outbox {
            match reply {
                Reply::Id(id) => {
                    let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
                    cs.results.insert(id, res);
                }
                Reply::Callback(cb) => cb(res),
            }
        }
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        cs.inflight = cs.inflight.saturating_sub(total);
        let closed_done = cs.closed && cs.inflight == 0 && cs.jobs.is_empty();
        drop(cs);
        inner.result_cv.notify_all();
        if closed_done {
            inner.applier_cv.notify_all();
        }
        return;
    }
    let mut callbacks: Vec<(AckFn, SqlResult<OkVal>)> = Vec::new();
    {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        for (reply, res) in outbox {
            match reply {
                Reply::Id(id) => {
                    cs.results.insert(id, res);
                }
                Reply::Callback(cb) => callbacks.push((cb, res)),
            }
        }
        cs.inflight = cs.inflight.saturating_sub(total);
        drop(cs);
        if !callbacks.is_empty() {
            inner.ack_queue.push_callbacks(callbacks);
        }
        inner.result_cv.notify_all();
        let closed_done = {
            let cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
            cs.closed && cs.inflight == 0 && cs.jobs.is_empty()
        };
        if closed_done {
            inner.applier_cv.notify_all();
        }
    }
}

fn enqueue_job(inner: &Arc<Inner>, job: Job) -> SqlResult<()> {
    let wake = {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        if cs.closed {
            return Err(closed());
        }
        if cs.jobs.is_empty() {
            cs.first_job_at = Some(std::time::Instant::now());
        }
        cs.jobs.push(job);
        cs.inflight += 1;
        let n = cs.jobs.len();
        take_wake(&mut cs, inner.group_target, n)
    };
    if wake {
        inner.applier_cv.notify_one();
    }
    Ok(())
}

fn submit_job(inner: &Arc<Inner>, body: JobBody, payload: JobPayload) -> SqlResult<OkVal> {
    let id = {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        if cs.closed {
            return Err(closed());
        }
        let id = cs.next_id;
        cs.next_id = cs.next_id.wrapping_add(1);
        if cs.jobs.is_empty() {
            cs.first_job_at = Some(std::time::Instant::now());
        }
        cs.jobs.push(Job {
            id: Reply::Id(id),
            body,
            payload,
        });
        cs.inflight += 1;
        let n = cs.jobs.len();
        let wake = take_wake(&mut cs, inner.group_target, n);
        if wake {
            inner.applier_cv.notify_one();
        }
        id
    };
    let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(res) = cs.results.remove(&id) {
            return res;
        }
        cs = inner
            .result_cv
            .wait(cs)
            .unwrap_or_else(|e| e.into_inner());
    }
}

fn submit_deferred(
    inner: &Arc<Inner>,
    body: JobBody,
    payload: JobPayload,
    cb: AckFn,
) -> SqlResult<()> {
    let job = Job {
        id: Reply::Callback(cb),
        body,
        payload,
    };
    enqueue_job(inner, job)
}

fn applier_loop(inner: &Arc<Inner>) {
    let target = inner.group_target;
    let window_us = inner.group_window_us;
    let mut last_batch_single = true;
    loop {
        let jobs = {
            let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            while cs.jobs.is_empty() && !cs.closed {
                cs.waiting_empty = true;
                let (guard, _) = inner
                    .applier_cv
                    .wait_timeout(cs, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                cs = guard;
                cs.waiting_empty = false;
            }
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            if cs.jobs.len() < target {
                let probe_us = inner.group_probe_us;
                let first = cs.first_job_at.unwrap_or_else(std::time::Instant::now);
                let max_deadline = first + std::time::Duration::from_micros(window_us);
                let mut probing = last_batch_single && cs.jobs.len() <= 1;
                let probe_deadline = if probing {
                    Some(std::time::Instant::now() + std::time::Duration::from_micros(probe_us))
                } else {
                    None
                };
                while cs.jobs.len() < target && !cs.closed {
                    let now = std::time::Instant::now();
                    if now >= max_deadline {
                        break;
                    }
                    let wait_until = if probing && cs.jobs.len() <= 1 {
                        let pd = probe_deadline.unwrap_or(now);
                        if now >= pd {
                            break;
                        }
                        pd.min(max_deadline)
                    } else {
                        probing = false;
                        max_deadline
                    };
                    cs.waiting_batch = true;
                    let (guard, _) = inner
                        .applier_cv
                        .wait_timeout(cs, wait_until - now)
                        .unwrap_or_else(|e| e.into_inner());
                    cs = guard;
                    cs.waiting_batch = false;
                }
            }
            let jobs = std::mem::take(&mut cs.jobs);
            cs.first_job_at = None;
            jobs
        };
        last_batch_single = jobs.len() <= 1;
        process_jobs(inner, jobs);
    }
}

impl FastWalStorage {
    pub fn open(dir: &Path) -> io::Result<FastWalStorage> {
        fs::create_dir_all(dir)?;
        let mut state = State::new();

        // 1. snapshot (atomically written, so a torn snapshot means the rename
        //    never happened and the previous snapshot is still in place)
        let snapshot_path = dir.join(SNAPSHOT_NAME);
        let mut snapshot_records = 0u64;
        if snapshot_path.exists() {
            let bytes = fs::read(&snapshot_path)?;
            if bytes.len() >= 16 && &bytes[..8] == SNAPSHOT_MAGIC {
                let saved_ts = u64::from_le_bytes([
                    bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                    bytes[15],
                ]);
                let (records, _) = parse_frames(&bytes[16..]);
                let mut snap_state = State::new_empty();
                for rec in &records {
                    replay_or_fail(&mut snap_state, rec)?;
                }
                if saved_ts > snap_state.commit_ts {
                    snap_state.commit_ts = saved_ts;
                }
                state = snap_state;
                snapshot_records = records.len() as u64;
            }
        }

        // 2. write-ahead log
        let wal_path = dir.join(WAL_NAME);
        let bytes = fs::read(&wal_path).unwrap_or_default();
        let (records, good_len) = parse_frames(&bytes);
        for rec in &records {
            replay_or_fail(&mut state, rec)?;
        }
        if good_len < bytes.len() {
            // a torn tail means the transaction never completed: drop it
            let truncate_handle = OpenOptions::new().write(true).open(&wal_path)?;
            truncate_handle.set_len(good_len as u64)?;
            truncate_handle.sync_all()?;
        }

        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&wal_path)?;
        // Trim any garbage after the valid prefix and preallocate a sparse
        // zero tail so appends do not grow the file (and therefore do not
        // force metadata journal commits on every fdatasync).
        let cap = wal_cap_for(good_len as u64);
        preallocate_zeroed(&file, good_len as u64, cap)?;

        let max_ts = state.current_ts();
        let state_has_views = !state.views.is_empty();
        let meta_map = build_meta_map(&state);
        let group_target: usize = std::env::var("YASQL_GROUP_TARGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);
        let group_window_us: u64 = std::env::var("YASQL_GROUP_WINDOW_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4000);
        let group_probe_us: u64 = std::env::var("YASQL_GROUP_PROBE_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300);
        let max_row = state
            .tables
            .values()
            .filter_map(|t| t.rows.keys().next_back().copied())
            .max()
            .unwrap_or(0);
        let ack_queue = Arc::new(AckQueue::new());
        let ack_workers: usize = std::env::var("YASQL_ACK_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let available_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let affinity_disabled = std::env::var("YASQL_AFFINITY")
            .map(|v| v == "0")
            .unwrap_or(false);
        let applier_cpu: Option<usize> = if affinity_disabled {
            None
        } else {
            match std::env::var("YASQL_APPLIER_CPU") {
                Ok(v) => v.parse().ok(),
                Err(_) if available_cpus >= 2 => Some(0),
                Err(_) => None,
            }
        };
        let ack_cpus: Vec<usize> = if affinity_disabled {
            Vec::new()
        } else {
            match std::env::var("YASQL_ACK_CPUS") {
                Ok(v) => parse_cpu_list(&v),
                Err(_) if available_cpus >= 2 => vec![1],
                Err(_) => Vec::new(),
            }
        };
        let inner = Arc::new(Inner {
            state: RwLock::new(state),
            wal: Mutex::new(WalFile {
                file,
                len: good_len as u64,
                cap,
                syncs: 0,
                records: snapshot_records + records.len() as u64,
            }),
            scanned: AtomicU64::new(0),
            dir: dir.to_path_buf(),
            locks: LockManager::new(),
            commit: Mutex::new(CommitState {
                jobs: Vec::new(),
                results: HashMap::new(),
                inflight: 0,
                closed: false,
                next_id: 1,
                waiting_empty: false,
                waiting_batch: false,
                first_job_at: None,
            }),
            applier_cv: std::sync::Condvar::new(),
            result_cv: std::sync::Condvar::new(),
            applier: Mutex::new(None),
            ack_queue: ack_queue.clone(),
            ack_threads: Mutex::new(Vec::new()),
            next_row: AtomicU64::new(max_row + 1),
            auto_allocs: RwLock::new(HashMap::new()),
            wal_batches: AtomicU64::new(0),
            commit_ts: AtomicU64::new(max_ts),
            has_views: AtomicBool::new(state_has_views),
            meta_version: AtomicU64::new(1),
            meta: RwLock::new(meta_map),
            group_target,
            group_window_us,
            group_probe_us,
        });

        let applier_inner = inner.clone();
        let handle = std::thread::Builder::new()
            .name("yasql-fast-wal".to_string())
            .spawn(move || {
                if let Some(cpu) = applier_cpu {
                    pin_current_thread(cpu);
                }
                applier_loop(&applier_inner);
            })?;
        *inner.applier.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        let mut handles = Vec::with_capacity(ack_workers.max(1));
        for i in 0..ack_workers.max(1) {
            let q = ack_queue.clone();
            let cpu = if ack_cpus.is_empty() {
                None
            } else {
                Some(ack_cpus[i % ack_cpus.len()])
            };
            let handle = std::thread::Builder::new()
                .name(format!("yasql-fast-ack-{}", i))
                .spawn(move || {
                    if let Some(cpu) = cpu {
                        pin_current_thread(cpu);
                    }
                    while let Some((cb, res)) = q.pop_task() {
                        cb(res);
                        q.complete_task();
                    }
                })?;
            handles.push(handle);
        }
        *inner
            .ack_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = handles;
        Ok(FastWalStorage { inner })
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn wal_len(&self) -> u64 {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len
    }

    pub fn sync_count(&self) -> u64 {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .syncs
    }

    fn submit_op(&self, rec: WalRecord) -> SqlResult<u64> {
        match submit_job(&self.inner, JobBody::Prepared(rec), JobPayload::Unit)? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    fn reserve_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
        let exists = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .next_row_id(table)
            .is_some();
        if !exists {
            return Err(err_table_missing(table));
        }
        let start = self
            .inner
            .next_row
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        Ok((start..start + count as u64).collect())
    }

    fn prepare_insert_auto_record(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<(WalRecord, InsertOutcome)> {
        let count = rows.len();
        let mut rows = rows;
        let counter = self.auto_ref(table)?;
        let mut auto_ids = Vec::with_capacity(rows.len());
        for r in rows.iter_mut() {
            if yasql_storage_api::needs_auto_value(r.get(auto_col)) {
                let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(slot) = r.get_mut(auto_col) {
                    *slot = Value::Int(id);
                }
                auto_ids.push(id);
            } else {
                let val = r.get(auto_col).and_then(yasql_storage_api::value_i64).unwrap_or(0);
                if val >= 0 {
                    counter.fetch_max(
                        val.saturating_add(1),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                auto_ids.push(val);
            }
        }
        let start = self
            .inner
            .next_row
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        let ids: Vec<RowId> = (start..start + count as u64).collect();
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let outcome = InsertOutcome {
            row_ids: ids,
            auto_ids,
        };
        let rec = WalRecord::Insert {
            table: table.to_string(),
            rows: with_ids,
        };
        Ok((rec, outcome))
    }

    #[allow(dead_code)]
    fn initial_auto(&self, table: &str) -> SqlResult<i64> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))
    }

    fn meta_for(&self, table: &str) -> Option<Arc<TableMeta>> {
        let ver = self
            .inner
            .meta_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let kc = super::fast_state::table_key(table);
        let k = kc.as_ref();
        let cached = META_TL.with(|c| {
            let mut c = c.borrow_mut();
            if c.0 != ver {
                c.0 = ver;
                c.1.clear();
            }
            c.1.get(k).cloned()
        });
        if cached.is_some() {
            return cached;
        }
        let looked = self
            .inner
            .meta
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(k)
            .cloned();
        if let Some(m) = &looked {
            let key = k.to_string();
            META_TL.with(|c| {
                c.borrow_mut().1.insert(key, m.clone());
            });
        }
        looked
    }

    fn auto_ref(&self, table: &str) -> SqlResult<Arc<AtomicI64>> {
        let ver = self
            .inner
            .meta_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let kc = super::fast_state::table_key(table);
        let k = kc.as_ref();
        if let Some(hit) = AUTO_LAST_TL.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|(v, name, _)| *v == ver && name == k)
                .map(|(_, _, counter)| counter.clone())
        }) {
            return Ok(hit);
        }
        let cached = AUTO_TL.with(|c| {
            let mut c = c.borrow_mut();
            if c.0 != ver {
                c.0 = ver;
                c.1.clear();
            }
            c.1.get(k).cloned()
        });
        if let Some(cur) = cached {
            AUTO_LAST_TL.with(|c| {
                *c.borrow_mut() = Some((ver, k.to_string(), cur.clone()));
            });
            return Ok(cur);
        }
        let counter = self.auto_ref_slow(table)?;
        AUTO_TL.with(|c| {
            let mut c = c.borrow_mut();
            c.0 = ver;
            c.1.insert(k.to_string(), counter.clone());
        });
        AUTO_LAST_TL.with(|c| {
            *c.borrow_mut() = Some((ver, k.to_string(), counter.clone()));
        });
        Ok(counter)
    }

    fn auto_ref_slow(&self, table: &str) -> SqlResult<Arc<AtomicI64>> {
        if let Some(cur) = self
            .inner
            .auto_allocs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(table)
        {
            return Ok(cur.clone());
        }
        let initial = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))?;
        let mut map = self
            .inner
            .auto_allocs
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = map.get(table) {
            return Ok(cur.clone());
        }
        let counter = Arc::new(AtomicI64::new(initial));
        map.insert(table.to_string(), counter.clone());
        Ok(counter)
    }

    fn prepare_insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<(WalRecord, InsertOutcome)> {
        let schema = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .schema(table)
            .ok_or_else(|| err_table_missing(table))?;
        let ids = self.reserve_row_ids(table, rows.len())?;
        if let Some(ai) = schema.auto_increment_column() {
            let counter = self.auto_ref(table)?;
            for r in &rows {
                if let Some(n) = r.get(ai).and_then(yasql_storage_api::value_i64) {
                    counter.fetch_max(
                        n.saturating_add(1),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
        }
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let outcome = InsertOutcome {
            row_ids: ids,
            auto_ids: Vec::new(),
        };
        Ok((
            WalRecord::Insert {
                table: table.to_string(),
                rows: with_ids,
            },
            outcome,
        ))
    }

    pub fn checkpoint(&self) -> SqlResult<()> {
        let _ = submit_job(&self.inner, JobBody::Checkpoint, JobPayload::Unit)?;
        Ok(())
    }
}

impl Drop for FastWalStorage {
    fn drop(&mut self) {
        let mut cs = self
            .inner
            .commit
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cs.closed = true;
        self.inner.applier_cv.notify_all();
        self.inner.result_cv.notify_all();
        while cs.inflight > 0 || !cs.jobs.is_empty() {
            let (g, _) = self
                .inner
                .result_cv
                .wait_timeout(cs, std::time::Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner());
            cs = g;
        }
        drop(cs);
        if let Some(handle) = self
            .inner
            .applier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        self.inner.ack_queue.close();
        let handles = std::mem::take(
            &mut *self
                .inner
                .ack_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for handle in handles {
            let _ = handle.join();
        }
        let _ = do_checkpoint(&self.inner);
    }
}

fn replay_or_fail(state: &mut State, rec: &WalRecord) -> io::Result<()> {
    apply_replay(state, rec).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn apply_replay(state: &mut State, rec: &WalRecord) -> SqlResult<()> {
    let outcome = match rec {
        WalRecord::CreateTable(schema) => {
            if !state.has_table(&schema.name) {
                state.create_table(schema.clone())
            } else {
                Ok(())
            }
        }
        WalRecord::DropTable(name) => state.drop_table(name),
        WalRecord::Truncate(name) => state.truncate(name),
        WalRecord::Insert { table, rows } => {
            state.insert_with_ids_unchecked(table, rows.clone()).map(|_| ())
        }
        WalRecord::Update { table, changes } => state.update(table, changes).map(|_| ()),
        WalRecord::Delete { table, ids } => state.delete(table, ids).map(|_| ()),
        WalRecord::AllocateIds { table, first, count } => state.set_auto_after(table, *first, *count),
        WalRecord::Increment { table, key_cols, key_values, changes } => {
            state.increment_by_key(table, key_cols, key_values, changes).map(|_| ())
        }
        WalRecord::Txn(ops) => state.apply_txn_ops(ops),
        WalRecord::CreateView {
            name,
            columns,
            query_sql,
        } => {
            let def = ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            };
            match state.create_view(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1050 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::ReplaceView {
            name,
            columns,
            query_sql,
        } => state.replace_view(ViewDef {
            name: name.clone(),
            columns: columns.clone(),
            query_sql: query_sql.clone(),
        }),
        WalRecord::DropView { name } => {
            let _ = state.drop_view(name);
            Ok(())
        }
        WalRecord::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => {
            let def = TriggerDef {
                name: name.clone(),
                table: table.clone(),
                timing: timing.clone(),
                event: event.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_trigger(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1359 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropTrigger { name } => {
            let _ = state.drop_trigger(name);
            Ok(())
        }
        WalRecord::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => {
            let def = RoutineDef {
                name: name.clone(),
                kind: kind.clone(),
                params_sql: params_sql.clone(),
                returns_sql: returns_sql.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_routine(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1304 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropRoutine { name, kind } => {
            let _ = state.drop_routine(name, kind);
            Ok(())
        }
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema.clone()),
        WalRecord::CreateDatabase { name } => {
            let _ = state.create_database(name, true);
            Ok(())
        }
        WalRecord::DropDatabase { name } => {
            let _ = state.drop_database(name, false);
            Ok(())
        }
        WalRecord::CreateUser(user) => {
            let _ = state.create_user(user.clone());
            Ok(())
        }
        WalRecord::DropUser { name } => {
            let _ = state.drop_user(name);
            Ok(())
        }
        WalRecord::ReplaceUser(user) => state.replace_user(user.clone()),
        WalRecord::SetGlobalIsolation { level } => {
            if let Some(lvl) = IsolationLevel::from_u8(*level) {
                state.set_global_isolation(lvl);
            }
            Ok(())
        }
    };
    match outcome {
        // a log written for a table that is already gone is not fatal
        Err(e) if e.code == 1146 || e.code == 1051 => Ok(()),
        other => other,
    }
}

fn write_snapshot(dir: &Path, state: &State) -> SqlResult<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&state.current_ts().to_le_bytes());
    for schema in state.list_tables() {
        buf.extend_from_slice(&frame(&WalRecord::CreateTable(schema.clone()).encode()));
        let rows = state.scan(&schema.name)?;
        if !rows.is_empty() {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::Insert {
                        table: schema.name.clone(),
                        rows: rows.into_iter().map(|r| (r.id, r.values)).collect(),
                    }
                    .encode(),
                ),
            );
        }
        if let Some(next_auto) = state.auto_counter(&schema.name) {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::AllocateIds {
                        table: schema.name.clone(),
                        first: next_auto,
                        count: 0,
                    }
                    .encode(),
                ),
            );
        }
    }

    for v in state.list_views() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateView {
                name: v.name,
                columns: v.columns,
                query_sql: v.query_sql,
            }
            .encode(),
        ));
    }
    for t in state.list_triggers() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateTrigger {
                name: t.name,
                table: t.table,
                timing: t.timing,
                event: t.event,
                body_sql: t.body_sql,
            }
            .encode(),
        ));
    }
    for r in state.list_routines() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateRoutine {
                name: r.name,
                kind: r.kind,
                params_sql: r.params_sql,
                returns_sql: r.returns_sql,
                body_sql: r.body_sql,
            }
            .encode(),
        ));
    }

    if state.global_isolation() != IsolationLevel::RepeatableRead {
        buf.extend_from_slice(
            &frame(
                &WalRecord::SetGlobalIsolation {
                    level: state.global_isolation().as_u8(),
                }
                .encode(),
            ),
        );
    }
    for db in state.list_databases() {
        buf.extend_from_slice(&frame(&WalRecord::CreateDatabase { name: db }.encode()));
    }
    for user in state.list_users() {
        buf.extend_from_slice(&frame(&WalRecord::CreateUser(user).encode()));
    }

    let tmp = dir.join("snapshot.tmp");
    let final_path = dir.join(SNAPSHOT_NAME);
    {
        let mut f = File::create(&tmp).map_err(io_err)?;
        f.write_all(&buf).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
    }
    fs::rename(&tmp, &final_path).map_err(io_err)?;
    Ok(())
}

fn err_table_missing(table: &str) -> MysqlError {
    table_not_found("yasql", table)
}

impl Storage for FastWalStorage {
    fn kind(&self) -> StorageKind {
        StorageKind::FastWal
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_tables()
    }

    fn schema(&self, table: &str) -> Option<TableSchema> {
        self.meta_for(table).map(|m| (*m.schema).clone())
    }

    fn schema_arc(&self, table: &str) -> Option<Arc<TableSchema>> {
        self.meta_for(table).map(|m| m.schema.clone())
    }

    fn create_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateTable(schema)).map(|_| ())
    }

    fn alter_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.submit_op(WalRecord::AlterTable(schema)).map(|_| ())
    }

    fn create_database(&self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if st.database_exists(name) {
                if if_not_exists {
                    return Ok(());
                }
                return Err(MysqlError::new(
                    1007,
                    "HY000",
                    format!("Can't create database '{}'; database exists", name),
                ));
            }
        }
        self.submit_op(WalRecord::CreateDatabase {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn drop_database(&self, name: &str, if_exists: bool) -> SqlResult<()> {
        {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if !st.database_exists(name) {
                if if_exists {
                    return Ok(());
                }
                return Err(MysqlError::new(
                    1008,
                    "HY000",
                    format!("Can't drop database '{}'; database doesn't exist", name),
                ));
            }
        }
        self.submit_op(WalRecord::DropDatabase {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn list_databases(&self) -> Vec<String> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_databases()
    }

    fn database_exists(&self, name: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .database_exists(name)
    }

    fn create_user(&self, user: UserDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateUser(user)).map(|_| ())
    }

    fn drop_user(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropUser {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn get_user(&self, name: &str) -> Option<UserDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_user(name)
    }

    fn list_users(&self) -> Vec<UserDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_users()
    }

    fn replace_user(&self, user: UserDef) -> SqlResult<()> {
        self.submit_op(WalRecord::ReplaceUser(user)).map(|_| ())
    }

    fn global_isolation(&self) -> IsolationLevel {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .global_isolation()
    }

    fn set_global_isolation(&self, level: IsolationLevel) -> SqlResult<()> {
        self.submit_op(WalRecord::SetGlobalIsolation {
            level: level.as_u8(),
        })
        .map(|_| ())
    }

    fn set_uncommitted(&self, conn_id: u32, commits: &[TableCommit]) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_uncommitted(conn_id, commits);
    }

    fn clear_uncommitted(&self, conn_id: u32) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear_uncommitted(conn_id);
    }

    fn apply_uncommitted_overlay(&self, table: &str, viewer: u32, rows: &mut Vec<StoredRow>) {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .apply_uncommitted_overlay(table, viewer, rows);
    }

    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.lock_table(conn_id, table, mode, wait_ms)
    }

    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.lock_row(conn_id, table, row, mode, wait_ms)
    }

    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.probe_row(conn_id, table, row, mode, wait_ms)
    }
    fn has_active_locks(&self) -> bool {
        self.inner.locks.has_entries()
    }

    fn metadata_version(&self) -> Option<u64> {
        Some(
            self.inner
                .meta_version
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn release_locks(&self, conn_id: u32) {
        self.inner.locks.release_all(conn_id);
    }

    fn drop_table(&self, table: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropTable(table.to_string()))
            .map(|_| ())
    }

    fn truncate(&self, table: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::Truncate(table.to_string()))
            .map(|_| ())
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let rows = {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan(table)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.inner
            .scanned
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        let (rec, outcome) = self.prepare_insert(table, rows)?;
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Insert(outcome),
        )? {
            OkVal::Insert(o) => Ok(o),
            _ => Ok(InsertOutcome {
                row_ids: Vec::new(),
                auto_ids: Vec::new(),
            }),
        }
    }

    fn insert_auto(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<InsertOutcome> {
        let (rec, outcome) = self.prepare_insert_auto_record(table, rows, auto_col)?;
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Insert(outcome),
        )? {
            OkVal::Insert(o) => Ok(o),
            _ => Ok(InsertOutcome {
                row_ids: Vec::new(),
                auto_ids: Vec::new(),
            }),
        }
    }

    fn supports_deferred_insert(&self) -> bool {
        true
    }

    fn insert_auto_deferred(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
        ack: yasql_storage_api::InsertAck,
    ) -> SqlResult<bool> {
        let count = rows.len();
        let mut rows = rows;
        let counter = self.auto_ref(table)?;
        let mut last_auto = 0i64;
        for r in rows.iter_mut() {
            if yasql_storage_api::needs_auto_value(r.get(auto_col)) {
                let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(slot) = r.get_mut(auto_col) {
                    *slot = Value::Int(id);
                }
                last_auto = id;
            } else {
                let val = r.get(auto_col).and_then(yasql_storage_api::value_i64).unwrap_or(0);
                if val >= 0 {
                    counter.fetch_max(
                        val.saturating_add(1),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                last_auto = val;
            }
        }
        let start = self
            .inner
            .next_row
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        let with_ids: Vec<(RowId, Vec<Value>)> = rows
            .into_iter()
            .enumerate()
            .map(|(i, row)| (start + i as u64, row))
            .collect();
        let rec = WalRecord::Insert {
            table: table.to_string(),
            rows: with_ids,
        };
        let last_id = if count > 0 { last_auto.max(0) as u64 } else { 0 };
        let mapped = Box::new(move |res: SqlResult<OkVal>| {
            let out = match res {
                Ok(_) => Ok((count as u64, last_id)),
                Err(e) => Err(e),
            };
            ack(out);
        });
        submit_deferred(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Unit,
            mapped,
        )?;
        Ok(true)
    }

    fn increment_by_unique(
        &self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
    ) -> SqlResult<Option<u64>> {
        let rec = JobBody::Increment {
            table: table.to_string(),
            key_cols: key_cols.to_vec(),
            key_values: key_values.to_vec(),
            changes: increments.to_vec(),
        };
        match submit_job(&self.inner, rec, JobPayload::Unit)? {
            OkVal::Count(n) => Ok(Some(n)),
            _ => Ok(Some(0)),
        }
    }

    fn supports_deferred_increment(&self) -> bool {
        true
    }

    fn increment_by_unique_deferred(
        &self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
        ack: Box<dyn FnOnce(SqlResult<u64>) + Send>,
    ) -> SqlResult<bool> {
        let rec = JobBody::Increment {
            table: table.to_string(),
            key_cols: key_cols.to_vec(),
            key_values: key_values.to_vec(),
            changes: increments.to_vec(),
        };
        let mapped = Box::new(move |res: SqlResult<OkVal>| {
            let out = match res {
                Ok(OkVal::Count(n)) => Ok(n),
                Ok(_) => Ok(0),
                Err(e) => Err(e),
            };
            ack(out);
        });
        submit_deferred(&self.inner, rec, JobPayload::Unit, mapped)?;
        Ok(true)
    }

    fn update(&self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        self.submit_op(WalRecord::Update {
            table: table.to_string(),
            changes: changes.to_vec(),
        })
    }

    fn update_checked(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot_ts: u64,
    ) -> SqlResult<u64> {
        match submit_job(
            &self.inner,
            JobBody::UpdateChecked {
                table: table.to_string(),
                changes: changes.to_vec(),
                snapshot_ts,
            },
            JobPayload::Unit,
        )? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    fn delete(&self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.submit_op(WalRecord::Delete {
            table: table.to_string(),
            ids: ids.to_vec(),
        })
    }

    fn allocate_auto_ids(&self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let counter = self.auto_ref(table)?;
        let first = counter.fetch_add(count as i64, std::sync::atomic::Ordering::Relaxed);
        let ids: Vec<i64> = (first..first + count as i64).collect();
        let rec = WalRecord::AllocateIds {
            table: table.to_string(),
            first,
            count: count as u64,
        };
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Ids(ids),
        )? {
            OkVal::Ids(ids) => Ok(ids),
            _ => Ok(Vec::new()),
        }
    }

    fn auto_counter(&self, table: &str) -> Option<i64> {
        if let Some(v) = self
            .inner
            .auto_allocs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(table)
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Some(v);
        }
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
    }

    fn insert_with_ids(&self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<u64> {
        self.submit_op(WalRecord::Insert {
            table: table.to_string(),
            rows,
        })
    }

    fn create_view(&self, def: ViewDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateView {
            name: def.name,
            columns: def.columns,
            query_sql: def.query_sql,
        })
        .map(|_| ())
    }

    fn replace_view(&self, def: ViewDef) -> SqlResult<()> {
        self.submit_op(WalRecord::ReplaceView {
            name: def.name,
            columns: def.columns,
            query_sql: def.query_sql,
        })
        .map(|_| ())
    }

    fn drop_view(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropView {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn get_view(&self, name: &str) -> Option<ViewDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_view(name)
    }

    fn list_views(&self) -> Vec<ViewDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_views()
    }
    fn has_views(&self) -> bool {
        self.inner
            .has_views
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn create_trigger(&self, def: TriggerDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateTrigger {
            name: def.name,
            table: def.table,
            timing: def.timing,
            event: def.event,
            body_sql: def.body_sql,
        })
        .map(|_| ())
    }

    fn drop_trigger(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropTrigger {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn list_triggers(&self) -> Vec<TriggerDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_triggers()
    }

    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .triggers_for_table(table)
    }

    fn has_triggers(&self, table: &str) -> bool {
        self.meta_for(table).map(|m| m.needs_implicit).unwrap_or(false)
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        self.has_triggers(table)
    }

    fn needs_implicit_txn(&self, table: &str) -> bool {
        self.has_triggers(table)
    }

    fn create_routine(&self, def: RoutineDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateRoutine {
            name: def.name,
            kind: def.kind,
            params_sql: def.params_sql,
            returns_sql: def.returns_sql,
            body_sql: def.body_sql,
        })
        .map(|_| ())
    }

    fn drop_routine(&self, name: &str, kind: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropRoutine {
            name: name.to_string(),
            kind: kind.to_string(),
        })
        .map(|_| ())
    }

    fn get_routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_routine(name, kind)
    }

    fn list_routines(&self) -> Vec<RoutineDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_routines()
    }

    fn flush(&self) -> SqlResult<()> {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file
            .sync_data()
            .map_err(io_err)
    }

    fn checkpoint(&self) -> SqlResult<()> {
        FastWalStorage::checkpoint(self)
    }

    #[allow(clippy::too_many_arguments)]
    fn index_entries_at(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
        desc: bool,
    ) -> Option<Vec<(RowId, Vec<Value>)>> {
        let res = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index_entries_at(table, cols, prefix_values, lo, hi, snapshot, desc);
        if let Some(entries) = &res {
            self.inner
                .scanned
                .fetch_add(entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn index_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
        order_col: usize,
        desc: bool,
        limit: usize,
    ) -> Option<Vec<StoredRow>> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index_eq_topk_by_col_at(table, cols, values, snapshot, order_col, desc, limit)
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
        order_col: usize,
        desc: bool,
        limit: usize,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .visit_index_eq_topk_by_col_at(
                table, cols, values, snapshot, order_col, desc, limit, visit,
            )
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.meta_for(table)
            .map(|m| m.row_count.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        self.inner
            .scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_unique(table, cols, key))
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_by_id(table, id))
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_range(table, col, lo, hi);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn current_ts(&self) -> u64 {
        self.inner
            .commit_ts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        let rows = {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan_at(table, snapshot)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.inner
            .scanned
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn scan_filtered_at(
        &self,
        table: &str,
        snapshot: u64,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan_at(table, snapshot)?;
            st.apply_uncommitted_overlay(table, viewer, &mut rows);
            let examined = rows.len() as u64;
            let rows = rows.into_iter().filter(|r| pred(&r.values)).collect();
            self.inner
                .scanned
                .fetch_add(examined, std::sync::atomic::Ordering::Relaxed);
            return Ok(rows);
        }
        let (rows, examined) = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .scan_filtered_at(table, snapshot, pred)?;
        self.inner
            .scanned
            .fetch_add(examined, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<RowId>> {
        self.inner
            .scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_unique_at(table, cols, key, snapshot))
    }

    fn get_row_at(&self, table: &str, id: RowId, snapshot: u64) -> SqlResult<Option<StoredRow>> {
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_by_id_at(table, id, snapshot))
    }
    fn unique_row_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<StoredRow>> {
        let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
        let id = match st.lookup_unique_at(table, cols, key, snapshot) {
            Some(id) => id,
            None => return Ok(None),
        };
        Ok(st.row_by_id_at(table, id, snapshot))
    }

    fn visit_unique_row_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
        st.visit_unique_row_at(table, cols, key, snapshot, visit)
    }
    fn lookup_index_eq_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_index_eq_at(table, cols, values, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn lookup_index_range_at(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_index_range_at(table, cols, prefix_values, lo, hi, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn lookup_range_at(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_range_at(table, col, lo, hi, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn register_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .register_snapshot(ts);
    }

    fn pin_snapshot(&self) -> u64 {
        let mut st = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        let ts = st.current_ts();
        st.register_snapshot(ts);
        ts
    }

    fn unpin_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_snapshot(ts);
    }

    fn unregister_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_snapshot(ts);
    }

    fn commit_txn(&self, commits: &[TableCommit], snapshot_ts: u64) -> SqlResult<()> {
        let _ = submit_job(
            &self.inner,
            JobBody::Txn {
                commits: commits.to_vec(),
                snapshot_ts,
            },
            JobPayload::Unit,
        )?;
        Ok(())
    }

    fn stats(&self) -> Vec<(String, u64)> {
        let (tables, rows, bytes) = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_counts();
        let wal = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
        let scanned = self
            .inner
            .scanned
            .load(std::sync::atomic::Ordering::Relaxed);
        vec![
            ("tables".to_string(), tables),
            ("rows".to_string(), rows),
            ("bytes".to_string(), bytes),
            ("wal_bytes".to_string(), wal.len),
            ("wal_syncs".to_string(), wal.syncs),
            (
                "wal_batches".to_string(),
                self.inner
                    .wal_batches
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            ("wal_records".to_string(), wal.records),
            ("rows_scanned".to_string(), scanned),
        ]
    }

    fn rows_scanned(&self) -> u64 {
        self.inner
            .scanned
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use yasql_storage_api::{IndexDef, Storage, StorageKind, TableSchema};
    use yasql_core::types::{Column, DataType};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yasql-fast-wal-unit-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn schema() -> TableSchema {
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        id.auto_increment = true;
        let mut code = Column::new("code", DataType::VarChar(16));
        code.unique = true;
        let mut sc = TableSchema::new("yasql.t", vec![id, code, Column::new("n", DataType::Int)]);
        sc.uniques.push(vec![1]);
        sc.indexes.push(IndexDef {
            name: "idx_t_n".to_string(),
            columns: vec![2],
            unique: false,
            prefixes: vec![None],
        });
        sc
    }

    #[test]
    fn fast_wal_record_roundtrip_and_fast_path_variants() {
        let records = vec![
            WalRecord::Increment {
                table: "t".to_string(),
                key_cols: vec![0],
                key_values: vec![Value::Int(1)],
                changes: vec![(2, 3)],
            },
            WalRecord::Txn(vec![
                WalRecord::Insert {
                    table: "t".to_string(),
                    rows: vec![(10, vec![Value::Int(1), Value::Str("a".into()), Value::Int(0)])],
                },
                WalRecord::Update {
                    table: "t".to_string(),
                    changes: vec![(10, vec![(2, Value::Int(9))])],
                },
            ]),
            WalRecord::CreateView {
                name: "v".to_string(),
                columns: vec!["id".to_string()],
                query_sql: "SELECT id FROM t".to_string(),
            },
            WalRecord::CreateTrigger {
                name: "tr".to_string(),
                table: "t".to_string(),
                timing: "BEFORE".to_string(),
                event: "INSERT".to_string(),
                body_sql: "SET NEW.n = 1".to_string(),
            },
            WalRecord::CreateRoutine {
                name: "p1".to_string(),
                kind: "PROCEDURE".to_string(),
                params_sql: "()".to_string(),
                returns_sql: None,
                body_sql: "BEGIN END".to_string(),
            },
            WalRecord::CreateUser(UserDef {
                name: "u1".to_string(),
                host: "%".to_string(),
                password: "pw".to_string(),
                grants: vec![Grant {
                    db: None,
                    table: None,
                    privileges: vec!["SELECT".to_string()],
                    grant_option: false,
                }],
            }),
            WalRecord::SetGlobalIsolation { level: 2 },
        ];
        for rec in records {
            let encoded = rec.encode();
            let decoded = WalRecord::decode(&encoded).expect("decode");
            assert_eq!(decoded, rec);
        }
    }

    #[test]
    fn fast_wal_reopen_replays_views_triggers_routines_and_isolation() {
        let dir = temp_dir("replay-meta");
        {
            let storage = FastWalStorage::open(&dir).expect("open");
            assert_eq!(storage.kind(), StorageKind::FastWal);
            assert!(!storage.has_views());
            storage.create_table(schema()).expect("create table");
            storage
                .insert_with_ids(
                    "yasql.t",
                    vec![(1, vec![Value::Int(1), Value::Str("a".into()), Value::Int(0)])],
                )
                .expect("insert");
            storage
                .update("yasql.t", &[(1, vec![(2, Value::Int(7))])])
                .expect("update");
            storage
                .create_view(ViewDef {
                    name: "v".to_string(),
                    columns: vec!["id".to_string()],
                    query_sql: "SELECT id FROM t".to_string(),
                })
                .expect("create view");
            storage
                .create_trigger(TriggerDef {
                    name: "tr".to_string(),
                    table: "yasql.t".to_string(),
                    timing: "BEFORE".to_string(),
                    event: "INSERT".to_string(),
                    body_sql: "SET NEW.n = 1".to_string(),
                })
                .expect("create trigger");
            storage
                .create_routine(RoutineDef {
                    name: "p1".to_string(),
                    kind: "PROCEDURE".to_string(),
                    params_sql: "()".to_string(),
                    returns_sql: None,
                    body_sql: "BEGIN END".to_string(),
                })
                .expect("create routine");
            storage
                .create_user(UserDef {
                    name: "u1".to_string(),
                    host: "%".to_string(),
                    password: "pw".to_string(),
                    grants: vec![],
                })
                .expect("create user");
            storage
                .set_global_isolation(IsolationLevel::Serializable)
                .expect("set isolation");
            assert!(storage.has_views());
            assert!(storage.needs_implicit_txn("yasql.t"));
            // Drop without checkpoint so the replayed WAL is the only source.
            std::mem::forget(storage);
        }
        {
            let storage = FastWalStorage::open(&dir).expect("reopen");
            assert!(
                storage.has_views(),
                "replayed view must set has_views for autocommit readers"
            );
            assert_eq!(storage.list_views().len(), 1);
            assert_eq!(storage.get_view("v").expect("view").query_sql, "SELECT id FROM t");
            assert_eq!(storage.list_triggers().len(), 1);
            assert!(storage.has_triggers("yasql.t"));
            assert_eq!(storage.list_routines().len(), 1);
            assert_eq!(storage.get_user("u1").expect("user").password, "pw");
            assert_eq!(storage.global_isolation(), IsolationLevel::Serializable);
            let row = storage.get_row("yasql.t", 1).expect("get").expect("row");
            assert_eq!(row.values[2], Value::Int(7));
            storage.drop_view("v").expect("drop view");
            assert!(!storage.has_views());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_wal_checkpoint_empties_wal_and_survives_reopen() {
        let dir = temp_dir("checkpoint");
        let storage = FastWalStorage::open(&dir).expect("open");
        storage.create_table(schema()).expect("create table");
        storage
            .insert_with_ids(
                "yasql.t",
                vec![(1, vec![Value::Int(1), Value::Str("a".into()), Value::Int(3)])],
            )
            .expect("insert");
        assert!(storage.wal_len() > 0);
        storage.checkpoint().expect("checkpoint");
        assert_eq!(storage.wal_len(), 0);
        assert_eq!(fs::metadata(dir.join(WAL_NAME)).unwrap().len(), 0);
        drop(storage);
        let reopened = FastWalStorage::open(&dir).expect("reopen");
        let row = reopened.get_row("yasql.t", 1).expect("get").expect("row");
        assert_eq!(row.values[2], Value::Int(3));
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_wal_parallel_ack_queue_preserves_batch_barrier_and_fifo() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let q = Arc::new(AckQueue::new());
        let mut workers = Vec::new();
        for _ in 0..3 {
            let qw = q.clone();
            workers.push(std::thread::spawn(move || {
                while let Some((cb, res)) = qw.pop_task() {
                    cb(res);
                    qw.complete_task();
                }
            }));
        }
        type TestEvent = (u32, u32, &'static str);
        let events: Arc<Mutex<Vec<TestEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let make_cb = |batch: u32, conn: u32| -> (AckFn, SqlResult<OkVal>) {
            let events = events.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let cb: AckFn = Box::new(move |_res| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                events.lock().unwrap().push((batch, conn, "start"));
                std::thread::sleep(std::time::Duration::from_millis(2));
                events.lock().unwrap().push((batch, conn, "end"));
                active.fetch_sub(1, Ordering::SeqCst);
            });
            (cb, Ok(OkVal::Unit))
        };
        let mut batch1 = Vec::new();
        let mut batch2 = Vec::new();
        for conn in 0..6 {
            batch1.push(make_cb(1, conn));
        }
        for conn in 0..6 {
            batch2.push(make_cb(2, conn));
        }
        q.push_callbacks(batch1);
        q.push_callbacks(batch2);
        q.flush();
        q.close();
        for h in workers {
            h.join().unwrap();
        }
        let evs = events.lock().unwrap().clone();
        assert!(max_active.load(Ordering::SeqCst) >= 2, "callbacks must run in parallel");
        let max_b1_end = evs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.0 == 1 && e.2 == "end")
            .map(|(i, _)| i)
            .max()
            .unwrap();
        let min_b2_start = evs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.0 == 2 && e.2 == "start")
            .map(|(i, _)| i)
            .min()
            .unwrap();
        assert!(
            max_b1_end < min_b2_start,
            "batch barrier must finish batch1 callbacks before batch2 starts"
        );
        for conn in 0..6 {
            let order: Vec<(u32, &'static str)> = evs
                .iter()
                .filter(|e| e.1 == conn)
                .map(|e| (e.0, e.2))
                .collect();
            assert_eq!(
                order,
                vec![(1, "start"), (1, "end"), (2, "start"), (2, "end")],
                "per-connection FIFO order across batches"
            );
        }
    }
}
