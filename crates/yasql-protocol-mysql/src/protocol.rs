//! MySQL wire protocol: packet framing, length-encoded primitives, handshake,
//! auth response parsing and packet builders (OK / ERR / EOF / column / row).

use crate::conn::Conn;
use yasql_core::types::{Column, DataType, Value};
use yasql_core::charset::find_collation;
use std::io::{self, Read, Write};
use std::net::TcpStream;

// -- capability flags -------------------------------------------------------
pub const CAP_LONG_PASSWORD: u32 = 0x0000_0001;
pub const CAP_FOUND_ROWS: u32 = 0x0000_0002;
pub const CAP_LONG_FLAG: u32 = 0x0000_0004;
pub const CAP_CONNECT_WITH_DB: u32 = 0x0000_0008;
pub const CAP_NO_SCHEMA: u32 = 0x0000_0010;
pub const CAP_COMPRESS: u32 = 0x0000_0020;
pub const CAP_LOCAL_FILES: u32 = 0x0000_0080;
pub const CAP_IGNORE_SPACE: u32 = 0x0000_0100;
pub const CAP_PROTOCOL_41: u32 = 0x0000_0200;
pub const CAP_INTERACTIVE: u32 = 0x0000_0400;
pub const CAP_SSL: u32 = 0x0000_0800;
pub const CAP_TRANSACTIONS: u32 = 0x0000_2000;
pub const CAP_SECURE_CONNECTION: u32 = 0x0000_8000;
pub const CAP_MULTI_STATEMENTS: u32 = 0x0001_0000;
pub const CAP_MULTI_RESULTS: u32 = 0x0002_0000;
pub const CAP_PS_MULTI_RESULTS: u32 = 0x0004_0000;
pub const CAP_PLUGIN_AUTH: u32 = 0x0008_0000;
pub const CAP_CONNECT_ATTRS: u32 = 0x0010_0000;
pub const CAP_PLUGIN_AUTH_LENENC_CLIENT_DATA: u32 = 0x0020_0000;
pub const CAP_SESSION_TRACK: u32 = 0x0080_0000;
pub const CAP_DEPRECATE_EOF: u32 = 0x0100_0000;

/// What we advertise. Deliberately never SSL and never DEPRECATE_EOF so the
/// classic (EOF-terminated) resultset flow is used by every client.
pub const SERVER_CAPS: u32 = CAP_LONG_PASSWORD
    | CAP_LOCAL_FILES
    | CAP_FOUND_ROWS
    | CAP_LONG_FLAG
    | CAP_CONNECT_WITH_DB
    | CAP_PROTOCOL_41
    | CAP_TRANSACTIONS
    | CAP_SECURE_CONNECTION
    | CAP_MULTI_STATEMENTS
    | CAP_MULTI_RESULTS
    | CAP_PS_MULTI_RESULTS
    | CAP_PLUGIN_AUTH
    | CAP_CONNECT_ATTRS
    | CAP_PLUGIN_AUTH_LENENC_CLIENT_DATA;

/// Advertised capabilities, with `CLIENT_SSL` only when TLS is configured.
pub fn server_caps(tls_enabled: bool) -> u32 {
    if tls_enabled {
        SERVER_CAPS | CAP_SSL
    } else {
        SERVER_CAPS
    }
}

// -- status flags -----------------------------------------------------------
pub const SERVER_STATUS_IN_TRANS: u16 = 0x0001;
pub const SERVER_STATUS_AUTOCOMMIT: u16 = 0x0002;
pub const SERVER_MORE_RESULTS_EXISTS: u16 = 0x0008;

// -- commands ---------------------------------------------------------------
pub const COM_QUIT: u8 = 0x01;
pub const COM_INIT_DB: u8 = 0x02;
pub const COM_QUERY: u8 = 0x03;
pub const COM_FIELD_LIST: u8 = 0x04;
pub const COM_SHUTDOWN: u8 = 0x0a;
pub const COM_PING: u8 = 0x0e;
pub const COM_STMT_PREPARE: u8 = 0x16;
pub const COM_STMT_EXECUTE: u8 = 0x17;
pub const COM_STMT_CLOSE: u8 = 0x19;
pub const COM_STMT_RESET: u8 = 0x1a;
pub const COM_SET_OPTION: u8 = 0x1b;
pub const COM_RESET_CONNECTION: u8 = 0x1f;

// -- field types (re-exported from yasql-core) -----------------------------
pub use yasql_core::types::{
    MYSQL_TYPE_DECIMAL,
    MYSQL_TYPE_TINY,
    MYSQL_TYPE_SHORT,
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_FLOAT,
    MYSQL_TYPE_DOUBLE,
    MYSQL_TYPE_NULL,
    MYSQL_TYPE_TIMESTAMP,
    MYSQL_TYPE_LONGLONG,
    MYSQL_TYPE_INT24,
    MYSQL_TYPE_DATE,
    MYSQL_TYPE_TIME,
    MYSQL_TYPE_DATETIME,
    MYSQL_TYPE_YEAR,
    MYSQL_TYPE_NEWDATE,
    MYSQL_TYPE_VARCHAR,
    MYSQL_TYPE_NEWDECIMAL,
    MYSQL_TYPE_TINY_BLOB,
    MYSQL_TYPE_MEDIUM_BLOB,
    MYSQL_TYPE_LONG_BLOB,
    MYSQL_TYPE_BLOB,
    MYSQL_TYPE_VAR_STRING,
    MYSQL_TYPE_STRING,
    MYSQL_TYPE_BIT,
};

// -- column flags -----------------------------------------------------------
pub const NOT_NULL_FLAG: u16 = 0x0001;
pub const PRI_KEY_FLAG: u16 = 0x0002;
pub const BLOB_FLAG: u16 = 0x0010;
pub const UNSIGNED_FLAG: u16 = 0x0020;
pub const BINARY_FLAG: u16 = 0x0080;
pub const ENUM_FLAG: u16 = 0x0100;
pub const AUTO_INCREMENT_FLAG: u16 = 0x0200;
pub const SET_FLAG: u16 = 0x0800;

/// utf8_general_ci, understood by every client.
pub const CHARSET_UTF8: u8 = 33;
pub const CHARSET_BINARY: u8 = 63;

fn bit_value_bytes(v: &Value, width: usize) -> Vec<u8> {
    let mut full = Vec::new();
    match v {
        Value::Bytes(b) => full.extend_from_slice(b),
        Value::Str(s) => {
            if let Some(hex) = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")) {
                let mut h = hex.to_string();
                if h.len() % 2 == 1 { h.insert(0, '0'); }
                for i in (0..h.len()).step_by(2) {
                    if let Ok(b) = u8::from_str_radix(&h[i..i + 2], 16) {
                        full.push(b);
                    }
                }
            } else if let Ok(n) = s.trim().parse::<u128>() {
                full.extend_from_slice(&n.to_be_bytes());
            }
        }
        other => {
            let n = other.as_i64().unwrap_or(0) as i128 as u128;
            full.extend_from_slice(&n.to_be_bytes());
        }
    }
    let mut out = vec![0u8; width];
    let src = if full.len() > width {
        &full[full.len() - width..]
    } else {
        &full[..]
    };
    let off = width - src.len();
    out[off..].copy_from_slice(src);
    out
}

fn push_text_value(p: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => p.push(0xfb),
        Value::Bytes(b) => push_lenenc_bytes(p, b),
        Value::Str(s) => push_lenenc_bytes(p, s.as_bytes()),
        Value::Int(i) => {
            let mut tmp = [0u8; 20];
            let n = *i;
            let neg = n < 0;
            let mut pos = tmp.len();
            if n == 0 {
                pos -= 1;
                tmp[pos] = b'0';
            } else {
                let mut mag = if neg { (n as i128).unsigned_abs() } else { n as u128 };
                while mag > 0 {
                    pos -= 1;
                    tmp[pos] = b'0' + (mag % 10) as u8;
                    mag /= 10;
                }
                if neg {
                    pos -= 1;
                    tmp[pos] = b'-';
                }
            }
            push_lenenc_bytes(p, &tmp[pos..]);
        }
        other => match other.to_text() {
            None => p.push(0xfb),
            Some(s) => push_lenenc_bytes(p, s.as_bytes()),
        },
    }
}

/// Framed packet I/O over a TCP stream, tracking the sequence id.
///
/// Reads are buffered so a query header+payload typically arrives in one
/// `read` syscall; writes are buffered until the next read/connection close so
/// a multi-packet response (column defs + rows + EOFs) goes out in one write.
pub struct PacketIo {
    stream: Option<Conn>,
    seq: u8,
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    wbuf: Vec<u8>,
    /// During the pre-TLS handshake reads are exact so a coalesced
    /// ClientHello is never consumed into the plaintext read buffer.
    exact_reads: bool,
}

const IO_BUF: usize = 16 * 1024;
const WRITE_FLUSH_THRESHOLD: usize = 256 * 1024;

impl PacketIo {
    pub fn new(stream: Conn) -> PacketIo {
        PacketIo {
            stream: Some(stream),
            seq: 0,
            rbuf: vec![0u8; IO_BUF],
            rpos: 0,
            rlen: 0,
            wbuf: Vec::with_capacity(1024),
            exact_reads: false,
        }
    }

    /// Remove the transport (used to upgrade it to TLS and swap it back).
    pub fn take_stream(&mut self) -> Option<Conn> {
        let _ = self.flush_writes();
        self.rpos = 0;
        self.rlen = 0;
        self.stream.take()
    }

    pub fn set_stream(&mut self, stream: Conn) {
        self.stream = Some(stream);
        self.rpos = 0;
        self.rlen = 0;
        self.wbuf.clear();
    }

    pub fn plain_clone_stream(&self) -> Option<TcpStream> {
        self.stream.as_ref().and_then(|s| s.try_clone_plain())
    }

    pub fn is_tls(&self) -> bool {
        self.stream.as_ref().map(|s| s.is_tls()).unwrap_or(false)
    }

    pub fn set_exact_reads(&mut self, exact: bool) {
        if exact {
            self.rpos = 0;
            self.rlen = 0;
        }
        self.exact_reads = exact;
    }

    pub fn reset_seq(&mut self) {
        self.seq = 0;
    }

    pub fn set_sequence(&mut self, seq: u8) {
        self.seq = seq;
    }

    pub fn take_unread_bytes(&mut self) -> Vec<u8> {
        let unread = if self.rpos < self.rlen {
            self.rbuf[self.rpos..self.rlen].to_vec()
        } else {
            Vec::new()
        };
        self.rpos = 0;
        self.rlen = 0;
        unread
    }

    pub fn set_nonblocking(&mut self, nonblocking: bool) -> io::Result<()> {
        match self.stream.as_ref() {
            Some(Conn::Plain(s)) => s.set_nonblocking(nonblocking),
            _ => Ok(()),
        }
    }

    pub fn read_raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.stream.as_mut() {
            Some(Conn::Plain(s)) => s.read(buf),
            Some(Conn::Tls(s)) => s.read(buf),
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "connection closed")),
        }
    }

    /// Detach a plain TCP stream together with any bytes already buffered but
    /// not yet consumed by the packet layer (used by the writer reactor).
    pub fn take_plain_and_unread(&mut self) -> Option<(TcpStream, Vec<u8>)> {
        let _ = self.flush_writes();
        let unread = if self.rpos < self.rlen {
            self.rbuf[self.rpos..self.rlen].to_vec()
        } else {
            Vec::new()
        };
        self.rpos = 0;
        self.rlen = 0;
        match self.stream.take()? {
            Conn::Plain(s) => Some((s, unread)),
            other => {
                self.stream = Some(other);
                None
            }
        }
    }

    pub fn sequence(&self) -> u8 {
        self.seq
    }

    /// Flush any buffered response bytes to the socket immediately.
    pub fn flush_pending(&mut self) -> io::Result<()> {
        self.flush_writes()
    }

    fn flush_writes(&mut self) -> io::Result<()> {
        if self.wbuf.is_empty() {
            return Ok(());
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "connection closed"))?;
        stream.write_all(&self.wbuf)?;
        stream.flush()?;
        self.wbuf.clear();
        Ok(())
    }

    fn fill_read(&mut self) -> io::Result<()> {
        if self.rpos < self.rlen {
            return Ok(());
        }
        let PacketIo {
            stream,
            rbuf,
            rpos,
            rlen,
            ..
        } = self;
        *rpos = 0;
        *rlen = 0;
        let stream = stream
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "connection closed"))?;
        let n = stream.read(&mut rbuf[..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed by peer",
            ));
        }
        *rlen = n;
        Ok(())
    }

    fn read_exact_buffered(&mut self, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            if self.rpos >= self.rlen {
                if self.exact_reads {
                    let stream = self.stream.as_mut().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotConnected, "connection closed")
                    })?;
                    let n = stream.read(out)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "connection closed by peer",
                        ));
                    }
                    out = &mut out[n..];
                    continue;
                }
                self.fill_read()?;
            }
            let avail = self.rlen - self.rpos;
            let n = avail.min(out.len());
            out[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            out = &mut out[n..];
        }
        Ok(())
    }

    /// Read one logical packet into a reusable buffer.
    pub fn read_packet_into(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        // Flush any response produced by the previous command before blocking.
        self.flush_writes()?;
        out.clear();
        loop {
            let mut hdr = [0u8; 4];
            self.read_exact_buffered(&mut hdr)?;
            let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
            self.seq = hdr[3].wrapping_add(1);
            let start = out.len();
            if self.rlen - self.rpos >= len {
                out.extend_from_slice(&self.rbuf[self.rpos..self.rpos + len]);
                self.rpos += len;
            } else {
                out.resize(start + len, 0);
                if len > 0 {
                    self.read_exact_buffered(&mut out[start..start + len])?;
                }
            }
            if len < 0xff_ffff {
                return Ok(());
            }
        }
    }

    /// Read one logical packet, reassembling MAX_PACKET_SIZE continuations.
    pub fn read_packet(&mut self) -> io::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        self.read_packet_into(&mut out)?;
        Ok(out)
    }

    fn begin_packet(&mut self) -> usize {
        let start = self.wbuf.len();
        self.wbuf.extend_from_slice(&[0u8; 4]);
        start
    }

    fn finish_packet(&mut self, start: usize) -> io::Result<()> {
        let payload_len = self.wbuf.len().saturating_sub(start + 4);
        if payload_len < 0xff_ffff {
            self.wbuf[start] = (payload_len & 0xff) as u8;
            self.wbuf[start + 1] = ((payload_len >> 8) & 0xff) as u8;
            self.wbuf[start + 2] = ((payload_len >> 16) & 0xff) as u8;
            self.wbuf[start + 3] = self.seq;
            self.seq = self.seq.wrapping_add(1);
        } else {
            let payload = self.wbuf.split_off(start + 4);
            self.wbuf.truncate(start);
            return self.write_packet(&payload);
        }
        if self.wbuf.len() >= WRITE_FLUSH_THRESHOLD {
            self.flush_writes()?;
        }
        Ok(())
    }

    pub fn write_ok_packet(
        &mut self,
        affected: u64,
        last_insert_id: u64,
        status: u16,
        warnings: u16,
        info: &str,
    ) -> io::Result<()> {
        let start = self.begin_packet();
        self.wbuf.push(0x00);
        push_lenenc_int(&mut self.wbuf, affected);
        push_lenenc_int(&mut self.wbuf, last_insert_id);
        self.wbuf.extend_from_slice(&status.to_le_bytes());
        self.wbuf.extend_from_slice(&warnings.to_le_bytes());
        self.wbuf.extend_from_slice(info.as_bytes());
        self.finish_packet(start)
    }

    pub fn write_eof_packet(&mut self, warnings: u16, status: u16) -> io::Result<()> {
        let start = self.begin_packet();
        self.wbuf.push(0xfe);
        self.wbuf.extend_from_slice(&warnings.to_le_bytes());
        self.wbuf.extend_from_slice(&status.to_le_bytes());
        self.finish_packet(start)
    }

    pub fn write_column_count(&mut self, n: u64) -> io::Result<()> {
        let start = self.begin_packet();
        push_lenenc_int(&mut self.wbuf, n);
        self.finish_packet(start)
    }

    pub fn write_column_def(&mut self, col: &Column, table: &str) -> io::Result<()> {
        self.write_column_def_with_charset(col, table, None)
    }

    /// Write a column definition; `default_charset` is the collation id of
    /// `character_set_results` for string columns (None preserves the legacy
    /// explicit-column/utf8mb3 behavior used by direct protocol helpers).
    pub fn write_column_def_with_charset(
        &mut self,
        col: &Column,
        table: &str,
        default_charset: Option<u16>,
    ) -> io::Result<()> {
        let start = self.begin_packet();
        {
            let p = &mut self.wbuf;
            let charset = field_charset_id(col, default_charset);
            let meta_charset = default_charset.unwrap_or(charset);
            let table_name = if !table.is_empty() {
                table
            } else if !col.qualifier.is_empty() {
                col.qualifier.as_ref()
            } else {
                ""
            };
            let table_b = encode_meta_text(table_name, meta_charset);
            let name_b = encode_meta_text(&col.name, meta_charset);
            push_lenenc_bytes(p, b"def");
            push_lenenc_bytes(p, b"");
            push_lenenc_bytes(p, &table_b);
            push_lenenc_bytes(p, &table_b);
            push_lenenc_bytes(p, &name_b);
            push_lenenc_bytes(p, &name_b);
            p.push(0x0c);
            p.extend_from_slice(&charset.to_le_bytes());
            p.extend_from_slice(&col.mysql_column_length().to_le_bytes());
            p.push(col.mysql_field_type());
            p.extend_from_slice(&column_field_flags(col).to_le_bytes());
            p.push(col.mysql_decimals());
            p.extend_from_slice(&[0u8, 0u8]);
        }
        self.finish_packet(start)
    }

    pub fn write_text_row_cols(
        &mut self,
        cols: &[Column],
        values: &[Value],
    ) -> io::Result<()> {
        let start = self.begin_packet();
        {
            let p = &mut self.wbuf;
            for (i, v) in values.iter().enumerate() {
                if let Some(c) = cols.get(i) {
                    if c.mysql_field_type() == MYSQL_TYPE_BIT && !v.is_null() {
                        let width = (c.mysql_column_length().max(1) as usize).div_ceil(8);
                        let bytes = bit_value_bytes(v, width);
                        push_lenenc_bytes(p, &bytes);
                        continue;
                    }
                }
                push_text_value(p, v);
            }
        }
        self.finish_packet(start)
    }

    pub fn write_text_row_projected_cols(
        &mut self,
        values: &[Value],
        indices: &[usize],
        cols: &[Column],
    ) -> io::Result<()> {
        let start = self.begin_packet();
        {
            let p = &mut self.wbuf;
            for (ci, idx) in indices.iter().enumerate() {
                let v = values.get(*idx).unwrap_or(&Value::Null);
                let col = cols.get(ci);
                if let Some(c) = col {
                    if c.mysql_field_type() == MYSQL_TYPE_BIT && !v.is_null() {
                        let width = (c.mysql_column_length().max(1) as usize).div_ceil(8);
                        let bytes = bit_value_bytes(v, width);
                        push_lenenc_bytes(p, &bytes);
                        continue;
                    }
                }
                push_text_value(p, v);
            }
        }
        self.finish_packet(start)
    }

    pub fn write_text_row(&mut self, values: &[Value]) -> io::Result<()> {
        let start = self.begin_packet();
        {
        let p = &mut self.wbuf;
        for v in values {
            match v {
                Value::Null => p.push(0xfb),
                Value::Bytes(b) => push_lenenc_bytes(p, b),
                Value::Str(s) => push_lenenc_bytes(p, s.as_bytes()),
                Value::Int(i) => {
                    let mut tmp = [0u8; 20];
                    let n = *i;
                    let neg = n < 0;
                    let mut pos = tmp.len();
                    if n == 0 {
                        pos -= 1;
                        tmp[pos] = b'0';
                    } else {
                        let mut mag = if neg { (n as i128).unsigned_abs() } else { n as u128 };
                        while mag > 0 {
                            pos -= 1;
                            tmp[pos] = b'0' + (mag % 10) as u8;
                            mag /= 10;
                        }
                        if neg {
                            pos -= 1;
                            tmp[pos] = b'-';
                        }
                    }
                    push_lenenc_bytes(p, &tmp[pos..]);
                }
                other => match other.to_text() {
                    None => p.push(0xfb),
                    Some(s) => push_lenenc_bytes(p, s.as_bytes()),
                },
            }
        }
        }
        self.finish_packet(start)
    }

    pub fn write_text_row_projected(
        &mut self,
        values: &[Value],
        indices: &[usize],
    ) -> io::Result<()> {
        let start = self.begin_packet();
        {
            let p = &mut self.wbuf;
            for idx in indices {
                push_text_value(p, values.get(*idx).unwrap_or(&Value::Null));
            }
        }
        self.finish_packet(start)
    }

    pub fn write_text_row_refs(&mut self, values: &[&Value]) -> io::Result<()> {
        let start = self.begin_packet();
        {
            let p = &mut self.wbuf;
            for v in values {
                push_text_value(p, v);
            }
        }
        self.finish_packet(start)
    }

    /// Append a prebuilt result-set header (column count + column defs +
    /// column EOF) when the connection is at the start of a response. Returns
    /// false when the sequence state does not match the cached template.
    pub fn try_write_result_header(&mut self, bytes: &[u8], next_seq: u8) -> bool {
        if self.seq != 1 || !self.wbuf.is_empty() {
            return false;
        }
        self.wbuf.extend_from_slice(bytes);
        self.seq = next_seq;
        true
    }

    pub fn write_packet(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        loop {
            let remaining = payload.len().saturating_sub(offset);
            let chunk = remaining.min(0xff_ffff);
            let hdr = [
                (chunk & 0xff) as u8,
                ((chunk >> 8) & 0xff) as u8,
                ((chunk >> 16) & 0xff) as u8,
                self.seq,
            ];
            self.seq = self.seq.wrapping_add(1);
            self.wbuf.extend_from_slice(&hdr);
            self.wbuf
                .extend_from_slice(&payload[offset..offset + chunk]);
            offset += chunk;
            if chunk < 0xff_ffff {
                break;
            }
        }
        if self.wbuf.len() >= WRITE_FLUSH_THRESHOLD {
            self.flush_writes()?;
        }
        Ok(())
    }
}

impl Drop for PacketIo {
    fn drop(&mut self) {
        let _ = self.flush_writes();
    }
}

// -- length-encoded primitives ---------------------------------------------

pub fn push_lenenc_int(buf: &mut Vec<u8>, v: u64) {
    if v < 251 {
        buf.push(v as u8);
    } else if v < 1 << 16 {
        buf.push(0xfc);
        buf.extend_from_slice(&(v as u16).to_le_bytes());
    } else if v < 1 << 24 {
        buf.push(0xfd);
        buf.extend_from_slice(&(v as u32).to_le_bytes()[..3]);
    } else {
        buf.push(0xfe);
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

pub fn push_lenenc_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    push_lenenc_int(buf, bytes.len() as u64);
    buf.extend_from_slice(bytes);
}

pub fn read_lenenc_int(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *buf.get(*pos)?;
    *pos += 1;
    match first {
        0xfb => None, // NULL marker, not a length
        0xfc => {
            let b = buf.get(*pos..*pos + 2)?;
            *pos += 2;
            Some(u16::from_le_bytes([b[0], b[1]]) as u64)
        }
        0xfd => {
            let b = buf.get(*pos..*pos + 3)?;
            *pos += 3;
            Some(u32::from_le_bytes([b[0], b[1], b[2], 0]) as u64)
        }
        0xfe => {
            let b = buf.get(*pos..*pos + 8)?;
            *pos += 8;
            Some(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }
        n => Some(n as u64),
    }
}

pub fn read_lenenc_bytes(buf: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = read_lenenc_int(buf, pos)? as usize;
    let bytes = buf.get(*pos..*pos + len)?.to_vec();
    *pos += len;
    Some(bytes)
}

pub fn read_nul_bytes(buf: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let start = *pos;
    while *pos < buf.len() && buf[*pos] != 0 {
        *pos += 1;
    }
    if *pos >= buf.len() {
        return None;
    }
    let out = buf[start..*pos].to_vec();
    *pos += 1;
    Some(out)
}

pub fn read_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let b = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

pub fn read_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let b = buf.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub fn read_u64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let b = buf.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

// -- handshake --------------------------------------------------------------

pub fn handshake_packet(server_version: &str, conn_id: u32, seed: &[u8; 20], caps: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(128);
    p.push(0x0a); // protocol version 10
    p.extend_from_slice(server_version.as_bytes());
    p.push(0);
    p.extend_from_slice(&conn_id.to_le_bytes());
    p.extend_from_slice(&seed[0..8]);
    p.push(0); // filler
    p.extend_from_slice(&((caps & 0xffff) as u16).to_le_bytes());
    p.push(CHARSET_UTF8);
    p.extend_from_slice(&SERVER_STATUS_AUTOCOMMIT.to_le_bytes());
    p.extend_from_slice(&(((caps >> 16) & 0xffff) as u16).to_le_bytes());
    p.push(21); // auth plugin data length
    p.extend_from_slice(&[0u8; 10]); // reserved
    p.extend_from_slice(&seed[8..20]);
    p.push(0);
    p.extend_from_slice(b"mysql_native_password");
    p.push(0);
    p
}

#[derive(Debug, Clone)]
pub struct HandshakeResponse {
    pub caps: u32,
    pub charset: u8,
    pub username: String,
    pub auth_response: Vec<u8>,
    pub database: Option<String>,
    pub plugin: Option<String>,
}

/// Parse a HandshakeResponse41 / HandshakeResponse320 style login packet.
pub fn parse_handshake_response(p: &[u8]) -> Option<HandshakeResponse> {
    if p.len() < 32 {
        return None;
    }
    let mut pos = 0usize;
    let caps = read_u32(p, &mut pos)?;
    pos += 4; // max packet size
    let charset = *p.get(pos)?;
    pos += 1; // charset
    pos += 23; // reserved

    let username = String::from_utf8_lossy(&read_nul_bytes(p, &mut pos)?).into_owned();

    let auth_response = if caps & CAP_PLUGIN_AUTH_LENENC_CLIENT_DATA != 0 {
        read_lenenc_bytes(p, &mut pos)?
    } else if caps & CAP_SECURE_CONNECTION != 0 {
        let len = *p.get(pos)? as usize;
        pos += 1;
        let b = p.get(pos..pos + len)?.to_vec();
        pos += len;
        b
    } else {
        read_nul_bytes(p, &mut pos)?
    };

    let database = if caps & CAP_CONNECT_WITH_DB != 0 && pos < p.len() {
        Some(String::from_utf8_lossy(&read_nul_bytes(p, &mut pos)?).into_owned())
    } else {
        None
    };

    let plugin = if caps & CAP_PLUGIN_AUTH != 0 && pos < p.len() {
        Some(String::from_utf8_lossy(&read_nul_bytes(p, &mut pos)?).into_owned())
    } else {
        None
    };

    if caps & CAP_CONNECT_ATTRS != 0 && pos < p.len() {
        let _ = read_lenenc_bytes(p, &mut pos); // connection attributes, ignored
    }

    Some(HandshakeResponse {
        caps,
        charset,
        username,
        auth_response,
        database,
        plugin,
    })
}

// -- response packets -------------------------------------------------------

pub fn ok_packet(affected: u64, last_insert_id: u64, status: u16, warnings: u16, info: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(16 + info.len());
    p.push(0x00);
    push_lenenc_int(&mut p, affected);
    push_lenenc_int(&mut p, last_insert_id);
    p.extend_from_slice(&status.to_le_bytes());
    p.extend_from_slice(&warnings.to_le_bytes());
    p.extend_from_slice(info.as_bytes());
    p
}

pub fn err_packet(code: u16, sqlstate: &str, message: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(9 + message.len());
    p.push(0xff);
    p.extend_from_slice(&code.to_le_bytes());
    p.push(b'#');
    let mut state = sqlstate.as_bytes().to_vec();
    state.resize(5, b'0');
    p.extend_from_slice(&state[..5]);
    p.extend_from_slice(message.as_bytes());
    p
}

pub fn eof_packet(warnings: u16, status: u16) -> Vec<u8> {
    let mut p = Vec::with_capacity(5);
    p.push(0xfe);
    p.extend_from_slice(&warnings.to_le_bytes());
    p.extend_from_slice(&status.to_le_bytes());
    p
}

fn encode_meta_text(text: &str, charset_id: u16) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    if let Some(ci) = yasql_core::charset::find_collation_by_id(charset_id) {
        if ci.charset.eq_ignore_ascii_case("binary") {
            return text.as_bytes().to_vec();
        }
        if let Ok(bytes) = yasql_core::charset::encode_string(ci.charset, text) {
            return bytes;
        }
    }
    text.as_bytes().to_vec()
}

fn column_field_flags(col: &Column) -> u16 {
    let mut flags = 0u16;
    if !col.nullable {
        flags |= NOT_NULL_FLAG;
    }
    if col.primary_key {
        flags |= PRI_KEY_FLAG;
    }
    if col.auto_increment {
        flags |= AUTO_INCREMENT_FLAG;
    }
    let base = col.declared_type_name();
    if col.is_unsigned_column() || matches!(base.as_str(), "year") {
        flags |= UNSIGNED_FLAG;
    }
    if matches!(base.as_str(), "enum") {
        flags |= ENUM_FLAG;
    } else if matches!(base.as_str(), "set") {
        flags |= SET_FLAG;
    }
    if col.is_binary_string_type() || col.is_blob_type() {
        flags |= BINARY_FLAG;
    }
    if col.is_blob_type() || col.is_text_type() {
        flags |= BLOB_FLAG;
    }
    flags
}

fn field_charset_id(col: &Column, default_charset: Option<u16>) -> u16 {
    let base = col.declared_type_name();
    if matches!(
        base.as_str(),
        "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "bit"
    ) {
        return CHARSET_BINARY as u16;
    }
    let is_string = col.is_string_metadata_type()
        || matches!(base.as_str(), "enum" | "set" | "geometry" | "json");
    if !is_string {
        // Server metadata uses binary charset (63) for numeric/temporal
        // columns; direct helper callers keep the legacy utf8 charset.
        return if default_charset.is_some() {
            CHARSET_BINARY as u16
        } else {
            CHARSET_UTF8 as u16
        };
    }
    if col.charset.eq_ignore_ascii_case("binary") {
        return CHARSET_BINARY as u16;
    }
    if let Some(id) = default_charset {
        return id;
    }
    if !col.collation.is_empty() {
        find_collation(&col.collation).map(|c| c.id).unwrap_or(CHARSET_UTF8 as u16)
    } else {
        CHARSET_UTF8 as u16
    }
}

pub fn column_def_packet(col: &Column, table: &str) -> Vec<u8> {
    column_def_packet_with_charset(col, table, None)
}

pub fn column_def_packet_with_charset(
    col: &Column,
    table: &str,
    default_charset: Option<u16>,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(64);
    let charset = field_charset_id(col, default_charset);
    let meta_charset = default_charset.unwrap_or(charset);
    let table_name = if !table.is_empty() {
        table
    } else if !col.qualifier.is_empty() {
        col.qualifier.as_ref()
    } else {
        ""
    };
    let table_b = encode_meta_text(table_name, meta_charset);
    let name_b = encode_meta_text(&col.name, meta_charset);
    push_lenenc_bytes(&mut p, b"def"); // catalog
    push_lenenc_bytes(&mut p, b""); // schema
    push_lenenc_bytes(&mut p, &table_b); // table alias
    push_lenenc_bytes(&mut p, &table_b); // org table
    push_lenenc_bytes(&mut p, &name_b); // name
    push_lenenc_bytes(&mut p, &name_b); // org name
    p.push(0x0c); // length of fixed fields
    p.extend_from_slice(&charset.to_le_bytes());
    p.extend_from_slice(&col.mysql_column_length().to_le_bytes());
    p.push(col.mysql_field_type());
    p.extend_from_slice(&column_field_flags(col).to_le_bytes());
    p.push(col.mysql_decimals());
    p.extend_from_slice(&[0u8, 0u8]); // filler
    p
}

/// Parameter definition for prepared statements (name/type are placeholders —
/// the client only needs the shape).
pub fn param_def_packet(index: usize) -> Vec<u8> {
    let mut col = Column::new(&format!("?{}", index + 1), DataType::VarChar(255));
    col.nullable = true;
    column_def_packet(&col, "")
}

pub fn text_row_packet(values: &[Value]) -> Vec<u8> {
    let mut p = Vec::new();
    for v in values {
        match v {
            Value::Null => p.push(0xfb),
            Value::Bytes(b) => push_lenenc_bytes(&mut p, b),
            _ => match v.to_text() {
                None => p.push(0xfb),
                Some(s) => push_lenenc_bytes(&mut p, s.as_bytes()),
            },
        }
    }
    p
}

/// Binary protocol row (row header 0x00 + NULL bitmap offset 2 + values).
pub fn binary_row_packet(cols: &[Column], values: &[Value]) -> Vec<u8> {
    let mut p = Vec::with_capacity(64);
    p.push(0x00);
    let bitmap_len = (cols.len() + 7 + 2) / 8;
    let mut bitmap = vec![0u8; bitmap_len];
    for (i, v) in values.iter().enumerate() {
        if v.is_null() {
            let bit = i + 2;
            bitmap[bit / 8] |= 1 << (bit % 8);
        }
    }
    p.extend_from_slice(&bitmap);
    for (i, col) in cols.iter().enumerate() {
        let v = values.get(i).unwrap_or(&Value::Null);
        if v.is_null() {
            continue;
        }
        push_binary_value(&mut p, col, v);
    }
    p
}

fn push_binary_value(p: &mut Vec<u8>, col: &Column, v: &Value) {
    let ft = col.mysql_field_type();
    match ft {
        MYSQL_TYPE_TINY => {
            p.push(v.as_i64().unwrap_or(0) as u8);
        }
        MYSQL_TYPE_SHORT | MYSQL_TYPE_YEAR => {
            p.extend_from_slice(&(v.as_i64().unwrap_or(0) as u16).to_le_bytes());
        }
        MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG => {
            p.extend_from_slice(&(v.as_i64().unwrap_or(0) as u32).to_le_bytes());
        }
        MYSQL_TYPE_LONGLONG => {
            p.extend_from_slice(&v.as_i64().unwrap_or(0).to_le_bytes());
        }
        MYSQL_TYPE_FLOAT => {
            let d = v.as_f64().unwrap_or(0.0) as f32;
            p.extend_from_slice(&d.to_le_bytes());
        }
        MYSQL_TYPE_DOUBLE => {
            let d = v.as_f64().unwrap_or(0.0);
            p.extend_from_slice(&d.to_le_bytes());
        }
        MYSQL_TYPE_DATE => {
            let txt = v.to_text().unwrap_or_default();
            let parts = yasql_core::types::parse_datetime_parts(&txt)
                .unwrap_or((0, 0, 0, 0, 0, 0));
            if parts.0 == 0 && parts.1 == 0 && parts.2 == 0 {
                p.push(0);
            } else {
                p.push(4);
                p.extend_from_slice(&(parts.0 as u16).to_le_bytes());
                p.push(parts.1 as u8);
                p.push(parts.2 as u8);
            }
        }
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP => {
            let txt = v.to_text().unwrap_or_default();
            let parts = yasql_core::types::parse_datetime_with_frac(&txt)
                .unwrap_or((0, 0, 0, 0, 0, 0, 0));
            if parts.0 == 0 && parts.1 == 0 && parts.2 == 0 && parts.3 == 0 && parts.4 == 0 && parts.5 == 0 {
                p.push(0);
            } else if parts.6 != 0 {
                p.push(11);
                p.extend_from_slice(&(parts.0 as u16).to_le_bytes());
                p.push(parts.1 as u8);
                p.push(parts.2 as u8);
                p.push(parts.3 as u8);
                p.push(parts.4 as u8);
                p.push(parts.5 as u8);
                p.extend_from_slice(&parts.6.to_le_bytes());
            } else {
                p.push(7);
                p.extend_from_slice(&(parts.0 as u16).to_le_bytes());
                p.push(parts.1 as u8);
                p.push(parts.2 as u8);
                p.push(parts.3 as u8);
                p.push(parts.4 as u8);
                p.push(parts.5 as u8);
            }
        }
        MYSQL_TYPE_TIME => {
            let txt = v.to_text().unwrap_or_default();
            let tp = yasql_core::types::parse_time_parts(&txt).unwrap_or(
                yasql_core::types::TimeParts {
                    negative: false,
                    hours: 0,
                    minutes: 0,
                    seconds: 0,
                    micros: 0,
                    frac_digits: 0,
                },
            );
            let days = tp.hours / 24;
            let hours = tp.hours % 24;
            if tp.micros != 0 {
                p.push(12);
            } else {
                p.push(8);
            }
            p.push(if tp.negative { 1 } else { 0 });
            p.extend_from_slice(&days.to_le_bytes());
            p.push(hours as u8);
            p.push(tp.minutes as u8);
            p.push(tp.seconds as u8);
            if tp.micros != 0 {
                p.extend_from_slice(&tp.micros.to_le_bytes());
            }
        }
        MYSQL_TYPE_BIT => {
            let width = (col.mysql_column_length().max(1) as usize).div_ceil(8);
            let bytes = bit_value_bytes(v, width);
            push_lenenc_bytes(p, &bytes);
        }
        MYSQL_TYPE_NEWDECIMAL | MYSQL_TYPE_DECIMAL => {
            let text = match v {
                Value::Decimal(d, s) => yasql_core::types::format_decimal(*d, *s),
                other => {
                    let scale = col.mysql_decimals() as i32;
                    let scaled = other.as_f64().unwrap_or(0.0) * 10f64.powi(scale);
                    yasql_core::types::format_decimal(scaled.round() as i128, scale as u8)
                }
            };
            push_lenenc_bytes(p, text.as_bytes());
        }
        _ => {
            // BIT, BLOB/TEXT, VARCHAR/CHAR/ENUM/SET, etc. all use a
            // length-encoded byte payload in the binary protocol.
            match v {
                Value::Bytes(b) => push_lenenc_bytes(p, b),
                Value::Str(s) => push_lenenc_bytes(p, s.as_bytes()),
                other => push_lenenc_bytes(p, other.to_text().unwrap_or_default().as_bytes()),
            }
        }
    }
}

/// Decode a single binary-protocol parameter value given its MySQL type code.
pub fn decode_binary_param(buf: &[u8], pos: &mut usize, ty: u8, unsigned: bool) -> Option<Value> {
    decode_binary_param_charset(buf, pos, ty, unsigned, "utf8mb4")
}

/// Decode a binary-protocol parameter using the connection character set for
/// string-typed values (UTF-8/binary keep the legacy behavior).
pub fn decode_binary_param_charset(
    buf: &[u8],
    pos: &mut usize,
    ty: u8,
    unsigned: bool,
    charset: &str,
) -> Option<Value> {
    match ty {
        MYSQL_TYPE_NULL => Some(Value::Null),
        MYSQL_TYPE_TINY => {
            let b = *buf.get(*pos)?;
            *pos += 1;
            Some(Value::Int(if unsigned { b as i64 } else { b as i8 as i64 }))
        }
        MYSQL_TYPE_SHORT | MYSQL_TYPE_YEAR => {
            let b = buf.get(*pos..*pos + 2)?;
            *pos += 2;
            let raw = u16::from_le_bytes([b[0], b[1]]);
            Some(Value::Int(if unsigned { raw as i64 } else { raw as i16 as i64 }))
        }
        MYSQL_TYPE_LONG | MYSQL_TYPE_INT24 => {
            let b = buf.get(*pos..*pos + 4)?;
            *pos += 4;
            let raw = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            Some(Value::Int(if unsigned { raw as i64 } else { raw as i32 as i64 }))
        }
        MYSQL_TYPE_LONGLONG => {
            let raw = read_u64(buf, pos)?;
            if unsigned && raw > i64::MAX as u64 {
                Some(Value::Decimal(raw as i128, 0))
            } else {
                Some(Value::Int(raw as i64))
            }
        }
        MYSQL_TYPE_FLOAT => {
            let b = buf.get(*pos..*pos + 4)?;
            *pos += 4;
            Some(Value::Double(f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64))
        }
        MYSQL_TYPE_DOUBLE => {
            let raw = read_u64(buf, pos)?;
            Some(Value::Double(f64::from_bits(raw)))
        }
        MYSQL_TYPE_DATE | MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_NEWDATE => {
            let bytes = read_lenenc_bytes(buf, pos)?;
            Some(Value::Str(format_date_like(&bytes)))
        }
        MYSQL_TYPE_TIME => {
            let bytes = read_lenenc_bytes(buf, pos)?;
            Some(Value::Str(format_time_like(&bytes)))
        }
        MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB => {
            let bytes = read_lenenc_bytes(buf, pos)?;
            Some(Value::Bytes(bytes))
        }
        _ => {
            // VAR_STRING, VARCHAR, STRING, DECIMAL, and anything unknown:
            // decode text parameters using the connection character set;
            // utf8mb4/binary retain the legacy UTF-8-or-Bytes behavior.
            let bytes = read_lenenc_bytes(buf, pos)?;
            let lower = charset.to_ascii_lowercase();
            if matches!(lower.as_str(), "utf8" | "utf8mb3" | "utf8mb4" | "binary" | "") {
                return match String::from_utf8(bytes) {
                    Ok(s) => Some(Value::Str(s)),
                    Err(e) => Some(Value::Bytes(e.into_bytes())),
                };
            }
            match yasql_core::charset::decode_bytes(charset, &bytes) {
                Ok(s) => Some(Value::Str(s)),
                Err(_) => Some(Value::Bytes(bytes)),
            }
        }
    }
}

fn format_date_like(b: &[u8]) -> String {
    // packed date/datetime: len byte is already consumed by lenenc;
    // layout: year(2) month(1) day(1) [hour(1) min(1) sec(1) [usec(4)]]
    if b.len() >= 4 {
        let year = u16::from_le_bytes([b[0], b[1]]);
        let month = b[2];
        let day = b[3];
        if b.len() >= 7 {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                year, month, day, b[4], b[5], b[6]
            )
        } else {
            format!("{:04}-{:02}-{:02}", year, month, day)
        }
    } else {
        String::new()
    }
}

fn format_time_like(b: &[u8]) -> String {
    if b.len() >= 8 {
        let neg = b[0] != 0;
        let days = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
        let hours = days * 24 + b[5] as u32;
        format!(
            "{}{:02}:{:02}:{:02}",
            if neg { "-" } else { "" },
            hours,
            b[6],
            b[7]
        )
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenenc_int_roundtrip() {
        for v in [0u64, 1, 250, 251, 252, 65535, 65536, 1 << 23, 1 << 24, u32::MAX as u64] {
            let mut buf = Vec::new();
            push_lenenc_int(&mut buf, v);
            let mut pos = 0;
            assert_eq!(read_lenenc_int(&buf, &mut pos), Some(v), "value {}", v);
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn blob_binary_value_roundtrip() {
        let data = vec![0x00u8, 0xff, 0xfe, 0x80, b'a', b'b', 0x01];
        // binary parameter with MYSQL_TYPE_BLOB keeps exact bytes
        let mut buf = Vec::new();
        push_lenenc_bytes(&mut buf, &data);
        let mut pos = 0;
        assert_eq!(
            decode_binary_param(&buf, &mut pos, MYSQL_TYPE_BLOB, false),
            Some(Value::Bytes(data.clone()))
        );
        assert_eq!(pos, buf.len());

        let mut col = Column::new("b", DataType::Blob);
        col.nullable = true;
        // column metadata: type BLOB + binary charset (63)
        let def = column_def_packet(&col, "t");
        assert!(def.windows(1).any(|w| w[0] == MYSQL_TYPE_BLOB));
        // text row carries raw bytes
        let row = text_row_packet(&[Value::Bytes(data.clone())]);
        let mut p = 0;
        assert_eq!(read_lenenc_bytes(&row, &mut p), Some(data.clone()));
        // binary row carries raw bytes
        let brow = binary_row_packet(&[col], &[Value::Bytes(data.clone())]);
        let mut bp = 2usize; // 0x00 header + 1-byte null bitmap
        assert_eq!(read_lenenc_bytes(&brow, &mut bp), Some(data));
    }

    #[test]
    fn lenenc_bytes_roundtrip() {
        let mut buf = Vec::new();
        push_lenenc_bytes(&mut buf, b"hello");
        let mut pos = 0;
        assert_eq!(read_lenenc_bytes(&buf, &mut pos), Some(b"hello".to_vec()));
        assert_eq!(pos, buf.len());
    }

    #[test]
    fn handshake_layout() {
        let seed = [0x41u8; 20];
        let p = handshake_packet("8.0.0-yasql", 7, &seed, SERVER_CAPS);
        assert_eq!(p[0], 0x0a);
        let mut pos = 1;
        let ver = read_nul_bytes(&p, &mut pos).unwrap();
        assert_eq!(ver, b"8.0.0-yasql");
        assert_eq!(read_u32(&p, &mut pos), Some(7));
        assert_eq!(&p[pos..pos + 8], &seed[0..8]);
        pos += 8;
        assert_eq!(p[pos], 0); // filler
        pos += 1;
        let lower = read_u16(&p, &mut pos).unwrap() as u32;
        assert_eq!(p[pos], CHARSET_UTF8);
        pos += 1;
        assert_eq!(read_u16(&p, &mut pos), Some(SERVER_STATUS_AUTOCOMMIT));
        let upper = read_u16(&p, &mut pos).unwrap() as u32;
        assert_eq!((upper << 16) | lower, SERVER_CAPS);
        assert_eq!(p[pos], 21); // auth plugin data len
        pos += 1;
        assert_eq!(&p[pos..pos + 10], &[0u8; 10]);
        pos += 10;
        assert_eq!(&p[pos..pos + 12], &seed[8..20]);
        pos += 12;
        assert_eq!(p[pos], 0);
        pos += 1;
        assert_eq!(&p[pos..], b"mysql_native_password\0");
    }

    #[test]
    fn handshake_response_parse() {
        let mut p = Vec::new();
        let caps = CAP_PROTOCOL_41 | CAP_SECURE_CONNECTION | CAP_PLUGIN_AUTH | CAP_CONNECT_WITH_DB;
        p.extend_from_slice(&caps.to_le_bytes());
        p.extend_from_slice(&16_777_216u32.to_le_bytes());
        p.push(CHARSET_UTF8);
        p.extend_from_slice(&[0u8; 23]);
        p.extend_from_slice(b"root\0");
        p.push(20);
        p.extend_from_slice(&[9u8; 20]);
        p.extend_from_slice(b"mydb\0");
        p.extend_from_slice(b"mysql_native_password\0");

        let r = parse_handshake_response(&p).expect("parse");
        assert_eq!(r.caps, caps);
        assert_eq!(r.username, "root");
        assert_eq!(r.auth_response, vec![9u8; 20]);
        assert_eq!(r.database.as_deref(), Some("mydb"));
        assert_eq!(r.plugin.as_deref(), Some("mysql_native_password"));
    }

    #[test]
    fn ok_err_eof_packets() {
        let ok = ok_packet(3, 9, SERVER_STATUS_AUTOCOMMIT, 0, "");
        assert_eq!(ok[0], 0x00);
        assert_eq!(ok[1], 3); // affected rows
        assert_eq!(ok[2], 9); // insert id

        let err = err_packet(1064, "42000", "boom");
        assert_eq!(err[0], 0xff);
        assert_eq!(&err[1..3], &1064u16.to_le_bytes());
        assert_eq!(&err[3..4], b"#");
        assert_eq!(&err[4..9], b"42000");
        assert_eq!(&err[9..], b"boom");

        let eof = eof_packet(0, SERVER_STATUS_AUTOCOMMIT);
        assert_eq!(eof, vec![0xfe, 0, 0, 2, 0]);
        assert!(eof.len() < 9, "EOF marker must be < 9 bytes");
    }

    #[test]
    fn column_and_row_packets() {
        let col = Column::with_flags("id", DataType::Int, false, true);
        let p = column_def_packet(&col, "t");
        let mut pos = 0;
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"def".to_vec());
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"".to_vec());
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"t".to_vec());
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"t".to_vec());
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"id".to_vec());
        assert_eq!(read_lenenc_bytes(&p, &mut pos).unwrap(), b"id".to_vec());
        assert_eq!(p[pos], 0x0c);
        pos += 1;
        assert_eq!(read_u16(&p, &mut pos), Some(CHARSET_UTF8 as u16));
        assert_eq!(read_u32(&p, &mut pos), Some(11));
        assert_eq!(p[pos], MYSQL_TYPE_LONG);
        pos += 1;
        let flags = read_u16(&p, &mut pos).unwrap();
        assert!(flags & NOT_NULL_FLAG != 0);
        assert!(flags & AUTO_INCREMENT_FLAG != 0);
        assert_eq!(p[pos], 0); // decimals
        assert_eq!(&p[pos + 1..], &[0u8, 0u8]);

        let row = text_row_packet(&[Value::Int(1), Value::Null, Value::Str("a".into())]);
        assert_eq!(row, vec![1, b'1', 0xfb, 1, b'a']);

        let mut tiny = Column::with_flags("b", DataType::Int, false, false);
        tiny.type_name = "tinyint(1)".into();
        let tp = column_def_packet(&tiny, "t");
        let mut tpos = 0usize;
        // skip catalog/schema/table/org/name/org
        for _ in 0..6 {
            let _ = read_lenenc_bytes(&tp, &mut tpos).unwrap();
        }
        tpos += 1 + 2; // fixed length marker + charset
        assert_eq!(read_u32(&tp, &mut tpos), Some(1));
        assert_eq!(tp[tpos], MYSQL_TYPE_TINY);
        tpos += 1;
        let tflags = read_u16(&tp, &mut tpos).unwrap();
        assert!(tflags & NOT_NULL_FLAG != 0);

        let mut dt = Column::new("dt", DataType::DateTime);
        dt.type_name = "datetime(6)".into();
        let drow = binary_row_packet(
            std::slice::from_ref(&dt),
            &[Value::Str("2011-11-20 21:27:37.123456".into())],
        );
        assert_eq!(drow[2], 11);
        assert_eq!(&drow[10..14], &123456u32.to_le_bytes());

        let mut tm = Column::new("tm", DataType::Time);
        tm.type_name = "time(6)".into();
        let trow = binary_row_packet(
            std::slice::from_ref(&tm),
            &[Value::Str("-838:59:58.999999".into())],
        );
        assert_eq!(trow[2], 12);
        assert_eq!(trow[3], 1);
        assert_eq!(u32::from_le_bytes([trow[4], trow[5], trow[6], trow[7]]), 34);
        assert_eq!(trow[8], 22);
        assert_eq!(u32::from_le_bytes([trow[11], trow[12], trow[13], trow[14]]), 999999);

        let cols = vec![Column::new("id", DataType::Int), Column::new("n", DataType::VarChar(8))];
        let brow = binary_row_packet(&cols, &[Value::Int(7), Value::Null]);
        assert_eq!(brow[0], 0x00);
        assert_eq!(brow[1], 0b0000_1000); // NULL bit for column 2 (offset 2 => bit 3)
        assert_eq!(&brow[2..6], &7i32.to_le_bytes());
        assert_eq!(brow.len(), 6, "NULL column contributes no bytes");
    }

    #[test]
    fn binary_param_decode() {
        let mut pos = 0;
        let buf = 42i32.to_le_bytes();
        assert_eq!(
            decode_binary_param(&buf, &mut pos, MYSQL_TYPE_LONG, false),
            Some(Value::Int(42))
        );
        assert_eq!(pos, 4);

        let mut pos = 0;
        let mut buf = vec![3u8];
        buf.extend_from_slice(b"abc");
        assert_eq!(
            decode_binary_param(&buf, &mut pos, MYSQL_TYPE_VAR_STRING, false),
            Some(Value::Str("abc".into()))
        );
        assert_eq!(pos, 4);
    }
}
