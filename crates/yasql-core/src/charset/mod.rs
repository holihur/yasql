//! MySQL-compatible character set catalog, codecs and core collation helpers.

pub mod accent;
pub mod catalog;
pub mod tables;

use std::cmp::Ordering;
use std::fmt;

pub use catalog::{find_charset, find_collation, CharsetInfo, CollationInfo, CHARSETS, COLLATIONS};

/// Server default character set/collation (MySQL 8 utf8mb4 default).
pub const DEFAULT_CHARSET: &str = "utf8mb4";
pub const DEFAULT_COLLATION: &str = "utf8mb4_0900_ai_ci";

pub fn find_collation_by_id(id: u16) -> Option<&'static CollationInfo> {
    COLLATIONS.iter().find(|c| c.id == id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CharsetError {
    UnknownCharset(String),
    UnsupportedCharset(String),
    UnknownCollation(String),
    UnsupportedCollation(String),
    InvalidBytes { charset: &'static str, offset: usize },
    Unrepresentable { charset: &'static str, ch: char },
}

impl fmt::Display for CharsetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CharsetError::UnknownCharset(n) => write!(f, "Unknown character set: '{}'", n),
            CharsetError::UnsupportedCharset(n) => write!(f, "Unsupported character set: '{}'", n),
            CharsetError::UnknownCollation(n) => write!(f, "Unknown collation: '{}'", n),
            CharsetError::UnsupportedCollation(n) => write!(f, "Unsupported collation: '{}'", n),
            CharsetError::InvalidBytes { charset, offset } => {
                write!(f, "Invalid {} byte sequence at offset {}", charset, offset)
            }
            CharsetError::Unrepresentable { charset, ch } => {
                write!(f, "Character U+{:04X} cannot be represented in {}", *ch as u32, charset)
            }
        }
    }
}

impl std::error::Error for CharsetError {}

fn read_u32(data: &[u8], pos: usize) -> Option<usize> {
    if pos + 4 > data.len() {
        return None;
    }
    Some(u32::from_le_bytes([data[pos], data[pos+1], data[pos+2], data[pos+3]]) as usize)
}

fn read_u64(data: &[u8], pos: usize) -> Option<u64> {
    if pos + 8 > data.len() {
        return None;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&data[pos..pos+8]);
    Some(u64::from_le_bytes(b))
}

struct Table<'a> {
    raw: &'a [u8],
    enc_n: usize,
    dec_n: usize,
    enc_start: usize,
    dec_start: usize,
}

impl<'a> Table<'a> {
    fn parse(name: &'static str) -> Result<Table<'a>, CharsetError> {
        let raw = tables::table_for(name).ok_or_else(|| CharsetError::UnsupportedCharset(name.to_string()))?;
        if raw.len() < 12 || &raw[..4] != b"YCT1" {
            return Err(CharsetError::InvalidBytes { charset: name, offset: 0 });
        }
        let enc_n = read_u32(raw, 4).unwrap_or(0);
        let dec_n = read_u32(raw, 8).unwrap_or(0);
        let enc_start = 12;
        let dec_start = enc_start + enc_n * 8;
        if dec_start + dec_n * 8 > raw.len() {
            return Err(CharsetError::InvalidBytes { charset: name, offset: 0 });
        }
        Ok(Table { raw, enc_n, dec_n, enc_start, dec_start })
    }


    fn encode_entry(&self, idx: usize) -> Option<(u32, usize, [u8; 4])> {
        let pos = self.enc_start + idx * 8;
        let v = read_u64(self.raw, pos)?;
        let cp = (v & 0x1F_FFFF) as u32;
        let len = ((v >> 21) & 3) as usize + 1;
        let code = (v >> 24) as u32;
        let bytes = [(code & 0xFF) as u8, ((code >> 8) & 0xFF) as u8, ((code >> 16) & 0xFF) as u8, ((code >> 24) & 0xFF) as u8];
        Some((cp, len, bytes))
    }

    fn decode_entry(&self, idx: usize) -> Option<([u8; 4], usize, u32)> {
        let pos = self.dec_start + idx * 8;
        let v = read_u64(self.raw, pos)?;
        let code = v & 0xFFFF_FFFF;
        let bytes = [(code & 0xFF) as u8, ((code >> 8) & 0xFF) as u8, ((code >> 16) & 0xFF) as u8, ((code >> 24) & 0xFF) as u8];
        let len = ((v >> 32) & 3) as usize + 1;
        let cp = ((v >> 34) & 0x1F_FFFF) as u32;
        Some((bytes, len, cp))
    }

    fn find_encode(&self, cp: u32) -> Option<[u8; 4]> {
        let mut lo = 0usize;
        let mut hi = self.enc_n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (mcp, mlen, bytes) = self.encode_entry(mid)?;
            match cp.cmp(&mcp) {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => {
                    let mut out = [0u8; 4];
                    out[..mlen].copy_from_slice(&bytes[..mlen]);
                    return Some(out);
                }
            }
        }
        None
    }

    fn cmp_key(entry: [u8; 4], elen: usize, key: &[u8]) -> Ordering {
        let eb = &entry[..elen];
        for i in 0..eb.len().min(key.len()) {
            match eb[i].cmp(&key[i]) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        eb.len().cmp(&key.len())
    }

    fn find_decode(&self, key: &[u8]) -> Option<u32> {
        let mut lo = 0usize;
        let mut hi = self.dec_n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (bytes, len, cp) = self.decode_entry(mid)?;
            match Self::cmp_key(bytes, len, key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(cp),
            }
        }
        None
    }
}

fn decode_utf16(bytes: &[u8], little: bool, charset: &'static str) -> Result<String, CharsetError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(CharsetError::InvalidBytes { charset, offset: bytes.len() - 1 });
    }
    let mut units = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let u = if little {
            u16::from_le_bytes([bytes[i], bytes[i+1]])
        } else {
            u16::from_be_bytes([bytes[i], bytes[i+1]])
        };
        units.push(u);
        i += 2;
    }
    let mut out = String::with_capacity(units.len());
    let mut k = 0;
    while k < units.len() {
        let u = units[k];
        if (0xD800..=0xDBFF).contains(&u) {
            if k + 1 >= units.len() || !(0xDC00..=0xDFFF).contains(&units[k+1]) {
                return Err(CharsetError::InvalidBytes { charset, offset: k * 2 });
            }
            let high = (u as u32) - 0xD800;
            let low = (units[k+1] as u32) - 0xDC00;
            let cp = 0x10000 + ((high << 10) | low);
            out.push(char::from_u32(cp).ok_or(CharsetError::InvalidBytes { charset, offset: k * 2 })?);
            k += 2;
        } else if (0xDC00..=0xDFFF).contains(&u) {
            return Err(CharsetError::InvalidBytes { charset, offset: k * 2 });
        } else {
            out.push(char::from_u32(u as u32).ok_or(CharsetError::InvalidBytes { charset, offset: k * 2 })?);
            k += 1;
        }
    }
    Ok(out)
}

fn encode_utf16(text: &str, little: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for u in text.encode_utf16() {
        let b = if little { u.to_le_bytes() } else { u.to_be_bytes() };
        out.extend_from_slice(&b);
    }
    out
}

fn decode_ucs2(bytes: &[u8]) -> Result<String, CharsetError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(CharsetError::InvalidBytes { charset: "ucs2", offset: bytes.len() - 1 });
    }
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let u = u16::from_be_bytes([bytes[i], bytes[i+1]]) as u32;
        if (0xD800..=0xDFFF).contains(&u) || u > 0xFFFF {
            return Err(CharsetError::InvalidBytes { charset: "ucs2", offset: i });
        }
        out.push(char::from_u32(u).unwrap());
        i += 2;
    }
    Ok(out)
}

fn decode_utf32(bytes: &[u8]) -> Result<String, CharsetError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(CharsetError::InvalidBytes { charset: "utf32", offset: bytes.len() - bytes.len() % 4 });
    }
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let cp = u32::from_be_bytes([bytes[i], bytes[i+1], bytes[i+2], bytes[i+3]]);
        let ch = char::from_u32(cp).ok_or(CharsetError::InvalidBytes { charset: "utf32", offset: i })?;
        out.push(ch);
        i += 4;
    }
    Ok(out)
}

/// Decode bytes in `charset` (normalized names accepted) into a Unicode string.
pub fn decode_bytes(charset: &str, bytes: &[u8]) -> Result<String, CharsetError> {
    let info = find_charset(charset).ok_or_else(|| CharsetError::UnknownCharset(charset.to_string()))?;
    if !info.supported {
        return Err(CharsetError::UnsupportedCharset(info.name.to_string()));
    }
    match info.name {
        "binary" => Ok(bytes.iter().map(|&b| char::from_u32(b as u32).unwrap()).collect()),
        "utf8mb4" => std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|e| CharsetError::InvalidBytes { charset: "utf8mb4", offset: e.valid_up_to() }),
        "utf8mb3" => {
            let s = std::str::from_utf8(bytes).map_err(|e| CharsetError::InvalidBytes { charset: "utf8mb3", offset: e.valid_up_to() })?;
            if s.chars().any(|c| c as u32 > 0xFFFF) {
                return Err(CharsetError::InvalidBytes { charset: "utf8mb3", offset: 0 });
            }
            Ok(s.to_string())
        }
        "ucs2" => decode_ucs2(bytes),
        "utf16" => decode_utf16(bytes, false, "utf16"),
        "utf16le" => decode_utf16(bytes, true, "utf16le"),
        "utf32" => decode_utf32(bytes),
        name => {
            let table = Table::parse(name)?;
            let maxlen = info.maxlen as usize;
            let mut out = String::new();
            let mut pos = 0usize;
            while pos < bytes.len() {
                let mut found: Option<(usize, u32)> = None;
                for len in 1..=maxlen {
                    if pos + len > bytes.len() {
                        break;
                    }
                    if let Some(cp) = table.find_decode(&bytes[pos..pos+len]) {
                        found = Some((len, cp));
                        break;
                    }
                }
                let Some((len, cp)) = found else {
                    return Err(CharsetError::InvalidBytes { charset: info.name, offset: pos });
                };
                let ch = char::from_u32(cp).ok_or(CharsetError::InvalidBytes { charset: info.name, offset: pos })?;
                out.push(ch);
                pos += len;
            }
            Ok(out)
        }
    }
}

/// Encode a Unicode string into bytes of `charset`.
pub fn encode_string(charset: &str, text: &str) -> Result<Vec<u8>, CharsetError> {
    let info = find_charset(charset).ok_or_else(|| CharsetError::UnknownCharset(charset.to_string()))?;
    if !info.supported {
        return Err(CharsetError::UnsupportedCharset(info.name.to_string()));
    }
    match info.name {
        "binary" => {
            let mut out = Vec::with_capacity(text.len());
            for ch in text.chars() {
                let cp = ch as u32;
                if cp > 255 {
                    return Err(CharsetError::Unrepresentable { charset: "binary", ch });
                }
                out.push(cp as u8);
            }
            Ok(out)
        }
        "utf8mb4" => Ok(text.as_bytes().to_vec()),
        "utf8mb3" => {
            if let Some(ch) = text.chars().find(|c| *c as u32 > 0xFFFF) {
                return Err(CharsetError::Unrepresentable { charset: "utf8mb3", ch });
            }
            Ok(text.as_bytes().to_vec())
        }
        "ucs2" => {
            let mut out = Vec::with_capacity(text.len() * 2);
            for ch in text.chars() {
                if (ch as u32) > 0xFFFF {
                    return Err(CharsetError::Unrepresentable { charset: "ucs2", ch });
                }
                out.extend_from_slice(&(ch as u32 as u16).to_be_bytes());
            }
            Ok(out)
        }
        "utf16" => Ok(encode_utf16(text, false)),
        "utf16le" => Ok(encode_utf16(text, true)),
        "utf32" => {
            let mut out = Vec::with_capacity(text.len() * 4);
            for ch in text.chars() {
                out.extend_from_slice(&(ch as u32).to_be_bytes());
            }
            Ok(out)
        }
        name => {
            let table = Table::parse(name)?;
            let mut out = Vec::new();
            for ch in text.chars() {
                let Some(bytes) = table.find_encode(ch as u32) else {
                    return Err(CharsetError::Unrepresentable { charset: name, ch });
                };
                let len = table.find_encode_len(ch as u32).unwrap_or(1);
                out.extend_from_slice(&bytes[..len]);
            }
            Ok(out)
        }
    }
}

impl<'a> Table<'a> {
    fn find_encode_len(&self, cp: u32) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = self.enc_n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (mcp, mlen, _) = self.encode_entry(mid)?;
            match cp.cmp(&mcp) {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => return Some(mlen),
            }
        }
        None
    }
}

pub fn convert_bytes(bytes: &[u8], from: &str, to: &str) -> Result<Vec<u8>, CharsetError> {
    let text = decode_bytes(from, bytes)?;
    encode_string(to, &text)
}

/// Return the number of encoded characters and bytes consumed by the first
/// character (used for prefix-index length rules).
pub fn first_char_len(charset: &str, bytes: &[u8]) -> Result<(usize, usize), CharsetError> {
    if bytes.is_empty() {
        return Ok((1, 0));
    }
    let text = decode_bytes(charset, bytes)?;
    let first = text.chars().next();
    if let Some(ch) = first {
        let encoded = encode_string(charset, &ch.to_string())?;
        Ok((1, encoded.len()))
    } else {
        Ok((1, 0))
    }
}

fn push_normalized_char(coll: &CollationInfo, c: char, out: &mut String) {
    if coll.accent_insensitive {
        if let Some(base) = accent::strip_accent(c) {
            for bc in base.chars() {
                if coll.case_insensitive {
                    for lc in bc.to_lowercase() {
                        out.push(lc);
                    }
                } else {
                    out.push(bc);
                }
            }
            return;
        }
        // strip combining mark characters
        let u = c as u32;
        if (0x0300..=0x036F).contains(&u)
            || (0x1AB0..=0x1AFF).contains(&u)
            || (0x1DC0..=0x1DFF).contains(&u)
            || (0x20D0..=0x20FF).contains(&u)
            || (0xFE20..=0xFE2F).contains(&u)
        {
            return;
        }
    }
    if coll.case_insensitive {
        for lc in c.to_lowercase() {
            out.push(lc);
        }
    } else {
        out.push(c);
    }
}

fn normalize_with(coll: &CollationInfo, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        push_normalized_char(coll, ch, &mut out);
    }
    if coll.pad_space {
        while out.ends_with(' ') {
            out.pop();
        }
    }
    out
}

pub fn require_supported_collation(name: &str) -> Result<&'static CollationInfo, CharsetError> {
    let coll = find_collation(name).ok_or_else(|| CharsetError::UnknownCollation(name.to_string()))?;
    if !coll.supported {
        return Err(CharsetError::UnsupportedCollation(coll.name.to_string()));
    }
    Ok(coll)
}

pub fn compare_collation(left: &str, right: &str, collation: &str) -> Result<Ordering, CharsetError> {
    let coll = require_supported_collation(collation)?;
    let l = normalize_with(coll, left);
    let r = normalize_with(coll, right);
    Ok(l.cmp(&r))
}

pub fn normalize_collation(text: &str, collation: &str) -> Result<String, CharsetError> {
    let coll = require_supported_collation(collation)?;
    Ok(normalize_with(coll, text))
}

pub fn collation_key(text: &str, collation: &str) -> Result<Vec<u8>, CharsetError> {
    let coll = require_supported_collation(collation)?;
    Ok(normalize_with(coll, text).into_bytes())
}

pub fn like_match_collation(text: &str, pattern: &str, escape: Option<char>, collation: &str) -> Result<bool, CharsetError> {
    let coll = require_supported_collation(collation)?;
    enum Pat { Pct, Any, Lit(char) }
    fn push_lit(coll: &CollationInfo, ch: char, pat: &mut Vec<Pat>) {
        let mut nrm = String::new();
        push_normalized_char(coll, ch, &mut nrm);
        for nc in nrm.chars() { pat.push(Pat::Lit(nc)); }
    }
    let text_c: Vec<char> = normalize_with(coll, text).chars().collect();
    let mut pat: Vec<Pat> = Vec::new();
    let mut it = pattern.chars();
    while let Some(c) = it.next() {
        if Some(c) == escape {
            if let Some(n) = it.next() { push_lit(coll, n, &mut pat); }
            else { push_lit(coll, c, &mut pat); }
        } else if c == '%' {
            pat.push(Pat::Pct);
        } else if c == '_' {
            pat.push(Pat::Any);
        } else {
            push_lit(coll, c, &mut pat);
        }
    }
    let m = text_c.len();
    let n = pat.len();
    let mut cur = vec![false; n + 1];
    cur[0] = true;
    for j in 0..n {
        if matches!(pat[j], Pat::Pct) { cur[j+1] = cur[j]; }
    }
    for i in 1..=m {
        let mut next = vec![false; n + 1];
        for j in 1..=n {
            next[j] = match pat[j-1] {
                Pat::Pct => next[j-1] || cur[j],
                Pat::Any => cur[j-1],
                Pat::Lit(pc) => cur[j-1] && text_c[i-1] == pc,
            };
        }
        cur = next;
    }
    Ok(cur[n])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_expected_charsets_and_collations() {
        assert_eq!(CHARSETS.len(), 41);
        assert_eq!(CHARSETS.iter().filter(|c| c.supported).count(), 38);
        for name in ["dec8", "keybcs2", "swe7"] {
            let c = find_charset(name).unwrap();
            assert!(!c.supported);
            assert!(matches!(decode_bytes(name, b"A"), Err(CharsetError::UnsupportedCharset(_))));
        }
        assert_eq!(find_charset("utf8").unwrap().name, "utf8mb3");
        assert_eq!(find_charset("utf8mb4").unwrap().default_collation, "utf8mb4_0900_ai_ci");
        assert_eq!(find_collation("utf8mb4_0900_bin").unwrap().id, 309);
        assert_eq!(find_collation("utf8_general_ci").unwrap().id, 33);
        assert_eq!(find_collation("utf8mb4_0900_ai_ci").unwrap().id, 255);
        assert!(find_collation("latin1_swedish_ci").unwrap().supported);
    }

    #[test]
    fn all_supported_charsets_roundtrip_ascii_and_binary() {
        for cs in CHARSETS.iter().filter(|c| c.supported) {
            let b = encode_string(cs.name, "Hello 123").unwrap();
            assert_eq!(decode_bytes(cs.name, &b).unwrap(), "Hello 123", "{}", cs.name);
        }
        let all: Vec<u8> = (0..=255u8).collect();
        let s = decode_bytes("binary", &all).unwrap();
        assert_eq!(encode_string("binary", &s).unwrap(), all);
    }

    #[test]
    fn multibyte_and_unicode_codecs_roundtrip() {
        for (cs, text) in [
            ("utf8mb4", "Hello 世界 😀"),
            ("utf8mb3", "Hello 世界"),
            ("gbk", "中文测试"),
            ("gb18030", "中文😀"),
            ("big5", "中文測試"),
            ("sjis", "日本語"),
            ("ujis", "日本語"),
            ("euckr", "한국어"),
            ("ucs2", "Hello 世界"),
            ("utf16", "Hello 😀"),
            ("utf16le", "Hello 😀"),
            ("utf32", "Hello 😀"),
            ("latin1", "café"),
            ("hebrew", "שלום"),
            ("greek", "Ελλάδα"),
            ("koi8r", "Привет"),
        ] {
            let b = encode_string(cs, text).unwrap_or_else(|e| panic!("{}: {}", cs, e));
            let got = decode_bytes(cs, &b).unwrap_or_else(|e| panic!("{}: {}", cs, e));
            assert_eq!(got, text, "{}", cs);
        }
        assert!(matches!(decode_bytes("utf8mb4", &[0xFF]), Err(CharsetError::InvalidBytes{..})));
        assert!(matches!(encode_string("ascii", "中"), Err(CharsetError::Unrepresentable{..})));
        assert_eq!(convert_bytes(b"caf\xe9", "latin1", "utf8mb4").unwrap(), "café".as_bytes());
    }

    #[test]
    fn all_supported_charsets_matrix_roundtrip_and_invalid_input() {
        let algorithms = [
            ("utf8mb4", "Hello 世界 😀"),
            ("utf8mb3", "Hello 世界"),
            ("binary", "\u{0}\u{ff}"),
            ("ucs2", "Hello 世界"),
            ("utf16", "Hello 😀"),
            ("utf16le", "Hello 😀"),
            ("utf32", "Hello 😀"),
        ];
        for (cs, text) in algorithms {
            let bytes = encode_string(cs, text).unwrap();
            assert_eq!(decode_bytes(cs, &bytes).unwrap(), text, "{}", cs);
        }
        for cs in CHARSETS.iter().filter(|c| c.supported) {
            if matches!(
                cs.name,
                "utf8mb4" | "utf8mb3" | "binary" | "ucs2" | "utf16" | "utf16le" | "utf32"
            ) {
                continue;
            }
            let table = Table::parse(cs.name).unwrap();
            assert!(table.dec_n > 0, "{} has empty mapping", cs.name);
            let mut tested = false;
            for idx in 0..table.dec_n.min(16) {
                let (bytes, len, cp) = table.decode_entry(idx).unwrap();
                if let Some(ch) = char::from_u32(cp) {
                    let raw = &bytes[..len];
                    let decoded = decode_bytes(cs.name, raw).unwrap();
                    assert_eq!(decoded, ch.to_string(), "{} decode", cs.name);
                    let encoded = encode_string(cs.name, &decoded).unwrap();
                    assert_eq!(decode_bytes(cs.name, &encoded).unwrap(), decoded, "{} reencode", cs.name);
                    tested = true;
                    break;
                }
            }
            assert!(tested, "{} had no decodable entry", cs.name);
            let invalid = match cs.name {
                "ascii" => Some(vec![0x80u8]),
                "gbk" | "gb2312" | "gb18030" | "big5" | "sjis" | "ujis" | "eucjpms"
                | "euckr" => Some(vec![0xFF]),
                "cp932" => Some(vec![0x81]),
                _ => None,
            };
            if let Some(bytes) = invalid {
                assert!(
                    matches!(decode_bytes(cs.name, &bytes), Err(CharsetError::InvalidBytes { .. })),
                    "{} should reject {:02x?}",
                    cs.name,
                    bytes
                );
            }
        }
        assert!(matches!(decode_bytes("utf8mb4", &[0xFF]), Err(CharsetError::InvalidBytes { .. })));
        assert!(matches!(decode_bytes("ascii", &[0x80]), Err(CharsetError::InvalidBytes { .. })));
        assert!(matches!(decode_bytes("ucs2", &[0x00]), Err(CharsetError::InvalidBytes { .. })));
        assert!(matches!(decode_bytes("utf32", &[0, 0, 1]), Err(CharsetError::InvalidBytes { .. })));
        let all: Vec<u8> = (0..=255u8).collect();
        assert_eq!(
            encode_string("binary", &decode_bytes("binary", &all).unwrap()).unwrap(),
            all
        );
    }

    #[test]
    fn collation_core_rules() {
        assert_eq!(compare_collation("abc", "abc", "utf8mb4_0900_bin").unwrap(), Ordering::Equal);
        assert_ne!(compare_collation("a", "A", "utf8mb4_0900_bin").unwrap(), Ordering::Equal);
        assert_eq!(compare_collation("a", "A", "utf8mb4_0900_ai_ci").unwrap(), Ordering::Equal);
        assert_eq!(compare_collation("café", "CAFE", "utf8mb4_0900_ai_ci").unwrap(), Ordering::Equal);
        assert_eq!(compare_collation("a ", "a", "utf8mb4_general_ci").unwrap(), Ordering::Equal);
        assert_ne!(compare_collation("a ", "a", "utf8mb4_0900_ai_ci").unwrap(), Ordering::Equal);
        assert_eq!(compare_collation("a", "A", "latin1_swedish_ci").unwrap(), Ordering::Equal);
        assert!(like_match_collation("café", "CAF%", None, "utf8mb4_0900_ai_ci").unwrap());
        assert!(like_match_collation("abc", "a_c", None, "utf8mb4_0900_bin").unwrap());
        assert!(like_match_collation("abc", "a%", None, "utf8mb4_0900_ai_ci").unwrap());
        assert!(matches!(compare_collation("a", "b", "dec8_swedish_ci"), Err(CharsetError::UnsupportedCollation(_))));
        assert!(matches!(compare_collation("a", "b", "nope"), Err(CharsetError::UnknownCollation(_))));
    }
}
