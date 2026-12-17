//! RESP2 command parsing and reply encoding.

use std::io::{self, BufRead};

#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<RespValue>>),
}

impl RespValue {
    pub fn ok() -> RespValue {
        RespValue::Simple("OK".to_string())
    }

    pub fn err(msg: impl Into<String>) -> RespValue {
        RespValue::Error(msg.into())
    }
}

pub fn encode_reply(value: &RespValue, out: &mut Vec<u8>) {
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
        RespValue::Bulk(Some(data)) => {
            out.push(b'$');
            out.extend_from_slice(data.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        RespValue::Bulk(None) => out.extend_from_slice(b"$-1\r\n"),
        RespValue::Array(Some(items)) => {
            out.push(b'*');
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for item in items {
                encode_reply(item, out);
            }
        }
        RespValue::Array(None) => out.extend_from_slice(b"*-1\r\n"),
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
        b'+' | b':' => Ok(line[1..].to_vec()),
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
            } else if c.is_ascii_whitespace() {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
            i += 1;
        }
        if !cur.is_empty() {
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
