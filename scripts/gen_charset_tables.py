#!/usr/bin/env python3
"""Generate offline static charset codec tables and MySQL 8 charset/collation catalog.

Sources:
  * MySQL 8.0.30 collation metadata snapshot in scripts/mysql8_collations.tsv
    (extracted from mysql-connector-python charsets.py metadata).
  * Python standard-library codecs (offline) for supported encodings; iconv CLI
    for single-byte encodings absent from Python (armscii8/geostd8/hp8/macce);
    eucjpms uses the offline EUC-JP mapping (documented boundary).
Tables are static binary files committed under crates/yasql-core/src/charset/tables/.
No runtime external dependency is introduced.
"""
from pathlib import Path
import codecs, subprocess, struct, sys, time

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / 'crates/yasql-core/src/charset'
TABLES = OUT / 'tables'
TABLES.mkdir(parents=True, exist_ok=True)

SUPPORTED_CHARSETS = [
    'armscii8','ascii','big5','binary','cp1250','cp1251','cp1256','cp1257',
    'cp850','cp852','cp866','cp932','eucjpms','euckr','gb18030','gb2312','gbk',
    'geostd8','greek','hebrew','hp8','koi8r','koi8u','latin1','latin2','latin5',
    'latin7','macce','macroman','sjis','tis620','ucs2','ujis','utf16','utf16le',
    'utf32','utf8mb3','utf8mb4',
]
UNSUPPORTED_CHARSETS = ['dec8','keybcs2','swe7']
ALL_CHARSETS = SUPPORTED_CHARSETS + UNSUPPORTED_CHARSETS
ALGORITHMIC = {'binary','ucs2','utf16','utf16le','utf32','utf8mb3','utf8mb4'}

PY_CODECS = {
    'ascii':'ascii','big5':'big5','cp1250':'cp1250','cp1251':'cp1251','cp1256':'cp1256',
    'cp1257':'cp1257','cp850':'cp850','cp852':'cp852','cp866':'cp866','cp932':'cp932',
    'euckr':'euc_kr','gb18030':'gb18030','gb2312':'gb2312','gbk':'gbk','greek':'greek',
    'hebrew':'hebrew','koi8r':'koi8_r','koi8u':'koi8_u','latin1':'latin1','latin2':'latin2',
    'latin5':'latin5','latin7':'latin7','macroman':'mac_roman','sjis':'shift_jis',
    'tis620':'tis620','ujis':'euc_jp','eucjpms':'euc_jp',
}
ICONV_NAMES = {
    'armscii8':'ARMSCII-8','geostd8':'GEORGIAN-PS','hp8':'HP-ROMAN8','macce':'MAC-CENTRALEUROPE',
}
MULTIBYTE = {'big5','cp932','eucjpms','euckr','gb18030','gb2312','gbk','sjis','ujis'}
SINGLEBYTE = [c for c in SUPPORTED_CHARSETS if c not in ALGORITHMIC and c not in MULTIBYTE]

# ---------- catalog TSV from committed snapshot ----------
def load_collations():
    rows = []
    tsv = ROOT / 'scripts/mysql8_collations.tsv'
    for line in tsv.read_text(encoding='utf-8').splitlines():
        if not line or line.startswith('#'):
            continue
        parts = line.split('\t')
        cid, charset, collation, default = int(parts[0]), parts[1], parts[2], parts[3] == '1'
        pad = (parts[4] == '1') if len(parts) > 4 else (not ('_0900_' in collation.lower() or collation.lower() == 'binary'))
        rows.append((cid, charset, collation, default, pad))
    return rows

def charset_maxlen(name):
    if name in ('utf8mb4','gb18030'): return 4
    if name in ('utf8mb3',): return 3
    if name in ('ucs2',): return 2
    if name in ('utf16','utf16le','utf32'): return 4
    if name in ('big5','cp932','euckr','gb2312','gbk','sjis'): return 2
    if name in ('eucjpms','ujis'): return 3
    return 1

SUPPORTED_COLLATIONS_EXTRA = {
    'utf8mb4_bin','utf8mb4_0900_bin','utf8mb4_general_ci','utf8mb4_0900_ai_ci',
    'utf8mb4_unicode_ci','utf8mb3_general_ci','utf8mb3_bin','utf8mb3_unicode_ci',
    'latin1_swedish_ci','latin1_bin','ascii_general_ci','ascii_bin','binary',
    'gbk_chinese_ci','gbk_bin',
}
COLLATION_ALIASES = {
    'utf8_general_ci': 'utf8mb3_general_ci',
    'utf8_bin': 'utf8mb3_bin',
    'utf8_unicode_ci': 'utf8mb3_unicode_ci',
}

def gen_catalog():
    cols = load_collations()
    by_charset = {}
    for cid, cs, coll, default, _pad in cols:
        by_charset.setdefault(cs, []).append((cid, coll, default, _pad))
    supported = set(SUPPORTED_COLLATIONS_EXTRA)
    for cs in SUPPORTED_CHARSETS:
        for cid, coll, default, _p in by_charset.get(cs, []):
            if default:
                supported.add(coll)
            elif coll.endswith('_bin'):
                supported.add(coll)
    # Ensure each supported charset has a default collation; if TSV lacks it, use first collation.
    charsets = []
    for cs in ALL_CHARSETS:
        entries = by_charset.get(cs, [])
        default = next((coll for _, coll, d, _p in entries if d), entries[0][1] if entries else f'{cs}_general_ci')
        charsets.append((cs, default, 'true' if cs in SUPPORTED_CHARSETS else 'false', charset_maxlen(cs), 'true' if cs=='uf8' else 'false'))
    # aliases field: utf8mb3 -> utf8; binary -> none
    out = []
    out.append('//! Generated MySQL 8 charset/collation catalog (see scripts/gen_charset_tables.py).')
    out.append('pub struct CharsetInfo { pub name: &\'static str, pub default_collation: &\'static str, pub supported: bool, pub maxlen: u8, pub alias: Option<&\'static str> }')
    out.append('pub struct CollationInfo { pub id: u16, pub name: &\'static str, pub charset: &\'static str, pub default: bool, pub supported: bool, pub pad_space: bool, pub case_insensitive: bool, pub accent_insensitive: bool }')
    out.append('pub const CHARSETS: &[CharsetInfo] = &[')
    for cs in ALL_CHARSETS:
        entries = by_charset.get(cs, [])
        default = next((coll for _, coll, d, _p in entries if d), entries[0][1] if entries else f'{cs}_general_ci')
        sup = 'true' if cs in SUPPORTED_CHARSETS else 'false'
        alias = 'Some("utf8")' if cs == 'utf8mb3' else 'None'
        out.append(f'    CharsetInfo {{ name: "{cs}", default_collation: "{default}", supported: {sup}, maxlen: {charset_maxlen(cs)}, alias: {alias} }},')
    out.append('];')
    out.append('pub const COLLATIONS: &[CollationInfo] = &[')
    seen = set()
    for cid, cs, coll, default, pad_flag in cols:
        if coll in seen:
            continue
        seen.add(coll)
        sup = cs in SUPPORTED_CHARSETS and coll in supported
        name_l = coll.lower()
        pad = pad_flag
        ci = name_l.endswith('_ci') or '_ci_' in name_l
        ai = ci and (name_l.endswith('_ai_ci') or '_ai_' in name_l or name_l.endswith('_unicode_ci') or name_l.endswith('_general_ci'))
        out.append(f'    CollationInfo {{ id: {cid}, name: "{coll}", charset: "{cs}", default: {"true" if default else "false"}, supported: {"true" if sup else "false"}, pad_space: {"true" if pad else "false"}, case_insensitive: {"true" if ci else "false"}, accent_insensitive: {"true" if ai else "false"} }},')
    out.append('];')
    out.append('')
    out.append('pub fn find_charset(name: &str) -> Option<&\'static CharsetInfo> {')
    out.append('    let l = name.to_ascii_lowercase();')
    out.append('    CHARSETS.iter().find(|c| c.name.eq_ignore_ascii_case(&l) || c.alias.map(|a| a == l).unwrap_or(false))')
    out.append('}')
    out.append('pub fn find_collation(name: &str) -> Option<&\'static CollationInfo> {')
    out.append('    let l = name.to_ascii_lowercase();')
    for alias, target in COLLATION_ALIASES.items():
        out.append(f'    let l = if l == "{alias}" {{ "{target}".to_string() }} else {{ l }};')
    out.append('    COLLATIONS.iter().find(|c| c.name.eq_ignore_ascii_case(&l))')
    out.append('}')
    (OUT / 'catalog.rs').write_text('\n'.join(out) + '\n')
    print('catalog: charsets', len(ALL_CHARSETS), 'collations', len(cols), 'supported', len(supported))

def iconv_one(name, b):
    p = subprocess.run(['iconv','-f',name,'-t','UTF-8'], input=bytes([b]), capture_output=True)
    if p.returncode != 0: return None
    try:
        s = p.stdout.decode('utf-8')
        return ord(s) if len(s) == 1 else None
    except Exception:
        return None

def pack_code(b):
    v = 0
    for i, x in enumerate(b): v |= x << (8*i)
    return v

def gen_table(name):
    if name in ALGORITHMIC:
        return
    enc = {}  # cp -> bytes
    dec = []  # (bytes, cp)
    if name in SINGLEBYTE:
        if name in PY_CODECS:
            codec = PY_CODECS[name]
            for b in range(256):
                try:
                    s = bytes([b]).decode(codec)
                    if len(s) == 1: enc[ord(s)] = bytes([b]); dec.append((bytes([b]), ord(s)))
                except Exception:
                    pass
        else:
            iconv = ICONV_NAMES[name]
            for b in range(256):
                cp = iconv_one(iconv, b)
                if cp is not None:
                    enc[cp] = bytes([b]); dec.append((bytes([b]), cp))
    else:
        codec = PY_CODECS[name]
        t0 = time.time()
        # Iterate Unicode scalar values; keep round-trippable mappings.
        for cp in range(0x110000):
            if 0xD800 <= cp <= 0xDFFF: continue
            ch = chr(cp)
            try:
                b = ch.encode(codec)
            except Exception:
                continue
            if not (1 <= len(b) <= 4): continue
            try:
                if b.decode(codec) != ch: continue
            except Exception:
                continue
            enc[cp] = b
            dec.append((b, cp))
        print(f'table {name}: {len(enc)} entries in {time.time()-t0:.1f}s')
    # If multibyte ASCII identity missing? Python codecs include ASCII; iconv singlebyte too.
    enc_items = sorted(enc.items())
    dec.sort(key=lambda x: x[0])
    data = bytearray(b'YCT1')
    data += struct.pack('<II', len(enc_items), len(dec))
    for cp, b in enc_items:
        packed = (cp & 0x1fffff) | ((len(b)-1) << 21) | (pack_code(b) << 24)
        data += struct.pack('<Q', packed)
    for b, cp in dec:
        packed = (pack_code(b) & 0xffffffff) | ((len(b)-1) << 32) | ((cp & 0x1fffff) << 34)
        data += struct.pack('<Q', packed)
    (TABLES / f'{name}.bin').write_bytes(bytes(data))

def gen_tables_rs():
    lines = ['//! Generated static codec table map (see scripts/gen_charset_tables.py).']
    lines.append('macro_rules! table { ($name:literal) => { include_bytes!(concat!("tables/", $name, ".bin")) }; }')
    for cs in SUPPORTED_CHARSETS:
        if cs in ALGORITHMIC: continue
        ident = cs.replace('-', '_')
        lines.append(f'static TABLE_{ident.upper()}: &[u8] = table!("{cs}");')
    lines.append('pub fn table_for(name: &str) -> Option<&\'static [u8]> {')
    lines.append('    match name {')
    for cs in SUPPORTED_CHARSETS:
        if cs in ALGORITHMIC: continue
        lines.append(f'        "{cs}" => Some(TABLE_{cs.replace("-", "_").upper()}),')
    lines.append('        _ => None,')
    lines.append('    }')
    lines.append('}')
    (OUT / 'tables.rs').write_text('\n'.join(lines) + '\n')

if __name__ == '__main__':
    gen_catalog()
    for cs in SUPPORTED_CHARSETS:
        if cs not in ALGORITHMIC:
            gen_table(cs)
    gen_tables_rs()
    print('done')
