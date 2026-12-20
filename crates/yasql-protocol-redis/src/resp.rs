//! RESP2 command parsing and reply encoding.

use std::io::{self, BufRead};
pub use yasql_ir::RespValue;




pub fn encode_reply(value: &RespValue, out: &mut Vec<u8>) {
    encode_reply_proto(value, 2, out);
}

fn fmt_plain(n: f64) -> String {
    format_double(n)
}

pub(crate) fn format_double(n: f64) -> String {
    if n.is_nan() { return "nan".into(); }
    if n == f64::INFINITY { return "inf".into(); }
    if n == f64::NEG_INFINITY { return "-inf".into(); }
    if n == 0.0 { return "0".into(); }
    let neg = n.is_sign_negative();
    let a = n.abs();
    // Rust's shortest decimal digits, formatted using Redis 8 fpconv_dtoa's
    // emit_digits layout rules.
    let sci = format!("{:e}", a);
    let (mant, exp_s) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp_s.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let nd = digits.len() as i32;
    if nd == 0 { return "0".into(); }
    let k = exp - (nd - 1);
    let exp_abs = (k + nd - 1).abs();
    let body = if k >= 0 && exp_abs < nd + 7 {
        format!("{}{}", digits, "0".repeat(k as usize))
    } else if k < 0 && (k > -7 || exp_abs < 4) {
        let offset = nd + k;
        if offset <= 0 {
            let off = (-offset) as usize;
            format!("0.{}{}", "0".repeat(off), digits)
        } else {
            let off = offset as usize;
            format!("{}.{}", &digits[..off], &digits[off..])
        }
    } else {
        let maxd = 18 - if neg { 1 } else { 0 };
        let d = if digits.len() > maxd { &digits[..maxd] } else { &digits[..] };
        let m = if d.len() > 1 { format!("{}.{}", &d[..1], &d[1..]) } else { d.to_string() };
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{}", m, sign, exp.abs())
    };
    if neg { format!("-{}", body) } else { body }
}
fn encode_bulk(data: &[u8], out: &mut Vec<u8>) {
    out.push(b'$');
    out.extend_from_slice(data.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
}

/// Encode a value using RESP2 (`proto < 3`) or RESP3 wire types.
pub fn encode_reply_proto(value: &RespValue, proto: u8, out: &mut Vec<u8>) {
    let r3 = proto >= 3;
    match value {
        RespValue::Simple(s) => {
            let clean = s.replace(['\r', '\n'], " ");
            out.push(b'+');
            out.extend_from_slice(clean.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        RespValue::Error(s) => {
            let clean = s.replace(['\r', '\n'], " ");
            out.push(b'-');
            out.extend_from_slice(clean.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        RespValue::Integer(n) => {
            out.push(b':');
            out.extend_from_slice(n.to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        RespValue::Bulk(Some(data)) => encode_bulk(data, out),
        RespValue::Verbatim(fmt, data) => {
            if r3 {
                let n = data.len() + fmt.len() + 1;
                out.push(b'=');
                out.extend_from_slice(n.to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                out.extend_from_slice(fmt.as_bytes());
                out.push(b':');
                out.extend_from_slice(data);
                out.extend_from_slice(b"\r\n");
            } else {
                encode_bulk(data, out);
            }
        }
        RespValue::Bulk(None) | RespValue::Null => {
            if r3 {
                out.extend_from_slice(b"_\r\n");
            } else {
                out.extend_from_slice(b"$-1\r\n");
            }
        }
        RespValue::Array(Some(items)) => {
            out.push(b'*');
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for item in items {
                encode_reply_proto(item, proto, out);
            }
        }
        RespValue::Array(None) => {
            if r3 {
                out.extend_from_slice(b"_\r\n");
            } else {
                out.extend_from_slice(b"*-1\r\n");
            }
        }
        RespValue::NestedScorePairs(items) => {
            out.push(b'*');
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for (m, s) in items {
                out.extend_from_slice(b"*2\r\n");
                encode_bulk(m, out);
                if r3 {
                    out.push(b',');
                    out.extend_from_slice(format_double(*s).as_bytes());
                    out.extend_from_slice(b"\r\n");
                } else {
                    encode_bulk(fmt_plain(*s).as_bytes(), out);
                }
            }
        }
        RespValue::ScorePairs(items) => {
            if r3 {
                out.push(b'*');
                out.extend_from_slice(items.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (m, s) in items {
                    out.extend_from_slice(b"*2\r\n");
                    encode_bulk(m, out);
                    out.push(b',');
                    out.extend_from_slice(format_double(*s).as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
            } else {
                out.push(b'*');
                out.extend_from_slice((items.len() * 2).to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (m, s) in items {
                    encode_bulk(m, out);
                    encode_bulk(fmt_plain(*s).as_bytes(), out);
                }
            }
        }
        RespValue::FieldPairs(items) => {
            if r3 {
                out.push(b'*');
                out.extend_from_slice(items.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (f, v) in items {
                    out.extend_from_slice(b"*2\r\n");
                    encode_bulk(f, out);
                    encode_bulk(v, out);
                }
            } else {
                out.push(b'*');
                out.extend_from_slice((items.len() * 2).to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (f, v) in items {
                    encode_bulk(f, out);
                    encode_bulk(v, out);
                }
            }
        }
        RespValue::PairMap(pairs) => {
            if r3 {
                out.push(b'%');
                out.extend_from_slice(pairs.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (k, v) in pairs {
                    encode_reply_proto(k, proto, out);
                    encode_reply_proto(v, proto, out);
                }
            } else {
                out.push(b'*');
                out.extend_from_slice(pairs.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (k, v) in pairs {
                    out.extend_from_slice(b"*2\r\n");
                    encode_reply_proto(k, proto, out);
                    encode_reply_proto(v, proto, out);
                }
            }
        }
        RespValue::Map(pairs) => {
            if r3 {
                out.push(b'%');
                out.extend_from_slice(pairs.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (k, v) in pairs {
                    encode_reply_proto(k, proto, out);
                    encode_reply_proto(v, proto, out);
                }
            } else {
                out.push(b'*');
                out.extend_from_slice((pairs.len() * 2).to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
                for (k, v) in pairs {
                    encode_reply_proto(k, proto, out);
                    encode_reply_proto(v, proto, out);
                }
            }
        }
        RespValue::Set(items) | RespValue::Push(items) => {
            out.push(if r3 && matches!(value, RespValue::Set(_)) { b'~' } else if r3 { b'>' } else { b'*' });
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for item in items {
                encode_reply_proto(item, proto, out);
            }
        }
        RespValue::Bool(b) => {
            if r3 {
                out.extend_from_slice(if *b { b"#t\r\n" } else { b"#f\r\n" });
            } else {
                out.extend_from_slice(if *b { b":1\r\n" } else { b":0\r\n" });
            }
        }
        RespValue::Double(n) => {
            let s = format_double(*n);
            if r3 {
                out.push(b',');
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(b"\r\n");
            } else {
                encode_bulk(s.as_bytes(), out);
            }
        }
        RespValue::BigNumber(s) => {
            if r3 {
                out.push(b'(');
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(b"\r\n");
            } else {
                encode_bulk(s.as_bytes(), out);
            }
        }
    }
}

fn read_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let n = reader.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.ends_with(b"\r\n") {
        buf.truncate(buf.len() - 2);
    } else if buf.ends_with(b"\n") {
        buf.pop();
    }
    Ok(Some(buf))
}

fn parse_i64(bytes: &[u8]) -> io::Result<i64> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid RESP integer"))
}

fn read_resp_arg<R: BufRead>(reader: &mut R) -> io::Result<Vec<u8>> {
    let line = read_line(reader)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF in RESP arg"))?;
    if line.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty RESP arg"));
    }
    match line[0] {
        b'$' => {
            let len = parse_i64(&line[1..])?;
            if len < 0 {
                return Ok(Vec::new());
            }
            let len = len as usize;
            let mut data = vec![0u8; len];
            reader.read_exact(&mut data)?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf)?;
            Ok(data)
        }
        b'+' | b':' | b',' | b'(' => Ok(line[1..].to_vec()),
        b'_' => Ok(Vec::new()),
        b'#' => Ok(if &line[1..] == b"t" { b"1".to_vec() } else { b"0".to_vec() }),
        b'=' => {
            let len = parse_i64(&line[1..])?;
            if len < 0 {
                return Ok(Vec::new());
            }
            let len = len as usize;
            let mut data = vec![0u8; len];
            reader.read_exact(&mut data)?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf)?;
            if data.len() >= 4 && data[3] == b':' {
                data.drain(..4);
            }
            Ok(data)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported RESP argument type")),
    }
}

/// Read one RESP array command or inline command.
pub fn read_command<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<Vec<u8>>>> {
    loop {
        let first = {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                return Ok(None);
            }
            buf[0]
        };
        if first == b'*' {
            let line = read_line(reader)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"))?;
            let count = parse_i64(&line[1..])?;
            if count < 0 {
                return Ok(Some(Vec::new()));
            }
            if count > 1024 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "RESP array too large"));
            }
            let mut args = Vec::with_capacity(count as usize);
            for _ in 0..count {
                args.push(read_resp_arg(reader)?);
            }
            return Ok(Some(args));
        }
        let line = read_line(reader)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"))?;
        if line.is_empty() {
            continue;
        }
        if line[0] == b'$' || line[0] == b'*' || line[0] == b'+' || line[0] == b':' {
            // Single RESP primitive is not a valid command; treat as inline only if it has no spaces.
            if line[0] == b'$' {
                let len = parse_i64(&line[1..])?;
                if len >= 0 {
                    let mut data = vec![0u8; len as usize];
                    reader.read_exact(&mut data)?;
                    let mut crlf = [0u8; 2];
                    reader.read_exact(&mut crlf)?;
                    return Ok(Some(vec![data]));
                }
            }
        }
        let mut args = Vec::new();
        let mut cur = Vec::new();
        let mut quote: Option<u8> = None;
        let mut has_token = false;
        let mut i = 0usize;
        while i < line.len() {
            let c = line[i];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                } else if c == b'\\' && i + 1 < line.len() {
                    i += 1;
                    cur.push(line[i]);
                } else {
                    cur.push(c);
                }
            } else if c == b'"' || c == b'\'' {
                quote = Some(c);
                has_token = true;
            } else if c.is_ascii_whitespace() {
                if has_token {
                    args.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            } else {
                cur.push(c);
                has_token = true;
            }
            i += 1;
        }
        if quote.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "ERR Protocol error: unbalanced quotes in request"));
        }
        if has_token {
            args.push(cur);
        }
        if !args.is_empty() {
            return Ok(Some(args));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn resp_array_and_inline_roundtrip() {
        let mut c = Cursor::new(b"*2\r\n$3\r\nGET\r\n$3\r\nfoo\r\nPING\r\n".to_vec());
        let first = read_command(&mut c).unwrap().unwrap();
        assert_eq!(first, vec![b"GET".to_vec(), b"foo".to_vec()]);
        let second = read_command(&mut c).unwrap().unwrap();
        assert_eq!(second, vec![b"PING".to_vec()]);
        assert!(read_command(&mut c).unwrap().is_none());
        let mut out = Vec::new();
        encode_reply(
            &RespValue::Array(Some(vec![
                RespValue::Simple("OK".into()),
                RespValue::Bulk(Some(b"bar".to_vec())),
                RespValue::Integer(7),
                RespValue::Bulk(None),
            ])),
            &mut out,
        );
        assert_eq!(out, b"*4\r\n+OK\r\n$3\r\nbar\r\n:7\r\n$-1\r\n");
    }
}
