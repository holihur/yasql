#!/usr/bin/env python3
"""Runner for the vendored official MySQL mysql-test subset.

For each `<name>.test` under `tests/official_mtr/` (official files copied
verbatim from MySQL 8.0.46's `mysql-test` package, main `t/` and
`suite/.../t/`), this runner:

* parses the mtr script (echo, warnings/query/result log toggles, sorted_result,
  error expectations, replace_column/result/regex, query_vertical, delimiter);
* runs every SQL statement through a real MySQL-protocol connection against
  yasql's own server;
* renders the mtr output format and diffs it against the official `<name>.result`;
* honours `SKIP.txt` (each entry is `<path>\\t<reason>`), and enforces the gate:
  100% pass on executed tests, total >= 30, skipped <= 20%.

All vendored .test/.result files are unmodified official files; provenance and
skip reasons are recorded in `tests/official_mtr/README.md` and `SKIP.txt`.
"""
import difflib
import os
import re
import sys

import mysql.connector

SYMBOLIC_ERRORS = {
    'ER_DUP_ENTRY': 1062, 'ER_NO_SUCH_TABLE': 1146, 'ER_BAD_FIELD_ERROR': 1054,
    'ER_PARSE_ERROR': 1064, 'ER_BAD_NULL_ERROR': 1048, 'ER_SYNTAX_ERROR': 1149,
    'ER_UNKNOWN_ERROR': 1105, 'ER_WRONG_VALUE_COUNT_ON_ROW': 1136,
    'ER_DUP_FIELDNAME': 1060, 'ER_TABLE_EXISTS_ERROR': 1050,
    'ER_WRONG_VALUE_FOR_TYPE': 1366, 'ER_TRUNCATED_WRONG_VALUE': 1265,
    'ER_DATA_TOO_LONG': 1406, 'ER_WARN_DATA_OUT_OF_RANGE': 1264,
    'ER_NON_UNIQ_ERROR': 1052, 'ER_BAD_DB_ERROR': 1049,
    'ER_DBACCESS_DENIED_ERROR': 1044, 'ER_NOT_SUPPORTED_YET': 1235,
    'ER_SP_DOES_NOT_EXIST': 1305, 'ER_TOO_MANY_FIELDS': 1117,
    'ER_BAD_TABLE_ERROR': 1051, 'ER_DB_CREATE_EXISTS': 1007,
    'ER_UNKNOWN_SYSTEM_VARIABLE': 1193, 'ER_INVALID_GROUP_FUNC_USE': 1111,
    'ER_WRONG_NUMBER_OF_COLUMNS_IN_SELECT': 1222, 'ER_OPERAND_COLUMNS': 1241,
    'ER_SUBQUERY_NO_1_ROW': 1242, 'ER_TRUNCATED_WRONG_VALUE_FOR_FIELD': 1366,
    'ER_NO_DEFAULT_FOR_FIELD': 1364, 'ER_LOCK_DEADLOCK': 1213,
    'ER_ACCESS_DENIED_ERROR': 1045, 'ER_TABLEACCESS_DENIED_ERROR': 1142,
    'ER_WRONG_VALUE_FOR_VAR': 1231,
}

SUPPORTED_NOOP_DIRECTIVES = {
    'disable_ps_protocol', 'enable_ps_protocol',
    'disable_ps_protocol_no_reprepare', 'enable_ps_protocol_no_reprepare',
    'disable_metadata', 'enable_metadata', 'disable_column_type_check',
    'skip_if_hypergraph',
}


def parse_test(path):
    """Yield ('sql', text), ('echo', text), ('dir', name, arg) or ('unsupported', name, arg)."""
    lines = open(path, encoding='utf-8', errors='replace').read().splitlines()
    delimiter = ';'
    i = 0
    n = len(lines)
    while i < n:
        raw = lines[i]
        s = raw.strip()
        if s == '' or s.startswith('#'):
            i += 1
            continue
        if s.startswith('--'):
            after = s[2:].strip()
            mm = re.match(r'([A-Za-z_]+)\s*(.*)$', after)
            name = mm.group(1) if mm else after
            arg = mm.group(2) if mm else ''
            if name == 'echo':
                yield ('echo', arg)
            elif name in ('disable_warnings', 'enable_warnings',
                          'disable_query_log', 'enable_query_log',
                          'disable_result_log', 'enable_result_log',
                          'enable_info', 'disable_info', 'sorted_result',
                          'query_vertical'):
                yield ('dir', name, arg)
            elif name in ('error', 'replace_column', 'replace_result', 'replace_regex'):
                yield ('dir', name, arg)
            elif name in SUPPORTED_NOOP_DIRECTIVES:
                yield ('dir', name, arg)
            elif name == 'delimiter':
                delimiter = arg.strip()
                yield ('dir', name, arg)
            else:
                yield ('unsupported', name, arg)
            i += 1
            continue
        # SQL statement: accumulate lines until delimiter at end of line
        stmt_lines = [s]
        line = s
        while not line.endswith(delimiter):
            i += 1
            if i >= n:
                break
            line = lines[i].strip()
            stmt_lines.append(line)
        if i >= n and not stmt_lines[-1].endswith(delimiter):
            break
        i += 1
        text = '\n'.join(stmt_lines)
        if text.endswith(delimiter):
            text = text[:-len(delimiter)]
        parts = split_statements(text, delimiter)
        if len(parts) == 1:
            yield ('sql', parts[0])
        else:
            for idx, stmt in enumerate(parts):
                if idx > 0:
                    stmt = stmt.lstrip()
                if stmt.strip():
                    yield ('sql', stmt)


def split_statements(text, delimiter):
    """Split a line/chunk on the active delimiter outside quotes and comments."""
    out = []
    buf = []
    i = 0
    n = len(text)
    dlen = len(delimiter)
    quote = None
    while i < n:
        ch = text[i]
        if quote:
            buf.append(ch)
            if ch == '\\' and i + 1 < n:
                i += 1
                buf.append(text[i])
            elif ch == quote:
                quote = None
            i += 1
            continue
        if ch in ("'", '"', '`'):
            quote = ch
            buf.append(ch)
            i += 1
            continue
        if text.startswith(delimiter, i):
            out.append(''.join(buf))
            buf = []
            i += dlen
            continue
        buf.append(ch)
        i += 1
    if buf:
        out.append(''.join(buf))
    return out


def format_val(v):
    if v is None:
        return 'NULL'
    if isinstance(v, bytes):
        return v.decode('utf-8', 'replace')
    return str(v)


def apply_replaces(line, st):
    for toks in st['replace_results']:
        for i in range(0, len(toks) - 1, 2):
            line = line.replace(toks[i], toks[i + 1])
    for rx, repl in st['replace_regex']:
        try:
            line = re.sub(rx, repl, line)
        except re.error:
            pass
    return line


def reset_state(st):
    st['sorted'] = False
    st['vertical'] = False
    st['error'] = None
    st['replace_cols'] = []
    st['replace_results'] = []
    st['replace_regex'] = []


def new_state():
    return {
        'warnings': True, 'query_log': True, 'result_log': True,
        'info': False, 'sorted': False, 'vertical': False, 'error': None,
        'replace_cols': [], 'replace_results': [], 'replace_regex': [],
    }


def run_test(conn, path):
    out = []
    st = new_state()
    unsupported = []
    for item in parse_test(path):
        kind = item[0]
        if kind == 'unsupported':
            unsupported.append(item[1:])
            continue
        if kind == 'echo':
            out.append(item[1])
            continue
        if kind == 'dir':
            name, arg = item[1], item[2]
            if name == 'disable_warnings':
                st['warnings'] = False
            elif name == 'enable_warnings':
                st['warnings'] = True
            elif name == 'disable_query_log':
                st['query_log'] = False
            elif name == 'enable_query_log':
                st['query_log'] = True
            elif name == 'disable_result_log':
                st['result_log'] = False
            elif name == 'enable_result_log':
                st['result_log'] = True
            elif name == 'enable_info':
                st['info'] = True
            elif name == 'disable_info':
                st['info'] = False
            elif name == 'sorted_result':
                st['sorted'] = True
            elif name == 'query_vertical':
                st['vertical'] = True
            elif name == 'error':
                codes = []
                for part in arg.split(','):
                    part = part.strip()
                    if part.isdigit():
                        codes.append(int(part))
                    else:
                        codes.append(SYMBOLIC_ERRORS.get(part, -999))
                st['error'] = codes
            elif name == 'replace_column':
                parts = arg.split(None, 1)
                if parts and parts[0].isdigit():
                    st['replace_cols'].append((int(parts[0]), parts[1] if len(parts) > 1 else ''))
            elif name == 'replace_result':
                st['replace_results'].append(arg.split())
            elif name == 'replace_regex':
                pat = arg
                if pat.startswith('/') and pat.count('/') >= 2:
                    body = pat[1:]
                    idx = body.rindex('/')
                    rx, repl = body[:idx], body[idx + 1:]
                    st['replace_regex'].append((rx, repl))
            continue
        # SQL statement
        sql = item[1]
        if st['query_log']:
            out.append(sql + ';')
        cur = conn.cursor()
        try:
            cur.execute(sql)
            if cur.description is not None:
                rows = cur.fetchall()
                hdr = [d[0] for d in cur.description]
                if st['result_log']:
                    if st['sorted']:
                        rows = sorted(rows, key=lambda r: tuple(format_val(x) for x in r))
                    if st['vertical']:
                        for r in rows:
                            for h, v in zip(hdr, r):
                                out.append(apply_replaces(f'{h}: {format_val(v)}', st))
                    else:
                        out.append(apply_replaces('\t'.join(hdr), st))
                        for r in rows:
                            vals = [format_val(v) for v in r]
                            for idx, repl in st['replace_cols']:
                                if 1 <= idx <= len(vals):
                                    vals[idx - 1] = repl
                            out.append(apply_replaces('\t'.join(vals), st))
            else:
                if st['info']:
                    out.append(f'affected rows: {cur.rowcount}')
        except Exception as e:
            errno = getattr(e, 'errno', None)
            sqlstate = getattr(e, 'sqlstate', None) or 'HY000'
            msg = getattr(e, 'msg', None) or str(e)
            # Official mtr prints expected errors (--error) in the result too,
            # in the form `ERROR <sqlstate>: <message>`.
            if st['error'] is not None and errno in st['error']:
                if st['result_log']:
                    out.append(f'ERROR {sqlstate}: {msg}')
            else:
                out.append(f'ERROR {sqlstate}: {msg}')
        finally:
            cur.close()
        reset_state(st)
    if unsupported:
        return None, unsupported
    flat = []
    for chunk in out:
        flat.extend(chunk.split('\n'))
    return flat, None


def reset_tables(port):
    try:
        conn = mysql.connector.connect(host='127.0.0.1', port=port, user='root',
                                       password='', connection_timeout=3)
        conn.autocommit = True
        cur = conn.cursor()
        cur.execute('CREATE DATABASE IF NOT EXISTS test')
        cur.execute('USE test')
        cur.execute('SHOW DATABASES')
        dbs = [r[0] for r in cur.fetchall()]
        for db in dbs:
            if db.lower() == 'information_schema':
                continue
            try:
                cur.execute(f'USE `{db}`')
                cur.execute('SHOW TABLES')
                tables = [r[0] for r in cur.fetchall()]
                for tb in tables:
                    try:
                        cur.execute(f'DROP TABLE IF EXISTS `{tb}`')
                    except Exception:
                        pass
            except Exception:
                pass
        cur.close()
        conn.close()
    except Exception:
        pass


def main():
    if len(sys.argv) < 3:
        print('usage: mtr_official.py <port> <suite_dir>')
        return 2
    port = int(sys.argv[1])
    suite = sys.argv[2]
    skip_path = os.path.join(suite, 'SKIP.txt')
    skip = {}
    if os.path.exists(skip_path):
        for line in open(skip_path, encoding='utf-8'):
            line = line.rstrip('\n')
            if not line or line.startswith('#'):
                continue
            parts = line.split('\t', 1)
            skip[parts[0]] = parts[1] if len(parts) > 1 else ''
    tests = []
    for dp, _, fn in os.walk(suite):
        if os.path.basename(dp) != 't':
            continue
        for f in sorted(fn):
            if not f.endswith('.test'):
                continue
            p = os.path.join(dp, f)
            rel = os.path.relpath(p, suite)
            rp = os.path.join(os.path.dirname(dp), 'r', f[:-5] + '.result')
            tests.append((rel, p, rp))
    tests.sort()
    passed = failed = skipped = 0
    for rel, p, rp in tests:
        if rel in skip:
            print(f'  skip {rel}: {skip[rel]}')
            skipped += 1
            continue
        if not os.path.exists(rp):
            print(f'  FAIL {rel}: missing official .result')
            failed += 1
            continue
        reset_tables(port)
        try:
            conn = mysql.connector.connect(host='127.0.0.1', port=port, user='root',
                                           password='', connection_timeout=5)
            conn.autocommit = True
            _setup_cur = conn.cursor()
            _setup_cur.execute('CREATE DATABASE IF NOT EXISTS test')
            _setup_cur.execute('USE test')
            _setup_cur.close()
            try:
                conn._socket.sock.settimeout(5.0)
            except Exception:
                pass
            out, unsup = run_test(conn, p)
            conn.close()
        except Exception as e:
            print(f'  FAIL {rel}: {e}')
            failed += 1
            continue
        if out is None:
            print(f'  FAIL {rel}: unsupported directive {unsup}')
            failed += 1
            continue
        exp = open(rp, encoding='utf-8', errors='replace').read().splitlines()
        if out == exp:
            passed += 1
            print(f'  ok   {rel}')
        else:
            failed += 1
            print(f'  FAIL {rel}')
            for line in list(difflib.unified_diff(exp, out, lineterm='', n=0))[:12]:
                print('       ' + line[:160])
    total = passed + failed + skipped
    skip_pct = (skipped * 100 // total) if total else 0
    print()
    print(f'== official mysql-test subset: total={total} passed={passed} failed={failed} '
          f'skipped={skipped} (skip {skip_pct}%) ==')
    if failed != 0:
        print('FAIL: official mysql-test subset has failures')
        return 1
    if total < 30:
        print(f'FAIL: suite has {total} cases, expected >= 30')
        return 1
    if skipped * 100 > total * 20:
        print('FAIL: skip ratio above 20%')
        return 1
    print('PASS: official mysql-test subset green (diffed against official .result)')
    return 0


if __name__ == '__main__':
    sys.exit(main())
