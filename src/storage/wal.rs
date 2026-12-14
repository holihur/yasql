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
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::state::State;
use super::{table_not_found, InsertOutcome, RowId, Storage, StorageKind, StoredRow, TableSchema};
use crate::types::{Column, DataType, MysqlError, SqlResult, Value};

pub const WAL_NAME: &str = "wal.log";
pub const SNAPSHOT_NAME: &str = "snapshot.dat";
const SNAPSHOT_MAGIC: &[u8; 8] = b"YSNAP002";
const RECORD_MAGIC: [u8; 4] = *b"YWAL";
const FRAME_HEADER: usize = 12; // magic + len + crc
const MAX_RECORD: usize = 64 * 1024 * 1024;

fn io_err<E: std::fmt::Display>(e: E) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: {}", e))
}

fn corruption(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: corrupt record: {}", msg.into()))
}

/// CRC-32 (IEEE 802.3), used to detect torn or bit-rotted records.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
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
}

const KIND_CREATE: u8 = 1;
const KIND_DROP: u8 = 2;
const KIND_TRUNCATE: u8 = 3;
const KIND_INSERT: u8 = 4;
const KIND_UPDATE: u8 = 5;
const KIND_DELETE: u8 = 6;
const KIND_ALLOCATE: u8 = 7;

impl WalRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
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
        }
        w.finish()
    }

    pub fn decode(buf: &[u8]) -> SqlResult<WalRecord> {
        let mut r = Reader::new(buf);
        let rec = match r.u8()? {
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

const VAL_NULL: u8 = 0;
const VAL_INT: u8 = 1;
const VAL_DOUBLE: u8 = 2;
const VAL_STR: u8 = 3;
const VAL_DECIMAL: u8 = 4;

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Writer {
        Writer { buf: Vec::with_capacity(64) }
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }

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
        Ok(Column {
            qualifier: String::new(),
            name,
            ty,
            nullable: flags & 0b001 != 0,
            auto_increment: flags & 0b010 != 0,
            primary_key: flags & 0b100 != 0,
            unique: flags & 0b1000 != 0,
            default,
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
        Ok(TableSchema::new(&name, columns).with_uniques(uniques))
    }
}

// -- framing ----------------------------------------------------------------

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

pub struct WalStorage {
    state: RwLock<State>,
    wal: Mutex<WalFile>,
    /// Serialises the validate -> log -> apply sequence. It replaces the old
    /// single write lock: validation and application need the state lock only
    /// briefly, and **fsync never runs under a lock readers need**.
    commit: Mutex<()>,
    dir: PathBuf,
    scanned: AtomicU64,
}

struct WalFile {
    file: File,
    len: u64,
    syncs: u64,
    records: u64,
}

impl WalStorage {
    pub fn open(dir: &Path) -> io::Result<WalStorage> {
        fs::create_dir_all(dir)?;
        let mut state = State::new();

        // 1. snapshot (atomically written, so a torn snapshot means the rename
        //    never happened and the previous snapshot is still in place)
        let snapshot_path = dir.join(SNAPSHOT_NAME);
        let mut snapshot_records = 0u64;
        if snapshot_path.exists() {
            let bytes = fs::read(&snapshot_path)?;
            if bytes.len() >= SNAPSHOT_MAGIC.len() && &bytes[..8] == SNAPSHOT_MAGIC {
                let (records, _) = parse_frames(&bytes[8..]);
                for rec in &records {
                    replay_or_fail(&mut state, rec)?;
                }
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
            .read(true)
            .append(true)
            .open(&wal_path)?;

        Ok(WalStorage {
            state: RwLock::new(state),
            wal: Mutex::new(WalFile {
                file,
                len: good_len as u64,
                syncs: 0,
                records: snapshot_records + records.len() as u64,
            }),
            commit: Mutex::new(()),
            dir: dir.to_path_buf(),
            scanned: AtomicU64::new(0),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.dir
    }

    fn state_read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn state_write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    fn wal_lock(&self) -> std::sync::MutexGuard<'_, WalFile> {
        self.wal.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn commit_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.commit.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Append one record and fsync it. No state lock is held here, so readers
    /// keep running while the disk is busy.
    fn append(&self, rec: &WalRecord) -> SqlResult<()> {
        let framed = frame(&rec.encode());
        let mut wal = self.wal_lock();
        wal.file.write_all(&framed).map_err(io_err)?;
        wal.file.sync_data().map_err(io_err)?;
        wal.len += framed.len() as u64;
        wal.syncs += 1;
        wal.records += 1;
        Ok(())
    }

    /// Fold the log into a fresh snapshot and truncate it.
    pub fn checkpoint(&self) -> SqlResult<()> {
        let _commit = self.commit_lock();
        write_snapshot(&self.dir, &self.state_read())?;
        let mut wal = self.wal_lock();
        wal.file.set_len(0).map_err(io_err)?;
        wal.file.sync_data().map_err(io_err)?;
        wal.len = 0;
        Ok(())
    }

    pub fn wal_len(&self) -> u64 {
        self.wal_lock().len
    }

    pub fn sync_count(&self) -> u64 {
        self.wal_lock().syncs
    }
}

impl Drop for WalStorage {
    fn drop(&mut self) {
        // graceful shutdown: fold the log so the next start is fast
        let _ = self.checkpoint();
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

impl Storage for WalStorage {
    fn kind(&self) -> StorageKind {
        StorageKind::Wal
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        self.state_read().list_tables()
    }

    fn schema(&self, table: &str) -> Option<TableSchema> {
        self.state_read().schema(table)
    }

    fn create_table(&self, schema: TableSchema) -> SqlResult<()> {
        let _commit = self.commit_lock();
        if self.state_read().has_table(&schema.name) {
            return Err(MysqlError::new(
                1050,
                "42S01",
                format!("Table '{}' already exists", schema.name),
            ));
        }
        self.append(&WalRecord::CreateTable(schema.clone()))?;
        self.state_write().create_table(schema)
    }

    fn drop_table(&self, table: &str) -> SqlResult<()> {
        let _commit = self.commit_lock();
        if !self.state_read().has_table(table) {
            return Err(MysqlError::new(
                1051,
                "42S02",
                format!("Unknown table '{}'", table),
            ));
        }
        self.append(&WalRecord::DropTable(table.to_string()))?;
        self.state_write().drop_table(table)
    }

    fn truncate(&self, table: &str) -> SqlResult<()> {
        let _commit = self.commit_lock();
        if !self.state_read().has_table(table) {
            return Err(err_table_missing(table));
        }
        self.append(&WalRecord::Truncate(table.to_string()))?;
        self.state_write().truncate(table)
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let rows = self.state_read().scan(table)?;
        self.scanned
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        let _commit = self.commit_lock();
        let start = {
            let state = self.state_read();
            if !state.has_table(table) {
                return Err(err_table_missing(table));
            }
            state.validate_insert(table, &rows)?;
            state.next_row_id(table).unwrap_or(1)
        };
        let ids: Vec<RowId> = (start..start + rows.len() as u64).collect();
        let with_ids: Vec<(RowId, Vec<Value>)> =
            ids.iter().copied().zip(rows.into_iter()).collect();
        self.append(&WalRecord::Insert {
            table: table.to_string(),
            rows: with_ids.clone(),
        })?;
        self.state_write()
            .insert_with_ids_unchecked(table, with_ids)?;
        Ok(InsertOutcome { row_ids: ids })
    }

    fn update(&self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        let _commit = self.commit_lock();
        {
            let state = self.state_read();
            if !state.has_table(table) {
                return Err(err_table_missing(table));
            }
        }
        if changes.is_empty() {
            return Ok(0);
        }
        self.state_read().validate_update(table, changes)?;
        self.append(&WalRecord::Update {
            table: table.to_string(),
            changes: changes.to_vec(),
        })?;
        self.state_write().update(table, changes)
    }

    fn delete(&self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        let _commit = self.commit_lock();
        if !self.state_read().has_table(table) {
            return Err(err_table_missing(table));
        }
        if ids.is_empty() {
            return Ok(0);
        }
        self.append(&WalRecord::Delete {
            table: table.to_string(),
            ids: ids.to_vec(),
        })?;
        self.state_write().delete(table, ids)
    }

    fn allocate_auto_ids(&self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        let _commit = self.commit_lock();
        let first = self
            .state_read()
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))?;
        if count == 0 {
            return Ok(Vec::new());
        }
        self.append(&WalRecord::AllocateIds {
            table: table.to_string(),
            first,
            count: count as u64,
        })?;
        self.state_write().allocate_auto_ids(table, count)
    }

    fn insert_with_ids(&self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<u64> {
        let count = rows.len() as u64;
        let _commit = self.commit_lock();
        {
            let state = self.state_read();
            if !state.has_table(table) {
                return Err(err_table_missing(table));
            }
            if rows.is_empty() {
                return Ok(0);
            }
            let values: Vec<Vec<Value>> = rows.iter().map(|(_, v)| v.clone()).collect();
            state.validate_insert(table, &values)?;
        }
        self.append(&WalRecord::Insert {
            table: table.to_string(),
            rows: rows.clone(),
        })?;
        self.state_write()
            .insert_with_ids_unchecked(table, rows)?;
        Ok(count)
    }

    fn flush(&self) -> SqlResult<()> {
        self.wal_lock().file.sync_data().map_err(io_err)
    }

    fn checkpoint(&self) -> SqlResult<()> {
        WalStorage::checkpoint(self)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        self.scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.state_read().lookup_unique(table, cols, key))
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        self.scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.state_read().row_by_id(table, id))
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self.state_read().lookup_range(table, col, lo, hi);
        if let Some(ids) = &ids {
            self.scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn stats(&self) -> Vec<(String, u64)> {
        let (tables, rows, bytes) = self.state_read().row_counts();
        let wal = self.wal_lock();
        let scanned = self
            .scanned
            .load(std::sync::atomic::Ordering::Relaxed);
        vec![
            ("tables".to_string(), tables),
            ("rows".to_string(), rows),
            ("bytes".to_string(), bytes),
            ("wal_bytes".to_string(), wal.len),
            ("wal_syncs".to_string(), wal.syncs),
            ("wal_records".to_string(), wal.records),
            ("rows_scanned".to_string(), scanned),
        ]
    }

    fn rows_scanned(&self) -> u64 {
        self.scanned
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "yasql-wal-{}-{}-{}",
                std::process::id(),
                n,
                tag
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn open(dir: &TempDir) -> WalStorage {
        WalStorage::open(&dir.path).expect("open wal storage")
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_ne!(crc32(b"a"), crc32(b"b"));
    }

    #[test]
    fn record_codec_roundtrip() {
        let mut id = Column::new("id", DataType::Int);
        id.auto_increment = true;
        id.primary_key = true;
        id.nullable = false;
        let schema = TableSchema::new(
            "t",
            vec![
                id,
                Column::new("name", DataType::VarChar(32)),
                Column::new("score", DataType::Double),
                Column::new("note", DataType::Text),
            ],
        );
        let mut big = Column::new("b", DataType::BigInt);
        big.default = Some(Value::Int(-7));
        let mut schema2 = schema.clone();
        schema2.columns.push(big);

        let records = vec![
            WalRecord::CreateTable(schema),
            WalRecord::CreateTable(schema2),
            WalRecord::DropTable("t".into()),
            WalRecord::Truncate("t".into()),
            WalRecord::Insert {
                table: "t".into(),
                rows: vec![
                    (1, vec![Value::Int(5), Value::Null, Value::Double(1.25), Value::Str("x".into())]),
                    (2, vec![Value::Int(-5), Value::Str("a'b".into()), Value::Null, Value::Str("".into())]),
                ],
            },
            WalRecord::Update {
                table: "t".into(),
                changes: vec![(1, vec![(1, Value::Str("new".into())), (2, Value::Double(9.5))])],
            },
            WalRecord::Delete {
                table: "t".into(),
                ids: vec![1, 2, 3],
            },
            WalRecord::AllocateIds {
                table: "t".into(),
                first: 42,
                count: 7,
            },
        ];

        for rec in records {
            let encoded = rec.encode();
            let decoded = WalRecord::decode(&encoded).expect("decode");
            assert_eq!(decoded, rec, "roundtrip for {:?}", rec);
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(WalRecord::decode(&[]).is_err());
        assert!(WalRecord::decode(&[99]).is_err());
        assert!(WalRecord::decode(&[KIND_DROP, 0, 0]).is_err());
        // trailing bytes are rejected so frame boundaries stay trustworthy
        let mut ok = WalRecord::DropTable("t".into()).encode();
        ok.push(0);
        assert!(WalRecord::decode(&ok).is_err());
    }

    #[test]
    fn frames_detect_torn_tail() {
        let good = frame(&WalRecord::DropTable("t".into()).encode());
        let (_, len) = parse_frames(&good);
        assert_eq!(len, good.len());

        // truncate in the middle of the payload
        let (records, len2) = parse_frames(&good[..good.len() - 2]);
        assert!(records.is_empty());
        assert_eq!(len2, 0);

        // flip a byte: CRC must reject it
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        let (records, len3) = parse_frames(&bad);
        assert!(records.is_empty());
        assert_eq!(len3, 0);
    }

    #[test]
    fn conformance() {
        let dir = TempDir::new("conformance");
        let storage = open(&dir);
        crate::storage::conformance::run_conformance(&storage);
    }

    #[test]
    fn data_survives_unclean_shutdown() {
        let dir = TempDir::new("crash");
        {
            let storage = open(&dir);
            crate::storage::conformance::seed_simple_table(&storage);
            storage
                .insert(
                    "t",
                    vec![
                        vec![Value::Int(1), Value::Str("alice".into()), Value::Double(9.5)],
                        vec![Value::Int(2), Value::Str("bob".into()), Value::Null],
                    ],
                )
                .unwrap();
            // simulate `kill -9`: skip Drop/checkpoint entirely
            std::mem::forget(storage);
        }

        let reopened = open(&dir);
        let rows = reopened.scan("t").expect("table survived");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].values[1], Value::Str("alice".into()));
        assert_eq!(rows[1].values[2], Value::Null);
        assert_eq!(reopened.list_tables().len(), 1);
        assert!(dir.path.join(WAL_NAME).exists());
    }

    #[test]
    fn torn_tail_is_truncated_and_recovered() {
        let dir = TempDir::new("torn");
        {
            let storage = open(&dir);
            crate::storage::conformance::seed_simple_table(&storage);
            storage
                .insert("t", vec![vec![Value::Int(7), Value::Str("seven".into()), Value::Null]])
                .unwrap();
            std::mem::forget(storage);
        }

        let wal_path = dir.path.join(WAL_NAME);
        let before = fs::metadata(&wal_path).unwrap().len();
        // append a half-written record, as a crash mid-write would leave
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            let mut partial = frame(&WalRecord::DropTable("t".into()).encode());
            partial.truncate(partial.len() - 3);
            f.write_all(&partial).unwrap();
            f.sync_all().unwrap();
        }
        assert!(fs::metadata(&wal_path).unwrap().len() > before);

        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1, "row survived the torn tail");
        assert!(
            fs::metadata(&wal_path).unwrap().len() <= before,
            "torn tail must be truncated"
        );
        // and the table was not dropped by the partial record
        assert!(reopened.schema("t").is_some());
    }

    #[test]
    fn garbage_tail_does_not_break_startup() {
        let dir = TempDir::new("garbage");
        {
            let storage = open(&dir);
            crate::storage::conformance::seed_simple_table(&storage);
            storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
            std::mem::forget(storage);
        }
        {
            let mut f = OpenOptions::new().append(true).open(dir.path.join(WAL_NAME)).unwrap();
            f.write_all(&[0xff; 64]).unwrap();
            f.sync_all().unwrap();
        }
        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1);
    }

    #[test]
    fn checkpoint_compacts_the_log() {
        let dir = TempDir::new("checkpoint");
        let storage = open(&dir);
        crate::storage::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        assert!(storage.wal_len() > 0);
        storage.checkpoint().unwrap();
        assert_eq!(storage.wal_len(), 0);
        assert!(dir.path.join(SNAPSHOT_NAME).exists());
        drop(storage);

        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1);
        assert_eq!(reopened.wal_len(), 0, "checkpoint on drop leaves an empty log");
    }

    #[test]
    fn auto_increment_survives_restart() {
        let dir = TempDir::new("autoinc");
        {
            let storage = open(&dir);
            storage
                .create_table(crate::storage::conformance::simple_schema("t"))
                .unwrap();
            let ids = storage.allocate_auto_ids("t", 3).unwrap();
            assert_eq!(ids, vec![1, 2, 3]);
            std::mem::forget(storage);
        }
        let reopened = open(&dir);
        assert_eq!(reopened.allocate_auto_ids("t", 1).unwrap(), vec![4]);
    }

    #[test]
    fn replay_is_idempotent() {
        let dir = TempDir::new("idem");
        {
            let storage = open(&dir);
            crate::storage::conformance::seed_simple_table(&storage);
            storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
            storage.update("t", &[(1, vec![(1, Value::Str("x".into()))])]).unwrap();
            storage.delete("t", &[1]).unwrap();
            std::mem::forget(storage);
        }
        // replaying the same log onto the same base state must be stable
        let snapshot = |dir: &TempDir| -> Vec<(RowId, Vec<Value>)> {
            let s = open(dir);
            let rows = s.scan("t").unwrap();
            std::mem::forget(s);
            rows.into_iter().map(|r| (r.id, r.values)).collect()
        };
        assert_eq!(snapshot(&dir), snapshot(&dir));
    }

    #[test]
    fn auto_counter_replay_is_deterministic() {
        // the same log replayed into two independent directories must yield the
        // same next auto-increment value
        let a = TempDir::new("det-a");
        let b = TempDir::new("det-b");
        {
            let s = open(&a);
            s.create_table(crate::storage::conformance::simple_schema("t")).unwrap();
            s.insert(
                "t",
                vec![
                    vec![Value::Null, Value::Str("a".into()), Value::Null],
                    vec![Value::Null, Value::Str("b".into()), Value::Null],
                ],
            )
            .unwrap();
            std::mem::forget(s);
        }
        fs::copy(a.path.join(WAL_NAME), b.path.join(WAL_NAME)).unwrap();

        let sa = open(&a);
        let sb = open(&b);
        assert_eq!(
            sa.allocate_auto_ids("t", 1).unwrap(),
            sb.allocate_auto_ids("t", 1).unwrap(),
            "auto-increment replay must be deterministic"
        );
    }

    #[test]
    fn unique_constraints_survive_restart() {
        let dir = TempDir::new("unique");
        {
            let s = open(&dir);
            let mut id = Column::new("id", DataType::Int);
            id.primary_key = true;
            id.nullable = false;
            let mut email = Column::new("email", DataType::VarChar(32));
            email.unique = true;
            s.create_table(
                TableSchema::new("u", vec![id, email]).with_uniques(vec![vec![1]]),
            )
            .unwrap();
            s.insert("u", vec![vec![Value::Int(1), Value::Str("a".into())]])
                .unwrap();
            std::mem::forget(s);
        }
        let s = open(&dir);
        let schema = s.schema("u").expect("schema survived");
        assert_eq!(schema.uniques, vec![vec![1]]);
        assert!(schema.columns[0].primary_key);
        assert!(schema.columns[1].unique);
        // enforcement works after recovery, including the primary key
        assert_eq!(
            s.insert("u", vec![vec![Value::Int(2), Value::Str("a".into())]])
                .unwrap_err()
                .code,
            1062
        );
        assert_eq!(
            s.insert("u", vec![vec![Value::Int(1), Value::Str("b".into())]])
                .unwrap_err()
                .code,
            1062
        );
    }

    #[test]
    fn stats_report_log_size() {
        let dir = TempDir::new("stats");
        let storage = open(&dir);
        crate::storage::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        let stats = storage.stats();
        let wal_bytes = stats.iter().find(|(k, _)| k == "wal_bytes").unwrap().1;
        assert!(wal_bytes > 0);
        assert!(stats.iter().any(|(k, v)| k == "wal_syncs" && *v > 0));
    }

    #[test]
    fn concurrent_readers_see_committed_rows() {
        use std::sync::Arc;
        use std::thread;

        let dir = TempDir::new("concurrent");
        let storage = Arc::new(open(&dir));
        crate::storage::conformance::seed_simple_table(storage.as_ref());

        let mut handles = Vec::new();
        for w in 0..3 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                for i in 0..20 {
                    s.insert(
                        "t",
                        vec![vec![Value::Int(w * 100 + i), Value::Str("x".into()), Value::Null]],
                    )
                    .unwrap();
                }
            }));
        }
        for r in 0..3 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..20 {
                    let rows = s.scan("t").unwrap();
                    assert!(rows.len() <= 60, "reader {} saw too many rows", r);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(storage.row_count("t"), 60);
        storage.checkpoint().unwrap();
        assert_eq!(storage.row_count("t"), 60);
    }
}
