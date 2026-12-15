import os, re, json, sys, traceback

class ParseError(Exception): pass

TOKEN_RE = re.compile(r'''
    (?P<ws>[ \t\r\n]+)
  | (?P<lc>//[^\n]*)
  | (?P<bc>/\*.*?\*/)
  | (?P<raw>`[^`]*`)
  | (?P<str>"(?:\\.|[^"\\])*")
  | (?P<char>'(?:\\.|[^'\\])*')
  | (?P<num>(?:0[xX][0-9a-fA-F_]+|0[bB][01_]+|0[oO][0-7_]+|[0-9][0-9_]*(?:\.[0-9_]*)?(?:[eE][+-]?[0-9_]+)?|\.[0-9][0-9_]*(?:[eE][+-]?[0-9_]+)?)i?)
  | (?P<ident>[A-Za-z_][A-Za-z0-9_]*)
  | (?P<op><<=|>>=|&\^=|\.\.\.|:=|==|!=|<=|>=|&&|\|\||\+\+|--|<<|>>|&\^|\+=|-=|\*=|/=|%=|&=|\|=|\^=|<-|[{}()\[\],:;.+\-*/%&|^!<>=~])
''', re.X | re.S)

def _decode_double(body, line):
    val=[]
    j=0; n=len(body)
    while j<n:
        ch=body[j]
        if ch=='\\':
            j+=1
            if j>=n: raise ParseError(f'bad escape line {line}')
            e=body[j]
            mp={'n':'\n','t':'\t','r':'\r','a':'\a','b':'\b','f':'\f','v':'\v','\\':'\\','"':'"',"'":"'"}
            if e in mp: val.append(mp[e]); j+=1
            elif e=='x': val.append(chr(int(body[j+1:j+3],16))); j+=3
            elif e=='u': val.append(chr(int(body[j+1:j+5],16))); j+=5
            elif e=='U': val.append(chr(int(body[j+1:j+9],16))); j+=9
            elif e in '01234567':
                k=j
                while k<min(n,j+3) and body[k] in '01234567': k+=1
                val.append(chr(int(body[j:k],8))); j=k
            else: raise ParseError(f'escape {e} line {line}')
        else:
            val.append(ch); j+=1
    return ''.join(val)

def lex(s):
    toks=[]; last=0; line=1
    for m in TOKEN_RE.finditer(s):
        if m.start()!=last:
            bad=s[last:m.start()][:30]
            raise ParseError(f'unexpected char {bad!r} line {line}')
        line += s.count('\n', last, m.start())
        last=m.end(); kind=m.lastgroup; txt=m.group(0)
        if kind in ('ws','lc'): continue
        if kind=='bc':
            line += txt.count('\n'); continue
        if kind=='raw':
            toks.append(('str',txt[1:-1].replace('\r',''),line))
            line += txt.count('\n')
        elif kind=='str':
            toks.append(('str',_decode_double(txt[1:-1],line),line))
            line += txt.count('\n')
        elif kind=='char':
            toks.append(('char',_decode_double(txt[1:-1],line),line))
            line += txt.count('\n')
        elif kind=='num':
            toks.append(('num',txt,line))
        elif kind=='ident':
            toks.append(('ident',txt,line))
        else:
            toks.append(('op',txt,line))
    line += s.count('\n', last, len(s))
    toks.append(('eof','',line))
    return toks

class Parser:
    def __init__(self,toks):
        self.t=toks; self.i=0
    def peek(self,k=0):
        return self.t[min(self.i+k,len(self.t)-1)]
    def pop(self):
        tok=self.t[self.i]; self.i+=1; return tok
    def accept(self,val):
        if self.peek()[1]==val:
            self.i+=1; return True
        return False
    def expect(self,val):
        tok=self.peek()
        if tok[1]!=val: raise ParseError(f'expected {val} got {tok[1]!r} line {tok[2]}')
        self.i+=1; return tok
    def parse_type_text(self):
        # incremental type parser for complex type after tokens; only used in contexts.
        # Accumulate a textual type from brackets / identifiers / pointers / func? returns string.
        parts=[]; depth_brack=0
        while True:
            tok=self.peek()
            if tok[0]=='ident':
                parts.append(tok[1]); self.i+=1
                if tok[1]=='interface' and self.peek()[1]=='{' and self.peek(1)[1]=='}':
                    self.i+=2; parts.append('{}'); continue
                if self.accept('.'):
                    parts.append('.'); continue
                # optional generic [..]
                if self.peek()[1]=='[':
                    # '[' can be array/slice in type or generic args; consume balanced
                    depth=0; seg=''
                    while True:
                        t=self.pop(); seg+=t[1]
                        if t[1]=='[': depth+=1
                        elif t[1]==']':
                            depth-=1
                            if depth==0: break
                    parts.append(seg); continue
                # next could be '.' handled; else end unless '*'? 
                if self.peek()[1]=='.': self.expect('.'); parts.append('.'); continue
                break
            elif tok[1]=='[':
                depth=0; seg=''
                while True:
                    t=self.pop(); seg+=t[1]
                    if t[1]=='[': depth+=1
                    elif t[1]==']':
                        depth-=1
                        if depth==0: break
                parts.append(seg); continue
            elif tok[1]=='*':
                parts.append('*'); self.i+=1; continue
            elif tok[0]=='ident' and tok[1]=='map':
                parts.append(tok[1]); self.i+=1; continue
            else:
                break
        return ''.join(parts)
    def parse_expr(self, min_prec=0):
        left=self.parse_unary()
        while True:
            tok=self.peek()
            if tok[0]!='op': break
            op=tok[1]
            prec={'||':1,'&&':2,'==':3,'!=':3,'<':3,'<=':3,'>':3,'>=':3,'+':4,'-':4,'|':4,'^':4,'*':5,'/':5,'%':5,'<<':5,'>>':5,'&':5,'&^':5}.get(op)
            if prec is None or prec<min_prec: break
            self.i+=1
            right=self.parse_expr(prec+1)
            left=('bin',op,left,right)
        return left
    def parse_unary(self):
        tok=self.peek()
        if tok[0]=='op' and tok[1] in ('+','-','!','^','&','*','<-'):
            self.i+=1; return ('unary',tok[1],self.parse_unary())
        return self.parse_postfix()
    def parse_postfix(self):
        e=self.parse_primary()
        while True:
            tok=self.peek()
            if tok[1]=='(':
                args=self.parse_args()
                if e[0]=='ref': e=('call',e[1],args)
                else: e=('call_expr',e,args)
                continue
            if tok[1]=='{':
                if e[0]=='ref':
                    items=self.parse_fields()
                    e=('comp',e[1],items)
                    continue
                else:
                    break
            if tok[1]=='[':
                # index / slice expression: consume balanced bracket into raw expression
                self.i+=1; depth=1; raw=''
                while depth>0:
                    t=self.pop()
                    if t[1]=='[': depth+=1
                    elif t[1]==']':
                        depth-=1
                        if depth==0: break
                    raw+=t[1]
                e=('indexexpr',e,raw)
                continue
            if tok[1]=='.':
                self.i+=1; nxt=self.pop()
                if nxt[0]!='ident':
                    raise ParseError(f'bad selector token {nxt} line {tok[2]}')
                if e[0]=='ref':
                    e=('ref',e[1]+'.'+nxt[1])
                else:
                    e=('selector',e,nxt[1])
                continue
            break
        return e
    def parse_args(self):
        self.expect('('); args=[]
        while not self.accept(')'):
            if self.accept('...'): pass
            args.append(self.parse_expr())
            if self.accept('...'): pass
            if self.accept(')'): break
            self.expect(',')
        return args
    def parse_fields(self):
        self.expect('{'); items=[]
        while not self.accept('}'):
            # keyed? ident/string/number followed by ':'
            tok=self.peek(); nxt=self.peek(1)
            if nxt[1]==':' and tok[0] in ('ident','str','num'):
                key=tok[1]; self.i+=2
                val=self.parse_expr()
                items.append((key,val))
            else:
                val=self.parse_expr()
                items.append((None,val))
            if self.accept('}'): break
            if self.accept(','):
                # allow trailing comma } next loop
                continue
            raise ParseError(f'expected comma in composite at line {self.peek()[2]} token {self.peek()}')
        return items
    def parse_primary(self):
        tok=self.peek()
        kind,val,line=tok
        if kind=='str': self.i+=1; return ('lit',val)
        if kind=='num': self.i+=1; return ('numlit',val)
        if kind=='char': self.i+=1; return ('lit',val)
        if kind=='ident':
            # keywords
            if val in ('nil','true','false'):
                self.i+=1; return ('lit', None if val=='nil' else (val=='true'))
            if val=='func':
                raise ParseError('func literal')
            if val=='map':
                # map[K]V{...}
                self.i+=1; self.expect('[')
                kt=self.parse_type_text()
                self.expect(']')
                vt=self.parse_type_text()
                typ='map['+kt+']'+vt
                items=self.parse_fields()
                return ('comp',typ,items)
            if val=='struct':
                # struct{...}{...} maybe not
                raise ParseError('struct type literal')
            # dotted ref
            name=val; self.i+=1
            while self.peek()[1]=='.':
                self.i+=1; t2=self.pop()
                if t2[0]!='ident': raise ParseError('bad selector')
                name+='.'+t2[1]
            # after name: maybe generic type args? skip not expected
            if self.peek()[1]=='{':
                items=self.parse_fields()
                return ('comp',name,items)
            if self.peek()[1]=='(':
                args=self.parse_args()
                return ('call',name,args)
            return ('ref',name)
        if val=='(':
            self.i+=1
            # could be pointer type conversion (*T)(x); handle expr then )
            e=self.parse_expr()
            self.expect(')')
            # if followed ( then call? rare
            return ('paren',e)
        if val=='{':
            items=self.parse_fields()
            return ('anon',items)
        if val=='[':
            # slice/array type or composite/type conversion
            self.i+=1
            # parse contents until matching ] as type length/empty
            length=''; depth=1
            while depth>0:
                t=self.pop()
                if t[1]=='[': depth+=1
                elif t[1]==']':
                    depth-=1
                    if depth==0: break
                length+=t[1]
            typ='['+length+']'+self.parse_type_text()
            if self.peek()[1]=='{':
                items=self.parse_fields(); return ('comp',typ,items)
            if self.peek()[1]=='(':
                args=self.parse_args(); return ('call',typ,args)
            return ('ref',typ)
        if val=='*':
            # pointer type prefix e.g. *int(value)? rare
            self.i+=1
            typ='*'+self.parse_type_text()
            if self.peek()[1]=='{': return ('comp',typ,self.parse_fields())
            if self.peek()[1]=='(': return ('call',typ,self.parse_args())
            return ('ref',typ)
        raise ParseError(f'unexpected token {tok} at line {line}')

# ---------- value conversion ----------
class Unsupported(Exception): pass

def format_timespan_us(us):
    neg = us < 0
    us = abs(int(us))
    total_sec = us // 1_000_000
    frac = us % 1_000_000
    h = total_sec // 3600
    m = (total_sec % 3600) // 60
    sec = total_sec % 60
    out = f"{h:02d}:{m:02d}:{sec:02d}"
    if frac:
        out += "." + f"{frac:06d}".rstrip('0')
    return ("-" if neg else "") + out

def eval_expr(ast, constants=None, env=None):
    tag=ast[0]
    if tag=='lit': return ast[1]
    if tag=='numlit':
        t=ast[1].replace('_','')
        if t.endswith('i'): raise Unsupported('imaginary')
        if t.startswith(('0x','0X')): return int(t,16)
        if t.startswith(('0b','0B')): return int(t,2)
        if t.startswith(('0o','0O')): return int(t,8)
        if re.match(r'^0[0-7]+$',t): return int(t,8)
        if '.' in t or 'e' in t.lower(): return float(t)
        return int(t)
    if tag=='paren': return eval_expr(ast[1],constants,env)
    if tag=='ref':
        name=ast[1]
        if constants and name in constants: return constants[name]
        if env and name in env: return env[name]
        if name=='nil': return None
        if name in ('sql.True',): return True
        if name in ('sql.False',): return False
        if name in ('types.ZeroTime',): return '0000-00-00 00:00:00'
        if name in ('types.ZeroDateStr',): return '0000-00-00'
        if name in ('types.MaxTimespan',): return {'$timespan': '838:59:59'}
        if name in ('types.MinTimespan',): return {'$timespan': '-838:59:59'}
        if name in ('time.UTC','time.Local'): return 'UTC'
        # known constants
        if name.startswith('time.'):
            m={'time.January':1,'time.February':2,'time.March':3,'time.April':4,'time.May':5,'time.June':6,'time.July':7,'time.August':8,'time.September':9,'time.October':10,'time.November':11,'time.December':12}
            if name in m: return m[name]
            raise Unsupported('go-ref:'+name)
        if name in ('math.MaxInt8','math.MinInt8','math.MaxInt16','math.MinInt16','math.MaxInt32','math.MinInt32','math.MaxInt64','math.MinInt64','math.MaxUint8','math.MaxUint16','math.MaxUint32','math.MaxUint64'):
            vals={'math.MaxInt8':127,'math.MinInt8':-128,'math.MaxInt16':32767,'math.MinInt16':-32768,'math.MaxInt32':2147483647,'math.MinInt32':-2147483648,'math.MaxInt64':9223372036854775807,'math.MinInt64':-9223372036854775808,'math.MaxUint8':255,'math.MaxUint16':65535,'math.MaxUint32':4294967295,'math.MaxUint64':18446744073709551615}
            return vals[name]
        return {'$ref': name}
    if tag=='unary':
        op=ast[1]; v=eval_expr(ast[2],constants,env)
        if op=='-': return -v
        if op=='+': return +v
        if op=='!': return not v
        if op=='^': return ~v
        if op=='&': return v
        raise Unsupported('unary '+op)
    if tag=='bin':
        op=ast[1]; l=eval_expr(ast[2],constants,env); r=eval_expr(ast[3],constants,env)
        if op=='+':
            if isinstance(l,str) and isinstance(r,str): return l+r
            if isinstance(l,(int,float)) and isinstance(r,(int,float)): return l+r
            raise Unsupported('bin+ types')
        if op=='-' : return l-r
        if op=='*' : return l*r
        if op=='/' : return l/r
        if op=='%' : return l%r
        if op=='|': return l|r
        if op=='&': return l&r
        if op=='<<': return l<<r
        if op=='>>': return l>>r
        raise Unsupported('bin '+op)
    if tag=='selector':
        return {'$expr': 'selector'}
    if tag=='indexexpr':
        return {'$expr': 'index'}
    if tag=='call_expr':
        return {'$expr': 'call_expr'}
    if tag=='call':
        name=ast[1]
        try:
            args=[eval_expr(a,constants,env) for a in ast[2]]
        except Exception:
            args=[]
        if name in ('append','make','len','cap') or name.startswith('fmt.'):
            return {'$call': name, 'args': args}
        if name in ('int','int8','int16','int32','int64','uint','uint8','uint16','uint32','uint64','byte','rune'):
            return int(args[0])
        if name in ('float32','float64'):
            return float(args[0])
        if name=='string':
            return str(args[0])
        if name=='[]byte' or name=='[]uint8':
            a=args[0]
            if isinstance(a,bytes): return a
            if isinstance(a,str): return a.encode('utf-8')
            raise Unsupported('[]byte arg')
        if name=='[]string':
            return list(args)
        if name in ('sql.NewRow','NewRow'):
            a=[eval_expr(x,constants,env) for x in ast[2]]
            return a
        if name in ('types.NewOkResult','gmstypes.NewOkResult'):
            return {'$ok_result': args[0] if args else 0}
        if name in ('NewUpdateResult',):
            return {'$update_result': args}
        if name in ('types.Timespan',):
            if args and isinstance(args[0], (int,float)):
                return {'$timespan': format_timespan_us(int(args[0]))}
            return {'$call': name, 'args': args}
        if name=='time.Date':
            try:
                y,mo,d,h,mi,se=[int(x) for x in args[:6]]
                if h==0 and mi==0 and se==0:
                    return f'{y:04d}-{mo:02d}-{d:02d}'
                return f'{y:04d}-{mo:02d}-{d:02d} {h:02d}:{mi:02d}:{se:02d}'
            except Exception:
                return {'$call':name,'args':args}
        if name in ('time.UTC','time.Local'):
            return 'UTC'
        if name in ('sql.Timestamp',):
            return args[0]
        return {'$call': name, 'args': args}
    if tag=='comp':
        typ=ast[1].replace(' ',''); items=ast[2]
        if any(k is not None for k,_ in items):
            out={}
            for k,v in items:
                if k is None:
                    out['$unsupported']='mixed composite'
                    continue
                try: out[str(k)]=eval_expr(v,constants,env)
                except Exception as e: out[str(k)]={'$unsupported':str(e)}
            return out
        if typ in ('[]byte','[]uint8') and all(not isinstance(eval_expr(v,constants,env), (dict,list)) for _,v in items):
            try: return {'$bytes': bytes(int(eval_expr(v,constants,env)) for _,v in items).hex()}
            except Exception: pass
        if typ.startswith('map['):
            # unkeyed map? convert to dict if pairs? normally keyed parsed as dict above
            return {'$unsupported':'unkeyed_map'}
        out=[]
        for _,v in items:
            try: out.append(eval_expr(v,constants,env))
            except Exception as e: out.append({'$unsupported':str(e)})
        return out
    if tag=='anon':
        items=ast[1]
        if any(k is not None for k,_ in items):
            out={}
            for k,v in items:
                if k is None:
                    out['$unsupported']='mixed anon'; continue
                try: out[str(k)]=eval_expr(v,constants,env)
                except Exception as e: out[str(k)]={'$unsupported':str(e)}
            return out
        out=[]
        for _,v in items:
            try: out.append(eval_expr(v,constants,env))
            except Exception as e: out.append({'$unsupported':str(e)})
        return out
    return {'$unsupported':'ast '+tag}


TARGET_KINDS = {
    '[]ScriptTest': 'script',
    '[]QueryTest': 'query',
    '[]WriteQueryTest': 'write',
    '[]QueryErrorTest': 'query_error',
    '[]GenericErrorQueryTest': 'generic_error',
}

def find_init_end(s, start):
    """Find the end offset of a top-level Go var initializer starting at start."""
    n=len(s); i=start; depth=0; last=''; line_start=True
    while i<n and s[i] in ' \t\r\n':
        i+=1
    j=i
    while j<n:
        c=s[j]
        if c=='/' and j+1<n and s[j+1]=='/':
            k=s.find('\n',j+2); j=n if k<0 else k; continue
        if c=='/' and j+1<n and s[j+1]=='*':
            k=s.find('*/',j+2)
            if k<0: return n
            j=k+2; continue
        if c=='"':
            j+=1
            while j<n:
                if s[j]=='\\': j+=2; continue
                if s[j]=='"': j+=1; break
                j+=1
            last='"'; continue
        if c=='`':
            k=s.find('`',j+1)
            j=n if k<0 else k+1
            last='`'; continue
        if c=="'":
            j+=1
            while j<n:
                if s[j]=='\\': j+=2; continue
                if s[j]=="'": j+=1; break
                j+=1
            last="'"; continue
        if c in '({[':
            depth+=1; last=c; j+=1; continue
        if c in ')}]':
            depth=max(0,depth-1); last=c; j+=1; continue
        if c=='\n' and depth==0:
            # allow explicit continuation after a binary operator/comma or before a leading dot
            k=j+1
            while k<n and s[k] in ' \t\r\n': k+=1
            nxt=s[k] if k<n else ''
            if last in '+-*/%&|^,=<>!' or nxt in '.+-*/%&|^':
                j+=1; continue
            return j
        if not c.isspace():
            last=c
        j+=1
    return n

def norm_value(v):
    import math
    if isinstance(v, dict):
        out={}
        for k,val in v.items():
            out[str(k)]=norm_value(val)
        return out
    if isinstance(v, (list, tuple)):
        return [norm_value(x) for x in v]
    if isinstance(v, (bytes, bytearray)):
        return {'$bytes': bytes(v).hex()}
    if isinstance(v, float):
        if math.isnan(v) or math.isinf(v):
            return {'$float': repr(v)}
        return v
    if isinstance(v, bool) or v is None or isinstance(v, (int, str)):
        return v
    return {'$unsupported': type(v).__name__}

def markers_in(v, path=''):
    out=[]
    if isinstance(v, dict):
        if any(str(k).startswith('$') and k not in ('$bytes','$ok_result','$update_result','$timespan') for k in v.keys()):
            out.append((path or '<root>', str(v)))
        else:
            for k,val in v.items():
                out += markers_in(val, path+'.'+str(k) if path else str(k))
    elif isinstance(v, list):
        for i,val in enumerate(v):
            out += markers_in(val, f'{path}[{i}]')
    return out

def ref_name(v):
    if isinstance(v, dict) and set(v.keys())=={'$ref'}:
        return str(v['$ref'])
    return None

def parse_columns_names(v):
    if v is None: return [], []
    unsup=[]
    names=[]
    if not isinstance(v, list):
        return [], [f'expected_columns:{type(v).__name__}']
    for i,item in enumerate(v):
        if isinstance(item, dict):
            nm=item.get('Name')
            if isinstance(nm, str): names.append(nm)
            else:
                names.append(None); unsup.append(f'expected_columns[{i}].Name')
        else:
            names.append(None); unsup.append(f'expected_columns[{i}]')
    return names, unsup

def eval_field_map(item_ast, constants):
    tag=item_ast[0]
    if tag=='anon':
        pairs=item_ast[1]
    elif tag=='comp':
        pairs=item_ast[2]
    else:
        return None, f'non-struct entry {tag}'
    if any(k is None for k,_ in pairs):
        return None, f'non-struct unkeyed entry {tag}'
    fields={}
    for k,astv in pairs:
        try:
            fields[str(k)] = eval_expr(astv, constants)
        except Exception as e:
            fields[str(k)] = {'$unsupported': f'{type(e).__name__}: {e}'}
    return fields, None

def normalize_assertion(fields, constants):
    unsupported=[]
    def get(name, default=None):
        return fields.get(name, default)
    query=get('Query')
    if not isinstance(query, str):
        unsupported.append('query_not_literal')
        query=None
    exp_present='Expected' in fields
    expected=norm_value(get('Expected')) if exp_present else None
    if exp_present:
        for path,desc in markers_in(expected):
            unsupported.append('expected_expr'+(':'+path if path else ''))
    err_raw=get('ExpectedErr')
    expected_err=None
    if err_raw is not None:
        rn=ref_name(err_raw)
        if rn: expected_err=rn
        else:
            expected_err=repr(err_raw)[:200]
            unsupported.append('expected_err_expr')
    expected_err_str=get('ExpectedErrStr')
    if expected_err_str is not None:
        if not isinstance(expected_err_str,str):
            unsupported.append('expected_err_str_expr'); expected_err_str=repr(expected_err_str)[:200]
    expected_cols=None
    if 'ExpectedColumns' in fields and get('ExpectedColumns') is not None:
        names,uns=parse_columns_names(norm_value(get('ExpectedColumns')))
        if names: expected_cols=names
        unsupported+=uns
    return {
        'query': query,
        'expected_present': exp_present,
        'expected': expected,
        'expected_err': expected_err,
        'expected_err_str': expected_err_str,
        'expected_columns': expected_cols,
        'skip_results_check': bool(get('SkipResultsCheck', False)),
        'skip_warnings': bool(get('SkipWarnings', False)),
        'skip': bool(get('Skip', False)),
        'dialect': get('Dialect') if isinstance(get('Dialect'),str) else '',
        'new_session': bool(get('NewSession', False)),
        'warning': get('ExpectedWarning') if get('ExpectedWarning') not in (None,0) else 0,
        'warnings_count': get('ExpectedWarningsCount') if get('ExpectedWarningsCount') not in (None,0) else 0,
        'warning_substring': get('ExpectedWarningMessageSubstring') if get('ExpectedWarningMessageSubstring') not in (None,'') else '',
        'expected_indexes': get('ExpectedIndexes') if get('ExpectedIndexes') not in (None,[]) else [],
        'join_types': get('JoinTypes') if get('JoinTypes') not in (None,[]) else [],
        'expected_plan': get('ExpectedPlan') if get('ExpectedPlan') not in (None,'') else '',
        'check_indexed_access': bool(get('CheckIndexedAccess', False)),
        'bindings': get('Bindings') if get('Bindings') not in (None,{},[]) else None,
        'unsupported': unsupported,
    }

def norm_string_list(v, field):
    if v is None: return [], []
    if not isinstance(v,list): return [], [f'{field}_not_list']
    uns=[]; out=[]
    for i,item in enumerate(v):
        if isinstance(item,str): out.append(item)
        else:
            uns.append(f'{field}[{i}]_not_literal')
            out.append(None)
    return out, uns

def normalize_entry(kind, fields, constants):
    unsupported=[]
    common={'kind':kind,'name':None,'skip':False,'dialect':'','unsupported':unsupported}
    def sfield(name):
        v=fields.get(name)
        return v if isinstance(v,str) else ''
    if 'Skip' in fields and fields.get('Skip') not in (None, False, {}) and fields.get('Skip') is not True:
        unsupported.append('skip_expr')
    if kind=='script':
        name=fields.get('Name')
        if not isinstance(name,str):
            if name is not None: unsupported.append('name_not_literal')
        common['name']=name if isinstance(name,str) else None
        common['skip']=bool(fields.get('Skip', False))
        common['dialect']=sfield('Dialect')
        setup,uns=norm_string_list(fields.get('SetUpScript'), 'setup')
        unsupported+=uns
        assertions=[]
        raw_assertions=fields.get('Assertions')
        if raw_assertions is not None:
            if not isinstance(raw_assertions,list):
                unsupported.append('assertions_not_list')
            else:
                # assertions are normalized already as list of dicts if evaluator evaluated them; but
                # we need field-level markers; parse directly from AST in caller when available.
                for a in raw_assertions:
                    if isinstance(a,dict):
                        assertions.append(normalize_assertion(a,constants))
                    else:
                        unsupported.append('assertion_not_struct')
        if not assertions and 'Query' in fields:
            assertions.append(normalize_assertion(fields, constants))
        if any(x is not None for x in setup):
            pass
        if 'Dialect' in fields and not isinstance(fields.get('Dialect'),str) and fields.get('Dialect') is not None:
            unsupported.append('dialect_expr')
        if fields.get('ExpectedIndexes') not in (None,[]): unsupported.append('plan-index-assertion')
        if fields.get('JoinTypes') not in (None,[]): unsupported.append('plan-join-assertion')
        common.update({'setup':setup,'assertions':assertions})
    elif kind=='query':
        query=fields.get('Query')
        if not isinstance(query,str): unsupported.append('query_not_literal'); query=None
        expected_present='Expected' in fields
        expected=norm_value(fields.get('Expected')) if expected_present else None
        if expected_present:
            for path,desc in markers_in(expected): unsupported.append('expected_expr'+(':'+path if path else ''))
        err_raw=fields.get('ExpectedErr'); expected_err=None
        if err_raw is not None:
            rn=ref_name(err_raw)
            if rn: expected_err=rn
            else: expected_err=repr(err_raw)[:200]; unsupported.append('expected_err_expr')
        err_str=fields.get('ExpectedErrStr')
        if err_str is not None and not isinstance(err_str,str):
            unsupported.append('expected_err_str_expr'); err_str=repr(err_str)[:200]
        exp_cols=None
        if 'ExpectedColumns' in fields and fields.get('ExpectedColumns') is not None:
            names,uns=parse_columns_names(norm_value(fields.get('ExpectedColumns')))
            if names: exp_cols=names
            unsupported+=uns
        if fields.get('Dialect') not in (None,'','mysql'): pass
        if 'Bindings' in fields and fields.get('Bindings') not in (None,{},[]): unsupported.append('prepared-bindings')
        if fields.get('UsesValueRowIter') not in (None,False): unsupported.append('upstream-row-iter-assertion')
        common.update({'query':query,'expected_present':expected_present,'expected':expected,
            'expected_err':expected_err,'expected_err_str':err_str if isinstance(err_str,str) or err_str is None else None,
            'expected_columns':exp_cols,'skip_results_check':bool(fields.get('SkipResultsCheck',False)),
            'skip_warnings':bool(fields.get('SkipWarnings',False)),
            'skip':bool(fields.get('Skip',False)),'dialect':fields.get('Dialect') if isinstance(fields.get('Dialect'),str) else '',
            'warning':fields.get('ExpectedWarning') if fields.get('ExpectedWarning') not in (None,0) else 0,
            'warnings_count':fields.get('ExpectedWarningsCount') if fields.get('ExpectedWarningsCount') not in (None,0) else 0,
            'warning_substring':fields.get('ExpectedWarningMessageSubstring') if fields.get('ExpectedWarningMessageSubstring') not in (None,'') else '',
            'expected_indexes':fields.get('ExpectedIndexes') if fields.get('ExpectedIndexes') not in (None,[]) else [],
            'join_types':fields.get('JoinTypes') if fields.get('JoinTypes') not in (None,[]) else [],
        })
        if fields.get('ExpectedIndexes') not in (None,[]): unsupported.append('plan-index-assertion')
        if fields.get('JoinTypes') not in (None,[]): unsupported.append('plan-join-assertion')
    elif kind=='query_error':
        query=fields.get('Query')
        if not isinstance(query,str): unsupported.append('query_not_literal'); query=None
        err_raw=fields.get('ExpectedErr'); expected_err=None
        if err_raw is not None:
            rn=ref_name(err_raw)
            if rn: expected_err=rn
            else: expected_err=repr(err_raw)[:200]; unsupported.append('expected_err_expr')
        err_str=fields.get('ExpectedErrStr')
        if err_str is not None and not isinstance(err_str,str):
            unsupported.append('expected_err_str_expr'); err_str=repr(err_str)[:200]
        if 'Bindings' in fields and fields.get('Bindings') not in (None,{},[]): unsupported.append('prepared-bindings')
        common.update({'query':query,'expected_err':expected_err,'expected_err_str':err_str,
            'skip':bool(fields.get('Skip',False))})
    elif kind=='generic_error':
        query=fields.get('Query')
        if not isinstance(query,str): unsupported.append('query_not_literal'); query=None
        name=fields.get('Name')
        common['name']=name if isinstance(name,str) else None
        if 'Bindings' in fields and fields.get('Bindings') not in (None,{},[]): unsupported.append('prepared-bindings')
        common.update({'query':query,'expected_any_error':True})
    elif kind=='write':
        wq=fields.get('WriteQuery'); sq=fields.get('SelectQuery')
        if not isinstance(wq,str): unsupported.append('write_query_not_literal'); wq=None
        if sq is not None and not isinstance(sq,str): unsupported.append('select_query_not_literal'); sq=None
        expw=norm_value(fields.get('ExpectedWriteResult')) if 'ExpectedWriteResult' in fields else None
        exps=norm_value(fields.get('ExpectedSelect')) if 'ExpectedSelect' in fields else None
        for path,desc in markers_in(expw or []): unsupported.append('expected_write_expr'+(':'+path if path else ''))
        for path,desc in markers_in(exps or []): unsupported.append('expected_select_expr'+(':'+path if path else ''))
        if fields.get('Dialect') not in (None,'','mysql'): pass
        if 'Bindings' in fields and fields.get('Bindings') not in (None,{},[]): unsupported.append('prepared-bindings')
        common.update({'write_query':wq,'expected_write_result':expw,'select_query':sq,'expected_select':exps,
            'expected_write_present':'ExpectedWriteResult' in fields,'expected_select_present':'ExpectedSelect' in fields,
            'skip':bool(fields.get('Skip',False)),'dialect':fields.get('Dialect') if isinstance(fields.get('Dialect'),str) else ''})
    return common

def parse_assertion_ast(ast_item, constants):
    fields,err=eval_field_map(ast_item,constants)
    if fields is None:
        return None,err
    return normalize_assertion(fields,constants), None

def extract_cases(upstream_root=None):
    if upstream_root is None:
        here=os.path.dirname(os.path.abspath(__file__))
        upstream_root=os.path.join(here,'upstream','enginetest','queries')
    files=sorted(f for f in os.listdir(upstream_root) if f.endswith('.go'))
    # pass 1: parse declarations and build simple constant env
    decls=[]; constants={}; parse_failures=[]; unconverted=[]; decl_meta=[]
    var_re=re.compile(r'(?m)^var\s+([A-Za-z_]\w*)\s*=\s*')
    for fn in files:
        text=open(os.path.join(upstream_root,fn),errors='replace').read()
        for m in var_re.finditer(text):
            name=m.group(1); start=m.end(); end=find_init_end(text,start); expr=text[start:end]
            try:
                ast=Parser(lex(expr)).parse_expr()
            except Exception as e:
                parse_failures.append({'file':fn,'var':name,'error':f'{type(e).__name__}: {e}'})
                decl_meta.append({'file':fn,'var':name,'type':None,'entries':0,'converted':False,'error':str(e)[:200]})
                continue
            decls.append((fn,name,ast))
    # constants from non-target declarations (top-level simple values)
    for fn,name,ast in decls:
        rtype=ast[1] if ast[0]=='comp' else None
        if rtype in TARGET_KINDS or rtype in ('[]string',):
            continue
        if fn.startswith('queries') or True:
            try:
                val=eval_expr(ast,{})
                if not isinstance(val,dict) or not any(str(k).startswith('$') for k in val):
                    # avoid huge composite constants; only simple refs/calls/lits
                    if not (isinstance(val,dict) and any(k in val for k in ('Name','Query','Assertions'))):
                        constants[name]=val
            except Exception:
                pass
    cases=[]
    for fn,name,ast in decls:
        rtype=ast[1] if ast[0]=='comp' else None
        if rtype not in TARGET_KINDS:
            if rtype:
                unconverted.append({'file':fn,'var':name,'type':rtype,'entries':len(ast[2]) if ast[0]=='comp' else 0})
            decl_meta.append({'file':fn,'var':name,'type':rtype,'entries':len(ast[2]) if ast[0]=='comp' else 0,'converted':False})
            continue
        kind=TARGET_KINDS[rtype]
        items=ast[2] if ast[0]=='comp' else []
        decl_meta.append({'file':fn,'var':name,'type':rtype,'entries':len(items),'converted':True})
        for idx,(key,item_ast) in enumerate(items):
            if key is not None:
                parse_failures.append({'file':fn,'var':name,'index':idx,'error':'keyed slice element'})
                continue
            fields,err=eval_field_map(item_ast,constants)
            if fields is None:
                parse_failures.append({'file':fn,'var':name,'index':idx,'error':err})
                continue
            # For ScriptTest assertions we want field-level parsing from AST to catch unsupported per assertion
            entry=normalize_entry(kind,fields,constants)
            if kind=='script':
                # reparse assertions from AST to normalize individually without losing markers
                f2={}
                pairs=item_ast[1] if item_ast[0]=='anon' else item_ast[2]
                ast_fields={str(k):v for k,v in pairs}
                assertions=[]
                if 'Assertions' in ast_fields:
                    raw_ast=ast_fields['Assertions']
                    def list_elements(x):
                        if x[0] in ('comp','anon'):
                            return [v for _,v in x[2]]
                        return None
                    elems=list_elements(raw_ast)
                    if elems is not None:
                        for ai,aast in enumerate(elems):
                            af,err=eval_field_map(aast,constants)
                            if af is None:
                                entry['unsupported'].append(f'assertion[{ai}]:{err}')
                                continue
                            assertions.append(normalize_assertion(af,constants))
                    elif raw_ast[0]=='lit' and raw_ast[1] is None:
                        pass
                    else:
                        entry['unsupported'].append('assertions_not_list')
                if 'Query' in fields and not assertions:
                    assertions.append(normalize_assertion(fields,constants))
                entry['assertions']=assertions
                # parse setup from AST if possible
                if 'SetUpScript' in fields and not isinstance(fields.get('SetUpScript'),list):
                    entry['unsupported'].append('setup_not_list')
            entry.update({'id':f'{fn}:{name}:{idx}','file':fn,'declaration':name,'index':idx})
            entry=norm_value(entry)
            cases.append(entry)
    inventory={
        'upstream':{'repo':'https://github.com/dolthub/go-mysql-server','commit':'d483d117d2d7e7624c86f3d21afd2b1657d21221','file':'enginetest/queries'},
        'files':len(files),
        'declarations':decl_meta,
        'unconverted_declarations':unconverted,
        'parse_failures':parse_failures,
        'counts':{
            'cases':len(cases),
            'by_kind':{k:sum(1 for c in cases if c['kind']==k) for k in sorted(set(c['kind'] for c in cases))},
            'with_unsupported_markers':sum(1 for c in cases if c.get('unsupported')),
        },
    }
    return cases, inventory

def main():
    import argparse
    ap=argparse.ArgumentParser()
    ap.add_argument('--upstream-root', default=None)
    ap.add_argument('--out', default=None)
    ap.add_argument('--inventory-out', default=None)
    ap.add_argument('--stats', action='store_true')
    args=ap.parse_args()
    cases,inv=extract_cases(args.upstream_root)
    if args.out:
        with open(args.out,'w',encoding='utf-8') as f: json.dump(cases,f,ensure_ascii=False,indent=1)
    if args.inventory_out:
        with open(args.inventory_out,'w',encoding='utf-8') as f: json.dump(inv,f,ensure_ascii=False,indent=1)
    print(json.dumps(inv['counts'],ensure_ascii=False,indent=2))
    print('unconverted declarations:',len(inv['unconverted_declarations']))
    print('parse failures:',len(inv['parse_failures']))
    for p in inv['parse_failures'][:10]: print('  PF',p)
    if args.stats:
        for k in inv['counts']['by_kind']:
            ks=[c for c in cases if c['kind']==k]
            print(k,'cases',len(ks),'with unsupported',sum(1 for c in ks if c.get('unsupported')))

if __name__=='__main__':
    main()

