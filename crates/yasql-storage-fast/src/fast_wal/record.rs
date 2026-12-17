use super::*;

const SCHEMA_EXT_MAGIC: &[u8] = b"YCH1";
const DB_EXT_MAGIC: &[u8] = b"YDB1";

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
        charset: String,
        collation: String,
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

pub(super) const KIND_CREATE: u8 = 1;
pub(super) const KIND_DROP: u8 = 2;
pub(super) const KIND_TRUNCATE: u8 = 3;
pub(super) const KIND_INSERT: u8 = 4;
pub(super) const KIND_UPDATE: u8 = 5;
pub(super) const KIND_DELETE: u8 = 6;
pub(super) const KIND_ALLOCATE: u8 = 7;
pub(super) const KIND_TXN: u8 = 8;
pub(super) const KIND_CREATE_VIEW: u8 = 9;
pub(super) const KIND_REPLACE_VIEW: u8 = 10;
pub(super) const KIND_DROP_VIEW: u8 = 11;
pub(super) const KIND_CREATE_TRIGGER: u8 = 12;
pub(super) const KIND_DROP_TRIGGER: u8 = 13;
pub(super) const KIND_CREATE_ROUTINE: u8 = 14;
pub(super) const KIND_DROP_ROUTINE: u8 = 15;
pub(super) const KIND_ALTER_TABLE: u8 = 16;
pub(super) const KIND_CREATE_DATABASE: u8 = 17;
pub(super) const KIND_DROP_DATABASE: u8 = 18;
pub(super) const KIND_CREATE_USER: u8 = 19;
pub(super) const KIND_DROP_USER: u8 = 20;
pub(super) const KIND_REPLACE_USER: u8 = 21;
pub(super) const KIND_SET_ISOLATION: u8 = 22;
pub(super) const KIND_INCREMENT: u8 = 23;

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
            WalRecord::CreateDatabase { name, charset, collation } => {
                w.u8(KIND_CREATE_DATABASE);
                w.str(name);
                w.buf.extend_from_slice(DB_EXT_MAGIC);
                w.str(charset);
                w.str(collation);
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
            KIND_CREATE_DATABASE => {
                let name = r.str()?;
                let (charset, collation) = if r.remaining() > 0 {
                    let magic = r.take(DB_EXT_MAGIC.len())?;
                    if magic != DB_EXT_MAGIC {
                        return Err(corruption("invalid database extension marker"));
                    }
                    (r.str()?, r.str()?)
                } else {
                    ("utf8mb4".to_string(), "utf8mb4_0900_bin".to_string())
                };
                WalRecord::CreateDatabase { name, charset, collation }
            }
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

pub(super) const TYPE_INT: u8 = 1;
pub(super) const TYPE_BIGINT: u8 = 2;
pub(super) const TYPE_DOUBLE: u8 = 3;
pub(super) const TYPE_VARCHAR: u8 = 4;
pub(super) const TYPE_TEXT: u8 = 5;
pub(super) const TYPE_DATE: u8 = 6;
pub(super) const TYPE_DATETIME: u8 = 7;
pub(super) const TYPE_TIME: u8 = 8;
pub(super) const TYPE_DECIMAL: u8 = 9;
pub(super) const TYPE_BLOB: u8 = 10;

pub(super) const VAL_NULL: u8 = 0;
pub(super) const VAL_INT: u8 = 1;
pub(super) const VAL_DOUBLE: u8 = 2;
pub(super) const VAL_STR: u8 = 3;
pub(super) const VAL_DECIMAL: u8 = 4;
pub(super) const VAL_BYTES: u8 = 5;

pub(super) struct Writer {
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
        self.buf.extend_from_slice(SCHEMA_EXT_MAGIC);
        self.u32(s.columns.len() as u32);
        for c in &s.columns {
            self.str(&c.charset);
            self.str(&c.collation);
        }
        self.str(&s.charset);
        self.str(&s.collation);
    }
}

pub(super) struct Reader<'a> {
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
            charset: Arc::from(""),
            collation: Arc::from(""),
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
        let mut schema = TableSchema::new(&name, columns)
            .with_uniques(uniques)
            .with_foreign_keys(fks)
            .with_indexes(indexes)
            .with_comment(comment);
        if self.remaining() > 0 {
            let magic = self.take(SCHEMA_EXT_MAGIC.len())?;
            if magic != SCHEMA_EXT_MAGIC {
                return Err(corruption("invalid schema extension marker"));
            }
            let ncols = self.u32()? as usize;
            if ncols != schema.columns.len() {
                return Err(corruption("schema extension column count mismatch"));
            }
            for col in &mut schema.columns {
                col.charset = self.str()?.into();
                col.collation = self.str()?.into();
            }
            schema.charset = self.str()?;
            schema.collation = self.str()?;
        } else {
            schema.charset = "utf8mb4".to_string();
            schema.collation = "utf8mb4_0900_bin".to_string();
        }
        Ok(schema)
    }
}

// -- framing ----------------------------------------------------------------

pub(super) fn append_frame(buf: &mut Vec<u8>, rec: &WalRecord) {
    let start = buf.len();
    buf.extend_from_slice(&[0u8; FRAME_HEADER]);
    rec.encode_into(buf);
    let payload_len = buf.len() - start - FRAME_HEADER;
    let crc = crc32(&buf[start + FRAME_HEADER..]);
    buf[start..start + 4].copy_from_slice(&RECORD_MAGIC);
    buf[start + 4..start + 8].copy_from_slice(&(payload_len as u32).to_le_bytes());
    buf[start + 8..start + 12].copy_from_slice(&crc.to_le_bytes());
}

pub(super) fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEADER);
    out.extend_from_slice(&RECORD_MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Parse as many valid frames as possible; also return the length of the valid
/// prefix so a torn tail can be truncated.
pub(super) fn parse_frames(buf: &[u8]) -> (Vec<WalRecord>, usize) {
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


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use yasql_core::types::{Column, DataType};

    fn sample_schema() -> TableSchema {
        let mut c = Column::new("name", DataType::VarChar(8));
        c.charset = Arc::from("gbk");
        c.collation = Arc::from("gbk_chinese_ci");
        let mut s = TableSchema::new("t", vec![Column::new("id", DataType::Int), c]);
        s.charset = "gbk".to_string();
        s.collation = "gbk_bin".to_string();
        s
    }

    #[test]
    fn schema_charset_roundtrip_and_legacy_decode() {
        let rec = WalRecord::CreateTable(sample_schema());
        let bytes = rec.encode();
        let pos = bytes
            .windows(SCHEMA_EXT_MAGIC.len())
            .rposition(|w| w == SCHEMA_EXT_MAGIC)
            .expect("extension marker");
        let legacy = bytes[..pos].to_vec();
        match WalRecord::decode(&bytes).unwrap() {
            WalRecord::CreateTable(d) => {
                assert_eq!(d.charset, "gbk");
                assert_eq!(d.collation, "gbk_bin");
                assert_eq!(&*d.columns[1].charset, "gbk");
                assert_eq!(&*d.columns[1].collation, "gbk_chinese_ci");
            }
            other => panic!("unexpected {other:?}"),
        }
        match WalRecord::decode(&legacy).unwrap() {
            WalRecord::CreateTable(d) => {
                assert_eq!(d.charset, "utf8mb4");
                assert_eq!(d.collation, "utf8mb4_0900_bin");
                assert_eq!(&*d.columns[1].charset, "");
                assert_eq!(&*d.columns[1].collation, "");
            }
            other => panic!("unexpected {other:?}"),
        }
        let db = WalRecord::CreateDatabase {
            name: "d".to_string(),
            charset: "latin1".to_string(),
            collation: "latin1_swedish_ci".to_string(),
        };
        let db_bytes = db.encode();
        let pos = db_bytes
            .windows(DB_EXT_MAGIC.len())
            .rposition(|w| w == DB_EXT_MAGIC)
            .expect("db extension marker");
        match WalRecord::decode(&db_bytes).unwrap() {
            WalRecord::CreateDatabase { name, charset, collation } => {
                assert_eq!((name.as_str(), charset.as_str(), collation.as_str()), ("d", "latin1", "latin1_swedish_ci"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match WalRecord::decode(&db_bytes[..pos]).unwrap() {
            WalRecord::CreateDatabase { name, charset, collation } => {
                assert_eq!((name.as_str(), charset.as_str(), collation.as_str()), ("d", "utf8mb4", "utf8mb4_0900_bin"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
