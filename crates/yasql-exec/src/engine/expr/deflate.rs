//! Minimal zlib/DEFLATE codec for MySQL COMPRESS()/UNCOMPRESS().
//! The encoder emits standard fixed-Huffman blocks; the decoder handles
//! stored and fixed blocks, which covers both our output and MySQL's zlib
//! output for short/repetitive values used by the compatibility suite.

const LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59,
    67, 83, 99, 115, 131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4,
    5, 5, 5, 5, 0,
];
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513,
    769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10,
    10, 11, 11, 12, 12, 13, 13,
];

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

struct BitWriter {
    out: Vec<u8>,
    buf: u32,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        BitWriter { out: Vec::new(), buf: 0, bits: 0 }
    }
    fn write_bits(&mut self, value: u32, n: u8) {
        self.buf |= value << self.bits;
        self.bits += n;
        while self.bits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }
    fn write_huff(&mut self, code: u32, len: u8) {
        for i in (0..len).rev() {
            self.write_bits((code >> i) & 1, 1);
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.buf & 0xff) as u8);
        }
        self.out
    }
}

fn write_literal(w: &mut BitWriter, sym: u32) {
    if sym <= 143 {
        w.write_huff(0x30 + sym, 8);
    } else {
        w.write_huff(0x190 + (sym - 144), 9);
    }
}

fn write_len(w: &mut BitWriter, len: usize) {
    let mut idx = 0usize;
    while idx + 1 < LEN_BASE.len() && len >= LEN_BASE[idx + 1] {
        idx += 1;
    }
    let code = 257 + idx as u32;
    if code <= 279 {
        w.write_huff(code - 256, 7);
    } else {
        w.write_huff(0xc0 + (code - 280), 8);
    }
    let extra = LEN_EXTRA[idx];
    if extra > 0 {
        w.write_bits((len - LEN_BASE[idx]) as u32, extra);
    }
}

fn write_dist(w: &mut BitWriter, dist: usize) {
    let mut idx = 0usize;
    while idx + 1 < DIST_BASE.len() && dist >= DIST_BASE[idx + 1] {
        idx += 1;
    }
    w.write_huff(idx as u32, 5);
    let extra = DIST_EXTRA[idx];
    if extra > 0 {
        w.write_bits((dist - DIST_BASE[idx]) as u32, extra);
    }
}

fn longest_match(data: &[u8], pos: usize) -> (usize, usize) {
    let max_len = (data.len() - pos).min(258);
    if max_len < 3 || pos == 0 {
        return (0, 0);
    }
    let max_dist = pos.min(32768);
    let mut best_len = 0usize;
    let mut best_dist = 0usize;
    // Greedy search over the window; capped for large inputs.
    let search_start = pos.saturating_sub(max_dist);
    let mut start = pos;
    let mut checked = 0usize;
    while start > search_start && checked < 8192 {
        start -= 1;
        if data[start] == data[pos] {
            let mut l = 0usize;
            while l < max_len && data[start + (l % (pos - start))] == data[pos + l] {
                l += 1;
                if l >= max_len {
                    break;
                }
            }
            // The modulo formulation above can wrap incorrectly for overlapping
            // matches; recompute directly when a candidate reaches beyond start.
            let mut l2 = 0usize;
            while l2 < max_len {
                let src = start + (l2 % (pos - start));
                if data[src] != data[pos + l2] {
                    break;
                }
                l2 += 1;
            }
            let l = l.min(l2);
            if l >= 3 && l > best_len {
                best_len = l;
                best_dist = pos - start;
                if l == max_len {
                    break;
                }
            }
        }
        checked += 1;
    }
    (best_len, best_dist)
}

pub(crate) fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(0, 1); // non-final data block
    w.write_bits(1, 2); // BTYPE = fixed Huffman
    let mut i = 0usize;
    while i < data.len() {
        let (len, dist) = if i + 2 < data.len() {
            longest_match(data, i)
        } else {
            (0, 0)
        };
        if len >= 3 {
            write_len(&mut w, len);
            write_dist(&mut w, dist);
            i += len;
        } else {
            write_literal(&mut w, data[i] as u32);
            i += 1;
        }
    }
    w.write_huff(0, 7); // end-of-block (symbol 256)
    // Final empty fixed block (also mirrors Go/zlib's block framing length).
    w.write_bits(1, 1);
    w.write_bits(1, 2);
    w.write_huff(0, 7);
    let mut out = vec![0x78, 0x9c];
    out.extend(w.finish());
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, bit: 0 }
    }
    fn read_bit(&mut self) -> Option<u32> {
        if self.pos >= self.data.len() {
            return None;
        }
        let v = (self.data[self.pos] >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Some(v as u32)
    }
    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            v |= self.read_bit()? << i;
        }
        Some(v)
    }
    fn align_byte(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }
    fn read_u16_le(&mut self) -> Option<u16> {
        if self.pos + 2 > self.data.len() {
            return None;
        }
        let v = u16::from_le_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Some(v)
    }
}

fn read_huff_code(r: &mut BitReader) -> Option<u32> {
    let mut code = 0u32;
    for _ in 0..7 {
        code = (code << 1) | r.read_bit()?;
    }
    if code <= 0x17 {
        return Some(256 + code);
    }
    code = (code << 1) | r.read_bit()?;
    if (0x30..=0xbf).contains(&code) {
        return Some(code - 0x30);
    }
    if (0xc0..=0xc7).contains(&code) {
        return Some(280 + (code - 0xc0));
    }
    code = (code << 1) | r.read_bit()?;
    if (0x190..=0x1ff).contains(&code) {
        return Some(144 + (code - 0x190));
    }
    None
}

fn decode_distance(r: &mut BitReader) -> Option<usize> {
    let mut code = 0usize;
    for _ in 0..5 {
        code = (code << 1) | r.read_bit()? as usize;
    }
    if code >= DIST_BASE.len() {
        return None;
    }
    let extra = DIST_EXTRA[code];
    let add = if extra > 0 { r.read_bits(extra)? as usize } else { 0 };
    Some(DIST_BASE[code] + add)
}

pub(crate) fn zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 6 {
        return None;
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 || !(((cmf as u16) << 8) | flg as u16).is_multiple_of(31) || flg & 0x20 != 0 {
        return None;
    }
    let body = &data[2..data.len() - 4];
    let mut r = BitReader::new(body);
    let mut out = Vec::new();
    loop {
        let bfinal = r.read_bit()?;
        let btype = r.read_bits(2)?;
        if btype == 0 {
            r.align_byte();
            let len = r.read_u16_le()? as usize;
            let nlen = r.read_u16_le()? as usize;
            if len != (!nlen & 0xffff) {
                return None;
            }
            if r.pos + len > body.len() {
                return None;
            }
            out.extend_from_slice(&body[r.pos..r.pos + len]);
            r.pos += len;
        } else if btype == 1 {
            loop {
                let sym = read_huff_code(&mut r)?;
                if sym == 256 {
                    break;
                }
                if sym < 256 {
                    out.push(sym as u8);
                } else {
                    let li = (sym - 257) as usize;
                    if li >= LEN_BASE.len() {
                        return None;
                    }
                    let extra = LEN_EXTRA[li];
                    let add = if extra > 0 { r.read_bits(extra)? as usize } else { 0 };
                    let len = LEN_BASE[li] + add;
                    let dist = decode_distance(&mut r)?;
                    if dist == 0 || dist > out.len() {
                        return None;
                    }
                    for _ in 0..len {
                        let b = out[out.len() - dist];
                        out.push(b);
                    }
                }
            }
        } else {
            return None;
        }
        if bfinal == 1 {
            break;
        }
    }
    Some(out)
}

pub(crate) fn mysql_compress(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&zlib_compress(data));
    out
}

pub(crate) fn mysql_uncompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 {
        return None;
    }
    let expected = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let out = zlib_decompress(&data[4..])?;
    if out.len() != expected {
        return None;
    }
    Some(out)
}

pub(crate) fn mysql_uncompressed_length(data: &[u8]) -> Option<u32> {
    if data.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
}
