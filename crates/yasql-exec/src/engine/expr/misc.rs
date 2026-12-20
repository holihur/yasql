//! Small pure-Rust helpers for SQL scalar functions that cannot use extra deps.

pub(crate) fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let mut k = [0u32; 64];
    for (i, slot) in k.iter_mut().enumerate() {
        let x = ((i + 1) as f64).sin().abs() * 4_294_967_296.0;
        *slot = x as u32;
    }
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    let mut s = String::with_capacity(32);
    for b in out {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub(crate) fn soundex(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let first = chars[0];
    let mut out = String::new();
    out.push(first);
    if !first.is_ascii_alphabetic() {
        out.push_str("000");
        return out;
    }
    let code = |c: char| -> Option<char> {
        match c.to_ascii_uppercase() {
            'B' | 'F' | 'P' | 'V' => Some('1'),
            'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => Some('2'),
            'D' | 'T' => Some('3'),
            'L' => Some('4'),
            'M' | 'N' => Some('5'),
            'R' => Some('6'),
            _ => None,
        }
    };
    let mut last = code(first).unwrap_or('0');
    for &c in chars.iter().skip(1) {
        if !c.is_ascii_alphabetic() {
            continue;
        }
        let u = c.to_ascii_uppercase();
        if matches!(u, 'A' | 'E' | 'I' | 'O' | 'U' | 'Y') {
            last = '0';
            continue;
        }
        if let Some(d) = code(c) {
            if d != last {
                out.push(d);
                if out.chars().count() >= 4 {
                    break;
                }
            }
            last = d;
        }
    }
    while out.chars().count() < 4 {
        out.push('0');
    }
    out.chars().take(4).collect()
}

pub(crate) fn random_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut out = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut out).is_ok() {
            return out;
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0x9e3779b97f4a7c15);
    let mut x = STATE.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed)
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
    for b in out.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    out
}

// -- Tiny regex engine ------------------------------------------------------

#[derive(Clone, Debug)]
enum RNode {
    Char(char),
    Any,
    Class(Vec<ClassItem>, bool),
    Start,
    End,
    Seq(Vec<RNode>),
    Alt(Vec<RNode>),
    Rep(Box<RNode>, usize, Option<usize>),
}

#[derive(Clone, Debug)]
enum ClassItem {
    One(char),
    Range(char, char),
}

fn parse_regex(pat: &str) -> Result<RNode, String> {
    let chars: Vec<char> = pat.chars().collect();
    let mut pos = 0usize;
    let node = parse_alt(&chars, &mut pos)?;
    if pos != chars.len() {
        return Err("the given regular expression is invalid".to_string());
    }
    Ok(node)
}

fn parse_alt(chars: &[char], pos: &mut usize) -> Result<RNode, String> {
    let mut alts = vec![parse_seq(chars, pos)?];
    while *pos < chars.len() && chars[*pos] == '|' {
        *pos += 1;
        alts.push(parse_seq(chars, pos)?);
    }
    if alts.len() == 1 {
        Ok(alts.remove(0))
    } else {
        Ok(RNode::Alt(alts))
    }
}

fn parse_seq(chars: &[char], pos: &mut usize) -> Result<RNode, String> {
    let mut items = Vec::new();
    while *pos < chars.len() && chars[*pos] != ')' && chars[*pos] != '|' {
        let atom = parse_atom(chars, pos)?;
        let atom = parse_quant(chars, pos, atom)?;
        items.push(atom);
    }
    if items.len() == 1 {
        Ok(items.remove(0))
    } else {
        Ok(RNode::Seq(items))
    }
}

fn parse_atom(chars: &[char], pos: &mut usize) -> Result<RNode, String> {
    let c = chars[*pos];
    *pos += 1;
    match c {
        '.' => Ok(RNode::Any),
        '^' => Ok(RNode::Start),
        '$' => Ok(RNode::End),
        '(' => {
            let inner = parse_alt(chars, pos)?;
            if *pos >= chars.len() || chars[*pos] != ')' {
                return Err("the given regular expression is invalid".to_string());
            }
            *pos += 1;
            Ok(inner)
        }
        '[' => {
            let mut neg = false;
            if *pos < chars.len() && chars[*pos] == '^' {
                neg = true;
                *pos += 1;
            }
            let mut items = Vec::new();
            let mut first = true;
            while *pos < chars.len() && (chars[*pos] != ']' || first) {
                first = false;
                let ch = if chars[*pos] == '\\' {
                    *pos += 1;
                    if *pos >= chars.len() {
                        return Err("the given regular expression is invalid".to_string());
                    }
                    let v = chars[*pos];
                    *pos += 1;
                    v
                } else {
                    let v = chars[*pos];
                    *pos += 1;
                    v
                };
                if *pos + 1 < chars.len() && chars[*pos] == '-' && chars[*pos + 1] != ']' {
                    *pos += 1;
                    let end = chars[*pos];
                    *pos += 1;
                    items.push(ClassItem::Range(ch, end));
                } else {
                    items.push(ClassItem::One(ch));
                }
            }
            if *pos >= chars.len() || chars[*pos] != ']' {
                return Err("the given regular expression is invalid".to_string());
            }
            *pos += 1;
            Ok(RNode::Class(items, neg))
        }
        '\\' => {
            if *pos >= chars.len() {
                return Err("the given regular expression is invalid".to_string());
            }
            let v = chars[*pos];
            *pos += 1;
            Ok(RNode::Char(v))
        }
        '*' | '+' | '?' => Err("the given regular expression is invalid".to_string()),
        other => Ok(RNode::Char(other)),
    }
}

fn parse_quant(chars: &[char], pos: &mut usize, atom: RNode) -> Result<RNode, String> {
    if *pos >= chars.len() {
        return Ok(atom);
    }
    let (min, max) = match chars[*pos] {
        '*' => {
            *pos += 1;
            (0, None)
        }
        '+' => {
            *pos += 1;
            (1, None)
        }
        '?' => {
            *pos += 1;
            (0, Some(1))
        }
        '{' => {
            let start = *pos;
            *pos += 1;
            let mut nums = String::new();
            while *pos < chars.len() && (chars[*pos].is_ascii_digit() || chars[*pos] == ',') {
                nums.push(chars[*pos]);
                *pos += 1;
            }
            if *pos >= chars.len() || chars[*pos] != '}' || nums.is_empty() {
                *pos = start;
                return Ok(atom);
            }
            *pos += 1;
            if let Some((a, b)) = nums.split_once(',') {
                let min = a.parse::<usize>().unwrap_or(0);
                let max = if b.is_empty() {
                    None
                } else {
                    Some(b.parse::<usize>().unwrap_or(min))
                };
                (min, max)
            } else {
                let n = nums.parse::<usize>().unwrap_or(1);
                (n, Some(n))
            }
        }
        _ => return Ok(atom),
    };
    let greedy = if *pos < chars.len() && chars[*pos] == '?' {
        *pos += 1;
        false
    } else {
        true
    };
    let _ = greedy;
    Ok(RNode::Rep(Box::new(atom), min, max))
}

fn class_matches(items: &[ClassItem], neg: bool, c: char) -> bool {
    let mut hit = false;
    for item in items {
        match item {
            ClassItem::One(x) if *x == c => hit = true,
            ClassItem::Range(a, b) if c >= *a && c <= *b => hit = true,
            _ => {}
        }
    }
    if neg { !hit } else { hit }
}

fn match_node(node: &RNode, s: &[char], pos: usize, out: &mut Vec<usize>) -> bool {
    match node {
        RNode::Char(c) => pos < s.len() && s[pos] == *c && {
            out.push(pos + 1);
            true
        },
        RNode::Any => pos < s.len() && s[pos] != '\n' && {
            out.push(pos + 1);
            true
        },
        RNode::Class(items, neg) => pos < s.len() && class_matches(items, *neg, s[pos]) && {
            out.push(pos + 1);
            true
        },
        RNode::Start => pos == 0 && {
            out.push(pos);
            true
        },
        RNode::End => pos == s.len() && {
            out.push(pos);
            true
        },
        RNode::Seq(items) => {
            let mut positions = vec![pos];
            for item in items {
                let mut next = Vec::new();
                for p in positions {
                    let mut inner = Vec::new();
                    if match_node(item, s, p, &mut inner) {
                        next.extend(inner);
                    }
                }
                positions = next;
                if positions.is_empty() {
                    return false;
                }
            }
            out.extend(positions);
            true
        }
        RNode::Alt(alts) => {
            let mut any = false;
            for alt in alts {
                let mut inner = Vec::new();
                if match_node(alt, s, pos, &mut inner) {
                    out.extend(inner);
                    any = true;
                }
            }
            any
        }
        RNode::Rep(inner, min, max) => {
            let mut frontier = vec![(pos, 0usize)];
            let mut results = Vec::new();
            while let Some((p, count)) = frontier.pop() {
                if count >= *min {
                    results.push(p);
                }
                if max.map(|m| count >= m).unwrap_or(false) {
                    continue;
                }
                let mut inner_pos = Vec::new();
                if match_node(inner, s, p, &mut inner_pos) {
                    for np in inner_pos {
                        if np != p || count == 0 {
                            frontier.push((np, count + 1));
                        }
                    }
                }
            }
            if results.is_empty() {
                false
            } else {
                out.extend(results);
                true
            }
        }
    }
}

fn regex_find_at(node: &RNode, chars: &[char], start: usize) -> Option<(usize, usize)> {
    let mut positions = Vec::new();
    if !match_node(node, chars, start, &mut positions) {
        return None;
    }
    let end = positions.into_iter().max().unwrap_or(start);
    Some((start, end))
}

pub(crate) fn regex_find(text: &str, pattern: &str, start_char: usize) -> Result<Option<(usize, usize)>, String> {
    let node = parse_regex(pattern)?;
    let chars: Vec<char> = text.chars().collect();
    let start = start_char.min(chars.len());
    for i in start..=chars.len() {
        if let Some(m) = regex_find_at(&node, &chars, i) {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

pub(crate) fn regex_like(text: &str, pattern: &str) -> Result<bool, String> {
    Ok(regex_find(text, pattern, 0)?.is_some())
}

pub(crate) fn regex_instr(text: &str, pattern: &str) -> Result<i64, String> {
    Ok(match regex_find(text, pattern, 0)? {
        Some((s, _)) => (s + 1) as i64,
        None => 0,
    })
}

pub(crate) fn regex_substr(text: &str, pattern: &str) -> Result<Option<String>, String> {
    let node = parse_regex(pattern)?;
    let chars: Vec<char> = text.chars().collect();
    for i in 0..=chars.len() {
        let mut positions = Vec::new();
        if match_node(&node, &chars, i, &mut positions) {
            let end = positions.into_iter().max().unwrap_or(i);
            return Ok(Some(chars[i..end].iter().collect()));
        }
    }
    Ok(None)
}

pub(crate) fn regex_replace(text: &str, pattern: &str, replacement: &str) -> Result<String, String> {
    let node = parse_regex(pattern)?;
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i <= chars.len() {
        let mut matched = None;
        for start in i..=chars.len() {
            let mut positions = Vec::new();
            if match_node(&node, &chars, start, &mut positions) {
                let end = positions.into_iter().max().unwrap_or(start);
                matched = Some((start, end));
                break;
            }
        }
        match matched {
            Some((start, end)) if start == i => {
                out.push_str(replacement);
                if end == i {
                    if i < chars.len() {
                        out.push(chars[i]);
                    }
                    i += 1;
                } else {
                    i = end;
                }
            }
            Some((start, end)) => {
                out.extend(chars[i..start].iter());
                out.push_str(replacement);
                if end == start {
                    if start < chars.len() {
                        out.push(chars[start]);
                    }
                    i = start + 1;
                } else {
                    i = end;
                }
            }
            None => {
                out.extend(chars[i..].iter());
                break;
            }
        }
    }
    Ok(out)
}
